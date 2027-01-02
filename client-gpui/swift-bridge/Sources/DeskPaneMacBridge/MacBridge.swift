import Accelerate
import AppKit
import AVFoundation
import CoreAudio
import CoreMedia
import CoreVideo
import DeskPaneCore
import Foundation
import ImageIO
import os
import VideoToolbox

// Integration binaries use the app library. Their opt-in is process-wide,
// one-way, and happens before the first bridge, clipboard or codec operation.
private let testProcess = OSAllocatedUnfairLock(initialState: false)

@_cdecl("dp_mac_isolate_test_process")
public func dp_mac_isolate_test_process() {
    testProcess.withLock { $0 = true }
}

private var isolated: Bool {
    #if DESKPANE_ISOLATED_TESTS
    return true
    #else
    return testProcess.withLock { $0 }
    #endif
}

// MARK: - C ABI Callback Signatures

public typealias DPFrameCallback = @convention(c) (
    UnsafeMutableRawPointer?, // userData
    UInt16,                   // streamId (0 = main display / capture card; 1..N = window streams)
    UnsafeMutableRawPointer,  // retained CVPixelBufferRef (+1 ownership transferred to Rust)
    UInt64,                   // sequence
    UInt32,                   // width
    UInt32,                   // height
    UInt32,                   // pixelFormat FourCC
    UInt8,                    // hasIOSurface (1/0)
    UInt64,                   // captureHostTimeNs
    UInt64                    // ptsUs (unwrapped Host QPC microseconds, 0 = unknown)
) -> Void

/// Generic UTF-8 JSON event callback for video state, video devices, audio state, and window notifications.
/// eventKind:
///   1 = video_signal_state JSON
///   2 = video_devices_list JSON
///   3 = audio_snapshot JSON
///   4 = local_shortcut (payload string = "release_control" | "toggle_fullscreen" | "toggle_controls" | "toggle_mute")
///   5 = window_event (payload string = "resign_active" | "become_active" | "cursor_restored_outside_window:<generation>")
///   6 = network_video_need_idr JSON ({ "streamId": UInt16, "reason": String })
public typealias DPEventCallback = @convention(c) (
    UnsafeMutableRawPointer?, // userData
    Int32,                    // eventKind
    UnsafePointer<CChar>      // UTF-8 payload
) -> Void

/// Raw macOS physical key event callback bypassing Chinese IME during active remote control.
/// modifierBits: bit0=shift, bit1=control, bit2=option, bit3=command, bit4=capsLock
public typealias DPKeyEventCallback = @convention(c) (
    UnsafeMutableRawPointer?, // userData
    UInt16,                   // CGKeyCode
    UInt8,                    // pressed (1/0)
    UInt8,                    // isRepeat (1/0)
    UInt32                    // modifierBits
) -> Void

// MARK: - JSON DTOs

private struct VideoDeviceDTO: Codable {
    let id: String
    let name: String
    let supports4K60NV12: Bool
    let isTestPattern: Bool
    let isExternal: Bool
    let kind: String
    let modelId: String?
    let manufacturer: String?

    init(_ dev: VideoDeviceDescriptor) {
        self.id = dev.id
        self.name = dev.name
        self.supports4K60NV12 = dev.supports4K60NV12
        self.isTestPattern = dev.isTestPattern
        self.isExternal = dev.isExternal
        switch dev.kind {
        case .external: self.kind = "external"
        case .builtIn: self.kind = "built_in"
        case .testPattern: self.kind = "test_pattern"
        case .network: self.kind = "network"
        }
        self.modelId = dev.modelID
        self.manufacturer = dev.manufacturer
    }
}

private struct VideoSignalStateDTO: Codable {
    let streamId: UInt16
    let kind: String
    let deviceId: String?
    let deviceName: String?
    let width: Int?
    let height: Int?
    let fps: Double?
    let pixelFormat: String?
    let reason: String?
    let description: String
}

private struct NetworkNeedIdrDTO: Codable {
    let streamId: UInt16
    let reason: String
}

private struct AudioDeviceDTO: Codable {
    let id: UInt32
    let uid: String
    let name: String
    let manufacturer: String
    let transport: String
    let inputChannels: Int
    let outputChannels: Int
    let nominalSampleRate: Double

    init(_ dev: AudioDeviceDescriptor) {
        self.id = dev.id
        self.uid = dev.uid
        self.name = dev.name
        self.manufacturer = dev.manufacturer
        self.transport = dev.transportType.rawValue
        self.inputChannels = dev.inputChannels
        self.outputChannels = dev.outputChannels
        self.nominalSampleRate = dev.nominalSampleRate
    }
}

private struct AudioTelemetryDTO: Codable {
    let inputSampleRate: Double
    let outputSampleRate: Double
    let inputBufferFrames: UInt32
    let outputBufferFrames: UInt32
    let estimatedTotalLatencyMs: Double
    let inputPeakDBFS: Double
    let outputPeakDBFS: Double
    let hasActiveInputSignal: Bool
    let inputFramesWritten: UInt64
    let outputFramesRead: UInt64
    let underrunCount: UInt64
    let overrunCount: UInt64
    let driftCorrectionPPM: Double
    let lastInputRenderError: Int32
}

private struct NetworkAudioTelemetryDTO: Codable {
    let streamId: UInt16
    let sampleRate: Double
    let channels: Int
    let frameDurationMs: Int
    let rxPackets: UInt64
    let decodedPackets: UInt64
    let decodeErrors: UInt64
    let lostPackets: UInt64
    let outOfOrderPackets: UInt64
    let rxPacketsPerSec: Double
    let rxBitrateKbps: Double
}

private struct AudioSnapshotDTO: Codable {
    let sourceKind: String           // "capture_card" | "network_opus"
    let stateKind: String
    let statusDescription: String
    let isRunning: Bool
    let isPermissionDenied: Bool
    let effectiveMuted: Bool
    let inputDeviceName: String?
    let outputDeviceName: String?
    let activeOutputIsMonitor: Bool
    let isMutedPref: Bool
    let volume: Float
    let muteWhenWindowInactive: Bool
    let inputSelectionMode: String   // "auto" | "off" | "device"
    let inputSelectionUid: String?
    let outputSelectionMode: String  // "system_default" | "device"
    let outputSelectionUid: String?
    let defaultOutputDeviceId: UInt32?
    let inputs: [AudioDeviceDTO]
    let outputs: [AudioDeviceDTO]
    let telemetry: AudioTelemetryDTO?
    let networkAudio: NetworkAudioTelemetryDTO?
}

// MARK: - Transparent Cursor Factory (Plan 1: .remoteOnly)

private final class MacCursorHelper {
    private lazy var transparentCursor: NSCursor = Self.makeTransparentCursor()
    private(set) var hiddenActive = false
    #if DESKPANE_ISOLATED_TESTS
    var testInside = true
    var testMonitorCount: Int { [localCursorMonitor, globalCursorMonitor].compactMap { $0 }.count }
    #endif
    private var hideGeneration: UInt64 = 0
    private var localCursorMonitor: Any?
    private var globalCursorMonitor: Any?
    /// Called after a fallback restore (pointer left the key window) so Rust
    /// can clear its stale pointer state and invalidate its cached hide
    /// state. Explicit `setHidden(false)` calls do not notify: Rust already
    /// knows about those through focus / session events.
    var onFallbackRestore: ((UInt64) -> Void)?

    /// Single entry point for every hide/unhide decision. Idempotent: the
    /// native side is stateful, so repeated hides or unhides must not stack
    /// monitors or fight AppKit cursor restoration.
    func setHidden(_ hidden: Bool, generation: UInt64) {
        let apply = { [weak self] in
            guard let self else { return }
            if hidden {
                // A new owner can take over without an intervening unhide.
                self.hideGeneration = generation
                guard self.pointerInsideKeyWindow() else {
                    // A missed exit can leave both monitors installed. Remove
                    // them before reporting the rejected hide to Rust.
                    self.restoreForPointerOutsideWindow()
                    return
                }
                self.hiddenActive = true
                self.installMonitorsIfNeeded()
                if !isolated { self.transparentCursor.set() }
            } else {
                self.restoreArrow()
            }
        }
        if isolated || Thread.isMainThread {
            apply()
        } else {
            DispatchQueue.main.async(execute: apply)
        }
    }

    private func restoreArrow() {
        let wasHidden = hiddenActive
        hiddenActive = false
        removeMonitors()
        if wasHidden && !isolated { NSCursor.arrow.set() }
    }

    /// Restore the system cursor after resign key / app deactivate / shutdown.
    /// Shares `setHidden(false)`, so an out-of-band restore cannot leave a
    /// monitor installed or the `hiddenActive` flag stuck on.
    func forceRestoreImmediately() {
        setHidden(false, generation: 0)
    }

    /// Restore the cursor because the pointer left the key window, and tell
    /// Rust so its pointer state and cached hide state do not go stale.
    /// The hide generation lets Rust ignore restores for a superseded hide.
    func restoreForPointerOutsideWindow() {
        restoreArrow()
        onFallbackRestore?(hideGeneration)
    }

    /// True only while the pointer is over the app's key window (global
    /// screen coordinates). Outside it, the local cursor must be visible:
    /// title bars, other monitors, and other apps are not the video rect.
    private func pointerInsideKeyWindow() -> Bool {
        #if DESKPANE_ISOLATED_TESTS
        return testInside
        #else
        if isolated { return true }
        guard let keyWindow = NSApplication.shared.keyWindow else { return false }
        return keyWindow.frame.contains(NSEvent.mouseLocation)
        #endif
    }

    private func installLocalMonitorIfNeeded() {
        guard localCursorMonitor == nil else { return }
        localCursorMonitor = NSEvent.addLocalMonitorForEvents(
            matching: [.mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged, .cursorUpdate]
        ) { [weak self] event in
            self?.handleCursorUpdate()
            return event
        }
    }

    func handleCursorUpdate() {
        guard hiddenActive else { return }
        if pointerInsideKeyWindow() {
            if !isolated { transparentCursor.set() }
        } else {
            restoreForPointerOutsideWindow()
        }
    }

    private func installMonitorsIfNeeded() {
        if isolated {
            // Exercise monitor ownership without registering AppKit hooks.
            localCursorMonitor = localCursorMonitor ?? NSObject()
            globalCursorMonitor = globalCursorMonitor ?? NSObject()
            return
        }
        installLocalMonitorIfNeeded()
        installGlobalMonitorIfNeeded()
    }

