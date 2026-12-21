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

    public func takeDecodeMetrics() -> (UInt64, UInt64) {
        stateLock.lock()
        defer { stateLock.unlock() }
        let peak = decodePeakUs
        decodePeakUs = 0
        return (_stats.droppedFrames, peak)
    }

    // Decode-queue-only state
    private var vps: Data?
    private var sps: Data?
    private var pps: Data?
    private var formatDescription: CMVideoFormatDescription?
    private var decompressionSession: VTDecompressionSession?
    private var activeDimensions: VideoDimensions?
    private var frameSequence: UInt64 = 0
    private var fpsWindowStartNs: UInt64 = 0
    private var fpsWindowFrames: UInt64 = 0
    private var lastNeedKeyFrameNs: UInt64 = 0

    public init(
        streamId: UInt16 = 0,
        codec: NetworkVideoCodec = .hevc,
        sourceName: String = "Network video"
    ) {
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
        guard isRunning, pending < 6 else {
            _stats.droppedFrames &+= 1
            stateLock.unlock()
            return false
        }
        let epoch = frameTag.map { UInt32(truncatingIfNeeded: $0 >> 16) & Self.epochMask }
        if let epoch, isOlderEpoch(epoch) {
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

        if status == noErr && previous == frameSequence && (flagsOut.contains(.frameDropped) || !needsIDR) { recordDroppedFrame() }
        if status != noErr {
            Self.logger.error("VTDecompressionSessionDecodeFrame failed: \(status)")
            recordDroppedFrame()
            // Invalidate broken session (e.g. hardware reset) and request IDR.
            if status == kVTInvalidSessionErr {
                resetDecoderState()
            }
            notifyNeedKeyFrame("vt_submit_error_\(status)")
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

        // Reuse existing VTDecompressionSession if format description still matches!
        if let existingSession = decompressionSession,
           VTDecompressionSessionCanAcceptFormatDescription(existingSession, formatDescription: validDesc) {
            formatDescription = validDesc
            return true
        }

        if let oldSession = decompressionSession {
            VTDecompressionSessionWaitForAsynchronousFrames(oldSession)
            VTDecompressionSessionInvalidate(oldSession)
            decompressionSession = nil
        }

        let decoderSpec: [CFString: Any] = [
            kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: kCFBooleanTrue as Any
        ]
        // Strictly lock output format to 420f Full-Range + IOSurface + Metal compatibility
        // for zero-copy `gpui_kit::surface` rendering.
        let destAttrs: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: NSNumber(value: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange),
            kCVPixelBufferMetalCompatibilityKey: kCFBooleanTrue as Any,
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary
        ]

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
            Self.logger.error("VTDecompressionSessionCreate failed: \(createStatus)")
            notifyNeedKeyFrame("vt_session_create_error_\(createStatus)")
            return false
        }

        VTSessionSetProperty(
            validSession,
            key: kVTDecompressionPropertyKey_RealTime,
            value: kCFBooleanTrue
        )

        formatDescription = validDesc
        decompressionSession = validSession
        sessionCreations &+= 1
        let dims = CMVideoFormatDescriptionGetDimensions(validDesc)
        activeDimensions = VideoDimensions(width: Int(dims.width), height: Int(dims.height))
        Self.logger.info(
            "VTDecompressionSession ready (stream=\(self.streamId), codec=\(self.codec.displayName), \(dims.width)x\(dims.height), 420f IOSurface)"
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
        guard status == noErr, let pixelBuffer = imageBuffer else {
            recordDroppedFrame()
            notifyNeedKeyFrame("vt_decode_cb_error_\(status)")
            return
        }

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

        let fmtLabel = "\(codec.displayName) · 420f"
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
}
