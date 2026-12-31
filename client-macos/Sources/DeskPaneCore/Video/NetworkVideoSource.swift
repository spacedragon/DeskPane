import CoreMedia
import CoreVideo
import Foundation
import os
import VideoToolbox

/// Wire codec identifier matching `deskpane-protocol` `VideoCodec::to_wire_byte()`.
public enum NetworkVideoCodec: UInt8, Equatable, Sendable {
    case hevc = 1
    case h264 = 2

    public var displayName: String {
        switch self {
        case .hevc: return "HEVC"
        case .h264: return "H.264"
        }
    }
}

/// Hardware-accelerated Apple `VideoToolbox` (`VTDecompressionSession`) network video source.
///
/// Design invariants:
/// - Implements `VideoSource` so network streams feed the exact same zero-copy `IOSurface`
///   `420f` `CVPixelBuffer` pipeline as USB UVC capture cards.
/// - Parses Annex-B start codes (`00 00 01` / `00 00 00 01`), extracts VPS/SPS/PPS for HEVC
///   and SPS/PPS for H.264, builds `CMVideoFormatDescription`, and converts VCL NALUs into
///   4-byte big-endian HVCC/AVCC length-prefixed `CMSampleBuffer`s with `DisplayImmediately = true`.
/// - Hard-locks destination pixel format to `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (`420f`)
///   + `kCVPixelBufferMetalCompatibilityKey = true` + `kCVPixelBufferIOSurfacePropertiesKey = [:]`
///   for zero-copy Metal rendering in `gpui_kit::surface`.
/// - Rebuilds `VTDecompressionSession` seamlessly on parameter-set / resolution changes and
///   notifies `onNeedKeyFrame` on missing parameter sets or decode errors to trigger `RequestIdr`.
public final class NetworkVideoSource: VideoSource {
    public static let deviceIdPrefix = "network-stream-"

    public static func deviceId(for streamId: UInt16) -> String {
        "\(deviceIdPrefix)\(streamId)"
    }

    public static func descriptor(
        streamId: UInt16 = 0,
        name: String = "Network video"
    ) -> VideoDeviceDescriptor {
        VideoDeviceDescriptor(
            id: deviceId(for: streamId),
            name: name,
            supports4K60NV12: true,
            isTestPattern: false,
            kind: .network
        )
    }

    public let streamId: UInt16
    public private(set) var codec: NetworkVideoCodec
    public let sourceName: String
    private let softwareOnly: Bool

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

