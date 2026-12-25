import AVFoundation
import CoreGraphics
import CoreMedia
import CoreVideo
import Foundation
import os

/// Value-type snapshot of `AVFrameRateRange` used for deterministic hardware frame-duration selection.
public struct FrameRateRangeDescriptor: Equatable, Sendable {
    public let minFrameRate: Double
    public let maxFrameRate: Double
    public let minFrameDuration: CMTime
    public let maxFrameDuration: CMTime

    public init(
        minFrameRate: Double,
        maxFrameRate: Double,
        minFrameDuration: CMTime,
        maxFrameDuration: CMTime
    ) {
        self.minFrameRate = minFrameRate
        self.maxFrameRate = maxFrameRate
        self.minFrameDuration = minFrameDuration
        self.maxFrameDuration = maxFrameDuration
    }

    public init(_ range: AVFrameRateRange) {
        self.minFrameRate = range.minFrameRate
        self.maxFrameRate = range.maxFrameRate
        self.minFrameDuration = range.minFrameDuration
        self.maxFrameDuration = range.maxFrameDuration
    }
}

/// Result of selecting a hardware-supported frame duration from `videoSupportedFrameRateRanges`.
public struct SelectedFrameRateConfiguration: Equatable, Sendable {
    public let rangeIndex: Int
    public let frameDuration: CMTime
    public let nominalFPS: Double

    public init(rangeIndex: Int, frameDuration: CMTime, nominalFPS: Double) {
        self.rangeIndex = rangeIndex
        self.frameDuration = frameDuration
        self.nominalFPS = nominalFPS
    }
}

/// Value-type snapshot of `AVCaptureDevice.Format` used for deterministic format ranking and tests.
public struct CaptureFormatDescriptor: Equatable, Sendable {
    public let width: Int
    public let height: Int
    public let mediaSubType: FourCharCode
    public let frameRateRanges: [FrameRateRangeDescriptor]

    public init(
        width: Int,
        height: Int,
        mediaSubType: FourCharCode,
        frameRateRanges: [FrameRateRangeDescriptor]
    ) {
        self.width = width
        self.height = height
        self.mediaSubType = mediaSubType
        self.frameRateRanges = frameRateRanges
    }

    public init(_ format: AVCaptureDevice.Format) {
        let desc = format.formatDescription
        let dims = CMVideoFormatDescriptionGetDimensions(desc)
        self.width = Int(dims.width)
        self.height = Int(dims.height)
        self.mediaSubType = CMFormatDescriptionGetMediaSubType(desc)
        self.frameRateRanges = format.videoSupportedFrameRateRanges.map(FrameRateRangeDescriptor.init)
    }
}

/// Result of ranking available capture formats.
public struct SelectedCaptureFormat: Equatable, Sendable {
    public let formatIndex: Int
    public let frameRateConfiguration: SelectedFrameRateConfiguration?
    public let score: Int64

    public init(
        formatIndex: Int,
        frameRateConfiguration: SelectedFrameRateConfiguration?,
        score: Int64
    ) {
        self.formatIndex = formatIndex
        self.frameRateConfiguration = frameRateConfiguration
        self.score = score
    }
}

/// Deterministic decision returned when video capture devices change (hot-plug / unplug).
public enum VideoDeviceSelectionDecision: Equatable, Sendable {
    case keepCurrent(index: Int)
    case switchTo(index: Int)
    case clear
}

/// AVFoundation-backed UVC HDMI capture video source.
///
/// Key design properties:
/// - Enumerates external UVC capture devices and inspects 4K60 8-bit NV12 capabilities.
/// - Prefers 3840x2160 @ 60fps 8-bit NV12 (`420v` / `420f`), gracefully falling back to the
///   highest resolution & frame rate NV12 format supported by the connected device.
/// - Sets `alwaysDiscardsLateVideoFrames = true` and uses a bounded frame pipeline so slow
///   consumers drop old frames rather than accumulating latency.
/// - Observes device disconnect/reconnect notifications and resumes preview automatically when
///   the capture card is replugged, keeping the Host connection untouched.
public final class CaptureVideoSource: NSObject, VideoSource {
    public var onFrame: ((VideoFrame) -> Void)? {
        get {
            stateLock.lock()
            defer { stateLock.unlock() }
            return _onFrame
        }
        set {
            stateLock.lock()
            _onFrame = newValue
            stateLock.unlock()
        }
    }

    public var onSignalStateChange: ((VideoSignalState) -> Void)? {
        get {
            stateLock.lock()
            defer { stateLock.unlock() }
            return _onSignalStateChange
        }
        set {
            stateLock.lock()
            _onSignalStateChange = newValue
            stateLock.unlock()
        }
    }

    public var currentSignalState: VideoSignalState {
        stateLock.lock()
        defer { stateLock.unlock() }
        return _currentSignalState
    }

    public var stats: VideoStats {
        stateLock.lock()
        defer { stateLock.unlock() }
        return _stats
    }

    private static let logger = Logger(subsystem: "com.deskpane.client", category: "CaptureVideoSource")

    private let deviceId: String
    private let deviceName: String
    public let outputPixelFormat: OSType
    private let session = AVCaptureSession()
    private let captureQueue = DispatchQueue(
        label: "com.deskpane.capture.video",
        qos: .userInteractive,
        autoreleaseFrequency: .workItem
    )
    private let stateLock = NSLock()