    private func installGlobalMonitorIfNeeded() {
        guard globalCursorMonitor == nil else { return }
        // Local monitors never fire for another app's window, which is
        // exactly how the cursor used to stay invisible there.
        globalCursorMonitor = NSEvent.addGlobalMonitorForEvents(
            matching: [.mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged]
        ) { [weak self] _ in
            guard let self, self.hiddenActive, !self.pointerInsideKeyWindow() else { return }
            self.restoreForPointerOutsideWindow()
        }
    }

    private func removeMonitors() {
        if let monitor = localCursorMonitor {
            if !isolated { NSEvent.removeMonitor(monitor) }
            localCursorMonitor = nil
        }
        if let monitor = globalCursorMonitor {
            if !isolated { NSEvent.removeMonitor(monitor) }
            globalCursorMonitor = nil
        }
    }

    private static func makeTransparentCursor() -> NSCursor {
        guard let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: 1,
            pixelsHigh: 1,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: 4,
            bitsPerPixel: 32
        ), let bitmapData = rep.bitmapData else {
            let fallbackImage = NSImage(size: NSSize(width: 1, height: 1))
            return NSCursor(image: fallbackImage, hotSpot: .zero)
        }

        let buffer = UnsafeMutableBufferPointer(start: bitmapData, count: 4)
        buffer.initialize(repeating: 0)

        let image = NSImage(size: NSSize(width: 1, height: 1))
        image.addRepresentation(rep)
        return NSCursor(image: image, hotSpot: .zero)
    }
}

// MARK: - Main Bridge Controller

private final class MacBridgeController {
    private let frameCallback: DPFrameCallback
    private let eventCallback: DPEventCallback?
    private let keyCallback: DPKeyEventCallback?
    private let userData: UnsafeMutableRawPointer?

    private let lock = NSLock()
    /// Per-stream video sources (`0` = primary display/capture card; `1..N` = M4 per-window streams).
    private var videoSources: [UInt16: VideoSource] = [:]
    // A decoder has neither a capture controller nor a playback engine.
    private let devicesEnabled: Bool
    private let audioController: AudioPassthroughController?
    private let networkAudioPlayer: NetworkAudioPlayer
    /// Independent per-window isolated audio players (`1..=65534`) for single-application sessions.
    private var streamAudioPlayers: [UInt16: NetworkAudioPlayer] = [:]
    fileprivate let cursorHelper = MacCursorHelper()

    // Hot-plug & app focus observers
    private var observers: [NSObjectProtocol] = []

    // Key capture monitor (main-thread only)
    private var keyMonitor: Any?
    private var keyCaptureActive: Bool = false
    private var forwardSystemShortcuts: Bool = true
    private var lastModifierFlags: NSEvent.ModifierFlags = []
    private var releaseComboArmed: Bool = false

    private static let jsonEncoder: JSONEncoder = {
        let enc = JSONEncoder()
        return enc
    }()

    init(
        frameCallback: DPFrameCallback,
        eventCallback: DPEventCallback?,
        keyCallback: DPKeyEventCallback?,
        userData: UnsafeMutableRawPointer?,
        devices: Bool
    ) {
        self.devicesEnabled = devices
        self.audioController = devices ? AudioPassthroughController(hostManagedPreferences: true) : nil
        self.networkAudioPlayer = devices ? NetworkAudioPlayer() : NetworkAudioPlayer.decodeOnly()
        self.frameCallback = frameCallback
        self.eventCallback = eventCallback
        self.keyCallback = keyCallback
        self.userData = userData

        // Assigned before the audio guard so decoder-only controllers also
        // report native cursor fallbacks instead of silently dropping them.
        cursorHelper.onFallbackRestore = { [weak self] generation in
            self?.emitEvent(kind: 5, payload: "cursor_restored_outside_window:\(generation)")
        }

        guard let audioController else { return }
        audioController.onStateChange = { [weak self] _ in
            self?.emitAudioSnapshot()
        }
        audioController.onDevicesChange = { [weak self] _ in
            self?.emitAudioSnapshot()
        }
        self.networkAudioPlayer.onStateChange = { [weak self] in
            self?.emitAudioSnapshot()
        }

        installSystemObservers()
    }

    deinit {
        shutdown()
    }

    // MARK: - Lifecycle

    func shutdown() {
        lock.lock()
        let sources = Array(videoSources.values)
        videoSources.removeAll()
        let appAudio = Array(streamAudioPlayers.values)
        streamAudioPlayers.removeAll()
        let currentObservers = observers
        observers.removeAll()
        lock.unlock()

        for src in sources {
            src.onFrame = nil
            src.onSignalStateChange = nil
            if let net = src as? NetworkVideoSource {
                net.onNeedKeyFrame = nil
            }
            src.stop()
        }
        for player in appAudio {
            player.stop()
        }

        let center = NotificationCenter.default
        for obs in currentObservers {
            center.removeObserver(obs)
        }

        networkAudioPlayer.stop()
        // Restore the cursor even for decoder-only controllers: hiding is
        // UI state, not a device feature, and must never be left behind.
        cursorHelper.forceRestoreImmediately()
        removeKeyMonitor()
        guard let audioController else { return }
        audioController.shutdown()
    }

    // MARK: - Video Discovery & Switching

    func listVideoDevicesJSON() -> String {
        guard devicesEnabled else { return "[]" }
        let latest = CaptureVideoSource.listDevices()
        let dtos = latest.map(VideoDeviceDTO.init)
        return encodeJSON(dtos) ?? "[]"
    }

    func selectVideoDevice(id: String?) -> Int32 {
        guard devicesEnabled else { return -1 }
        let devices = CaptureVideoSource.listDevices()

        let target: VideoDeviceDescriptor?
        if let id, !id.isEmpty {
            target = devices.first(where: { $0.id == id })
        } else {
            target = devices.first(where: { $0.isExternal }) ?? devices.first
        }

        guard let target else {
            stopVideo()
            emitVideoSignalState(.idle, streamId: 0, device: nil)
            return -1
        }

        activateVideoDevice(target, streamId: 0)
        return 0
    }

    func stopVideo(streamId: UInt16 = 0) {
        lock.lock()
        let prev = videoSources.removeValue(forKey: streamId)
        lock.unlock()

        prev?.onFrame = nil
        prev?.onSignalStateChange = nil
        if let net = prev as? NetworkVideoSource {
            net.onNeedKeyFrame = nil
        }
        prev?.stop()
        if streamId == 0 {
            audioController?.setActiveVideoDevice(nil)
        }
    }

    func openNetworkVideo(streamId: UInt16, codecByte: UInt8, label: String?) -> Int32 {
        let codec = NetworkVideoCodec(rawValue: codecByte) ?? .hevc
        let displayName = (label?.isEmpty == false) ? label! : "Network video"
        let descriptor = NetworkVideoSource.descriptor(streamId: streamId, name: displayName)

        lock.lock()
        let prev = videoSources.removeValue(forKey: streamId)
        lock.unlock()

        prev?.onFrame = nil
        prev?.onSignalStateChange = nil
        if let oldNet = prev as? NetworkVideoSource {
            oldNet.onNeedKeyFrame = nil
        }
        prev?.stop()

        let netSource = NetworkVideoSource(
            streamId: streamId,
            codec: codec,
            sourceName: displayName,
            softwareOnly: !devicesEnabled
        )
        netSource.onSignalStateChange = { [weak self] state in
            self?.emitVideoSignalState(state, streamId: streamId, device: descriptor)
        }
        netSource.onNeedKeyFrame = { [weak self] reason in
            guard let self else { return }
            let dto = NetworkNeedIdrDTO(streamId: streamId, reason: reason)
            if let json = self.encodeJSON(dto) {
                self.emitEvent(kind: 6, payload: json)
            }
        }
        attachFrameForwarder(to: netSource, streamId: streamId)

        lock.lock()
        videoSources[streamId] = netSource
        lock.unlock()

        if streamId == 0 {
            audioController?.setActiveVideoDevice(descriptor)
            emitAudioSnapshot()
        }
        netSource.start()
        return 0
    }

    func discardVideo(_ epoch: UInt32) {
        lock.lock()
        let source = videoSources[0] as? NetworkVideoSource
        lock.unlock()
        source?.discardNetworkFrames(keeping: epoch)
    }

    func takeVideoMetrics() -> (UInt64, UInt64, UInt64) {
        lock.lock()
        let source = videoSources[0] as? NetworkVideoSource
        lock.unlock()
        return source?.takeDecodeMetrics() ?? (0, 0, 0)
    }

    func pushNetworkVideoAU(
        streamId: UInt16,
        codecByte: UInt8,
        dataPtr: UnsafePointer<UInt8>,
        dataLen: Int,
        ptsUs: UInt64,
        frameTag: UInt64,
        isIdr: Bool
    ) -> Int32 {
        guard dataLen > 0 else { return -1 }
        lock.lock()
        let source = videoSources[streamId] as? NetworkVideoSource
        lock.unlock()
        guard let source else { return -2 }

        let data = Data(bytes: dataPtr, count: dataLen)
        let overrideCodec = NetworkVideoCodec(rawValue: codecByte)
        return source.pushAccessUnit(data, codec: overrideCodec, ptsUs: ptsUs, isIdr: isIdr, frameTag: frameTag) ? 0 : -3
    }

    func closeNetworkVideo(streamId: UInt16) {
        lock.lock()
        let existing = videoSources[streamId] as? NetworkVideoSource
        if existing != nil {
            videoSources.removeValue(forKey: streamId)
        }
        lock.unlock()

        if let existing {
            existing.onFrame = nil
            existing.onSignalStateChange = nil
            existing.onNeedKeyFrame = nil
            existing.stop()
            emitVideoSignalState(.idle, streamId: streamId, device: nil)
        }
    }