    /// Triggered when the decoder needs a fresh IDR frame (e.g. awaiting VPS/SPS/PPS or VT decode error).
    public var onNeedKeyFrame: ((String) -> Void)? {
        get {
            stateLock.lock()
            defer { stateLock.unlock() }
            return _onNeedKeyFrame
        }
        set {
            stateLock.lock()
            _onNeedKeyFrame = newValue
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

    private static let logger = Logger(subsystem: "com.deskpane.client", category: "NetworkVideoSource")

    private let decodeQueue: DispatchQueue
    private let stateLock = NSLock()

    private var _onFrame: ((VideoFrame) -> Void)?
    private var _onSignalStateChange: ((VideoSignalState) -> Void)?
    private var _onNeedKeyFrame: ((String) -> Void)?
    private var _currentSignalState: VideoSignalState = .idle
    private var _stats = VideoStats()
    private var isRunning = false
    private var runGeneration: UInt64 = 0
    private var pending = 0
    private var queueFull: UInt64 = 0
    private var decodePeakUs: UInt64 = 0
    private var queuedEpoch: UInt32?
    private var decoderEpoch: UInt32?
    private var checkSessionForIDR = false
    // Decode queue only. Tests read this after flushAndWait().
    private(set) var sessionCreations: UInt64 = 0
    private static let epochMask: UInt32 = 0xff_ffff
    private var needsIDR = true
    // Private bridge frame tags. Only a successful decode establishes slot 0.
    private var hasLTR = false
    private static let markLTR: UInt64 = 1 << 62
    private static let useLTR: UInt64 = 1 << 61
    private let queueKey = DispatchSpecificKey<Bool>()

    // Control and media race. Both use the same 24-bit serial number, never
    // the IDR/LTR bits in the frame tag. Called under stateLock.
    private func isOlderEpoch(_ epoch: UInt32) -> Bool {
        guard let queuedEpoch, queuedEpoch != 0, epoch != 0 else { return false }
        return ((epoch &- queuedEpoch) & Self.epochMask) >= 0x80_0000
    }

    /// Fence old work immediately, including when the IDR precedes control.
    public func discardNetworkFrames(keeping epoch: UInt32) {
        stateLock.lock()
        defer { stateLock.unlock() }
        let epoch = epoch & Self.epochMask
        guard isRunning, !isOlderEpoch(epoch), queuedEpoch != epoch || epoch == 0 else { return }
        runGeneration &+= 1
        queuedEpoch = epoch == 0 ? nil : epoch
        decodeQueue.async { [weak self] in
            self?.beginEpoch(epoch == 0 ? nil : epoch)
        }
    }

    // The serial decoder submits synchronously. Only a healthy HEVC session
    // can survive until the first AU proves the new picture is independent.
    private func beginEpoch(_ epoch: UInt32?) {
        checkSessionForIDR = codec == .hevc && !needsIDR && decompressionSession != nil
            && (decoderEpoch ?? 0) != 0 && (epoch ?? 0) != 0
        if !checkSessionForIDR { resetDecoderState() }
        decoderEpoch = epoch
        hasLTR = false
        needsIDR = true
    }

    public func takeDecodeMetrics() -> (drops: UInt64, peakUs: UInt64, queueFull: UInt64) {
        stateLock.lock()
        defer { stateLock.unlock() }
        let peak = decodePeakUs
        decodePeakUs = 0
        return (_stats.droppedFrames, peak, queueFull)
    }

    // Decode-queue-only state
    private var vps: Data?
    private var sps: Data?
    private var pps: Data?
    private var formatDescription: CMVideoFormatDescription?
    private var decompressionSession: VTDecompressionSession?
    private var activeDestinationPixelFormat: OSType?
    private var activeDimensions: VideoDimensions?
    private var frameSequence: UInt64 = 0
    private var fpsWindowStartNs: UInt64 = 0
    private var fpsWindowFrames: UInt64 = 0
    private var lastNeedKeyFrameNs: UInt64 = 0
    // Keep failures across decoder rebuilds and IDR epochs, but never across streams.
    private var failed444Keys = 0
    private var signalled444Fallback = false

    public init(
        streamId: UInt16 = 0,
        codec: NetworkVideoCodec = .hevc,
        sourceName: String = "Network video",
        softwareOnly: Bool = false
    ) {
        #if DESKPANE_ISOLATED_TESTS
        precondition(softwareOnly, "hardware decoding requested in an isolated test")
        #endif
        self.softwareOnly = softwareOnly
        self.streamId = streamId
        self.codec = codec
        self.sourceName = sourceName
        self.decodeQueue = DispatchQueue(
            label: "com.deskpane.network.video.s\(streamId)",
            qos: .userInteractive,
            autoreleaseFrequency: .workItem
        )
        decodeQueue.setSpecific(key: queueKey, value: true)
    }

    deinit {
        teardown(notifySignalState: false)
    }

    public func start() {
        let generation: UInt64
        stateLock.lock()
        isRunning = true
        runGeneration &+= 1
        generation = runGeneration
        _stats = VideoStats()
        queueFull = 0
        stateLock.unlock()

        setSignalState(.searching(deviceName: "\(sourceName) (\(codec.displayName))"), expectedGeneration: generation)
    }

    public func stop() {
        teardown(notifySignalState: true)
    }

    /// Switches expected codec (e.g., if host negotiates H.264 fallback instead of HEVC) and resets decoder state.
    public func updateCodec(_ newCodec: NetworkVideoCodec) {
        decodeQueue.async { [weak self] in
            guard let self else { return }
            guard self.codec != newCodec else { return }
            self.codec = newCodec
            self.resetDecoderState()
        }
    }

    /// Feeds one complete Annex-B Access Unit (e.g. IDR with VPS/SPS/PPS or P-frame) into VideoToolbox.
    @discardableResult
    public func pushAccessUnit(
        _ annexB: Data,
        codec overrideCodec: NetworkVideoCodec? = nil,
        ptsUs: UInt64,
        isIdr: Bool,
        frameTag: UInt64? = nil
    ) -> Bool {
        guard !annexB.isEmpty else { return false }
        let queuedNs = DispatchTime.now().uptimeNanoseconds
        stateLock.lock()
        let epoch = frameTag.map { UInt32(truncatingIfNeeded: $0 >> 16) & Self.epochMask }
        guard isRunning, !isOlderEpoch(epoch ?? 0) else {
            stateLock.unlock()
            return false
        }
        guard pending < 6 else {
            queueFull &+= 1
            _stats.droppedFrames &+= 1
            stateLock.unlock()
            return false
        }
        if epoch != queuedEpoch {
            if queuedEpoch != nil { runGeneration &+= 1 }
            queuedEpoch = epoch
        }
        pending += 1
        let generation = runGeneration
        stateLock.unlock()
        decodeQueue.async { [weak self] in
            guard let self else { return }
            defer {
                self.stateLock.lock()
                self.pending -= 1
                self.stateLock.unlock()
            }
            guard self.isActive(generation: generation) else { return }
            if let overrideCodec, overrideCodec != self.codec {
                self.codec = overrideCodec
                self.resetDecoderState()
            }
            if epoch != self.decoderEpoch { self.beginEpoch(epoch) }
            if self.checkSessionForIDR && (!isIdr || (frameTag ?? 0) & (Self.markLTR | Self.useLTR) != 0) {
                self.resetDecoderState()
            }
            if isIdr { self.hasLTR = false }
            if (frameTag ?? 0) & Self.useLTR != 0 && !self.hasLTR {
                self.recordDroppedFrame()
                return
            }
            guard !self.needsIDR || isIdr else {
                self.recordDroppedFrame()
                self.notifyNeedKeyFrame("waiting_idr")
                return
            }
            let nalus = Self.splitAnnexBNALUs(annexB)
            let reusing = self.checkSessionForIDR && self.matchesIndependentIDR(nalus)
            if self.checkSessionForIDR && !reusing { self.resetDecoderState() }
            self.checkSessionForIDR = false
            self.decodeAccessUnitOnQueue(nalus: nalus, ptsUs: ptsUs, isIdr: isIdr,
                generation: generation, frameTag: frameTag, queuedNs: queuedNs)
            if reusing && self.needsIDR { self.resetDecoderState() }
        }
        return true
    }

    /// Waits for all queued decode work and asynchronous VideoToolbox frames to complete (useful in tests).
    public func flushAndWait() {
        decodeQueue.sync {
            if let session = self.decompressionSession {
                VTDecompressionSessionWaitForAsynchronousFrames(session)
            }
        }
    }

    // MARK: - Lifecycle Helpers

    private func isActive(generation: UInt64) -> Bool {
        stateLock.lock()
        defer { stateLock.unlock() }
        return isRunning && runGeneration == generation
    }

    private func teardown(notifySignalState: Bool) {
        let callback: ((VideoSignalState) -> Void)?
        stateLock.lock()
        isRunning = false
        queuedEpoch = nil
        runGeneration &+= 1
        if notifySignalState && _currentSignalState != .idle {
            _currentSignalState = .idle
            callback = _onSignalStateChange
        } else {
            callback = nil
        }
        stateLock.unlock()

        // Release resources synchronously so deinit leaves no live VT session.
        let invalidateBlock = {
            self.resetDecoderState()
            self.decoderEpoch = nil
            self.failed444Keys = 0
            self.signalled444Fallback = false
        }
        if DispatchQueue.getSpecific(key: queueKey) == true {
            invalidateBlock()
        } else {
            decodeQueue.sync(execute: invalidateBlock)
        }
        callback?(.idle)
    }

    private func resetDecoderState() {
        checkSessionForIDR = false
        needsIDR = true
        hasLTR = false
        if let session = decompressionSession {
            VTDecompressionSessionWaitForAsynchronousFrames(session)
            VTDecompressionSessionInvalidate(session)
            decompressionSession = nil
        }
        formatDescription = nil
        activeDestinationPixelFormat = nil
        vps = nil
        sps = nil
        pps = nil
        activeDimensions = nil
    }

    private func setSignalState(_ newState: VideoSignalState, expectedGeneration: UInt64) {
        let callback: ((VideoSignalState) -> Void)?
        stateLock.lock()
        guard isRunning && runGeneration == expectedGeneration else {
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

    // A format change must reach the controller even just after an ordinary IDR request.
    private func request420Fallback() {
        guard !signalled444Fallback else { return }
        stateLock.lock()
        let callback = _onNeedKeyFrame
        stateLock.unlock()
        guard let callback else { return }
        signalled444Fallback = true
        callback("vt_444_unsupported")
    }

    private func notifyNeedKeyFrame(_ reason: String) {
        let now = DispatchTime.now().uptimeNanoseconds
        // Rate-limit keyframe requests to at most once every 250ms.
        if now >= lastNeedKeyFrameNs && (now - lastNeedKeyFrameNs) < 250_000_000 {
            return
        }
        lastNeedKeyFrameNs = now
        stateLock.lock()
        let cb = _onNeedKeyFrame
        stateLock.unlock()
        cb?(reason)
    }

    // MARK: - Annex-B Parsing & VideoToolbox Decode

    /// Splits an Annex-B byte buffer into raw NALU slices (without start codes).
    public static func splitAnnexBNALUs(_ data: Data) -> [Data] {
        var nalus: [Data] = []
        data.withUnsafeBytes { rawBuf in
            guard let ptr = rawBuf.bindMemory(to: UInt8.self).baseAddress else { return }
            let count = rawBuf.count
            var i = 0
            var currentStart: Int? = nil

            while i < count {
                var startCodeLen = 0
                if i + 3 < count && ptr[i] == 0 && ptr[i + 1] == 0 && ptr[i + 2] == 0 && ptr[i + 3] == 1 {
                    startCodeLen = 4
                } else if i + 2 < count && ptr[i] == 0 && ptr[i + 1] == 0 && ptr[i + 2] == 1 {
                    startCodeLen = 3
                }

                if startCodeLen > 0 {
                    if let start = currentStart, start < i {
                        nalus.append(Data(bytes: ptr.advanced(by: start), count: i - start))
                    }
                    i += startCodeLen
                    currentStart = i
                } else {
                    i += 1
                }
            }

            if let start = currentStart, start < count {
                nalus.append(Data(bytes: ptr.advanced(by: start), count: count - start))
            }
        }
        return nalus
    }

    // Require all three matching in-band parameter sets and only IDR slices.
    // CRA pictures and partial configurations keep the cold path.
    private func matchesIndependentIDR(_ nalus: [Data]) -> Bool {
        guard let vps, let sps, let pps else { return false }
        let expected = [vps, sps, pps]
        var sets = 0
        var idr: UInt8?
        for nalu in nalus {
            guard nalu.count >= 3, nalu[0] & 0x81 == 0, nalu[1] == 1 else { return false }
            let type = (nalu[0] >> 1) & 63
            switch type {
            case 32...34:
                guard idr == nil, sets < expected.count,
                      Int(type) == 32 + sets, nalu == expected[sets] else { return false }
                sets += 1
            case 19, 20:
                let firstSlice = nalu[2] & 0x80 != 0
                guard sets == 3, firstSlice == (idr == nil), idr == nil || idr == type else { return false }
                idr = type
            case 35, 39, 40: continue
            default: return false
            }
        }
        return idr != nil
    }

    private func decodeAccessUnitOnQueue(
        nalus: [Data],
        ptsUs: UInt64,
        isIdr: Bool,
        generation: UInt64, frameTag: UInt64?, queuedNs: UInt64
    ) {
        guard !nalus.isEmpty else { recordDroppedFrame(); return }
        if needsIDR {
            let randomAccess = nalus.contains { nalu in
                guard let byte = nalu.first else { return false }
                return codec == .hevc ? (19...21).contains((byte >> 1) & 63) : byte & 31 == 5
            }
            guard randomAccess else { recordDroppedFrame(); return }
        }

        var paramSetsChanged = false
        var vclNalus: [Data] = []
        vclNalus.reserveCapacity(nalus.count)

        switch codec {
        case .hevc:
            for nalu in nalus {
                guard let first = nalu.first else { continue }
                let nalType = (first >> 1) & 0x3F
                switch nalType {
                case 32: // VPS
                    if vps != nalu {
                        vps = nalu
                        paramSetsChanged = true
                    }
                case 33: // SPS
                    if sps != nalu {
                        sps = nalu
                        paramSetsChanged = true
                    }
                case 34: // PPS
                    if pps != nalu {
                        pps = nalu
                        paramSetsChanged = true
                    }
                case 35, 39, 40: // AUD / SEI
                    continue
                default:
                    if nalType <= 31 {
                        vclNalus.append(nalu)
                    }
                }
            }
        case .h264:
            for nalu in nalus {
                guard let first = nalu.first else { continue }
                let nalType = first & 0x1F
                switch nalType {
                case 7: // SPS
                    if sps != nalu {
                        sps = nalu
                        paramSetsChanged = true
                    }
                case 8: // PPS
                    if pps != nalu {
                        pps = nalu
                        paramSetsChanged = true
                    }
                case 6, 9: // SEI / AUD
                    continue
                default:
                    if nalType >= 1 && nalType <= 5 {
                        vclNalus.append(nalu)
                    }
                }
            }
        }

        if paramSetsChanged || formatDescription == nil || decompressionSession == nil {
            if !rebuildFormatAndSessionIfReady() {
                if !vclNalus.isEmpty {
                    recordDroppedFrame()
                    notifyNeedKeyFrame("awaiting_parameter_sets")
                }
                return
            }
        }

        guard !vclNalus.isEmpty,
              let formatDesc = formatDescription,
              let session = decompressionSession else {
            return
        }

        // Convert VCL NALUs to 4-byte big-endian length-prefixed (HVCC / AVCC) buffer.
        var totalLen = 0
        for nalu in vclNalus {
            totalLen += 4 + nalu.count
        }
        guard totalLen > 0 else { return }

        var blockBuffer: CMBlockBuffer?
        let allocStatus = CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault,
            memoryBlock: nil,
            blockLength: totalLen,
            blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: totalLen,
            flags: 0,
            blockBufferOut: &blockBuffer
        )
        guard allocStatus == kCMBlockBufferNoErr, let blockBuffer else {
            recordDroppedFrame()
            return
        }

        var offset = 0
        for nalu in vclNalus {
            var beLen = UInt32(nalu.count).bigEndian
            let lenStatus = withUnsafeBytes(of: &beLen) { lenBytes in
                CMBlockBufferReplaceDataBytes(
                    with: lenBytes.baseAddress!,
                    blockBuffer: blockBuffer,
                    offsetIntoDestination: offset,
                    dataLength: 4
                )
            }
            guard lenStatus == kCMBlockBufferNoErr else {
                recordDroppedFrame()
                return
            }
            offset += 4

            let dataStatus = nalu.withUnsafeBytes { naluBytes in
                CMBlockBufferReplaceDataBytes(
                    with: naluBytes.baseAddress!,
                    blockBuffer: blockBuffer,
                    offsetIntoDestination: offset,
                    dataLength: nalu.count
                )
            }
            guard dataStatus == kCMBlockBufferNoErr else {
                recordDroppedFrame()
                return
            }
            offset += nalu.count
        }

        var sampleBuffer: CMSampleBuffer?
        var timing = CMSampleTimingInfo(
            duration: .invalid,
            presentationTimeStamp: CMTime(value: Int64(ptsUs), timescale: 1_000_000),
            decodeTimeStamp: .invalid
        )
        var sampleSize = totalLen
        let sbStatus = CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault,
            dataBuffer: blockBuffer,
            formatDescription: formatDesc,
            sampleCount: 1,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &sampleSize,
            sampleBufferOut: &sampleBuffer
        )
        guard sbStatus == noErr, let sampleBuffer else {
            recordDroppedFrame()
            return
        }

        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: true),
           CFArrayGetCount(attachments) > 0 {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
            if !isIdr {
                CFDictionarySetValue(
                    dict,
                    Unmanaged.passUnretained(kCMSampleAttachmentKey_NotSync).toOpaque(),
                    Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
                )
            }
        }

        var flagsOut = VTDecodeInfoFlags()
        // Decode on the dedicated bounded serial queue. Without asynchronous
        // or temporal processing, the callback completes before submit returns.
        let decodeFlags: VTDecodeFrameFlags = []
        let previous = frameSequence
        let status = VTDecompressionSessionDecodeFrame(
            session,
            sampleBuffer: sampleBuffer,
            flags: decodeFlags,
            infoFlagsOut: &flagsOut
        ) { [weak self] decodeStatus, flags, imageBuffer, presentationTime, _ in
            guard let self else { return }
            self.handleDecodedFrame(
                status: decodeStatus,
                imageBuffer: flags.contains(.frameDropped) ? nil : imageBuffer,
                presentationTime: presentationTime,
                generation: generation, frameTag: frameTag, queuedNs: queuedNs
            )
        }

        guard isActive(generation: generation) else { return }
        // Synchronous VT can report a failed submission, a dropped callback, or both.
        // Count the access unit once, including a missing first IDR callback.
        if previous == frameSequence {
            if activeDestinationPixelFormat == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange && isIdr {
                failed444Keys += 1
                if failed444Keys >= 2 { request420Fallback() }
            }
            recordDroppedFrame()
        }
        if status != noErr {
            Self.logger.error("VTDecompressionSessionDecodeFrame failed: \(status)")
            if status == kVTInvalidSessionErr {
                resetDecoderState()
            }
        }
    }

    private func rebuildFormatAndSessionIfReady() -> Bool {
        var newDesc: CMVideoFormatDescription?
        let status: OSStatus

        switch codec {
        case .hevc:
            guard let vps, let sps, let pps else { return false }
            status = vps.withUnsafeBytes { vpsRaw in
                sps.withUnsafeBytes { spsRaw in
                    pps.withUnsafeBytes { ppsRaw in
                        let pointers: [UnsafePointer<UInt8>] = [
                            vpsRaw.bindMemory(to: UInt8.self).baseAddress!,
                            spsRaw.bindMemory(to: UInt8.self).baseAddress!,
                            ppsRaw.bindMemory(to: UInt8.self).baseAddress!
                        ]
                        let sizes: [Int] = [vps.count, sps.count, pps.count]
                        return CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                            allocator: kCFAllocatorDefault,
                            parameterSetCount: 3,
                            parameterSetPointers: pointers,
                            parameterSetSizes: sizes,
                            nalUnitHeaderLength: 4,
                            extensions: nil,
                            formatDescriptionOut: &newDesc
                        )
                    }
                }
            }
        case .h264:
            guard let sps, let pps else { return false }
            status = sps.withUnsafeBytes { spsRaw in
                pps.withUnsafeBytes { ppsRaw in
                    let pointers: [UnsafePointer<UInt8>] = [
                        spsRaw.bindMemory(to: UInt8.self).baseAddress!,
                        ppsRaw.bindMemory(to: UInt8.self).baseAddress!
                    ]
                    let sizes: [Int] = [sps.count, pps.count]
                    return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                        allocator: kCFAllocatorDefault,
                        parameterSetCount: 2,
                        parameterSetPointers: pointers,
                        parameterSetSizes: sizes,
                        nalUnitHeaderLength: 4,
                        formatDescriptionOut: &newDesc
                    )
                }
            }
        }