    /// Exposed internally for deterministic queue draining in lifecycle unit tests.
    internal var testingCaptureQueue: DispatchQueue { captureQueue }

    private var _onFrame: ((VideoFrame) -> Void)?
    private var _onSignalStateChange: ((VideoSignalState) -> Void)?
    private var _currentSignalState: VideoSignalState = .idle
    private var _stats = VideoStats()

    private var frameSequence: UInt64 = 0
    private var fpsWindowStartNs: UInt64 = 0
    private var fpsWindowFrames: UInt64 = 0
    private var lastFrameArrivalNs: UInt64 = 0
    private var watchdogTimer: DispatchSourceTimer?
    private var isRunning = false
    private var runGeneration: UInt64 = 0
    private var activeNominalFPS: Double = 60.0
    private var activePixelFormatLabel: String = "NV12"
    private var activeFormatIsStandardHD: Bool = true
    private var observers: [NSObjectProtocol] = []

    public init(
        deviceId: String,
        deviceName: String,
        outputPixelFormat: OSType = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
    ) {
        #if DESKPANE_ISOLATED_TESTS
        fatalError("local device access in an isolated test")
        #endif
        self.deviceId = deviceId
        self.deviceName = deviceName
        self.outputPixelFormat = outputPixelFormat
        super.init()
    }

    deinit {
        teardown(notifySignalState: false)
    }

    /// Sorts video devices so external capture cards always appear before built-in cameras,
    /// with the synthetic test pattern always last.
    public static func sortDevices(_ devices: [VideoDeviceDescriptor]) -> [VideoDeviceDescriptor] {
        devices.sorted { lhs, rhs in
            if lhs.kind != rhs.kind {
                return lhs.kind < rhs.kind
            }
            if lhs.supports4K60NV12 != rhs.supports4K60NV12 {
                return lhs.supports4K60NV12
            }
            let nameOrder = lhs.name.localizedCaseInsensitiveCompare(rhs.name)
            if nameOrder != .orderedSame {
                return nameOrder == .orderedAscending
            }
            return lhs.id < rhs.id
        }
    }

    /// Resolves which device should be active after a hot-plug device list refresh.
    ///
    /// Rules:
    /// - Initial load (`currentDeviceId == nil`): pick index 0 (external preferred).
    /// - Active external capture card still online: keep streaming uninterrupted.
    /// - Active built-in camera or test pattern + newly connected external capture card: auto-switch to it.
    /// - Active device unplugged: safely switch to the next available device (index 0), or clear if none.
    public static func resolveHotPlugSelection(
        previousDevices: [VideoDeviceDescriptor],
        newDevices: [VideoDeviceDescriptor],
        currentDeviceId: String?
    ) -> VideoDeviceSelectionDecision {
        guard !newDevices.isEmpty else { return .clear }
        guard let currentDeviceId else { return .switchTo(index: 0) }

        let currentIndex = newDevices.firstIndex(where: { $0.id == currentDeviceId })
        let currentDevice = currentIndex.map { newDevices[$0] }
            ?? previousDevices.first(where: { $0.id == currentDeviceId })

        if let idx = currentIndex, let active = currentDevice {
            if active.kind == .external {
                return .keepCurrent(index: idx)
            }
            let previousIds = Set(previousDevices.map(\.id))
            if let newExternalIdx = newDevices.firstIndex(where: {
                $0.kind == .external && !previousIds.contains($0.id)
            }) {
                return .switchTo(index: newExternalIdx)
            }
            return .keepCurrent(index: idx)
        }

        // Active device was unplugged -> switch to highest-priority remaining device.
        return .switchTo(index: 0)
    }

    /// Discovers connected video capture devices (prioritizing external UVC capture cards).
    /// Both UI clients use the same opt-in for initial discovery, hot-plug and selection.
    public static func listDevices(
        includeTestPattern: Bool = CommandLine.arguments.contains("--test")
    ) -> [VideoDeviceDescriptor] {
        #if DESKPANE_ISOLATED_TESTS
        fatalError("local device access in an isolated test")
        #endif
        var deviceTypes: [AVCaptureDevice.DeviceType] = []
        if #available(macOS 14.0, *) {
            deviceTypes.append(.external)
        } else {
            deviceTypes.append(.externalUnknown)
        }
        deviceTypes.append(.builtInWideAngleCamera)

        let discovery = AVCaptureDevice.DiscoverySession(
            deviceTypes: deviceTypes,
            mediaType: .video,
            position: .unspecified
        )