    private func attachFrameForwarder(to source: VideoSource, streamId: UInt16) {
        source.onFrame = { [weak self] frame in
            guard let self else { return }
            let pb = frame.pixelBuffer
            let width = UInt32(CVPixelBufferGetWidth(pb))
            let height = UInt32(CVPixelBufferGetHeight(pb))
            let fmt = CVPixelBufferGetPixelFormatType(pb)
            let hasIOSurface: UInt8 = CVPixelBufferGetIOSurface(pb) != nil ? 1 : 0
            // Zero-copy +1 retain ownership handoff to Rust (`CFRetained::from_raw`).
            let retainedPtr = Unmanaged.passRetained(pb).toOpaque()
            let ptsUs: UInt64
            if frame.presentationTime.isValid && !frame.presentationTime.isIndefinite {
                if frame.presentationTime.timescale == 1_000_000 {
                    ptsUs = frame.presentationTime.value > 0 ? UInt64(frame.presentationTime.value) : 0
                } else {
                    let converted = CMTimeConvertScale(
                        frame.presentationTime,
                        timescale: 1_000_000,
                        method: .default
                    )
                    ptsUs = converted.isValid && converted.value > 0 ? UInt64(converted.value) : 0
                }
            } else {
                ptsUs = 0
            }
            self.frameCallback(
                self.userData,
                streamId,
                retainedPtr,
                frame.sequence,
                width,
                height,
                fmt,
                hasIOSurface,
                frame.captureHostTimeNs,
                ptsUs
            )
        }
    }

    private func activateVideoDevice(_ device: VideoDeviceDescriptor, streamId: UInt16) {
        guard devicesEnabled else { return }
        lock.lock()
        let prev = videoSources.removeValue(forKey: streamId)
        lock.unlock()

        prev?.onFrame = nil
        prev?.onSignalStateChange = nil
        if let oldNet = prev as? NetworkVideoSource {
            oldNet.onNeedKeyFrame = nil
        }
        prev?.stop()

        let next: VideoSource
        if device.isTestPattern {
            next = TestPatternVideoSource(
                dimensions: VideoDimensions(width: 3840, height: 2160),
                targetFPS: 60.0,
                outputPixelFormat: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            )
        } else {
            next = CaptureVideoSource(
                deviceId: device.id,
                deviceName: device.name,
                outputPixelFormat: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            )
        }

        next.onSignalStateChange = { [weak self] state in
            self?.emitVideoSignalState(state, streamId: streamId, device: device)
        }
        attachFrameForwarder(to: next, streamId: streamId)

        lock.lock()
        videoSources[streamId] = next
        lock.unlock()

        if streamId == 0 {
            audioController?.setActiveVideoDevice(device)
        }
        next.start()
        emitVideoDevicesList()
        emitAudioSnapshot()
    }

    private func handleVideoDeviceHotPlug() {
        // The GPUI router owns selection, including when a bound card goes
        // missing. Never activate a different camera behind its back.
        emitVideoDevicesList()
    }

    // MARK: - Network Audio (AudioToolbox Opus -> Output-Only AUHAL)

    func startNetworkAudio(
        pcm: Bool,
        streamId: UInt16,
        sampleRate: UInt32,
        channels: UInt8,
        frameDurationMs: UInt16
    ) -> Int32 {
        let prefs = audioController?.preferences ?? AudioPreferences(inputSelection: .off)
        let effectiveMuted = audioController?.effectiveMuted ?? true
        do {
            try networkAudioPlayer.start(
                streamId: streamId,
                sampleRate: Double(sampleRate > 0 ? sampleRate : 48_000),
                channels: Int(channels > 0 ? channels : 2),
                frameDurationMs: Int(frameDurationMs > 0 ? frameDurationMs : 5),
                outputSelection: prefs.outputSelection,
                volume: prefs.volume,
                muted: effectiveMuted, pcm: pcm
            )
            emitAudioSnapshot()
            return 0
        } catch {
            emitAudioSnapshot()
            return -1
        }
    }

    func pushNetworkAudio(
        pcm: Bool,
        streamId: UInt16,
        seq: UInt16,
        timestampUs: UInt64,
        dataPtr: UnsafePointer<UInt8>,
        dataLen: Int
    ) -> Int32 {
        networkAudioPlayer.pushPacket(
            isPCM: pcm,
            streamId: streamId,
            seq: seq,
            timestampUs: timestampUs,
            dataPtr: UnsafeRawPointer(dataPtr),
            byteCount: dataLen
        )
    }

    func stopNetworkAudio() {
        networkAudioPlayer.stop()
        emitAudioSnapshot()
    }

    func startStreamAudio(
        pcm: Bool,
        streamId: UInt16,
        sampleRate: UInt32,
        channels: UInt8,
        frameDurationMs: UInt16
    ) -> Int32 {
        let prefs = audioController?.preferences ?? AudioPreferences(inputSelection: .off)
        lock.lock()
        let previous = streamAudioPlayers.removeValue(forKey: streamId)
        lock.unlock()
        previous?.stop()

        let player = devicesEnabled ? NetworkAudioPlayer() : NetworkAudioPlayer.decodeOnly()
        do {
            try player.start(
                streamId: streamId,
                sampleRate: Double(sampleRate > 0 ? sampleRate : 48_000),
                channels: Int(channels > 0 ? channels : 2),
                frameDurationMs: Int(frameDurationMs > 0 ? frameDurationMs : 5),
                outputSelection: prefs.outputSelection,
                volume: prefs.volume,
                muted: false,
                pcm: pcm
            )
            lock.lock()
            streamAudioPlayers[streamId] = player
            lock.unlock()
            return 0
        } catch {
            player.stop()
            return -1
        }
    }

    func pushStreamAudio(
        pcm: Bool,
        streamId: UInt16,
        seq: UInt16,
        timestampUs: UInt64,
        dataPtr: UnsafePointer<UInt8>,
        dataLen: Int
    ) -> Int32 {
        lock.lock()
        let player = streamAudioPlayers[streamId]
        lock.unlock()
        guard let player else { return -2 }
        return player.pushPacket(
            isPCM: pcm,
            streamId: streamId,
            seq: seq,
            timestampUs: timestampUs,
            dataPtr: UnsafeRawPointer(dataPtr),
            byteCount: dataLen
        )
    }

    func stopStreamAudio(streamId: UInt16) {
        lock.lock()
        let player = streamAudioPlayers.removeValue(forKey: streamId)
        lock.unlock()
        player?.stop()
    }

    func setStreamAudioMuted(streamId: UInt16, muted: Bool) {
        lock.lock()
        let player = streamAudioPlayers[streamId]
        lock.unlock()
        player?.setMuted(muted)
    }

    func setNetworkAudioExtraBufferMs(_ extraMs: Double) {
        networkAudioPlayer.setExtraBufferLatencyMs(extraMs)
    }

    func fillNetworkAudioClockSnapshot(
        u64Out: UnsafeMutablePointer<UInt64>,
        f64Out: UnsafeMutablePointer<Double>
    ) {
        let snap = networkAudioPlayer.currentClockSnapshot()
        var flags: UInt64 = 0
        if snap.valid { flags |= 1 << 0 }
        if snap.isActive { flags |= 1 << 1 }
        if snap.isMuted { flags |= 1 << 2 }
        if snap.hasActiveSignal { flags |= 1 << 3 }
        u64Out[0] = flags
        u64Out[1] = snap.generation
        u64Out[2] = snap.hostTimestampUs
        u64Out[3] = snap.macHostTimeNs
        u64Out[4] = snap.underrunCount
        u64Out[5] = snap.overrunCount
        u64Out[6] = snap.rxPackets
        u64Out[7] = snap.lostPackets
        f64Out[0] = snap.ringLatencyMs
        f64Out[1] = snap.hwOutputLatencyMs
        f64Out[2] = snap.driftPPM
        f64Out[3] = snap.inputPeakDBFS
    }

    // MARK: - Audio Passthrough

