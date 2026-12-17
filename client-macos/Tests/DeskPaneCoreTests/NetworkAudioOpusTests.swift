import AudioToolbox
import Foundation
import Testing
@testable import DeskPaneCore

/// Encodes interleaved Float32 48 kHz Stereo PCM into 5 ms (240 frames/ch) Opus packets using
/// Apple's native `AudioToolbox` `kAudioFormatOpus` encoder (zero third-party libraries).
private func encodeTestOpus5msPackets(pcmInterleaved: [Float], framesPerPacket: Int = 240) throws -> [Data] {
    var inASBD = AudioStreamBasicDescription(
        mSampleRate: 48_000.0,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        mBytesPerPacket: 8,
        mFramesPerPacket: 1,
        mBytesPerFrame: 8,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 32,
        mReserved: 0
    )
    var outASBD = AudioStreamBasicDescription(
        mSampleRate: 48_000.0,
        mFormatID: kAudioFormatOpus,
        mFormatFlags: 0,
        mBytesPerPacket: 0,
        mFramesPerPacket: UInt32(framesPerPacket),
        mBytesPerFrame: 0,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 0,
        mReserved: 0
    )

    var encOpt: AudioConverterRef?
    let createStatus = AudioConverterNew(&inASBD, &outASBD, &encOpt)
    guard createStatus == noErr, let enc = encOpt else {
        throw OpusAudioDecoderError.converterCreateFailed(createStatus)
    }
    defer { AudioConverterDispose(enc) }

    var bitrate: UInt32 = 128_000
    _ = AudioConverterSetProperty(
        enc,
        kAudioConverterEncodeBitRate,
        UInt32(MemoryLayout<UInt32>.size),
        &bitrate
    )

    struct EncodeState {
        var ptr: UnsafeMutablePointer<Float>
        var totalFrames: Int
        var offsetFrames: Int
    }

    let inputProc: AudioConverterComplexInputDataProc = {
        _, ioNumberDataPackets, ioData, _, inUserData in
        guard let inUserData else {
            ioNumberDataPackets.pointee = 0
            return noErr
        }
        let st = inUserData.assumingMemoryBound(to: EncodeState.self)
        let remaining = st.pointee.totalFrames - st.pointee.offsetFrames
        guard remaining > 0 else {
            ioNumberDataPackets.pointee = 0
            return noErr
        }
        let toProvide = min(Int(ioNumberDataPackets.pointee), remaining)
        ioNumberDataPackets.pointee = UInt32(toProvide)
        ioData.pointee.mNumberBuffers = 1
        ioData.pointee.mBuffers.mNumberChannels = 2
        ioData.pointee.mBuffers.mDataByteSize = UInt32(toProvide * 8)
        ioData.pointee.mBuffers.mData = UnsafeMutableRawPointer(
            st.pointee.ptr.advanced(by: st.pointee.offsetFrames * 2)
        )
        st.pointee.offsetFrames += toProvide
        return noErr
    }

    var packets: [Data] = []
    var pcmCopy = pcmInterleaved
    let totalFrames = pcmCopy.count / 2
    var packetScratch = [UInt8](repeating: 0, count: 1024)

    try pcmCopy.withUnsafeMutableBufferPointer { pcmBuf in
        var state = EncodeState(ptr: pcmBuf.baseAddress!, totalFrames: totalFrames, offsetFrames: 0)
        while state.offsetFrames < totalFrames {
            var outPacketCount: UInt32 = 1
            var outDesc = AudioStreamPacketDescription()
            let status: OSStatus = packetScratch.withUnsafeMutableBytes { outRaw in
                var outList = AudioBufferList(
                    mNumberBuffers: 1,
                    mBuffers: AudioBuffer(
                        mNumberChannels: 2,
                        mDataByteSize: UInt32(outRaw.count),
                        mData: outRaw.baseAddress
                    )
                )
                return withUnsafeMutablePointer(to: &state) { stPtr in
                    AudioConverterFillComplexBuffer(
                        enc,
                        inputProc,
                        UnsafeMutableRawPointer(stPtr),
                        &outPacketCount,
                        &outList,
                        &outDesc
                    )
                }
            }
            if status != noErr && outPacketCount == 0 {
                break
            }
            if outPacketCount == 1 && outDesc.mDataByteSize > 0 {
                let start = Int(outDesc.mStartOffset)
                let len = Int(outDesc.mDataByteSize)
                packets.append(Data(packetScratch[start..<(start + len)]))
            } else {
                break
            }
        }
    }

    return packets
}

