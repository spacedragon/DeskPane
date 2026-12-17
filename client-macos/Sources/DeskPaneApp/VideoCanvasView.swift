import AppKit
import AVFoundation
import CoreMedia
import CoreVideo
import DeskPaneCore
import os

/// Zero-copy AppKit video presentation canvas backed by `AVSampleBufferDisplayLayer` for 4K60
/// 8-bit NV12 `CVPixelBuffer` playback, plus keyboard/mouse/scroll capture gated on focus & control.
final class VideoCanvasView: NSView {
    private static let logger = Logger(subsystem: "com.deskpane.client", category: "VideoCanvas")

    private let displayLayer = AVSampleBufferDisplayLayer()
    private let latestFrameSlot = BoundedFrameSlot<VideoFrame>()
    private var sampleBufferBuilder = VideoSampleBufferBuilder()
    private let cursorFactory = LocalCursorFactory()
    private var trackingAreaRef: NSTrackingArea?
    private var videoRectTrackingAreaRef: NSTrackingArea?
    private var isDragging = false
    private var previousModifiers: NSEvent.ModifierFlags = []
    private var lastAppliedAppearance: LocalCursorAppearance = .systemDefault

    private var lastDimensions: VideoDimensions? {
        sampleBufferBuilder.lastDimensions
    }

    private(set) var videoDisplayRect: CGRect = .zero
    private(set) var presentedFrameCount: UInt64 = 0
    private(set) var presentationFailureCount: UInt64 = 0
    private(set) var lastPresentationErrorStatus: OSStatus?

    var inputController: InputSessionController?
    var cursorController: CursorPresentationController? {
        didSet {
            oldValue?.onOutputChange = nil
            if let controller = cursorController {
                controller.onOutputChange = { [weak self] _ in
                    self?.applyCursorPresentationUpdate()
                }
                refreshCursorPresentation()
            } else if Thread.isMainThread, lastAppliedAppearance != .systemDefault {
                lastAppliedAppearance = .systemDefault
                window?.invalidateCursorRects(for: self)
                NSCursor.arrow.set()
            }
        }
    }
    var onPresentedFrame: ((VideoDimensions) -> Void)?
    var onPresentationError: ((OSStatus, String) -> Void)?