    func audioSnapshotJSON() -> String {
        let state = audioController?.state ?? .off
        let prefs = audioController?.preferences ?? AudioPreferences(inputSelection: .off)
        let snapshot = audioController?.deviceSnapshot ?? AudioDeviceListSnapshot()
        let effectiveMuted = audioController?.effectiveMuted ?? true

        let activeOut = AudioDeviceMatcher.resolveOutput(
            selection: prefs.outputSelection,
            availableOutputs: snapshot.outputs,
            defaultOutputDeviceID: snapshot.defaultOutputDeviceID
        )

        let inMode: String
        let inUid: String?
        switch prefs.inputSelection {
        case .auto: inMode = "auto"; inUid = nil
        case .off: inMode = "off"; inUid = nil
        case let .device(uid): inMode = "device"; inUid = uid
        }

        let outMode: String
        let outUid: String?
        switch prefs.outputSelection {
        case .systemDefault: outMode = "system_default"; outUid = nil
        case let .device(uid): outMode = "device"; outUid = uid
        }

        if networkAudioPlayer.isActive {
            let netTel = networkAudioPlayer.currentTelemetry()
            let netRunning = networkAudioPlayer.isEngineRunning
            let outDev = networkAudioPlayer.activeOutputDevice ?? activeOut
            let outputIsMonitor = (outDev?.transportType == .displayPort || outDev?.transportType == .hdmi)
            let outName = outDev?.name
            // Rust formats these states in the user's language.
            let stateKind: String
            if netRunning {
                stateKind = "running"
            } else if networkAudioPlayer.lastError != nil {
                stateKind = "error"
            } else {
                stateKind = "waiting_output"
            }

            let telemetryDTO = netTel.engineTelemetry.map { t in
                AudioTelemetryDTO(
                    inputSampleRate: t.inputSampleRate,
                    outputSampleRate: t.outputSampleRate,
                    inputBufferFrames: t.inputBufferFrames,
                    outputBufferFrames: t.outputBufferFrames,
                    estimatedTotalLatencyMs: t.estimatedTotalLatencyMs,
                    inputPeakDBFS: t.ringStats.inputPeakDBFS,
                    outputPeakDBFS: t.ringStats.outputPeakDBFS,
                    hasActiveInputSignal: t.ringStats.hasActiveInputSignal,
                    inputFramesWritten: t.ringStats.inputFramesWritten,
                    outputFramesRead: t.ringStats.outputFramesRead,
                    underrunCount: t.ringStats.underrunCount,
                    overrunCount: t.ringStats.overrunCount,
                    driftCorrectionPPM: t.ringStats.driftCorrectionPPM,
                    lastInputRenderError: t.lastInputRenderError
                )
            }
            let netAudioDTO = NetworkAudioTelemetryDTO(
                streamId: netTel.streamId,
                sampleRate: netTel.sampleRate,
                channels: netTel.channels,
                frameDurationMs: netTel.frameDurationMs,
                rxPackets: netTel.rxPackets,
                decodedPackets: netTel.decodedPackets,
                decodeErrors: netTel.decodeErrors,
                lostPackets: netTel.lostPackets,
                outOfOrderPackets: netTel.outOfOrderPackets,
                rxPacketsPerSec: netTel.rxPacketsPerSec,
                rxBitrateKbps: netTel.rxBitrateKbps
            )

            let dto = AudioSnapshotDTO(
                sourceKind: networkAudioPlayer.isPCM ? "network_pcm" : "network_opus",
                stateKind: stateKind,
                statusDescription: "",
                isRunning: netRunning,
                isPermissionDenied: false,
                effectiveMuted: effectiveMuted,
                inputDeviceName: nil,
                outputDeviceName: outName,
                activeOutputIsMonitor: outputIsMonitor,
                isMutedPref: prefs.isMuted,
                volume: prefs.volume,
                muteWhenWindowInactive: prefs.muteWhenWindowInactive,
                inputSelectionMode: inMode,
                inputSelectionUid: inUid,
                outputSelectionMode: outMode,
                outputSelectionUid: outUid,
                defaultOutputDeviceId: snapshot.defaultOutputDeviceID,
                inputs: snapshot.inputs.map(AudioDeviceDTO.init),
                outputs: snapshot.outputs.map(AudioDeviceDTO.init),
                telemetry: telemetryDTO,
                networkAudio: netAudioDTO
            )
            return encodeJSON(dto) ?? "{}"
        }

        let telemetry = audioController?.currentTelemetry()

        let stateKind: String
        var inputName: String? = nil
        var outputName: String? = nil
        switch state {
        case .idle: stateKind = "idle"
        case .off: stateKind = "off"
        case .pausedForNonCaptureSource: stateKind = "paused_non_capture"
        case .awaitingPermission: stateKind = "awaiting_permission"
        case .permissionDenied: stateKind = "permission_denied"
        case let .waitingForInputDevice(device): stateKind = "waiting_input"; inputName = device
        case let .waitingForOutputDevice(device): stateKind = "waiting_output"; outputName = device
        case let .running(inN, outN, _):
            stateKind = "running"
            inputName = inN
            outputName = outN
        case .error: stateKind = "error"
        }

        let outputIsMonitor = (activeOut?.transportType == .displayPort || activeOut?.transportType == .hdmi)

        let telemetryDTO = telemetry.map { t in
            AudioTelemetryDTO(
                inputSampleRate: t.inputSampleRate,
                outputSampleRate: t.outputSampleRate,
                inputBufferFrames: t.inputBufferFrames,
                outputBufferFrames: t.outputBufferFrames,
                estimatedTotalLatencyMs: t.estimatedTotalLatencyMs,
                inputPeakDBFS: t.ringStats.inputPeakDBFS,
                outputPeakDBFS: t.ringStats.outputPeakDBFS,
                hasActiveInputSignal: t.ringStats.hasActiveInputSignal,
                inputFramesWritten: t.ringStats.inputFramesWritten,
                outputFramesRead: t.ringStats.outputFramesRead,
                underrunCount: t.ringStats.underrunCount,
                overrunCount: t.ringStats.overrunCount,
                driftCorrectionPPM: t.ringStats.driftCorrectionPPM,
                lastInputRenderError: t.lastInputRenderError
            )
        }

        let dto = AudioSnapshotDTO(
            sourceKind: "capture_card",
            stateKind: stateKind,
            statusDescription: "",
            isRunning: state.isRunning,
            isPermissionDenied: state.isPermissionDenied,
            effectiveMuted: effectiveMuted,
            inputDeviceName: inputName,
            outputDeviceName: outputName,
            activeOutputIsMonitor: outputIsMonitor,
            isMutedPref: prefs.isMuted,
            volume: prefs.volume,
            muteWhenWindowInactive: prefs.muteWhenWindowInactive,
            inputSelectionMode: inMode,
            inputSelectionUid: inUid,
            outputSelectionMode: outMode,
            outputSelectionUid: outUid,
            defaultOutputDeviceId: snapshot.defaultOutputDeviceID,
            inputs: snapshot.inputs.map(AudioDeviceDTO.init),
            outputs: snapshot.outputs.map(AudioDeviceDTO.init),
            telemetry: telemetryDTO,
            networkAudio: nil
        )
        return encodeJSON(dto) ?? "{}"
    }

    func setAudioMuted(_ muted: Bool) {
        guard let audioController else { return }
        audioController.setMuted(muted)
        networkAudioPlayer.setMuted(audioController.effectiveMuted)
        emitAudioSnapshot()
    }

    func toggleAudioMuted() {
        guard let audioController else { return }
        audioController.toggleMuted()
        networkAudioPlayer.setMuted(audioController.effectiveMuted)
        emitAudioSnapshot()
    }

    func setAudioVolume(_ volume: Float) {
        guard let audioController else { return }
        audioController.setVolume(volume)
        networkAudioPlayer.setVolume(audioController.preferences.volume)
        emitAudioSnapshot()
    }

    func setAudioInputAuto() {
        guard let audioController else { return }
        audioController.setInputSelection(.auto)
        emitAudioSnapshot()
    }

    func setAudioInputOff() {
        guard let audioController else { return }
        audioController.setInputSelection(.off)
        emitAudioSnapshot()
    }

    func setAudioInputDevice(_ uid: String) {
        guard let audioController else { return }
        audioController.setInputSelection(.device(uid: uid))
        emitAudioSnapshot()
    }

    func setAudioOutputDefault() {
        guard let audioController else { return }
        audioController.setOutputSelection(.systemDefault)
        networkAudioPlayer.setOutputSelection(.systemDefault)
        emitAudioSnapshot()
    }

    func setAudioOutputDevice(_ uid: String) {
        guard let audioController else { return }
        audioController.setOutputSelection(.device(uid: uid))
        networkAudioPlayer.setOutputSelection(.device(uid: uid))
        emitAudioSnapshot()
    }

    func setAudioMuteWhenInactive(_ enabled: Bool) {
        guard let audioController else { return }
        audioController.setMuteWhenWindowInactive(enabled)
        networkAudioPlayer.setMuted(audioController.effectiveMuted)
        emitAudioSnapshot()
    }

    func retryAudioPermission() {
        guard let audioController else { return }
        audioController.retryAuthorization()
        emitAudioSnapshot()
    }

    func refreshAudioDevices() {
        guard let audioController else { return }
        audioController.refreshDevices()
        networkAudioPlayer.reconcileOutputDevice()
        emitAudioSnapshot()
    }

    func setWindowActive(_ active: Bool) {
        // Main and desktop windows can report a late blur after another
        // window has claimed the shared cursor. Only update audio here.
        guard let audioController else { return }
        audioController.setWindowActive(active)
        networkAudioPlayer.setMuted(audioController.effectiveMuted)
    }

    // MARK: - Cursor & Raw Key Capture (IME Bypass)

    func setCursorHidden(_ hidden: Bool, generation: UInt64) {
        // Cursor hiding is UI state, not a device feature: honour it for
        // every controller, or a hide could be dropped with no unhide.
        cursorHelper.setHidden(hidden, generation: generation)
    }

    func setKeyCapture(active: Bool, forwardSystemShortcuts: Bool) {
        guard devicesEnabled else { return }
        let apply = { [weak self] in
            guard let self else { return }
            self.keyCaptureActive = active
            self.forwardSystemShortcuts = forwardSystemShortcuts
            if active {
                self.lastModifierFlags = NSEvent.modifierFlags
                self.releaseComboArmed = false
                self.installKeyMonitorIfNeeded()
            } else {
                self.releaseComboArmed = false
                self.removeKeyMonitor()
            }
        }
        if Thread.isMainThread {
            apply()
        } else {
            DispatchQueue.main.async(execute: apply)
        }
    }

    private func installKeyMonitorIfNeeded() {
        #if DESKPANE_ISOLATED_TESTS
        fatalError("unexpected observer in an isolated test")
        #endif
        guard keyMonitor == nil else { return }
        keyMonitor = NSEvent.addLocalMonitorForEvents(
            matching: [.keyDown, .keyUp, .flagsChanged]
        ) { [weak self] event in
            guard let self, self.keyCaptureActive else {
                return event
            }
            return self.handleMonitoredKeyEvent(event)
        }
    }

    private func removeKeyMonitor() {
        let work = { [weak self] in
            guard let self else { return }
            if let monitor = self.keyMonitor {
                NSEvent.removeMonitor(monitor)
                self.keyMonitor = nil
            }
        }
        if Thread.isMainThread {
            work()
        } else {
            DispatchQueue.main.async(execute: work)
        }
    }

    private func handleMonitoredKeyEvent(_ event: NSEvent) -> NSEvent? {
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
        let modBits = Self.encodeModifierBits(flags)
        let keyCode = event.keyCode

        switch event.type {
        case .flagsChanged:
            let ctrlAndOpt = flags.contains(.control) && flags.contains(.option)
            if ctrlAndOpt && !flags.contains(.command) && !flags.contains(.shift) {
                releaseComboArmed = true
            } else if releaseComboArmed && !ctrlAndOpt {
                releaseComboArmed = false
                emitEvent(kind: 4, payload: "release_control")
                return nil
            }

            if let pressed = Self.modifierPressedState(for: keyCode, flags: flags) {
                keyCallback?(userData, keyCode, pressed ? 1 : 0, 0, modBits)
            }
            lastModifierFlags = flags
            return nil

        case .keyDown:
            releaseComboArmed = false
            // Always honor essential macOS app/window shortcuts locally:
            // ⌘Q -> pass through to macOS app termination
            if keyCode == 0x0C && flags == [.command] {
                return event
            }
            // ⌃⌘F -> Toggle native fullscreen
            if keyCode == 0x03 && flags.contains(.control) && flags.contains(.command) && !flags.contains(.option) {
                emitEvent(kind: 4, payload: "toggle_fullscreen")
                return nil
            }
            // ⌥⌘T -> Toggle fullscreen controls / HUD
            if keyCode == 0x11 && flags.contains(.option) && flags.contains(.command) && !flags.contains(.control) {
                emitEvent(kind: 4, payload: "toggle_controls")
                return nil
            }
            // ⇧⌘M -> Toggle audio mute
            if keyCode == 0x2E && flags.contains(.shift) && flags.contains(.command) && !flags.contains(.control) {
                emitEvent(kind: 4, payload: "toggle_mute")
                return nil
            }
            // When forwardSystemShortcuts is OFF, let macOS handle ⌘Tab / ⌘Space / ⌘H / ⌘W locally.
            if !forwardSystemShortcuts && flags.contains(.command) {
                if keyCode == 0x30 || keyCode == 0x31 || keyCode == 0x04 || keyCode == 0x0D {
                    return event
                }
            }

            // Forward raw physical CGKeyCode directly and return nil to bypass Chinese IME!
            keyCallback?(userData, keyCode, 1, event.isARepeat ? 1 : 0, modBits)
            return nil

        case .keyUp:
            if keyCode == 0x0C && flags.contains(.command) {
                return event
            }
            keyCallback?(userData, keyCode, 0, 0, modBits)
            return nil

        default:
            return event
        }
    }

