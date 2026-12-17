import AudioToolbox
import Foundation

/// Custom non-EOF status returned by `AudioConverterComplexInputDataProc` after the single
/// packet for the current `decodePacket` call has been delivered. Using a custom status avoids
/// signaling EOF to `AudioConverter`, keeping Opus decoder state intact across packets.
private let kOpusNeedMoreDataStatus: OSStatus = 0x6D6F_7265 // 'more'

public enum OpusAudioDecoderError: Error, LocalizedError, Equatable, Sendable {
    case converterCreateFailed(OSStatus)
    case decodeFailed(OSStatus)
    case invalidPacket

    public var errorDescription: String? {
        switch self {
        case let .converterCreateFailed(status):
            return "AudioToolbox Opus AudioConverterNew failed (OSStatus=\(status))"
        case let .decodeFailed(status):
            return "AudioToolbox Opus decode failed (OSStatus=\(status))"
        case .invalidPacket:
            return "Empty or invalid Opus packet"
        }
    }
}

private struct OpusPacketInputState {
    var dataPtr: UnsafeMutableRawPointer
    var dataByteSize: UInt32
    var packetDesc: AudioStreamPacketDescription
    var consumed: Bool
}

private let opusConverterInputProc: AudioConverterComplexInputDataProc = {
    _, ioNumberDataPackets, ioData, outDataPacketDescription, inUserData in
    guard let inUserData else {
        ioNumberDataPackets.pointee = 0
        return kOpusNeedMoreDataStatus
    }
    let statePtr = inUserData.assumingMemoryBound(to: OpusPacketInputState.self)
    if statePtr.pointee.consumed {
        ioNumberDataPackets.pointee = 0
        return kOpusNeedMoreDataStatus
    }

    statePtr.pointee.consumed = true
    ioNumberDataPackets.pointee = 1
    ioData.pointee.mNumberBuffers = 1
    ioData.pointee.mBuffers.mNumberChannels = 2
    ioData.pointee.mBuffers.mDataByteSize = statePtr.pointee.dataByteSize
    ioData.pointee.mBuffers.mData = statePtr.pointee.dataPtr

    if let outDescPtr = outDataPacketDescription {
        outDescPtr.pointee = withUnsafeMutablePointer(to: &statePtr.pointee.packetDesc) { $0 }
    }
    return noErr
}

/// Zero-dependency Apple native `AudioToolbox` (`kAudioFormatOpus`) low-latency packet decoder.
///
/// Decodes raw RFC 6716 Opus frames (48 kHz Stereo, 5 ms = 240 frames/packet by default) into
/// interleaved Float32 Linear PCM with pre-allocated scratch memory and click-free packet-loss
/// concealment.
public final class OpusAudioDecoder {
    public let sampleRate: Double
    public let channels: Int
    public let framesPerPacket: Int

    private var converter: AudioConverterRef?
    private var lastOutL: Float = 0.0
    private var lastOutR: Float = 0.0

    public init(
        sampleRate: Double = 48_000.0,
        channels: Int = 2,
        framesPerPacket: Int = 240
    ) throws {
        self.sampleRate = sampleRate
        self.channels = max(1, channels)
        self.framesPerPacket = max(120, framesPerPacket)

        var inASBD = AudioStreamBasicDescription(
            mSampleRate: sampleRate,
            mFormatID: kAudioFormatOpus,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: UInt32(self.framesPerPacket),
            mBytesPerFrame: 0,
            mChannelsPerFrame: UInt32(self.channels),
            mBitsPerChannel: 0,
            mReserved: 0
        )

        let bytesPerSample = UInt32(MemoryLayout<Float>.size)
        let bytesPerFrame = bytesPerSample * UInt32(self.channels)
        var outASBD = AudioStreamBasicDescription(
            mSampleRate: sampleRate,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: bytesPerFrame,
            mFramesPerPacket: 1,
            mBytesPerFrame: bytesPerFrame,
            mChannelsPerFrame: UInt32(self.channels),
            mBitsPerChannel: bytesPerSample * 8,
            mReserved: 0
        )

        var created: AudioConverterRef?
        let status = AudioConverterNew(&inASBD, &outASBD, &created)
        guard status == noErr, let created else {
            throw OpusAudioDecoderError.converterCreateFailed(status)
        }
        self.converter = created
    }

    deinit {
        if let converter {
            AudioConverterDispose(converter)
        }
    }