        guard status == noErr, let validDesc = newDesc else {
            Self.logger.error("Failed to create CMVideoFormatDescription for \(self.codec.displayName): \(status)")
            return false
        }

        let isHevc444 = codec == .hevc && sps.flatMap(Self.hevcSpsChromaFormatIDC) == 3
        let targetPixelFormat: OSType = isHevc444
            ? kCVPixelFormatType_444YpCbCr8BiPlanarFullRange
            : kCVPixelFormatType_420YpCbCr8BiPlanarFullRange

        // Reuse existing VTDecompressionSession if format description and chroma output still match!
        if let existingSession = decompressionSession,
           activeDestinationPixelFormat == targetPixelFormat,
           VTDecompressionSessionCanAcceptFormatDescription(existingSession, formatDescription: validDesc) {
            formatDescription = validDesc
            return true
        }

        if let oldSession = decompressionSession {
            VTDecompressionSessionWaitForAsynchronousFrames(oldSession)
            VTDecompressionSessionInvalidate(oldSession)
            decompressionSession = nil
        }
        activeDestinationPixelFormat = nil

        var decoderSpec: [CFString: Any] = [
            kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder:
                (softwareOnly ? kCFBooleanFalse : kCFBooleanTrue) as Any
        ]
        if isHevc444 {
            guard !softwareOnly else { return false }
            // Require hardware acceleration for HEVC 4:4:4 so unsupported Macs fall back
            // to 4:2:0 immediately instead of burning CPU in software decode.
            decoderSpec[kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder] =
                kCFBooleanTrue as Any
        }
        // Strictly lock output format to 444f or 420f Full-Range + IOSurface + Metal compatibility
        // for zero-copy `gpui_kit::surface` rendering.
        let destAttrs: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: NSNumber(value: targetPixelFormat),
            kCVPixelBufferMetalCompatibilityKey: kCFBooleanTrue as Any,
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary
        ]

        #if DESKPANE_ISOLATED_TESTS
        precondition(decoderSpec[kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder] as? Bool == false)
        precondition(decoderSpec[kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder] == nil)
        #endif
        var newSession: VTDecompressionSession?
        let createStatus = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            formatDescription: validDesc,
            decoderSpecification: decoderSpec as CFDictionary,
            imageBufferAttributes: destAttrs as CFDictionary,
            outputCallback: nil,
            decompressionSessionOut: &newSession
        )
        guard createStatus == noErr, let validSession = newSession else {
            Self.logger.error("VTDecompressionSessionCreate failed (444=\(isHevc444)): \(createStatus)")
            if isHevc444 {
                request420Fallback()
            } else {
                notifyNeedKeyFrame("vt_session_create_error_\(createStatus)")
            }
            return false
        }

        if softwareOnly {
            var hardware: CFTypeRef?
            // The SDK defines this optional property as false when unsupported.
            let status = VTSessionCopyProperty(
                validSession, key: kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                allocator: kCFAllocatorDefault, valueOut: &hardware
            )
            guard status == kVTPropertyNotSupportedErr || (status == noErr && hardware as? Bool == false) else {
                VTDecompressionSessionInvalidate(validSession)
                return false
            }
        }
        VTSessionSetProperty(
            validSession,
            key: kVTDecompressionPropertyKey_RealTime,
            value: kCFBooleanTrue
        )

        formatDescription = validDesc
        decompressionSession = validSession
        activeDestinationPixelFormat = targetPixelFormat
        sessionCreations &+= 1
        let dims = CMVideoFormatDescriptionGetDimensions(validDesc)
        activeDimensions = VideoDimensions(width: Int(dims.width), height: Int(dims.height))
        let fmtTag = Self.pixelFormatLabel(targetPixelFormat)
        Self.logger.info(
            "VTDecompressionSession ready (stream=\(self.streamId), codec=\(self.codec.displayName), \(dims.width)x\(dims.height), \(fmtTag) IOSurface)"
        )
        return true
    }

    private func handleDecodedFrame(
        status: OSStatus,
        imageBuffer: CVImageBuffer?,
        presentationTime: CMTime,
        generation: UInt64, frameTag: UInt64?, queuedNs: UInt64
    ) {
        guard isActive(generation: generation) else { return }
        guard status == noErr, let pixelBuffer = imageBuffer else { return }
        if activeDestinationPixelFormat == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
           CVPixelBufferGetPixelFormatType(pixelBuffer) != kCVPixelFormatType_444YpCbCr8BiPlanarFullRange {
            request420Fallback()
            return
        }
        failed444Keys = 0
        signalled444Fallback = false

        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        let dims = VideoDimensions(width: width, height: height)
        let nowNs = DispatchTime.now().uptimeNanoseconds

        let seq: UInt64
        let frameCallback: ((VideoFrame) -> Void)?
        var nextSignalState: VideoSignalState? = nil

        stateLock.lock()
        guard isRunning && runGeneration == generation else {
            stateLock.unlock()
            return
        }
        frameSequence &+= 1
        seq = frameTag ?? frameSequence
        if seq & Self.markLTR != 0 { hasLTR = true }
        needsIDR = false
        decodePeakUs = max(decodePeakUs, (nowNs &- queuedNs) / 1000)
        _stats.receivedFrames &+= 1
        _stats.lastDimensions = dims

        if fpsWindowStartNs == 0 {
            fpsWindowStartNs = nowNs
            fpsWindowFrames = 1
        } else {
            fpsWindowFrames &+= 1
            let elapsedNs = nowNs &- fpsWindowStartNs
            if elapsedNs >= 500_000_000 {
                let measured = Double(fpsWindowFrames) / (Double(elapsedNs) / 1_000_000_000.0)
                _stats.measuredFPS = measured
                fpsWindowStartNs = nowNs
                fpsWindowFrames = 0
            }
        }

        let actualFmt = CVPixelBufferGetPixelFormatType(pixelBuffer)
        let fmtLabel = "\(codec.displayName) · \(Self.pixelFormatLabel(actualFmt))"
        let fps = _stats.measuredFPS > 1.0 ? _stats.measuredFPS : 60.0
        let candidateState = VideoSignalState.active(
            dimensions: dims,
            nominalFPS: fps,
            pixelFormat: fmtLabel
        )
        if case let .active(prevDims, _, prevFmt) = _currentSignalState {
            if prevDims != dims || prevFmt != fmtLabel {
                nextSignalState = candidateState
            }
        } else {
            nextSignalState = candidateState
        }
        frameCallback = _onFrame
        stateLock.unlock()

        if let nextSignalState {
            setSignalState(nextSignalState, expectedGeneration: generation)
        }

        let frame = VideoFrame(
            sequence: seq,
            pixelBuffer: pixelBuffer,
            presentationTime: presentationTime,
            captureHostTimeNs: nowNs,
            dimensions: dims
        )
        if isActive(generation: generation) { frameCallback?(frame) }
    }

    private func recordDroppedFrame() {
        hasLTR = false
        needsIDR = true
        notifyNeedKeyFrame("decode_drop")
        stateLock.lock()
        _stats.droppedFrames &+= 1
        stateLock.unlock()
    }

    // MARK: - HEVC 4:4:4 Bitstream Parsing & Real Hardware Capability Probing

    public static func pixelFormatLabel(_ format: OSType) -> String {
        switch format {
        case kCVPixelFormatType_444YpCbCr8BiPlanarFullRange: return "444f"
        case kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange: return "444v"
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange: return "420f"
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: return "420v"
        default:
            let bytes: [UInt8] = [
                UInt8((format >> 24) & 0xFF),
                UInt8((format >> 16) & 0xFF),
                UInt8((format >> 8) & 0xFF),
                UInt8(format & 0xFF)
            ]
            return String(bytes: bytes, encoding: .ascii) ?? String(format: "0x%08x", format)
        }
    }

    /// Parses `chroma_format_idc` (`0..=3`) from a raw HEVC SPS NALU (ISO/IEC 23008-2 §7.3.2.2.1).
    /// Returns `3` for 4:4:4, `1` for 4:2:0, or `nil` if malformed/truncated.
    public static func hevcSpsChromaFormatIDC(_ spsNalu: Data) -> UInt8? {
        guard spsNalu.count >= 4 else { return nil }
        let nalType = (spsNalu[0] >> 1) & 0x3F
        guard nalType == 33 else { return nil }
        let rbsp = removeEmulationPreventionBytes(spsNalu.dropFirst(2))
        var reader = BitReader(rbsp)
        guard reader.skip(4), // sps_video_parameter_set_id
              let maxSubLayersMinus1 = reader.readBits(3),
              reader.skip(1) // sps_temporal_id_nesting_flag
        else { return nil }

        // profile_tier_level(1, maxSubLayersMinus1):
        // general_profile_space(2) + tier(1) + profile_idc(5) + compat(32) + constraint(48) + level_idc(8) = 96 bits
        guard reader.skip(96) else { return nil }
        let subCount = Int(maxSubLayersMinus1)
        var subProfilePresent: [Bool] = []
        var subLevelPresent: [Bool] = []
        subProfilePresent.reserveCapacity(subCount)
        subLevelPresent.reserveCapacity(subCount)
        for _ in 0..<subCount {
            guard let p = reader.readBit(), let l = reader.readBit() else { return nil }
            subProfilePresent.append(p)
            subLevelPresent.append(l)
        }
        if subCount > 0 {
            for _ in subCount..<8 {
                guard reader.skip(2) else { return nil }
            }
        }
        for i in 0..<subCount {
            if subProfilePresent[i], !reader.skip(88) { return nil }
            if subLevelPresent[i], !reader.skip(8) { return nil }
        }

        guard reader.readUE() != nil, // sps_seq_parameter_set_id
              let chromaFormatIDC = reader.readUE(),
              chromaFormatIDC <= 3
        else { return nil }
        return UInt8(chromaFormatIDC)
    }

    /// Probes actual VideoToolbox hardware HEVC Main 4:4:4 (8-bit) decode into zero-copy
    /// `444f` IOSurface Metal buffers on this Mac.
    public static func probeHevc444HardwareDecodeSupport() -> Bool {
        #if DESKPANE_ISOLATED_TESTS
        fatalError("unexpected hardware decoder probe")
        #endif
        guard VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) else {
            return false
        }
        let (vps, sps, pps) = syntheticHevc444ParameterSets()
        guard hevcSpsChromaFormatIDC(sps) == 3 else { return false }

        var desc: CMVideoFormatDescription?
        let descStatus = vps.withUnsafeBytes { vpsRaw in
            sps.withUnsafeBytes { spsRaw in
                pps.withUnsafeBytes { ppsRaw in
                    let pointers: [UnsafePointer<UInt8>] = [
                        vpsRaw.bindMemory(to: UInt8.self).baseAddress!,
                        spsRaw.bindMemory(to: UInt8.self).baseAddress!,
                        ppsRaw.bindMemory(to: UInt8.self).baseAddress!
                    ]
                    let sizes: [Int] = [vps.count, sps.count, pps.count]
                    return CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                        allocator: kCFAllocatorDefault,
                        parameterSetCount: 3,
                        parameterSetPointers: pointers,
                        parameterSetSizes: sizes,
                        nalUnitHeaderLength: 4,
                        extensions: nil,
                        formatDescriptionOut: &desc
                    )
                }
            }
        }
        guard descStatus == noErr, let validDesc = desc else {
            return false
        }

        let decoderSpec: [CFString: Any] = [
            kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: kCFBooleanTrue as Any,
            kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: kCFBooleanTrue as Any
        ]
        let destAttrs: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: NSNumber(value: kCVPixelFormatType_444YpCbCr8BiPlanarFullRange),
            kCVPixelBufferMetalCompatibilityKey: kCFBooleanTrue as Any,
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary
        ]

        var session: VTDecompressionSession?
        let createStatus = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            formatDescription: validDesc,
            decoderSpecification: decoderSpec as CFDictionary,
            imageBufferAttributes: destAttrs as CFDictionary,
            outputCallback: nil,
            decompressionSessionOut: &session
        )
        guard createStatus == noErr, let validSession = session else {
            Self.logger.info("HEVC 4:4:4 hardware decode probe unsupported (status=\(createStatus))")
            return false
        }
        defer { VTDecompressionSessionInvalidate(validSession) }

        var rawHwFlag: CFTypeRef?
        let propStatus = withUnsafeMutablePointer(to: &rawHwFlag) { ptr in
            VTSessionCopyProperty(
                validSession,
                key: kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                allocator: kCFAllocatorDefault,
                valueOut: ptr
            )
        }
        let usingHardware = propStatus == noErr && (rawHwFlag as? Bool == true)
        Self.logger.info("HEVC 4:4:4 hardware decode probe: usingHardware=\(usingHardware)")
        return usingHardware
    }

    /// Minimal spec-compliant ISO/IEC 23008-2 HEVC Main 4:4:4 (8-bit, 64x64, Full-Range BT.601)
    /// VPS/SPS/PPS used only for local VideoToolbox capability probing and unit tests.
    internal static func syntheticHevc444ParameterSets() -> (vps: Data, sps: Data, pps: Data) {
        func writeProfileTierLevel(_ w: inout BitWriter) {
            w.bits(0, count: 2)   // general_profile_space
            w.bit(false)          // general_tier_flag
            w.bits(4, count: 5)   // general_profile_idc = 4 (RExt)
            w.bits(1 << (31 - 4), count: 32) // general_profile_compatibility_flag[4]
            w.bit(true)           // general_progressive_source_flag
            w.bit(false)          // general_interlaced_source_flag
            w.bit(true)           // general_non_packed_constraint_flag
            w.bit(true)           // general_frame_only_constraint_flag
            // Main 4:4:4 8-bit RExt constraints (ISO/IEC 23008-2 Table A.2)
            w.bit(true)           // general_max_12bit_constraint_flag
            w.bit(true)           // general_max_10bit_constraint_flag
            w.bit(true)           // general_max_8bit_constraint_flag
            w.bit(false)          // general_max_422chroma_constraint_flag
            w.bit(false)          // general_max_420chroma_constraint_flag
            w.bit(false)          // general_max_monochrome_constraint_flag
            w.bit(false)          // general_intra_constraint_flag
            w.bit(false)          // general_one_picture_only_constraint_flag
            w.bit(true)           // general_lower_bit_rate_constraint_flag
            w.bits(0, count: 35)  // reserved_zero_34bits + general_inbld_flag
            w.bits(120, count: 8) // general_level_idc = 120 (Level 4.0)
        }

        var vps = BitWriter()
        vps.bits(0, count: 4)
        vps.bits(3, count: 2)
        vps.bits(0, count: 6)
        vps.bits(0, count: 3)
        vps.bit(true)
        vps.bits(0xFFFF, count: 16)
        writeProfileTierLevel(&vps)
        vps.bit(false)
        vps.ue(1)
        vps.ue(0)
        vps.ue(0)
        vps.bits(0, count: 6)
        vps.ue(0)
        vps.bit(false)
        vps.bit(false)
        vps.rbspTrailingBits()

        var sps = BitWriter()
        sps.bits(0, count: 4)
        sps.bits(0, count: 3)
        sps.bit(true)
        writeProfileTierLevel(&sps)
        sps.ue(0)
        sps.ue(3)       // chroma_format_idc = 3 (4:4:4)
        sps.bit(false)  // separate_colour_plane_flag = 0
        sps.ue(64)      // pic_width_in_luma_samples
        sps.ue(64)      // pic_height_in_luma_samples
        sps.bit(false)  // conformance_window_flag
        sps.ue(0)       // bit_depth_luma_minus8
        sps.ue(0)       // bit_depth_chroma_minus8
        sps.ue(4)       // log2_max_pic_order_cnt_lsb_minus4
        sps.bit(false)
        sps.ue(1)
        sps.ue(0)
        sps.ue(0)
        sps.ue(0)       // log2_min_luma_coding_block_size_minus3
        sps.ue(3)       // log2_diff_max_min_luma_coding_block_size
        sps.ue(0)       // log2_min_luma_transform_block_size_minus2
        sps.ue(3)       // log2_diff_max_min_luma_transform_block_size
        sps.ue(0)
        sps.ue(0)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.ue(0)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.bit(true)   // vui_parameters_present_flag
        sps.bit(false)
        sps.bit(false)
        sps.bit(true)   // video_signal_type_present_flag
        sps.bits(5, count: 3)
        sps.bit(true)   // video_full_range_flag = 1
        sps.bit(true)   // colour_description_present_flag = 1
        sps.bits(6, count: 8)
        sps.bits(6, count: 8)
        sps.bits(5, count: 8)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.bit(false)
        sps.rbspTrailingBits()

        var pps = BitWriter()
        pps.ue(0)
        pps.ue(0)
        pps.bit(false)
        pps.bit(false)
        pps.bits(0, count: 3)
        pps.bit(false)
        pps.bit(false)
        pps.ue(0)
        pps.ue(0)
        pps.se(0)
        pps.bit(false)
        pps.bit(false)
        pps.bit(false)
        pps.se(0)
        pps.se(0)
        pps.bit(false)
        pps.bit(false)
        pps.bit(false)
        pps.bit(false)
        pps.bit(false)
        pps.bit(false)
        pps.bit(true)
        pps.bit(false)
        pps.bit(false)
        pps.bit(false)
        pps.ue(0)
        pps.bit(false)
        pps.bit(false)
        pps.rbspTrailingBits()

        return (vps.nalu(type: 32), sps.nalu(type: 33), pps.nalu(type: 34))
    }

    private static func removeEmulationPreventionBytes<S: Sequence>(_ bytes: S) -> [UInt8]
    where S.Element == UInt8 {
        var out: [UInt8] = []
        var zeros = 0
        for b in bytes {
            if zeros >= 2 && b == 3 {
                zeros = 0
                continue
            }
            out.append(b)
            zeros = (b == 0) ? (zeros + 1) : 0
        }
        return out
    }

    private struct BitReader {
        let bytes: [UInt8]
        var bitOffset = 0

        init(_ bytes: [UInt8]) { self.bytes = bytes }

        mutating func readBit() -> Bool? {
            let byteIndex = bitOffset >> 3
            guard byteIndex < bytes.count else { return nil }
            let shift = 7 - (bitOffset & 7)
            bitOffset += 1
            return ((bytes[byteIndex] >> shift) & 1) != 0
        }

        mutating func readBits(_ count: Int) -> UInt32? {
            var val: UInt32 = 0
            for _ in 0..<count {
                guard let b = readBit() else { return nil }
                val = (val << 1) | (b ? 1 : 0)
            }
            return val
        }

        mutating func skip(_ count: Int) -> Bool {
            guard bitOffset + count <= bytes.count * 8 else { return false }
            bitOffset += count
            return true
        }

        mutating func readUE() -> UInt32? {
            var zeros = 0
            while true {
                guard let b = readBit() else { return nil }
                if b { break }
                zeros += 1
                if zeros > 31 { return nil }
            }
            if zeros == 0 { return 0 }
            guard let suffix = readBits(zeros) else { return nil }
            return ((1 << zeros) - 1) + suffix
        }
    }

    private struct BitWriter {
        var bytes: [UInt8] = []
        var current: UInt8 = 0
        var bitsInCurrent = 0

        mutating func bit(_ b: Bool) {
            current = (current << 1) | (b ? 1 : 0)
            bitsInCurrent += 1
            if bitsInCurrent == 8 {
                bytes.append(current)
                current = 0
                bitsInCurrent = 0
            }
        }

        mutating func bits(_ value: UInt64, count: Int) {
            for i in stride(from: count - 1, through: 0, by: -1) {
                bit(((value >> i) & 1) != 0)
            }
        }

        mutating func ue(_ value: UInt32) {
            let code = UInt64(value) + 1
            let leadingZeros = 63 - code.leadingZeroBitCount
            for _ in 0..<leadingZeros { bit(false) }
            bits(code, count: leadingZeros + 1)
        }

        mutating func se(_ value: Int32) {
            let mapped: UInt32 = value <= 0 ? UInt32(-2 * Int64(value)) : UInt32(2 * Int64(value) - 1)
            ue(mapped)
        }

        mutating func rbspTrailingBits() {
            bit(true)
            while bitsInCurrent != 0 { bit(false) }
        }

        func nalu(type: UInt8) -> Data {
            var out = Data([type << 1, 1])
            var zeros = 0
            for b in bytes {
                if zeros >= 2 && b <= 3 {
                    out.append(3)
                    zeros = 0
                }
                out.append(b)
                zeros = (b == 0) ? (zeros + 1) : 0
            }
            return out
        }
    }
}