    private static func encodeModifierBits(_ flags: NSEvent.ModifierFlags) -> UInt32 {
        var bits: UInt32 = 0
        if flags.contains(.shift) { bits |= (1 << 0) }
        if flags.contains(.control) { bits |= (1 << 1) }
        if flags.contains(.option) { bits |= (1 << 2) }
        if flags.contains(.command) { bits |= (1 << 3) }
        if flags.contains(.capsLock) { bits |= (1 << 4) }
        return bits
    }

    private static func modifierPressedState(for keyCode: UInt16, flags: NSEvent.ModifierFlags) -> Bool? {
        switch keyCode {
        case 0x38, 0x3C: return flags.contains(.shift)
        case 0x3B, 0x3E: return flags.contains(.control)
        case 0x3A, 0x3D: return flags.contains(.option)
        case 0x37, 0x36: return flags.contains(.command)
        case 0x39: return flags.contains(.capsLock)
        default: return nil
        }
    }

    // MARK: - Observers & Event Emission

    private func installSystemObservers() {
        #if DESKPANE_ISOLATED_TESTS
        fatalError("unexpected observer in an isolated test")
        #endif
        let center = NotificationCenter.default
        let conn = center.addObserver(
            forName: .AVCaptureDeviceWasConnected,
            object: nil,
            queue: nil
        ) { [weak self] _ in
            self?.handleVideoDeviceHotPlug()
        }
        let disc = center.addObserver(
            forName: .AVCaptureDeviceWasDisconnected,
            object: nil,
            queue: nil
        ) { [weak self] _ in
            self?.handleVideoDeviceHotPlug()
        }
        let resignApp = center.addObserver(
            forName: NSApplication.didResignActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            guard let self else { return }
            self.cursorHelper.forceRestoreImmediately()
            self.audioController?.setWindowActive(false)
            self.emitEvent(kind: 5, payload: "resign_active")
        }
        let becomeApp = center.addObserver(
            forName: NSApplication.didBecomeActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            guard let self else { return }
            self.audioController?.setWindowActive(true)
            self.emitEvent(kind: 5, payload: "become_active")
        }

        // GPUI releases each window's own cursor on blur. Only app-wide
        // deactivation can safely restore it regardless of the current owner.
        lock.lock()
        observers = [conn, disc, resignApp, becomeApp]
        lock.unlock()
    }

    private func emitVideoSignalState(
        _ state: VideoSignalState,
        streamId: UInt16,
        device: VideoDeviceDescriptor?
    ) {
        let dto: VideoSignalStateDTO
        switch state {
        case .idle:
            dto = VideoSignalStateDTO(
                streamId: streamId,
                kind: "idle",
                deviceId: device?.id,
                deviceName: device?.name,
                width: nil,
                height: nil,
                fps: nil,
                pixelFormat: nil,
                reason: nil,
                description: state.statusDescription
            )
        case let .searching(name):
            dto = VideoSignalStateDTO(
                streamId: streamId,
                kind: "searching",
                deviceId: device?.id,
                deviceName: name,
                width: nil,
                height: nil,
                fps: nil,
                pixelFormat: nil,
                reason: nil,
                description: state.statusDescription
            )
        case let .active(dims, fps, fmt):
            dto = VideoSignalStateDTO(
                streamId: streamId,
                kind: "active",
                deviceId: device?.id,
                deviceName: device?.name,
                width: dims.width,
                height: dims.height,
                fps: fps,
                pixelFormat: fmt,
                reason: nil,
                description: state.statusDescription
            )
        case let .signalLost(reason):
            dto = VideoSignalStateDTO(
                streamId: streamId,
                kind: "signal_lost",
                deviceId: device?.id,
                deviceName: device?.name,
                width: nil,
                height: nil,
                fps: nil,
                pixelFormat: nil,
                reason: reason,
                description: state.statusDescription
            )
        case let .deviceDisconnected(name):
            dto = VideoSignalStateDTO(
                streamId: streamId,
                kind: "device_disconnected",
                deviceId: device?.id,
                deviceName: name,
                width: nil,
                height: nil,
                fps: nil,
                pixelFormat: nil,
                reason: "disconnected",
                description: state.statusDescription
            )
        case let .error(msg):
            dto = VideoSignalStateDTO(
                streamId: streamId,
                kind: "error",
                deviceId: device?.id,
                deviceName: device?.name,
                width: nil,
                height: nil,
                fps: nil,
                pixelFormat: nil,
                reason: msg,
                description: state.statusDescription
            )
        }
        if let json = encodeJSON(dto) {
            emitEvent(kind: 1, payload: json)
        }
    }

    private func emitVideoDevicesList() {
        let json = listVideoDevicesJSON()
        emitEvent(kind: 2, payload: json)
    }

    private func emitAudioSnapshot() {
        let json = audioSnapshotJSON()
        emitEvent(kind: 3, payload: json)
    }

    private func emitEvent(kind: Int32, payload: String) {
        guard let cb = eventCallback else { return }
        payload.withCString { cstr in
            cb(userData, kind, cstr)
        }
    }

    private func encodeJSON<T: Encodable>(_ value: T) -> String? {
        guard let data = try? Self.jsonEncoder.encode(value) else { return nil }
        return String(data: data, encoding: .utf8)
    }
}

// MARK: - C String Helper

private func makeOwnedCString(_ string: String) -> UnsafeMutablePointer<CChar>? {
    strdup(string)
}

// MARK: - Exported C ABI Functions

@_cdecl("dp_mac_free_string")
public func dp_mac_free_string(_ ptr: UnsafeMutablePointer<CChar>?) {
    guard let ptr else { return }
    free(ptr)
}

@_cdecl("dp_mac_create")
public func dp_mac_create(
    _ frameCallback: DPFrameCallback,
    _ eventCallback: DPEventCallback?,
    _ keyCallback: DPKeyEventCallback?,
    _ userData: UnsafeMutableRawPointer?
) -> UnsafeMutableRawPointer {
    #if DESKPANE_ISOLATED_TESTS
    fatalError("production bridge requested by an isolated test")
    #else
    let controller = MacBridgeController(
        frameCallback: frameCallback,
        eventCallback: eventCallback,
        keyCallback: keyCallback,
        userData: userData,
        devices: true
    )
    return Unmanaged.passRetained(controller).toOpaque()
    #endif
}

/// Synthetic media and controller tests. Never install app or hot-plug observers.
@_cdecl("dp_mac_create_decoder")
public func dp_mac_create_decoder(
    _ frameCallback: DPFrameCallback,
    _ eventCallback: DPEventCallback?,
    _ userData: UnsafeMutableRawPointer?
) -> UnsafeMutableRawPointer {
    let controller = MacBridgeController(
        frameCallback: frameCallback,
        eventCallback: eventCallback,
        keyCallback: nil,
        userData: userData,
        devices: false
    )
    return Unmanaged.passRetained(controller).toOpaque()
}

@_cdecl("dp_mac_destroy")
public func dp_mac_destroy(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeRetainedValue()
    controller.shutdown()
}

@_cdecl("dp_mac_list_video_devices")
public func dp_mac_list_video_devices(_ handle: UnsafeMutableRawPointer?) -> UnsafeMutablePointer<CChar>? {
    #if DESKPANE_ISOLATED_TESTS
    fatalError("unexpected video enumeration")
    #endif
    guard let handle else { return makeOwnedCString("[]") }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    return makeOwnedCString(controller.listVideoDevicesJSON())
}