    deinit {
        cursorController?.onOutputChange = nil
    }

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        setupLayer()
    }

    required init?(coder: NSCoder) {
        super.init(coder: coder)
        setupLayer()
    }

    private func setupLayer() {
        wantsLayer = true
        let rootLayer = CALayer()
        rootLayer.backgroundColor = NSColor.black.cgColor
        displayLayer.videoGravity = .resizeAspect
        displayLayer.backgroundColor = NSColor.black.cgColor
        displayLayer.frame = bounds
        displayLayer.autoresizingMask = [.layerWidthSizable, .layerHeightSizable]
        rootLayer.addSublayer(displayLayer)
        layer = rootLayer
    }

    override var acceptsFirstResponder: Bool { true }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        displayLayer.frame = bounds
        CATransaction.commit()
        updateVideoDisplayRectIfNeeded()
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        super.viewWillMove(toWindow: newWindow)
        if newWindow == nil {
            cursorController?.setPointerInVideoRect(false)
            if lastAppliedAppearance != .systemDefault {
                lastAppliedAppearance = .systemDefault
                NSCursor.arrow.set()
            }
        }
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let existing = trackingAreaRef {
            removeTrackingArea(existing)
        }
        let area = NSTrackingArea(
            rect: bounds,
            options: [.activeInKeyWindow, .mouseMoved, .mouseEnteredAndExited, .inVisibleRect],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
        trackingAreaRef = area

        rebuildVideoRectTrackingArea()
    }

    override func resetCursorRects() {
        super.resetCursorRects()
        guard let cursorController, !videoDisplayRect.isEmpty else { return }
        let rectAppearance = cursorController.videoRectAppearance
        guard rectAppearance != .systemDefault else { return }
        addCursorRect(videoDisplayRect, cursor: cursorFactory.cursor(for: rectAppearance))
    }

    override func cursorUpdate(with event: NSEvent) {
        syncPointerInVideoRect(from: event)
        let appearance = cursorController?.appearance ?? .systemDefault
        lastAppliedAppearance = appearance
        cursorFactory.cursor(for: appearance).set()
    }

    override func mouseEntered(with event: NSEvent) {
        syncPointerInVideoRect(from: event)
    }

    override func mouseExited(with event: NSEvent) {
        if event.trackingArea === videoRectTrackingAreaRef || event.trackingArea === trackingAreaRef {
            cursorController?.setPointerInVideoRect(false)
        } else {
            syncPointerInVideoRect(from: event)
        }
    }

    /// Re-evaluates pointer containment in `videoDisplayRect`, invalidates AppKit cursor rects,
    /// and immediately updates the active cursor when appearance transitions (or when forced
    /// after a full-screen/layout transition).
    func refreshCursorPresentation(forceReapply: Bool = false) {
        guard Thread.isMainThread else {
            DispatchQueue.main.async { [weak self] in
                self?.refreshCursorPresentation(forceReapply: forceReapply)
            }
            return
        }
        let inside = isCurrentPointerInsideVideoDisplayRect()
        cursorController?.setPointerInVideoRect(inside)
        applyCursorPresentationUpdate(forceReapply: forceReapply)
    }

    /// Synchronizes `AVSampleBufferDisplayLayer` bounds, recomputes `videoDisplayRect` and its
    /// tracking area, and refreshes cursor presentation after layout or full-screen transitions.
    func refreshGeometryAndCursorPresentation(forceReapplyCursor: Bool = false) {
        guard Thread.isMainThread else {
            DispatchQueue.main.async { [weak self] in
                self?.refreshGeometryAndCursorPresentation(forceReapplyCursor: forceReapplyCursor)
            }
            return
        }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        displayLayer.frame = bounds
        CATransaction.commit()
        updateVideoDisplayRectIfNeeded()
        refreshCursorPresentation(forceReapply: forceReapplyCursor)
    }

    private func rebuildVideoRectTrackingArea() {
        if let existing = videoRectTrackingAreaRef {
            removeTrackingArea(existing)
            videoRectTrackingAreaRef = nil
        }
        guard !videoDisplayRect.isEmpty else { return }
        let videoArea = NSTrackingArea(
            rect: videoDisplayRect,
            options: [.activeInKeyWindow, .mouseEnteredAndExited, .cursorUpdate],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(videoArea)
        videoRectTrackingAreaRef = videoArea
    }

    private func recomputeVideoDisplayRect() -> CGRect {
        guard let dims = lastDimensions else { return .zero }
        let rect = ViewportLayout.effectiveVideoRect(
            containerSize: bounds.size,
            videoDimensions: dims
        )
        guard rect.width > 0, rect.height > 0 else { return .zero }
        return rect.offsetBy(dx: bounds.origin.x, dy: bounds.origin.y)
    }

    private func updateVideoDisplayRectIfNeeded() {
        let newRect = recomputeVideoDisplayRect()
        guard !Self.rectsNearlyEqual(videoDisplayRect, newRect) else { return }
        videoDisplayRect = newRect
        rebuildVideoRectTrackingArea()
        refreshCursorPresentation()
    }

    private func syncPointerInVideoRect(from event: NSEvent) {
        guard !videoDisplayRect.isEmpty else {
            cursorController?.setPointerInVideoRect(false)
            return
        }
        let pt = convert(event.locationInWindow, from: nil)
        let inside = visibleRect.contains(pt) && videoDisplayRect.contains(pt)
        cursorController?.setPointerInVideoRect(inside)
    }

    private func isCurrentPointerInsideVideoDisplayRect() -> Bool {
        guard let window, !videoDisplayRect.isEmpty else { return false }
        let windowPoint = window.mouseLocationOutsideOfEventStream
        let viewPoint = convert(windowPoint, from: nil)
        return visibleRect.contains(viewPoint) && videoDisplayRect.contains(viewPoint)
    }

    private func applyCursorPresentationUpdate(forceReapply: Bool = false) {
        guard Thread.isMainThread else {
            DispatchQueue.main.async { [weak self] in
                self?.applyCursorPresentationUpdate(forceReapply: forceReapply)
            }
            return
        }
        let targetAppearance = cursorController?.appearance ?? .systemDefault
        window?.invalidateCursorRects(for: self)
        let shouldApply = targetAppearance != lastAppliedAppearance
            || (forceReapply && (window?.isKeyWindow ?? false))
        if shouldApply {
            lastAppliedAppearance = targetAppearance
            cursorFactory.cursor(for: targetAppearance).set()
        }
    }

    private static func rectsNearlyEqual(_ lhs: CGRect, _ rhs: CGRect) -> Bool {
        abs(lhs.origin.x - rhs.origin.x) < 0.25
            && abs(lhs.origin.y - rhs.origin.y) < 0.25
            && abs(lhs.size.width - rhs.size.width) < 0.25
            && abs(lhs.size.height - rhs.size.height) < 0.25
    }

    /// Accepts a captured video frame from any background queue into a 1-slot bounded buffer
    /// (dropping older unrendered frames) and schedules rendering on the main queue.
    func enqueueFrame(_ frame: VideoFrame) {
        let shouldSchedule = !latestFrameSlot.push(frame)
        if shouldSchedule {
            DispatchQueue.main.async { [weak self] in
                self?.presentLatestFrame()
            }
        }
    }

    func clearDisplay() {
        latestFrameSlot.clear()
        if Thread.isMainThread {
            resetDisplayOnMainThread()
        } else {
            DispatchQueue.main.async { [weak self] in
                self?.resetDisplayOnMainThread()
            }
        }
    }

    private func resetDisplayOnMainThread() {
        displayLayer.flushAndRemoveImage()
        sampleBufferBuilder.reset()
        presentedFrameCount = 0
        presentationFailureCount = 0
        lastPresentationErrorStatus = nil
        updateVideoDisplayRectIfNeeded()
    }

    private func presentLatestFrame() {
        guard let frame = latestFrameSlot.takeLatest() else { return }

        if displayLayer.status == .failed {
            let errDesc = displayLayer.error?.localizedDescription ?? "unknown display layer error"
            let errCode = OSStatus((displayLayer.error as NSError?)?.code ?? -1)
            recordPresentationError(status: errCode, message: "displayLayer failed before enqueue: \(errDesc)")
            displayLayer.flush()
        }

        switch sampleBufferBuilder.makeSampleBuffer(for: frame.pixelBuffer, dimensions: frame.dimensions) {
        case let .failure(status):
            recordPresentationError(
                status: status,
                message: "CMSampleBuffer creation failed with OSStatus \(status)"
            )
            return
        case let .success(sb):
            displayLayer.enqueue(sb)
            if displayLayer.status == .failed {
                let errDesc = displayLayer.error?.localizedDescription ?? "unknown display layer error"
                let errCode = OSStatus((displayLayer.error as NSError?)?.code ?? -1)
                recordPresentationError(status: errCode, message: "displayLayer failed after enqueue: \(errDesc)")
                displayLayer.flush()
                return
            }
            presentedFrameCount &+= 1
            updateVideoDisplayRectIfNeeded()
            onPresentedFrame?(frame.dimensions)
        }
    }

    private func recordPresentationError(status: OSStatus, message: String) {
        presentationFailureCount &+= 1
        lastPresentationErrorStatus = status
        if presentationFailureCount <= 5 || presentationFailureCount % 60 == 0 {
            Self.logger.error(
                "VideoCanvas presentation error #\(self.presentationFailureCount) (OSStatus=\(status)): \(message, privacy: .public)"
            )
        }
        onPresentationError?(status, message)
    }

    // MARK: - Mouse Input

    override func mouseMoved(with event: NSEvent) {
        forwardMouseMove(event, dragging: false)
    }

    override func mouseDragged(with event: NSEvent) {
        forwardMouseMove(event, dragging: true)
    }

    override func rightMouseDragged(with event: NSEvent) {
        forwardMouseMove(event, dragging: true)
    }

    override func otherMouseDragged(with event: NSEvent) {
        forwardMouseMove(event, dragging: true)
    }

    override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        isDragging = true
        forwardMouseButton(.left, pressed: true, event: event)
    }

    override func mouseUp(with event: NSEvent) {
        isDragging = false
        forwardMouseButton(.left, pressed: false, event: event)
    }

    override func rightMouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        forwardMouseButton(.right, pressed: true, event: event)
    }

    override func rightMouseUp(with event: NSEvent) {
        forwardMouseButton(.right, pressed: false, event: event)
    }

    override func otherMouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        let btn: MouseButton = event.buttonNumber == 2 ? .middle : (event.buttonNumber == 3 ? .x1 : .x2)
        forwardMouseButton(btn, pressed: true, event: event)
    }

    override func otherMouseUp(with event: NSEvent) {
        let btn: MouseButton = event.buttonNumber == 2 ? .middle : (event.buttonNumber == 3 ? .x1 : .x2)
        forwardMouseButton(btn, pressed: false, event: event)
    }

    override func scrollWheel(with event: NSEvent) {
        let scale: CGFloat = event.hasPreciseScrollingDeltas ? 4.0 : 120.0
        let dx = Int32((event.scrollingDeltaX * scale).rounded())
        let dy = Int32((event.scrollingDeltaY * scale).rounded())
        inputController?.handleMouseWheel(deltaX: dx, deltaY: dy)
    }

    private func forwardMouseMove(_ event: NSEvent, dragging: Bool) {
        syncPointerInVideoRect(from: event)
        guard let dims = lastDimensions else { return }
        let pt = convert(event.locationInWindow, from: nil)
        inputController?.handleMouseMove(
            viewPoint: pt,
            containerSize: bounds.size,
            videoDimensions: dims,
            isFlippedView: isFlipped,
            dragging: dragging || isDragging
        )
    }

    private func forwardMouseButton(_ button: MouseButton, pressed: Bool, event: NSEvent) {
        guard let dims = lastDimensions else { return }
        let pt = convert(event.locationInWindow, from: nil)
        inputController?.handleMouseButton(
            button: button,
            pressed: pressed,
            viewPoint: pt,
            containerSize: bounds.size,
            videoDimensions: dims,
            isFlippedView: isFlipped
        )
    }

    // MARK: - Keyboard Input

    override func keyDown(with event: NSEvent) {
        guard let key = KeyCodeMapper.mapMacKeyCode(event.keyCode) else { return }
        inputController?.handleKey(key: key, pressed: true, isRepeat: event.isARepeat)
    }

    override func keyUp(with event: NSEvent) {
        guard let key = KeyCodeMapper.mapMacKeyCode(event.keyCode) else { return }
        inputController?.handleKey(key: key, pressed: false, isRepeat: false)
    }

    override func flagsChanged(with event: NSEvent) {
        let current = event.modifierFlags
        let key = KeyCodeMapper.mapMacKeyCode(event.keyCode)

        if let key {
            let pressed: Bool
            switch key {
            case .shiftLeft, .shiftRight:
                pressed = current.contains(.shift)
            case .controlLeft, .controlRight:
                pressed = current.contains(.control)
            case .altLeft, .altRight:
                pressed = current.contains(.option)
            case .metaLeft, .metaRight:
                pressed = current.contains(.command)
            case .capsLock:
                pressed = current.contains(.capsLock)
            default:
                pressed = false
            }
            inputController?.handleKey(key: key, pressed: pressed, isRepeat: false)
        }
        previousModifiers = current
    }
}