        var results = discovery.devices.map { dev -> VideoDeviceDescriptor in
            let isExternal: Bool
            if #available(macOS 14.0, *) {
                isExternal = dev.deviceType == .external
            } else {
                isExternal = dev.deviceType == .externalUnknown
            }
            return VideoDeviceDescriptor(
                id: dev.uniqueID,
                name: dev.localizedName,
                supports4K60NV12: Self.supports4K60NV12(device: dev),
                isTestPattern: false,
                kind: isExternal ? .external : .builtIn,
                modelID: dev.modelID,
                manufacturer: dev.manufacturer
            )
        }

        if includeTestPattern {
            results.append(
                VideoDeviceDescriptor(
                    id: TestPatternVideoSource.deviceId,
                    name: "Synthetic 4K60 NV12 Test Pattern",
                    supports4K60NV12: true,
                    isTestPattern: true,
                    kind: .testPattern
                )
            )
        }
        return sortDevices(results)
    }

    public static func supports4K60NV12(device: AVCaptureDevice) -> Bool {
        for format in device.formats {
            let desc = format.formatDescription
            let dims = CMVideoFormatDescriptionGetDimensions(desc)
            let subtype = CMFormatDescriptionGetMediaSubType(desc)
            let isNV12 = subtype == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                || subtype == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            let has60 = format.videoSupportedFrameRateRanges.contains { $0.maxFrameRate >= 59.5 }
            if dims.width >= 3840 && dims.height >= 2160 && isNV12 && has60 {
                return true
            }
        }
        return false
    }

    /// Selects a hardware-supported frame duration from `videoSupportedFrameRateRanges`.
    ///
    /// UVC capture cards frequently expose discrete non-integer-reciprocal intervals such as
    /// `1000000/60000240` or `1001/60000`. Assigning a synthetic `CMTime(value: 1, timescale: 60)`
    /// throws an uncaught Objective-C `NSInvalidArgumentException`. This helper always returns the
    /// chosen range's exact `minFrameDuration` verified to be within `[minFrameDuration, maxFrameDuration]`,
    /// or `nil` when no valid range exists.
    public static func selectFrameRateConfiguration(
        from ranges: [FrameRateRangeDescriptor],
        preferredMaxFPS: Double = 60.0
    ) -> SelectedFrameRateConfiguration? {
        let indexedValid = ranges.enumerated().filter { _, range in
            range.minFrameDuration.isValid
                && range.minFrameDuration.isNumeric
                && range.maxFrameDuration.isValid
                && range.maxFrameDuration.isNumeric
                && CMTimeCompare(range.minFrameDuration, .zero) > 0
                && CMTimeCompare(range.maxFrameDuration, .zero) > 0
                && CMTimeCompare(range.minFrameDuration, range.maxFrameDuration) <= 0
        }
        guard !indexedValid.isEmpty else { return nil }

        let nearTarget = indexedValid.filter { _, range in
            range.maxFrameRate >= preferredMaxFPS - 0.5 && range.maxFrameRate <= preferredMaxFPS + 0.5
        }
        let chosen: (offset: Int, element: FrameRateRangeDescriptor)
        if let bestNearTarget = nearTarget.min(by: { lhs, rhs in
            let lDiff = abs(lhs.element.maxFrameRate - preferredMaxFPS)
            let rDiff = abs(rhs.element.maxFrameRate - preferredMaxFPS)
            if lDiff != rDiff { return lDiff < rDiff }
            return lhs.element.maxFrameRate > rhs.element.maxFrameRate
        }) {
            chosen = bestNearTarget
        } else if let highest = indexedValid.max(by: { $0.element.maxFrameRate < $1.element.maxFrameRate }) {
            chosen = highest
        } else {
            return nil
        }

        let duration = chosen.element.minFrameDuration
        guard CMTimeCompare(duration, chosen.element.minFrameDuration) >= 0,
              CMTimeCompare(duration, chosen.element.maxFrameDuration) <= 0 else {
            return nil
        }

        let seconds = CMTimeGetSeconds(duration)
        let derivedFPS = (seconds.isFinite && seconds > 0) ? (1.0 / seconds) : 30.0
        let nominalFPS = (chosen.element.maxFrameRate.isFinite && chosen.element.maxFrameRate > 0)
            ? chosen.element.maxFrameRate
            : derivedFPS

        return SelectedFrameRateConfiguration(
            rangeIndex: chosen.offset,
            frameDuration: duration,
            nominalFPS: nominalFPS
        )
    }

    /// Scores a capture format for desktop HDMI/UVC preview.
    ///
    /// Priority order:
    /// 1. Desktop widescreen aspect ratio (16:9 > 16:10 > other landscape > 1:1 / portrait)
    ///    so 1920x1080 (16:9) always beats 1:1 crop formats like 1552x1552.
    /// 2. Resolution (pixel count) and high frame rate (>= 59.5fps on HD+ and higher FPS),
    ///    strictly dominating pixel format preference so 1080p60/4K60 YUY2/MJPEG always beat
    ///    lower-resolution NV12 modes.
    /// 3. Native pixel format tie-breaker (NV12 > uncompressed YUV 4:2:2 > compressed/other).
    public static func scoreFormat(
        _ descriptor: CaptureFormatDescriptor,
        frameRateConfig: SelectedFrameRateConfiguration?
    ) -> Int64 {
        let width = max(0, descriptor.width)
        let height = max(0, descriptor.height)
        guard width > 0 && height > 0 else { return -1 }

        let pixels = Int64(width) * Int64(height)
        let aspect = Double(width) / Double(height)
        let is16By9 = abs(aspect - (16.0 / 9.0)) < 0.03
        let is16By10 = abs(aspect - (16.0 / 10.0)) < 0.03
        let isHDOrAbove = width >= 1280 && height >= 720

        let maxFPS = frameRateConfig?.nominalFPS ?? 30.0
        let clampedFPS = min(max(maxFPS, 0.0), 240.0)

        let isNV12 = descriptor.mediaSubType == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            || descriptor.mediaSubType == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        let isUncompressedYUV422 = descriptor.mediaSubType == kCVPixelFormatType_422YpCbCr8
            || descriptor.mediaSubType == kCVPixelFormatType_422YpCbCr8_yuvs

        var score: Int64 = 0

        // 1. Desktop widescreen aspect ratio preference (16:9 beats 4:3 and 1:1 crop like 1552x1552).
        if is16By9 {
            score += 4_000_000
        } else if is16By10 {
            score += 2_000_000
        } else if width > height {
            score += 500_000
        }

        // 2. Resolution (pixel area) & high frame rate strictly above pixel format tie-breaker.
        score += pixels
        if maxFPS >= 59.5 {
            score += isHDOrAbove ? 5_000_000 : 1_000_000
        }
        score += Int64((clampedFPS * 10_000.0).rounded())

        // 3. Pixel format tie-breaker (smaller than resolution step between 720p/1080p/4K and FPS step).
        if isNV12 {
            score += 200_000
        } else if isUncompressedYUV422 {
            score += 100_000
        }

        return score
    }

    /// Selects the highest-scoring capture format and its exact hardware frame-rate configuration.
    public static func selectBestFormatDescriptor(
        from descriptors: [CaptureFormatDescriptor]
    ) -> SelectedCaptureFormat? {
        var best: SelectedCaptureFormat?
        for (idx, desc) in descriptors.enumerated() {
            let fpsConfig = selectFrameRateConfiguration(from: desc.frameRateRanges)
            let score = scoreFormat(desc, frameRateConfig: fpsConfig)
            if best == nil || score > best!.score {
                best = SelectedCaptureFormat(
                    formatIndex: idx,
                    frameRateConfiguration: fpsConfig,
                    score: score
                )
            }
        }
        return best
    }

    /// Returns a human-readable pixel format label derived from a CoreVideo/FourCC pixel format type.
    public static func pixelFormatLabel(for pixelFormat: OSType) -> String {
        switch pixelFormat {
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange:
            return "NV12"
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange:
            return "NV12-Full"
        case kCVPixelFormatType_422YpCbCr8:
            return "UYVY"
        case kCVPixelFormatType_422YpCbCr8_yuvs:
            return "YUY2"
        case kCVPixelFormatType_32BGRA:
            return "BGRA"
        default:
            if pixelFormat == kCMVideoCodecType_JPEG_OpenDML {
                return "MJPEG"
            }
            let bytes: [UInt8] = [
                UInt8((pixelFormat >> 24) & 0xff),
                UInt8((pixelFormat >> 16) & 0xff),
                UInt8((pixelFormat >> 8) & 0xff),
                UInt8(pixelFormat & 0xff)
            ]
            if bytes.allSatisfy({ $0 >= 32 && $0 <= 126 }),
               let fourCC = String(bytes: bytes, encoding: .ascii) {
                return fourCC
            }
            return String(format: "0x%08X", pixelFormat)
        }
    }

    /// Normalizes HD (>= 1280x720) pixel-buffer color attachments to BT.709 when attachments are
    /// missing or mislabeled as SD (ITU_R_601_4 / SMPTE_C / Composite NTSC).
    ///
    /// - Leaves SD frames (< 1280x720) untouched.
    /// - Leaves wide-gamut / HDR frames (BT.2020, P3, PQ, HLG) untouched.
    /// - Returns `true` if attachments were modified.
    @discardableResult
    public static func normalizeHDColorAttachmentsIfNeeded(
        _ pixelBuffer: CVPixelBuffer,
        hardwareFormatIsStandardHD: Bool = true
    ) -> Bool {
        guard hardwareFormatIsStandardHD else { return false }
        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        guard width >= 1280 && height >= 720 else { return false }

        let ycbcr = CVBufferCopyAttachment(pixelBuffer, kCVImageBufferYCbCrMatrixKey, nil)
        let primaries = CVBufferCopyAttachment(pixelBuffer, kCVImageBufferColorPrimariesKey, nil)
        let transfer = CVBufferCopyAttachment(pixelBuffer, kCVImageBufferTransferFunctionKey, nil)
        let cgColorSpaceAttachment = CVBufferCopyAttachment(pixelBuffer, kCVImageBufferCGColorSpaceKey, nil)

        let ycbcrStr = ycbcr as? String
        let primariesStr = primaries as? String
        let transferStr = transfer as? String

        // Preserve HDR / wide-gamut signals untouched.
        if Self.isWideGamutOrHDRAttachment(ycbcr: ycbcrStr, primaries: primariesStr, transfer: transferStr) {
            return false
        }

        let bt709Matrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2 as String
        let bt709Primaries = kCVImageBufferColorPrimaries_ITU_R_709_2 as String
        let bt709Transfer = kCVImageBufferTransferFunction_ITU_R_709_2 as String

        let ycbcrNeedsFix = ycbcrStr == nil
            || ycbcrStr == (kCVImageBufferYCbCrMatrix_ITU_R_601_4 as String)
            || ycbcrStr == (kCVImageBufferYCbCrMatrix_SMPTE_240M_1995 as String)
        let primariesNeedsFix = primariesStr == nil
            || primariesStr == (kCVImageBufferColorPrimaries_SMPTE_C as String)
            || primariesStr == (kCVImageBufferColorPrimaries_EBU_3213 as String)
        let transferNeedsFix = transferStr == nil
            || transferStr == (kCVImageBufferTransferFunction_SMPTE_240M_1995 as String)

        let hasConflictingCGColorSpace: Bool
        if let rawSpace = cgColorSpaceAttachment, CFGetTypeID(rawSpace) == CGColorSpace.typeID {
            let cs = rawSpace as! CGColorSpace
            let csName = cs.name as String?
            let isBT709Space = csName == (CGColorSpace.itur_709 as String)
            hasConflictingCGColorSpace = !isBT709Space
        } else {
            hasConflictingCGColorSpace = false
        }

        let alreadyBT709 = (ycbcrStr == bt709Matrix)
            && (primariesStr == bt709Primaries)
            && (transferStr == bt709Transfer)
            && !hasConflictingCGColorSpace

        if alreadyBT709 {
            return false
        }

        guard ycbcrNeedsFix || primariesNeedsFix || transferNeedsFix || hasConflictingCGColorSpace else {
            return false
        }

        CVBufferSetAttachment(
            pixelBuffer,
            kCVImageBufferYCbCrMatrixKey,
            kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            .shouldPropagate
        )
        CVBufferSetAttachment(
            pixelBuffer,
            kCVImageBufferColorPrimariesKey,
            kCVImageBufferColorPrimaries_ITU_R_709_2,
            .shouldPropagate
        )
        CVBufferSetAttachment(
            pixelBuffer,
            kCVImageBufferTransferFunctionKey,
            kCVImageBufferTransferFunction_ITU_R_709_2,
            .shouldPropagate
        )
        if hasConflictingCGColorSpace {
            CVBufferRemoveAttachment(pixelBuffer, kCVImageBufferCGColorSpaceKey)
        }
        return true
    }

    private static func isWideGamutOrHDRAttachment(
        ycbcr: String?,
        primaries: String?,
        transfer: String?
    ) -> Bool {
        if ycbcr == (kCVImageBufferYCbCrMatrix_ITU_R_2020 as String) {
            return true
        }
        if primaries == (kCVImageBufferColorPrimaries_ITU_R_2020 as String)
            || primaries == (kCVImageBufferColorPrimaries_P3_D65 as String) {
            return true
        }
        if transfer == (kCVImageBufferTransferFunction_ITU_R_2020 as String)
            || transfer == (kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ as String)
            || transfer == (kCVImageBufferTransferFunction_ITU_R_2100_HLG as String) {
            return true
        }
        return false
    }

    private static func isStandardHDFormatDescription(_ desc: CMFormatDescription) -> Bool {
        guard let extensions = CMFormatDescriptionGetExtensions(desc) as? [String: Any] else {
            return true
        }
        let ycbcr = extensions[kCVImageBufferYCbCrMatrixKey as String] as? String
        let primaries = extensions[kCVImageBufferColorPrimariesKey as String] as? String
        let transfer = extensions[kCVImageBufferTransferFunctionKey as String] as? String
        return !isWideGamutOrHDRAttachment(ycbcr: ycbcr, primaries: primaries, transfer: transfer)
    }

    public func start() {
        let generation: UInt64
        let targetDeviceId = deviceId
        stateLock.lock()
        isRunning = true
        runGeneration &+= 1
        generation = runGeneration
        _stats = VideoStats()
        stateLock.unlock()

        captureQueue.async { [weak self] in
            let shouldLookup: Bool = autoreleasepool {
                guard let strongSelf = self, strongSelf.isActive(generation: generation) else {
                    return false
                }
                strongSelf.resetFPSWindow()
                strongSelf.installHotPlugObservers(generation: generation)
                return true
            }
            guard shouldLookup else { return }

            // Release the strong reference to `self` before calling `AVCaptureDevice(uniqueID:)`,
            // which can block for >1s during cold CoreMediaIO / AVFoundation initialization.
            // This lets `stop()` + release deallocate `CaptureVideoSource` immediately while
            // keeping `[weak self]` valid (and never forming a weak reference inside `deinit`).
            let device = AVCaptureDevice(uniqueID: targetDeviceId)

            autoreleasepool {
                guard let strongSelf = self, strongSelf.isActive(generation: generation) else {
                    return
                }
                strongSelf.configureAndStartCapture(device: device, generation: generation)
                strongSelf.startWatchdog(generation: generation)
            }
        }
    }

    private func resetFPSWindow() {
        fpsWindowStartNs = 0
        fpsWindowFrames = 0
        lastFrameArrivalNs = 0
        stateLock.lock()
        _stats.measuredFPS = 0.0
        stateLock.unlock()
    }

    public func stop() {
        teardown(notifySignalState: true)
    }

    /// Stops capture resources without capturing `self` (strongly or weakly), making it safe to
    /// invoke from both `stop()` and `deinit`.
    private func teardown(notifySignalState: Bool) {
        let timer: DispatchSourceTimer?
        let currentObservers: [NSObjectProtocol]
        let callback: ((VideoSignalState) -> Void)?

        stateLock.lock()
        isRunning = false
        runGeneration &+= 1
        timer = watchdogTimer
        watchdogTimer = nil
        currentObservers = observers
        observers.removeAll()
        if notifySignalState && _currentSignalState != .idle {
            _currentSignalState = .idle
            callback = _onSignalStateChange
        } else {
            callback = nil
        }
        stateLock.unlock()

        timer?.cancel()
        let center = NotificationCenter.default
        for obs in currentObservers {
            center.removeObserver(obs)
        }

        let session = self.session
        captureQueue.async {
            Self.stopSession(session)
        }

        callback?(.idle)
    }

    private static func stopSession(_ session: AVCaptureSession) {
        for case let videoOutput as AVCaptureVideoDataOutput in session.outputs {
            videoOutput.setSampleBufferDelegate(nil, queue: nil)
        }
        if session.isRunning {
            session.stopRunning()
        }
    }

    private func isActive(generation: UInt64) -> Bool {
        stateLock.lock()
        defer { stateLock.unlock() }
        return isRunning && runGeneration == generation
    }

    private func isCurrentlyRunning() -> Bool {
        stateLock.lock()
        defer { stateLock.unlock() }
        return isRunning
    }

    private func setSignalState(_ newState: VideoSignalState, expectedGeneration: UInt64? = nil) {
        let callback: ((VideoSignalState) -> Void)?
        stateLock.lock()
        if let expectedGeneration, !(isRunning && runGeneration == expectedGeneration) {
            stateLock.unlock()
            return
        }
        if expectedGeneration == nil && !isRunning && newState != .idle {
            stateLock.unlock()
            return
        }
        if _currentSignalState != newState {
            _currentSignalState = newState
            callback = _onSignalStateChange
        } else {
            callback = nil
        }
        stateLock.unlock()
        callback?(newState)
    }

    private func configureAndStartCapture(device: AVCaptureDevice?, generation: UInt64) {
        guard isActive(generation: generation) else { return }
        resetFPSWindow()

        guard let device else {
            setSignalState(.deviceDisconnected(deviceName: deviceName), expectedGeneration: generation)
            return
        }

        setSignalState(.searching(deviceName: device.localizedName), expectedGeneration: generation)

        var chosenFormat: AVCaptureDevice.Format?
        var chosenRange: AVFrameRateRange?
        var chosenConfig: SelectedFrameRateConfiguration?

        do {
            session.beginConfiguration()
            defer { session.commitConfiguration() }

            for input in session.inputs {
                session.removeInput(input)
            }
            for output in session.outputs {
                if let videoOutput = output as? AVCaptureVideoDataOutput {
                    videoOutput.setSampleBufferDelegate(nil, queue: nil)
                }
                session.removeOutput(output)
            }

            let input = try AVCaptureDeviceInput(device: device)
            guard session.canAddInput(input) else {
                setSignalState(.error("Cannot attach capture input"), expectedGeneration: generation)
                return
            }
            session.addInput(input)

            let output = AVCaptureVideoDataOutput()
            output.alwaysDiscardsLateVideoFrames = true
            output.videoSettings = [
                kCVPixelBufferPixelFormatTypeKey as String: NSNumber(
                    value: outputPixelFormat
                )
            ]
            output.setSampleBufferDelegate(self, queue: captureQueue)

            guard session.canAddOutput(output) else {
                setSignalState(.error("Cannot attach video data output"), expectedGeneration: generation)
                return
            }
            session.addOutput(output)

            let selection = try selectAndApplyBestFormat(for: device)
            chosenFormat = selection.format
            chosenRange = selection.range
            chosenConfig = selection.config
        } catch {
            setSignalState(.error(error.localizedDescription), expectedGeneration: generation)
            return
        }

        guard isActive(generation: generation) else {
            Self.stopSession(session)
            return
        }

        if !session.isRunning {
            session.startRunning()
        }

        guard isActive(generation: generation) else {
            Self.stopSession(session)
            return
        }

        // macOS AVCaptureSession.startRunning() frequently resets device.activeFormat and
        // activeVideoMinFrameDuration/MaxFrameDuration to a lower-FPS default (e.g. 25fps on UVC cards).
        // Re-apply the selected format & exact discrete CMTime after startRunning(), then read back
        // the effective hardware configuration.
        reapplyAndReadbackActiveFormat(
            device: device,
            desiredFormat: chosenFormat,
            desiredRange: chosenRange,
            desiredConfig: chosenConfig
        )
    }

    private func selectAndApplyBestFormat(
        for device: AVCaptureDevice
    ) throws -> (format: AVCaptureDevice.Format?, range: AVFrameRateRange?, config: SelectedFrameRateConfiguration?) {
        let formats = device.formats
        let descriptors = formats.map(CaptureFormatDescriptor.init)
        guard let selection = Self.selectBestFormatDescriptor(from: descriptors),
              selection.formatIndex < formats.count else {
            return (nil, nil, nil)
        }

        let chosen = formats[selection.formatIndex]
        let ranges = chosen.videoSupportedFrameRateRanges
        let matchedRange = selection.frameRateConfiguration.flatMap { config in
            config.rangeIndex < ranges.count ? ranges[config.rangeIndex] : nil
        }

        try device.lockForConfiguration()
        defer { device.unlockForConfiguration() }
        device.activeFormat = chosen
        Self.applyFrameDurationIfSupported(
            on: device,
            range: matchedRange
        )

        let effectiveSub = CMFormatDescriptionGetMediaSubType(chosen.formatDescription)
        activeNominalFPS = selection.frameRateConfiguration?.nominalFPS ?? 30.0
        activePixelFormatLabel = Self.pixelFormatLabel(for: effectiveSub)
        activeFormatIsStandardHD = Self.isStandardHDFormatDescription(chosen.formatDescription)
        return (chosen, matchedRange, selection.frameRateConfiguration)
    }

    private static func applyFrameDurationIfSupported(
        on device: AVCaptureDevice,
        range: AVFrameRateRange?
    ) {
        guard let range else { return }
        let frameDuration = range.minFrameDuration
        guard frameDuration.isValid,
              frameDuration.isNumeric,
              CMTimeCompare(frameDuration, .zero) > 0,
              CMTimeCompare(frameDuration, range.minFrameDuration) >= 0,
              CMTimeCompare(frameDuration, range.maxFrameDuration) <= 0 else {
            return
        }
        let supportedByActive = device.activeFormat.videoSupportedFrameRateRanges.contains { activeRange in
            CMTimeCompare(frameDuration, activeRange.minFrameDuration) >= 0
                && CMTimeCompare(frameDuration, activeRange.maxFrameDuration) <= 0
        }
        guard supportedByActive else { return }
        device.activeVideoMinFrameDuration = frameDuration
        device.activeVideoMaxFrameDuration = frameDuration
    }

    private func reapplyAndReadbackActiveFormat(
        device: AVCaptureDevice,
        desiredFormat: AVCaptureDevice.Format?,
        desiredRange: AVFrameRateRange?,
        desiredConfig: SelectedFrameRateConfiguration?
    ) {
        do {
            try device.lockForConfiguration()
            defer { device.unlockForConfiguration() }

            if let desiredFormat, device.activeFormat != desiredFormat {
                let currentDims = CMVideoFormatDescriptionGetDimensions(device.activeFormat.formatDescription)
                let desiredDims = CMVideoFormatDescriptionGetDimensions(desiredFormat.formatDescription)
                Self.logger.notice(
                    "startRunning() overwrote activeFormat on \(device.localizedName, privacy: .public) from \(desiredDims.width)x\(desiredDims.height) to \(currentDims.width)x\(currentDims.height); re-applying"
                )
                device.activeFormat = desiredFormat
            }

            if let range = desiredRange {
                let targetDuration = range.minFrameDuration
                let currentMin = device.activeVideoMinFrameDuration
                let currentMax = device.activeVideoMaxFrameDuration
                if CMTimeCompare(currentMin, targetDuration) != 0 || CMTimeCompare(currentMax, targetDuration) != 0 {
                    Self.logger.notice(
                        "startRunning() overwrote frame duration on \(device.localizedName, privacy: .public) to min=\(currentMin.value)/\(currentMin.timescale) max=\(currentMax.value)/\(currentMax.timescale); re-applying \(targetDuration.value)/\(targetDuration.timescale)"
                    )
                    Self.applyFrameDurationIfSupported(on: device, range: range)
                }
            }
        } catch {
            Self.logger.error(
                "Failed to lock \(device.localizedName, privacy: .public) after startRunning(): \(error.localizedDescription, privacy: .public)"
            )
        }

        let effectiveFormat = device.activeFormat
        let effectiveDesc = effectiveFormat.formatDescription
        let effectiveDims = CMVideoFormatDescriptionGetDimensions(effectiveDesc)
        let effectiveSub = CMFormatDescriptionGetMediaSubType(effectiveDesc)
        let effectiveMinDur = device.activeVideoMinFrameDuration

        let readbackFPS: Double
        if effectiveMinDur.isValid && effectiveMinDur.isNumeric && CMTimeCompare(effectiveMinDur, .zero) > 0 {
            let seconds = CMTimeGetSeconds(effectiveMinDur)
            readbackFPS = (seconds.isFinite && seconds > 0) ? (1.0 / seconds) : (desiredConfig?.nominalFPS ?? 30.0)
        } else if let maxRangeFPS = effectiveFormat.videoSupportedFrameRateRanges.map(\.maxFrameRate).max(),
                  maxRangeFPS.isFinite && maxRangeFPS > 0 {
            readbackFPS = maxRangeFPS
        } else {
            readbackFPS = desiredConfig?.nominalFPS ?? 30.0
        }

        activeNominalFPS = readbackFPS
        activePixelFormatLabel = Self.pixelFormatLabel(for: effectiveSub)
        activeFormatIsStandardHD = Self.isStandardHDFormatDescription(effectiveDesc)

        Self.logger.info(
            "Capture active on \(device.localizedName, privacy: .public): \(effectiveDims.width)x\(effectiveDims.height) @ \(readbackFPS, format: .fixed(precision: 2))fps (\(self.activePixelFormatLabel, privacy: .public)), minDur=\(effectiveMinDur.value)/\(effectiveMinDur.timescale), standardHD=\(self.activeFormatIsStandardHD)"
        )
    }

    private func installHotPlugObservers(generation: UInt64) {
        guard isActive(generation: generation) else { return }
        let center = NotificationCenter.default
        let disc = center.addObserver(
            forName: .AVCaptureDeviceWasDisconnected,
            object: nil,
            queue: nil
        ) { [weak self] note in
            guard let self,
                  let dev = note.object as? AVCaptureDevice,
                  dev.uniqueID == self.deviceId else { return }
            self.captureQueue.async { [weak self] in
                guard let self, self.isActive(generation: generation) else { return }
                Self.stopSession(self.session)
                self.setSignalState(.deviceDisconnected(deviceName: self.deviceName), expectedGeneration: generation)
            }
        }

        let conn = center.addObserver(
            forName: .AVCaptureDeviceWasConnected,
            object: nil,
            queue: nil
        ) { [weak self] note in
            guard let self,
                  let dev = note.object as? AVCaptureDevice,
                  dev.uniqueID == self.deviceId else { return }
            self.captureQueue.async { [weak self] in
                guard let self, self.isActive(generation: generation) else { return }
                self.configureAndStartCapture(device: dev, generation: generation)
            }
        }

        let previousObservers: [NSObjectProtocol]
        let keepNewObservers: Bool
        stateLock.lock()
        if isRunning && runGeneration == generation {
            previousObservers = observers
            observers = [disc, conn]
            keepNewObservers = true
        } else {
            previousObservers = []
            keepNewObservers = false
        }
        stateLock.unlock()

        for obs in previousObservers {
            center.removeObserver(obs)
        }
        if !keepNewObservers {
            center.removeObserver(disc)
            center.removeObserver(conn)
        }
    }

    private func startWatchdog(generation: UInt64) {
        guard isActive(generation: generation) else { return }
        let timer = DispatchSource.makeTimerSource(queue: captureQueue)
        timer.schedule(deadline: .now() + 1.5, repeating: 1.0)
        timer.setEventHandler { [weak self] in
            guard let self, self.isActive(generation: generation) else { return }
            let now = DispatchTime.now().uptimeNanoseconds
            if self.lastFrameArrivalNs > 0 && now &- self.lastFrameArrivalNs > 2_000_000_000 {
                if case .active = self.currentSignalState {
                    self.setSignalState(.signalLost(reason: "no frames for 2s"), expectedGeneration: generation)
                }
            }
        }

        let oldTimer: DispatchSourceTimer?
        let shouldResume: Bool
        stateLock.lock()
        if isRunning && runGeneration == generation {
            oldTimer = watchdogTimer
            watchdogTimer = timer
            shouldResume = true
        } else {
            oldTimer = nil
            shouldResume = false
        }
        stateLock.unlock()

        oldTimer?.cancel()
        if shouldResume {
            timer.resume()
        } else {
            timer.setEventHandler {}
            timer.cancel()
            timer.resume()
        }
    }
}