@_cdecl("dp_mac_select_video_device")
public func dp_mac_select_video_device(
    _ handle: UnsafeMutableRawPointer?,
    _ deviceIdCStr: UnsafePointer<CChar>?
) -> Int32 {
    #if DESKPANE_ISOLATED_TESTS
    fatalError("unexpected video selection")
    #endif
    guard let handle else { return -2 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    let id = deviceIdCStr.map { String(cString: $0) }
    return controller.selectVideoDevice(id: id)
}

@_cdecl("dp_mac_stop_video")
public func dp_mac_stop_video(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.stopVideo(streamId: 0)
}

@_cdecl("dp_mac_network_video_open")
public func dp_mac_network_video_open(
    _ handle: UnsafeMutableRawPointer?,
    _ streamId: UInt16,
    _ codec: UInt8,
    _ labelCStr: UnsafePointer<CChar>?
) -> Int32 {
    guard let handle else { return -1 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    let label = labelCStr.map { String(cString: $0) }
    return controller.openNetworkVideo(streamId: streamId, codecByte: codec, label: label)
}

@_cdecl("dp_mac_network_video_discard")
public func dp_mac_network_video_discard(_ handle: UnsafeMutableRawPointer?, _ keep: UInt32) {
    guard let handle else { return }
    Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue().discardVideo(keep)
}

@_cdecl("dp_mac_network_video_metrics_v2")
public func dp_mac_network_video_metrics_v2(
    _ handle: UnsafeMutableRawPointer?,
    _ peak: UnsafeMutablePointer<UInt64>?,
    _ full: UnsafeMutablePointer<UInt64>?
) -> UInt64 {
    guard let handle else { return 0 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    let (drops, us, rejected) = controller.takeVideoMetrics()
    full?.pointee = rejected
    peak?.pointee = us
    return drops
}

@_cdecl("dp_mac_network_video_push_au")
public func dp_mac_network_video_push_au(
    _ handle: UnsafeMutableRawPointer?,
    _ streamId: UInt16,
    _ codec: UInt8,
    _ dataPtr: UnsafePointer<UInt8>?,
    _ dataLen: Int,
    _ ptsUs: UInt64,
    _ frameTag: UInt64,
    _ isIdr: UInt8
) -> Int32 {
    guard let handle, let dataPtr, dataLen > 0 else { return -1 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    return controller.pushNetworkVideoAU(
        streamId: streamId,
        codecByte: codec,
        dataPtr: dataPtr,
        dataLen: dataLen,
        ptsUs: ptsUs,
        frameTag: frameTag,
        isIdr: isIdr != 0
    )
}

@_cdecl("dp_mac_network_video_close")
public func dp_mac_network_video_close(_ handle: UnsafeMutableRawPointer?, _ streamId: UInt16) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.closeNetworkVideo(streamId: streamId)
}

@_cdecl("dp_mac_free_bytes")
public func dp_mac_free_bytes(_ ptr: UnsafeMutablePointer<UInt8>?) {
    guard let ptr else { return }
    free(ptr)
}

/// Encodes one synthetic keyframe in Annex-B format using Apple Silicon VideoToolbox
/// for tests that need a real bitstream without a camera or a screen.
@_cdecl("dp_mac_encode_synthetic_annex_b")
public func dp_mac_encode_synthetic_annex_b(
    _ codecByte: UInt8,
    _ width: UInt32,
    _ height: UInt32,
    _ outPtr: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?,
    _ outLen: UnsafeMutablePointer<Int>?
) -> Int32 {
    guard let outPtr, let outLen, width >= 16, height >= 16 else { return -1 }
    outPtr.pointee = nil
    outLen.pointee = 0

    let codec = NetworkVideoCodec(rawValue: codecByte) ?? .hevc
    let cmCodec: CMVideoCodecType = codec == .hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264
    var session: VTCompressionSession?
    let softwareOnly = isolated
    let spec: [CFString: Any] = [
        kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder:
            (softwareOnly ? kCFBooleanFalse : kCFBooleanTrue) as Any
    ]
    #if DESKPANE_ISOLATED_TESTS
    precondition(spec[kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder] as? Bool == false)
    precondition(spec[kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder] == nil)
    #endif
    let st = VTCompressionSessionCreate(
        allocator: kCFAllocatorDefault,
        width: Int32(width),
        height: Int32(height),
        codecType: cmCodec,
        encoderSpecification: spec as CFDictionary,
        imageBufferAttributes: nil,
        compressedDataAllocator: nil,
        outputCallback: nil,
        refcon: nil,
        compressionSessionOut: &session
    )
    guard st == noErr, let session else { return Int32(st) }
    defer { VTCompressionSessionInvalidate(session) }

    VTSessionSetProperty(session, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
    VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
    VTCompressionSessionPrepareToEncodeFrames(session)
    if softwareOnly {
        var hardware: CFTypeRef?
        // The SDK defines this optional property as false when unsupported.
        let status = VTSessionCopyProperty(
            session, key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
            allocator: kCFAllocatorDefault, valueOut: &hardware
        )
        guard status == kVTPropertyNotSupportedErr || (status == noErr && hardware as? Bool == false) else {
            return status == noErr ? -5 : status
        }
    }

    var pb: CVPixelBuffer?
    let attrs: [CFString: Any] = [kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary]
    guard CVPixelBufferCreate(
        kCFAllocatorDefault,
        Int(width),
        Int(height),
        kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        attrs as CFDictionary,
        &pb
    ) == kCVReturnSuccess, let pixelBuffer = pb else {
        return -2
    }

    CVPixelBufferLockBaseAddress(pixelBuffer, [])
    if let yBase = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 0) {
        memset(yBase, 140, CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 0) * Int(height))
    }
    if let uvBase = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 1) {
        memset(uvBase, 128, CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 1) * Int(height / 2))
    }
    CVPixelBufferUnlockBaseAddress(pixelBuffer, [])

    var encoded = Data()
    let lock = NSLock()
    let frameProps: [CFString: Any] = [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue as Any]
    let encStatus = VTCompressionSessionEncodeFrame(
        session,
        imageBuffer: pixelBuffer,
        presentationTimeStamp: CMTime(value: 0, timescale: 1_000_000),
        duration: CMTime(value: 16_667, timescale: 1_000_000),
        frameProperties: frameProps as CFDictionary,
        infoFlagsOut: nil
    ) { status, _, sampleBuffer in
        guard status == noErr, let sb = sampleBuffer else { return }
        let startCode: [UInt8] = [0x00, 0x00, 0x00, 0x01]
        var buf = Data()
        if let fmtDesc = CMSampleBufferGetFormatDescription(sb) {
            var count = 0
            if codec == .hevc {
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    fmtDesc, parameterSetIndex: 0, parameterSetPointerOut: nil,
                    parameterSetSizeOut: nil, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil
                )
                for idx in 0..<count {
                    var p: UnsafePointer<UInt8>?
                    var s = 0
                    if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        fmtDesc, parameterSetIndex: idx, parameterSetPointerOut: &p,
                        parameterSetSizeOut: &s, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
                    ) == noErr, let p, s > 0 {
                        buf.append(contentsOf: startCode)
                        buf.append(p, count: s)
                    }
                }
            } else {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmtDesc, parameterSetIndex: 0, parameterSetPointerOut: nil,
                    parameterSetSizeOut: nil, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil
                )
                for idx in 0..<count {
                    var p: UnsafePointer<UInt8>?
                    var s = 0
                    if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmtDesc, parameterSetIndex: idx, parameterSetPointerOut: &p,
                        parameterSetSizeOut: &s, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
                    ) == noErr, let p, s > 0 {
                        buf.append(contentsOf: startCode)
                        buf.append(p, count: s)
                    }
                }
            }
        }
        if let dataBuf = CMSampleBufferGetDataBuffer(sb) {
            var lenAtOff = 0
            var totalLen = 0
            var rawPtr: UnsafeMutablePointer<Int8>?
            if CMBlockBufferGetDataPointer(
                dataBuf, atOffset: 0, lengthAtOffsetOut: &lenAtOff,
                totalLengthOut: &totalLen, dataPointerOut: &rawPtr
            ) == kCMBlockBufferNoErr, let rawPtr {
                let bytes = UnsafeRawPointer(rawPtr).assumingMemoryBound(to: UInt8.self)
                var off = 0
                while off + 4 <= totalLen {
                    let naluLen =
                        (Int(bytes[off]) << 24)
                        | (Int(bytes[off + 1]) << 16)
                        | (Int(bytes[off + 2]) << 8)
                        | Int(bytes[off + 3])
                    off += 4
                    guard naluLen > 0, off + naluLen <= totalLen else { break }
                    buf.append(contentsOf: startCode)
                    buf.append(bytes.advanced(by: off), count: naluLen)
                    off += naluLen
                }
            }
        }
        lock.lock()
        encoded = buf
        lock.unlock()
    }
    guard encStatus == noErr else { return Int32(encStatus) }
    VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)

    guard !encoded.isEmpty else { return -3 }
    guard let mem = malloc(encoded.count)?.assumingMemoryBound(to: UInt8.self) else { return -4 }
    encoded.copyBytes(to: mem, count: encoded.count)
    outPtr.pointee = mem
    outLen.pointee = encoded.count
    return 0
}

@_cdecl("dp_mac_audio_get_snapshot")
public func dp_mac_audio_get_snapshot(_ handle: UnsafeMutableRawPointer?) -> UnsafeMutablePointer<CChar>? {
    guard let handle else { return makeOwnedCString("{}") }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    return makeOwnedCString(controller.audioSnapshotJSON())
}

@_cdecl("dp_mac_network_audio_start")
public func dp_mac_network_audio_start(
    _ handle: UnsafeMutableRawPointer?,
    _ pcm: UInt8,
    _ streamId: UInt16,
    _ sampleRate: UInt32,
    _ channels: UInt8,
    _ frameDurationMs: UInt16
) -> Int32 {
    guard let handle else { return -1 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    return controller.startNetworkAudio(
        pcm: pcm != 0,
        streamId: streamId,
        sampleRate: sampleRate,
        channels: channels,
        frameDurationMs: frameDurationMs
    )
}

@_cdecl("dp_mac_network_audio_push_packet")
public func dp_mac_network_audio_push_packet(
    _ handle: UnsafeMutableRawPointer?,
    _ pcm: UInt8,
    _ streamId: UInt16,
    _ seq: UInt16,
    _ timestampUs: UInt64,
    _ dataPtr: UnsafePointer<UInt8>?,
    _ dataLen: Int
) -> Int32 {
    guard let handle, let dataPtr, dataLen > 0 else { return -1 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    return controller.pushNetworkAudio(
        pcm: pcm != 0,
        streamId: streamId,
        seq: seq,
        timestampUs: timestampUs,
        dataPtr: dataPtr,
        dataLen: dataLen
    )
}

@_cdecl("dp_mac_network_audio_stop")
public func dp_mac_network_audio_stop(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.stopNetworkAudio()
}

@_cdecl("dp_mac_stream_audio_start")
public func dp_mac_stream_audio_start(
    _ handle: UnsafeMutableRawPointer?,
    _ pcm: UInt8,
    _ streamId: UInt16,
    _ sampleRate: UInt32,
    _ channels: UInt8,
    _ frameDurationMs: UInt16
) -> Int32 {
    guard let handle else { return -1 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    return controller.startStreamAudio(
        pcm: pcm != 0,
        streamId: streamId,
        sampleRate: sampleRate,
        channels: channels,
        frameDurationMs: frameDurationMs
    )
}

@_cdecl("dp_mac_stream_audio_push_packet")
public func dp_mac_stream_audio_push_packet(
    _ handle: UnsafeMutableRawPointer?,
    _ pcm: UInt8,
    _ streamId: UInt16,
    _ seq: UInt16,
    _ timestampUs: UInt64,
    _ dataPtr: UnsafePointer<UInt8>?,
    _ dataLen: Int
) -> Int32 {
    guard let handle, let dataPtr, dataLen > 0 else { return -1 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    return controller.pushStreamAudio(
        pcm: pcm != 0,
        streamId: streamId,
        seq: seq,
        timestampUs: timestampUs,
        dataPtr: dataPtr,
        dataLen: dataLen
    )
}

@_cdecl("dp_mac_stream_audio_stop")
public func dp_mac_stream_audio_stop(_ handle: UnsafeMutableRawPointer?, _ streamId: UInt16) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.stopStreamAudio(streamId: streamId)
}

@_cdecl("dp_mac_stream_audio_set_muted")
public func dp_mac_stream_audio_set_muted(
    _ handle: UnsafeMutableRawPointer?,
    _ streamId: UInt16,
    _ muted: UInt8
) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setStreamAudioMuted(streamId: streamId, muted: muted != 0)
}

@_cdecl("dp_mac_network_audio_set_extra_buffer_ms")
public func dp_mac_network_audio_set_extra_buffer_ms(_ handle: UnsafeMutableRawPointer?, _ extraMs: Double) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setNetworkAudioExtraBufferMs(extraMs)
}

@_cdecl("dp_mac_network_audio_clock_snapshot")
public func dp_mac_network_audio_clock_snapshot(
    _ handle: UnsafeMutableRawPointer?,
    _ u64Out: UnsafeMutablePointer<UInt64>?,
    _ f64Out: UnsafeMutablePointer<Double>?
) -> Int32 {
    guard let handle, let u64Out, let f64Out else { return -1 }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.fillNetworkAudioClockSnapshot(u64Out: u64Out, f64Out: f64Out)
    return 0
}

@_cdecl("dp_mac_mach_now_ns")
public func dp_mac_mach_now_ns() -> UInt64 {
    DispatchTime.now().uptimeNanoseconds
}

@_cdecl("dp_mac_supports_hevc_444_decode")
public func dp_mac_supports_hevc_444_decode() -> UInt8 {
    #if DESKPANE_ISOLATED_TESTS
    fatalError("HEVC capability probe in an isolated test")
    #else
    NetworkVideoSource.probeHevc444HardwareDecodeSupport() ? 1 : 0
    #endif
}

@_cdecl("dp_mac_audio_set_muted")
public func dp_mac_audio_set_muted(_ handle: UnsafeMutableRawPointer?, _ muted: UInt8) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setAudioMuted(muted != 0)
}