@Suite("Native AudioToolbox Opus Decoder & RingBuffer")
struct NetworkAudioOpusTests {
    @Test("Decodes real 48kHz stereo 5ms Opus 440Hz sine wave into SPSCAudioRingBuffer with valid dBFS")
    func decodesRealOpus5msIntoRingBuffer() throws {
        // Generate 200 ms (40 x 5ms packets) of 440 Hz stereo sine wave at -6 dBFS (amplitude 0.5).
        let totalFrames = 48_000 / 5 // 9600 stereo frames
        var pcm = [Float](repeating: 0.0, count: totalFrames * 2)
        for i in 0..<totalFrames {
            let phase = 2.0 * Float.pi * 440.0 * Float(i) / 48_000.0
            let sample = 0.5 * sin(phase)
            pcm[i * 2] = sample
            pcm[i * 2 + 1] = sample
        }

        let opusPackets = try encodeTestOpus5msPackets(pcmInterleaved: pcm, framesPerPacket: 240)
        #expect(opusPackets.count >= 35)
        for pkt in opusPackets {
            #expect(!pkt.isEmpty && pkt.count <= 400)
        }

        let decoder = try OpusAudioDecoder(sampleRate: 48_000.0, channels: 2, framesPerPacket: 240)
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 16_384,
            inputSampleRate: 48_000.0,
            outputSampleRate: 48_000.0,
            targetLatencyMs: 18.0,
            maxFillFrames: 16_000,
            primingFrames: 0,
            driftCompensationEnabled: false,
            initialGain: 1.0,
            initialMuted: false,
            enableStartupFadeIn: false
        )

        var totalDecodedFrames = 0
        var nonZeroPackets = 0
        var outScratch = [Float](repeating: 0.0, count: 240 * 2)
        var maxPeak: Float = 0.0
        for pkt in opusPackets {
            let decoded = try decoder.decodePacket(pkt)
            let frameCount = decoded.count / 2
            totalDecodedFrames += frameCount
            if frameCount > 0 {
                nonZeroPackets += 1
                _ = decoded.withUnsafeBufferPointer { buf in
                    ring.writeInterleavedStereo(buf.baseAddress!, frameCount: frameCount)
                }
                while ring.availableFrames >= 240 {
                    _ = outScratch.withUnsafeMutableBufferPointer { buf in
                        ring.readInterleavedStereo(buf.baseAddress!, frameCount: 240)
                    }
                    for s in outScratch {
                        maxPeak = max(maxPeak, abs(s))
                    }
                }
            }
        }

        #expect(nonZeroPackets >= 30)
        #expect(totalDecodedFrames >= 7_200)