extension CaptureVideoSource: AVCaptureVideoDataOutputSampleBufferDelegate {
    public func captureOutput(
        _ output: AVCaptureOutput,
        didOutput sampleBuffer: CMSampleBuffer,
        from connection: AVCaptureConnection
    ) {
        guard isCurrentlyRunning() else { return }
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        Self.normalizeHDColorAttachmentsIfNeeded(
            pixelBuffer,
            hardwareFormatIsStandardHD: activeFormatIsStandardHD
        )
        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        let dims = VideoDimensions(width: width, height: height)
        let actualPixelFormat = CVPixelBufferGetPixelFormatType(pixelBuffer)
        activePixelFormatLabel = Self.pixelFormatLabel(for: actualPixelFormat)
        let nowNs = DispatchTime.now().uptimeNanoseconds

        frameSequence &+= 1
        lastFrameArrivalNs = nowNs

        if fpsWindowStartNs == 0 {
            fpsWindowStartNs = nowNs
        }
        fpsWindowFrames &+= 1
        let elapsedNs = nowNs &- fpsWindowStartNs
        var updatedFPS: Double?
        if elapsedNs >= 1_000_000_000 {
            updatedFPS = Double(fpsWindowFrames) * 1_000_000_000.0 / Double(elapsedNs)
            fpsWindowStartNs = nowNs
            fpsWindowFrames = 0
        }

        let frameCallback: ((VideoFrame) -> Void)?
        stateLock.lock()
        guard isRunning else {
            stateLock.unlock()
            return
        }
        if let updatedFPS {
            _stats.measuredFPS = updatedFPS
        }
        _stats.receivedFrames &+= 1
        _stats.lastDimensions = dims
        frameCallback = _onFrame
        stateLock.unlock()

        let newState = VideoSignalState.active(
            dimensions: dims,
            nominalFPS: activeNominalFPS,
            pixelFormat: activePixelFormatLabel
        )
        setSignalState(newState)

        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let frame = VideoFrame(
            sequence: frameSequence,
            pixelBuffer: pixelBuffer,
            presentationTime: pts,
            captureHostTimeNs: nowNs,
            dimensions: dims
        )
        frameCallback?(frame)
    }

    public func captureOutput(
        _ output: AVCaptureOutput,
        didDrop sampleBuffer: CMSampleBuffer,
        from connection: AVCaptureConnection
    ) {
        stateLock.lock()
        if isRunning {
            _stats.droppedFrames &+= 1
        }
        stateLock.unlock()
    }
}