@_cdecl("dp_mac_audio_toggle_muted")
public func dp_mac_audio_toggle_muted(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.toggleAudioMuted()
}

@_cdecl("dp_mac_audio_set_volume")
public func dp_mac_audio_set_volume(_ handle: UnsafeMutableRawPointer?, _ volume: Float) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setAudioVolume(volume)
}

@_cdecl("dp_mac_audio_set_input_auto")
public func dp_mac_audio_set_input_auto(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setAudioInputAuto()
}

@_cdecl("dp_mac_audio_set_input_off")
public func dp_mac_audio_set_input_off(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setAudioInputOff()
}

@_cdecl("dp_mac_audio_set_input_device")
public func dp_mac_audio_set_input_device(
    _ handle: UnsafeMutableRawPointer?,
    _ uidCStr: UnsafePointer<CChar>?
) {
    guard let handle, let uidCStr else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setAudioInputDevice(String(cString: uidCStr))
}

@_cdecl("dp_mac_audio_set_output_default")
public func dp_mac_audio_set_output_default(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setAudioOutputDefault()
}

@_cdecl("dp_mac_audio_set_output_device")
public func dp_mac_audio_set_output_device(
    _ handle: UnsafeMutableRawPointer?,
    _ uidCStr: UnsafePointer<CChar>?
) {
    guard let handle, let uidCStr else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setAudioOutputDevice(String(cString: uidCStr))
}

@_cdecl("dp_mac_audio_set_mute_when_inactive")
public func dp_mac_audio_set_mute_when_inactive(_ handle: UnsafeMutableRawPointer?, _ enabled: UInt8) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setAudioMuteWhenInactive(enabled != 0)
}

@_cdecl("dp_mac_audio_retry_permission")
public func dp_mac_audio_retry_permission(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.retryAudioPermission()
}

@_cdecl("dp_mac_audio_refresh_devices")
public func dp_mac_audio_refresh_devices(_ handle: UnsafeMutableRawPointer?) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.refreshAudioDevices()
}

@_cdecl("dp_mac_set_window_active")
public func dp_mac_set_window_active(_ handle: UnsafeMutableRawPointer?, _ active: UInt8) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setWindowActive(active != 0)
}

@_cdecl("dp_mac_set_cursor_hidden")
public func dp_mac_set_cursor_hidden(_ handle: UnsafeMutableRawPointer?, _ hidden: UInt8, _ generation: UInt64) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setCursorHidden(hidden != 0, generation: generation)
}

#if DESKPANE_ISOLATED_TESTS
@_cdecl("dp_mac_test_cursor_position")
public func dp_mac_test_cursor_position(_ handle: UnsafeMutableRawPointer, _ inside: UInt8) -> UInt8 {
    let helper = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue().cursorHelper
    // Moving outside deliberately skips the exit. Coming back sends
    // only a cursorUpdate, without a GPUI mouse move.
    helper.testInside = inside != 0
    if helper.testInside { helper.handleCursorUpdate() }
    return UInt8(helper.testMonitorCount)
}

@_cdecl("dp_mac_test_cursor_hidden")
public func dp_mac_test_cursor_hidden(_ handle: UnsafeMutableRawPointer) -> UInt8 {
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    return controller.cursorHelper.hiddenActive ? 1 : 0
}
#endif

@_cdecl("dp_mac_set_key_capture")
public func dp_mac_set_key_capture(
    _ handle: UnsafeMutableRawPointer?,
    _ active: UInt8,
    _ forwardSystemShortcuts: UInt8
) {
    guard let handle else { return }
    let controller = Unmanaged<MacBridgeController>.fromOpaque(handle).takeUnretainedValue()
    controller.setKeyCapture(active: active != 0, forwardSystemShortcuts: forwardSystemShortcuts != 0)
}

// MARK: - Clipboard & Window Helpers

// The Rust caller and Swift must agree on the exact board before any
// clipboard call. Cache the name, not the user's pasteboard.
private let boardName = ProcessInfo.processInfo.environment["DESKPANE_PASTEBOARD"]
private let privateBoardName: String? = {
    let prefix = "com.deskpane.test."
    guard let name = boardName, name.hasPrefix(prefix),
          let id = UUID(uuidString: String(name.dropFirst(prefix.count))),
          name == prefix + id.uuidString.lowercased() else { return nil }
    return name
}()

@_cdecl("dp_mac_matches_private_board")
public func dp_mac_matches_private_board(_ expected: UnsafePointer<CChar>?) -> UInt8 {
    guard let expected, let name = privateBoardName else { return 0 }
    return name == String(cString: expected) ? 1 : 0
}

#if DESKPANE_ISOLATED_TESTS
// Present only in the guarded library. A mismatched dylib must fail closed.
@_cdecl("dp_mac_test_guard")
public func dp_mac_test_guard() -> UInt8 { 1 }
#endif

private let clipboardBoard: NSPasteboard = {
    #if !DESKPANE_ISOLATED_TESTS
    if !isolated {
        guard let name = boardName, !name.isEmpty else { return .general }
        return NSPasteboard(name: .init(name))
    }
    #endif
    guard let name = privateBoardName else { fatalError("missing or invalid private board") }
    return NSPasteboard(name: .init(name))
}()

@_cdecl("dp_mac_clipboard_change_count")
public func dp_mac_clipboard_change_count() -> Int64 {
    Int64(clipboardBoard.changeCount)
}

/// Lengths of a result that is null although there is something to read. The
/// length is 0 if there is nothing.
private let unreadable = -1
private let tooLarge = -2

/// UTF-8 with its length, because text can contain NUL. Free the result with
/// `dp_mac_free_bytes`.
@_cdecl("dp_mac_clipboard_read_text")
public func dp_mac_clipboard_read_text(
    _ length: UnsafeMutablePointer<Int>
) -> UnsafeMutablePointer<UInt8>? {
    let pb = clipboardBoard
    length.pointee = 0
    guard pb.availableType(from: [.fileURL]) == nil, pb.availableType(from: [.string]) != nil
    else { return nil }
    guard let bytes = pb.string(forType: .string).map({ Array($0.utf8) }),
          let copy = malloc(max(bytes.count, 1))
    else {
        length.pointee = unreadable
        return nil
    }
    bytes.withUnsafeBytes { source in
        if let start = source.baseAddress { memcpy(copy, start, source.count) }
    }
    length.pointee = bytes.count
    return copy.assumingMemoryBound(to: UInt8.self)
}

@_cdecl("dp_mac_clipboard_write_string")
public func dp_mac_clipboard_write_string(_ textCStr: UnsafePointer<CChar>?) -> UInt8 {
    guard let textCStr else { return 0 }
    let text = String(cString: textCStr)
    let pb = clipboardBoard
    pb.clearContents()
    return pb.setString(text, forType: .string) ? 1 : 0
}

/// More than an uncompressed image of the largest shared size needs.
private let maxClipboardImageBytes = 320 << 20

private func ownedBytes(_ count: Int, _ fill: (UnsafeMutableRawPointer) -> Void) -> UnsafeMutablePointer<UInt8>? {
    guard let copy = malloc(max(count, 1)) else { return nil }
    fill(copy)
    return copy.assumingMemoryBound(to: UInt8.self)
}

/// The bytes of a copied image as they are, PNG if there is one and TIFF
/// otherwise. Nothing if the clipboard also has text or files, because then
/// the image is only another view of those. Free with `dp_mac_free_bytes`.
@_cdecl("dp_mac_clipboard_read_image")
public func dp_mac_clipboard_read_image(
    _ length: UnsafeMutablePointer<Int>
) -> UnsafeMutablePointer<UInt8>? {
    let pb = clipboardBoard
    length.pointee = 0
    guard pb.availableType(from: [.fileURL, .string]) == nil,
          let type = pb.availableType(from: [.png, .tiff])
    else { return nil }
    length.pointee = unreadable
    guard let data = pb.data(forType: type), !data.isEmpty else { return nil }
    guard data.count <= maxClipboardImageBytes else {
        length.pointee = tooLarge
        return nil
    }
    let copy = ownedBytes(data.count) {
        data.copyBytes(to: $0.assumingMemoryBound(to: UInt8.self), count: data.count)
    }
    if copy != nil { length.pointee = data.count }
    return copy
}