        let stats = ring.stats()
        #expect(stats.inputFramesWritten >= 7_200)
        #expect(stats.outputFramesRead >= 6_000)
        #expect(stats.inputPeakDBFS > -18.0 && stats.inputPeakDBFS < 0.0)
        #expect(stats.outputPeakDBFS > -18.0 && stats.outputPeakDBFS < 0.0)
        #expect(maxPeak > 0.25 && maxPeak < 0.9)
    }

    @Test("Packet loss concealment smoothly decays without NaN or spikes")
    func packetLossConcealmentSmoothDecay() throws {
        let decoder = try OpusAudioDecoder(sampleRate: 48_000.0, channels: 2, framesPerPacket: 240)
        var concealBuf = [Float](repeating: 0.0, count: 240 * 2)
        let frames = concealBuf.withUnsafeMutableBufferPointer { buf in
            decoder.concealLostPacket(into: buf.baseAddress!, frameCount: 240)
        }
        #expect(frames == 240)
        for sample in concealBuf {
            #expect(sample.isFinite)
            #expect(abs(sample) <= 1.0)
        }
    }

    @Test("Output-Only AudioEngineConfiguration sets externalPCM mode without hardware input ID")
    func outputOnlyEngineConfiguration() {
        let cfg = AudioEngineConfiguration(
            externalSampleRate: 48_000.0,
            externalChannels: 2,
            outputDeviceID: 42,
            preferredIOBufferFrames: 128,
            targetBufferLatencyMs: 18.0
        )
        #expect(cfg.inputMode == .externalPCM(sampleRate: 48_000.0, channels: 2))
        #expect(cfg.outputDeviceID == 42)
        #expect(cfg.targetBufferLatencyMs == 18.0)
    }

    @Test("Dynamic target buffer setpoint moves smoothly under PI drift without underruns or overrun trims")
    func dynamicTargetSetpointSmoothWithoutFightingPI() {
        let sampleRate = 48_000.0
        let baseTargetMs = 24.0
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 16_384,
            inputSampleRate: sampleRate,
            outputSampleRate: sampleRate,
            targetLatencyMs: baseTargetMs,
            primingFrames: Int(sampleRate * baseTargetMs / 1000.0),
            driftCompensationEnabled: true,
            maxDriftRatio: 0.005,
            initialGain: 1.0,
            initialMuted: false,
            enableStartupFadeIn: false
        )

        let inChunk = [Float](repeating: 0.25, count: 240 * 2) // 5 ms packets
        var outChunk = [Float](repeating: 0.0, count: 240 * 2)

        // Prime and run 8 s at 24 ms base target (PI regulates pre-read availableFrames to target).
        for _ in 0..<5 {
            _ = inChunk.withUnsafeBufferPointer { ring.writeInterleavedStereo($0.baseAddress!, frameCount: 240) }
        }
        var basePreReadMs = 0.0
        for _ in 0..<1_600 {
            _ = inChunk.withUnsafeBufferPointer { ring.writeInterleavedStereo($0.baseAddress!, frameCount: 240) }
            basePreReadMs = ring.stats().estimatedLatencyMs
            _ = outChunk.withUnsafeMutableBufferPointer { ring.readInterleavedStereo($0.baseAddress!, frameCount: 240) }
        }
        let baseStats = ring.stats()
        #expect(abs(basePreReadMs - 24.0) < 1.5)
        #expect(baseStats.underrunCount == 0)
        #expect(baseStats.overrunCount == 0)

        // Smoothly slew target from 24 ms -> 54 ms at 3.0 ms/s (10 s ramp + 8 s settle)
        var mediaPreReadMs = 0.0
        for step in 0..<3_600 {
            let elapsedSec = Double(step) * 0.005
            let targetMs = min(54.0, 24.0 + elapsedSec * 3.0)
            ring.setDynamicTargetFillFrames(Int((sampleRate * targetMs / 1000.0).rounded()))
            _ = inChunk.withUnsafeBufferPointer { ring.writeInterleavedStereo($0.baseAddress!, frameCount: 240) }
            mediaPreReadMs = ring.stats().estimatedLatencyMs
            _ = outChunk.withUnsafeMutableBufferPointer { ring.readInterleavedStereo($0.baseAddress!, frameCount: 240) }
        }
        let mediaStats = ring.stats()
        #expect(abs(mediaPreReadMs - 54.0) < 1.5)
        #expect(abs((mediaPreReadMs - basePreReadMs) - 30.0) < 1.5)
        #expect(mediaStats.underrunCount == 0)
        #expect(mediaStats.overrunCount == 0)

        // Smoothly slew back from 54 ms -> 24 ms at 3.5 ms/s (8.6 s ramp + 8 s settle)
        var gameReturnPreReadMs = 0.0
        for step in 0..<3_600 {
            let elapsedSec = Double(step) * 0.005
            let targetMs = max(24.0, 54.0 - elapsedSec * 3.5)
            ring.setDynamicTargetFillFrames(Int((sampleRate * targetMs / 1000.0).rounded()))
            _ = inChunk.withUnsafeBufferPointer { ring.writeInterleavedStereo($0.baseAddress!, frameCount: 240) }
            gameReturnPreReadMs = ring.stats().estimatedLatencyMs
            _ = outChunk.withUnsafeMutableBufferPointer { ring.readInterleavedStereo($0.baseAddress!, frameCount: 240) }
        }
        let gameReturnStats = ring.stats()
        #expect(abs(gameReturnPreReadMs - 24.0) < 1.5)
        #expect(gameReturnStats.underrunCount == 0)
        #expect(gameReturnStats.overrunCount == 0)
    }

    @Test("Lock-free Host QPC timestamp anchor maps exact rendered sample positions within sub-millisecond accuracy")
    func hostTimestampAnchorTracksExactSamplePosition() {
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 16_384,
            inputSampleRate: 48_000.0,
            outputSampleRate: 48_000.0,
            targetLatencyMs: 24.0,
            primingFrames: 0,
            driftCompensationEnabled: false,
            initialGain: 1.0,
            initialMuted: false,
            enableStartupFadeIn: false
        )

        let baseHostUs: UInt64 = (UInt64(1) << 32) + 10_000_000
        let inChunk = [Float](repeating: 0.1, count: 240 * 2) // 5 ms = 5000 us
        var outChunk = [Float](repeating: 0.0, count: 240 * 2)

        // Write 6 packets (30 ms total). Host stamps packet end: packet k ends at baseHostUs + (k+1)*5000.
        for k in 0..<6 {
            _ = inChunk.withUnsafeBufferPointer { ring.writeInterleavedStereo($0.baseAddress!, frameCount: 240) }
            ring.publishHostTimestampAnchor(hostTsUs: baseHostUs + UInt64(k + 1) * 5_000, generation: 7)
        }

        // Reading first 240 frames starts at readIndex=0, which is 1440 frames (30_000 us) before writeIndex=1440.
        // Expected Host QPC timestamp of first output sample = (baseHostUs + 30_000) - 30_000 = baseHostUs!
        _ = outChunk.withUnsafeMutableBufferPointer { ring.readInterleavedStereo($0.baseAddress!, frameCount: 240) }
        let firstAnchor = ring.lastRenderedSampleHostTimestamp()
        #expect(firstAnchor != nil)
        #expect(firstAnchor?.generation == 7)
        #expect(firstAnchor?.hostTsUs == baseHostUs)

        // Reading second 240 frames starts at readIndex=240 -> expected baseHostUs + 5_000 us!
        _ = outChunk.withUnsafeMutableBufferPointer { ring.readInterleavedStereo($0.baseAddress!, frameCount: 240) }
        let secondAnchor = ring.lastRenderedSampleHostTimestamp()
        #expect(secondAnchor?.hostTsUs == baseHostUs + 5_000)
    }
}