    public func reset() {
        if let converter {
            _ = AudioConverterReset(converter)
        }
        lastOutL = 0.0
        lastOutR = 0.0
    }

    /// Decodes one raw Opus packet into pre-allocated interleaved Float32 `outputBuffer`.
    /// Returns the number of decoded PCM frames (may be 0 on the very first priming packet).
    public func decodePacket(
        _ packetPtr: UnsafeRawPointer,
        byteCount: Int,
        into outputBuffer: UnsafeMutablePointer<Float>,
        maxOutputFrames: Int
    ) throws -> Int {
        guard byteCount > 0, let converter, maxOutputFrames > 0 else {
            throw OpusAudioDecoderError.invalidPacket
        }

        let targetFrames = min(maxOutputFrames, max(framesPerPacket, 960))
        var ioOutputPacketSize = UInt32(targetFrames)
        let outputBytes = UInt32(targetFrames * channels * MemoryLayout<Float>.size)
        var outBufferList = AudioBufferList(
            mNumberBuffers: 1,
            mBuffers: AudioBuffer(
                mNumberChannels: UInt32(channels),
                mDataByteSize: outputBytes,
                mData: UnsafeMutableRawPointer(outputBuffer)
            )
        )

        var inputState = OpusPacketInputState(
            dataPtr: UnsafeMutableRawPointer(mutating: packetPtr),
            dataByteSize: UInt32(byteCount),
            packetDesc: AudioStreamPacketDescription(
                mStartOffset: 0,
                mVariableFramesInPacket: 0,
                mDataByteSize: UInt32(byteCount)
            ),
            consumed: false
        )

        let status = withUnsafeMutablePointer(to: &inputState) { statePtr in
            AudioConverterFillComplexBuffer(
                converter,
                opusConverterInputProc,
                UnsafeMutableRawPointer(statePtr),
                &ioOutputPacketSize,
                &outBufferList,
                nil
            )
        }

        if status != noErr && status != kOpusNeedMoreDataStatus {
            throw OpusAudioDecoderError.decodeFailed(status)
        }

        let decodedFrames = Int(ioOutputPacketSize)
        if decodedFrames > 0 {
            let lastBase = (decodedFrames - 1) * channels
            lastOutL = outputBuffer[lastBase].isFinite ? outputBuffer[lastBase] : 0.0
            lastOutR = (channels >= 2 && outputBuffer[lastBase + 1].isFinite)
                ? outputBuffer[lastBase + 1]
                : lastOutL
        }
        return decodedFrames
    }

    /// Convenience wrapper for tests and callers holding a `Data` packet.
    public func decodePacket(_ packet: Data) throws -> [Float] {
        guard !packet.isEmpty else {
            throw OpusAudioDecoderError.invalidPacket
        }
        let maxFrames = max(framesPerPacket, 960)
        var pcm = [Float](repeating: 0.0, count: maxFrames * channels)
        let decodedFrames = try packet.withUnsafeBytes { rawBuf -> Int in
            guard let base = rawBuf.baseAddress else {
                throw OpusAudioDecoderError.invalidPacket
            }
            return try pcm.withUnsafeMutableBufferPointer { outBuf in
                try decodePacket(
                    base,
                    byteCount: packet.count,
                    into: outBuf.baseAddress!,
                    maxOutputFrames: maxFrames
                )
            }
        }
        if decodedFrames * channels < pcm.count {
            pcm.removeLast(pcm.count - decodedFrames * channels)
        }
        return pcm
    }

    /// Generates click-free concealment audio for a lost packet by smoothly decaying from the last
    /// decoded sample down to silence over `frameCount` frames.
    @discardableResult
    public func concealLostPacket(
        into outputBuffer: UnsafeMutablePointer<Float>,
        frameCount: Int? = nil
    ) -> Int {
        let count = max(1, frameCount ?? framesPerPacket)
        var l = lastOutL
        var r = lastOutR
        let decayPerFrame: Float = 0.96
        for i in 0..<count {
            l *= decayPerFrame
            r *= decayPerFrame
            if abs(l) < 1e-6 { l = 0.0 }
            if abs(r) < 1e-6 { r = 0.0 }
            let base = i * channels
            outputBuffer[base] = l
            if channels >= 2 {
                outputBuffer[base + 1] = r
            }
        }
        lastOutL = l
        lastOutR = r
        return count
    }
}