/// Converts any image that macOS can read to sRGB pixels: 8 bits each of red,
/// green, blue and alpha, not multiplied, without padding. Colors of another
/// profile, such as that of the display in a screenshot, are converted. The
/// size is checked before pixels are decoded. Safe on any thread.
/// Returns 0, 1 if the image is too large, or 2 if it cannot be read.
@_cdecl("dp_mac_decode_image")
public func dp_mac_decode_image(
    _ bytes: UnsafePointer<UInt8>?, _ length: Int, _ maxSide: UInt32, _ maxPixels: UInt64,
    _ width: UnsafeMutablePointer<UInt32>, _ height: UnsafeMutablePointer<UInt32>,
    _ pixels: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>
) -> Int32 {
    guard let bytes, length > 0 else { return 2 }
    return autoreleasepool {
        let data = Data(bytesNoCopy: UnsafeMutableRawPointer(mutating: bytes), count: length, deallocator: .none)
        let options = [kCGImageSourceShouldCache: false] as CFDictionary
        guard let source = CGImageSourceCreateWithData(data as CFData, options),
              CGImageSourceGetStatus(source) == .statusComplete,
              let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, options) as? [CFString: Any],
              let w = properties[kCGImagePropertyPixelWidth] as? Int, w > 0,
              let h = properties[kCGImagePropertyPixelHeight] as? Int, h > 0
        else { return 2 }
        guard w <= Int(maxSide), h <= Int(maxSide), UInt64(w) * UInt64(h) <= maxPixels else { return 1 }
        guard let image = CGImageSourceCreateImageAtIndex(source, 0, options),
              image.width == w, image.height == h,
              let sRGB = CGColorSpace(name: CGColorSpace.sRGB),
              let format = vImage_CGImageFormat(
                  bitsPerComponent: 8, bitsPerPixel: 32, colorSpace: sRGB,
                  bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue)),
              var buffer = try? vImage_Buffer(cgImage: image, format: format)
        else { return 2 }
        defer { buffer.free() }
        let row = w * 4
        guard let copy = ownedBytes(row * h, { out in
            for y in 0..<h {
                memcpy(out + y * row, buffer.data + y * buffer.rowBytes, row)
            }
        }) else { return 1 }
        width.pointee = UInt32(w)
        height.pointee = UInt32(h)
        pixels.pointee = copy
        return 0
    }
}

/// Replaces the clipboard with a PNG if nobody copied since the change count
/// was `expected`. Returns the new change count, or -1. The pasteboard has no
/// lock, so a copy at the very moment between check and write is still lost.
@_cdecl("dp_mac_clipboard_write_png")
public func dp_mac_clipboard_write_png(
    _ bytes: UnsafePointer<UInt8>?, _ length: Int, _ expected: Int64
) -> Int64 {
    guard let bytes, length > 0 else { return -1 }
    let data = Data(bytes: bytes, count: length)
    let pb = clipboardBoard
    guard Int64(pb.changeCount) == expected else { return -1 }
    pb.clearContents()
    return pb.setData(data, forType: .png) ? Int64(pb.changeCount) : -1
}

@_cdecl("dp_mac_clipboard_read_file_paths")
public func dp_mac_clipboard_read_file_paths() -> UnsafeMutablePointer<CChar>? {
    let pb = clipboardBoard
    let options: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
    guard let urls = pb.readObjects(forClasses: [NSURL.self], options: options) as? [URL],
          !urls.isEmpty
    else {
        return nil
    }
    let paths = urls.filter { $0.isFileURL }.map { $0.path }
    guard !paths.isEmpty,
          let data = try? JSONSerialization.data(withJSONObject: paths),
          let json = String(data: data, encoding: .utf8)
    else {
        return nil
    }
    return makeOwnedCString(json)
}

/// Writes only while the change count is still `expected`. Returns the count
/// that this write got, or -1. AppKit cannot compare and clear in one step, so
/// a copy made between those two lines is lost.
@_cdecl("dp_mac_clipboard_write_file_paths_if_unchanged")
public func dp_mac_clipboard_write_file_paths_if_unchanged(
    _ jsonCStr: UnsafePointer<CChar>?, _ expected: Int64
) -> Int64 {
    guard let jsonCStr else { return -1 }
    let json = String(cString: jsonCStr)
    guard let data = json.data(using: .utf8),
          let paths = try? JSONSerialization.jsonObject(with: data) as? [String],
          !paths.isEmpty
    else {
        return -1
    }
    let urls: [NSURL] = paths.map { NSURL(fileURLWithPath: $0) }
    let pb = clipboardBoard
    guard Int64(pb.changeCount) == expected else { return -1 }
    // Do not ask for the count again after writing. By then it can be that of
    // a copy that someone else made.
    let count = pb.clearContents()
    return pb.writeObjects(urls) ? Int64(count) : -1
}

@_cdecl("dp_mac_pick_local_paths")
public func dp_mac_pick_local_paths(
    _ directories: UInt8,
    _ multiple: UInt8,
    _ titleCStr: UnsafePointer<CChar>?
) -> UnsafeMutablePointer<CChar>? {
    let title = titleCStr.map { String(cString: $0) }
    let runPanel: () -> [String] = {
        let panel = NSOpenPanel()
        panel.canChooseFiles = (directories == 0)
        panel.canChooseDirectories = (directories != 0)
        panel.allowsMultipleSelection = (multiple != 0)
        panel.resolvesAliases = false
        if let title, !title.isEmpty {
            panel.message = title
        }
        guard panel.runModal() == .OK else { return [] }
        return panel.urls.filter { $0.isFileURL }.map { $0.path }
    }
    let selected: [String] = Thread.isMainThread ? runPanel() : DispatchQueue.main.sync(execute: runPanel)
    guard !selected.isEmpty,
          let data = try? JSONSerialization.data(withJSONObject: selected),
          let json = String(data: data, encoding: .utf8)
    else {
        return nil
    }
    return makeOwnedCString(json)
}

@_cdecl("dp_mac_toggle_key_window_fullscreen")
public func dp_mac_toggle_key_window_fullscreen() {
    let apply = {
        if let win = NSApp.keyWindow ?? NSApp.mainWindow {
            win.toggleFullScreen(nil)
        }
    }
    if Thread.isMainThread {
        apply()
    } else {
        DispatchQueue.main.async(execute: apply)
    }
}

// GPUI supplies the main window and machines through applicationDockMenu:. Suppress
// duplicate automatic window rows, keeping the system Dock commands intact.
@_cdecl("dp_mac_session_window")
public func dp_mac_session_window(_ view: UnsafeMutableRawPointer?, _ restore: UInt8) {
    guard let view, let window = Unmanaged<NSView>.fromOpaque(view).takeUnretainedValue().window else { return }
    window.isExcludedFromWindowsMenu = true
    if restore != 0 && window.isMiniaturized { window.deminiaturize(nil) }
}

/// Reports how many points of `view` extend outside the screen's safe area
/// (for example behind a MacBook camera notch in fullscreen).
@_cdecl("dp_mac_window_safe_insets")
public func dp_mac_window_safe_insets(
    _ view: UnsafeMutableRawPointer?,
    _ top: UnsafeMutablePointer<Double>?,
    _ left: UnsafeMutablePointer<Double>?,
    _ bottom: UnsafeMutablePointer<Double>?,
    _ right: UnsafeMutablePointer<Double>?
) {
    top?.pointee = 0
    left?.pointee = 0
    bottom?.pointee = 0
    right?.pointee = 0
    guard Thread.isMainThread, let view,
          let nsView = Unmanaged<NSView>.fromOpaque(view).takeUnretainedValue() as NSView?,
          let window = nsView.window,
          let screen = window.screen
    else { return }
    let screenFrame = screen.frame
    let insets = screen.safeAreaInsets
    guard insets.top > 0 || insets.bottom > 0 || insets.left > 0 || insets.right > 0 else { return }
    let safeRect = NSRect(
        x: screenFrame.minX + insets.left,
        y: screenFrame.minY + insets.bottom,
        width: max(0, screenFrame.width - insets.left - insets.right),
        height: max(0, screenFrame.height - insets.top - insets.bottom)
    )
    let viewInWindow = nsView.convert(nsView.bounds, to: nil)
    let viewOnScreen = window.convertToScreen(viewInWindow)
    top?.pointee = max(0, Double(viewOnScreen.maxY - safeRect.maxY))
    bottom?.pointee = max(0, Double(safeRect.minY - viewOnScreen.minY))
    left?.pointee = max(0, Double(safeRect.minX - viewOnScreen.minX))
    right?.pointee = max(0, Double(viewOnScreen.maxX - safeRect.maxX))
}

@_cdecl("dp_mac_window_menu")
public func dp_mac_window_menu(
    _ title: UnsafePointer<CChar>, _ minimize: UnsafePointer<CChar>, _ zoom: UnsafePointer<CChar>
) {
    guard let menu = NSApp.windowsMenu else { return }
    menu.title = String(cString: title)
    NSApp.mainMenu?.items.first { $0.submenu === menu }?.title = menu.title
    // Use the responder chain so AppKit validates against the actual key window,
    // including system panels. Leave Command-W to the session and terminal.
    menu.insertItem(withTitle: String(cString: minimize), action: #selector(NSWindow.performMiniaturize(_:)),
                    keyEquivalent: "m", at: 0)
    menu.insertItem(withTitle: String(cString: zoom), action: #selector(NSWindow.performZoom(_:)),
                    keyEquivalent: "", at: 1)
    menu.insertItem(.separator(), at: 2)
}

@_cdecl("dp_mac_about")
public func dp_mac_about(
    _ version: UnsafePointer<CChar>,
    _ build: UnsafePointer<CChar>,
    _ details: UnsafePointer<CChar>
) {
    let (version, build) = (String(cString: version), String(cString: build))
    let centered = NSMutableParagraphStyle()
    centered.alignment = .center
    let credits = NSAttributedString(string: String(cString: details), attributes: [
        .font: NSFont.systemFont(ofSize: NSFont.smallSystemFontSize),
        .foregroundColor: NSColor.secondaryLabelColor,
        .paragraphStyle: centered
    ])
    // Leave the GPUI action callback before AppKit changes key windows.
    DispatchQueue.main.async {
        // The commit stands in for CFBundleVersion, which has to be a number.
        NSApp.orderFrontStandardAboutPanel(options: [
            .applicationName: "DeskPane",
            .applicationVersion: version,
            .version: build,
            .credits: credits
        ])
    }
}
