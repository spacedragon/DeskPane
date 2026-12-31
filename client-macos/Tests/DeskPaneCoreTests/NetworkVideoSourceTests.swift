import CoreMedia
import CoreVideo
@testable import DeskPaneCore
import Foundation
import Testing
import VideoToolbox

@Suite("NetworkVideoSource VideoToolbox Hardware Decode")
struct NetworkVideoSourceTests {
    private func keyTag(_ epoch: UInt32) -> UInt64 {
        (1 << 63) | (1 << 60) | (UInt64(epoch) << 16) | 1
    }

    @Test("Only current work rejected by a full queue counts as decoder pressure")
    func queuePressureExcludesStaleAndStoppedWork() {
        let source = NetworkVideoSource(softwareOnly: true)
        let data = Data([1])
        // Hold the serial decoder inside the first callback. A delta before
        // the first IDR takes this path without opening a hardware decoder.
        let entered = DispatchSemaphore(value: 0)
        let resume = DispatchSemaphore(value: 0)
        source.onNeedKeyFrame = { _ in
            entered.signal()
            _ = resume.wait(timeout: .now() + 5)
        }
        source.start()
        let push = { (epoch: UInt32) in
            source.pushAccessUnit(data, ptsUs: 0, isIdr: false, frameTag: UInt64(epoch) << 16)
        }
        #expect(push(2))
        #expect(entered.wait(timeout: .now() + 2) == .success)
        for _ in 1..<6 { #expect(push(2)) }
        let initial = source.takeDecodeMetrics()
        for window in 1...3 {
            #expect(!push(1))
            for _ in 0..<5 { #expect(!push(2)) }
            let metrics = source.takeDecodeMetrics()
            #expect(metrics.queueFull == UInt64(window * 5))
            #expect(metrics.drops - initial.drops == metrics.queueFull)
        }
        source.onNeedKeyFrame = nil
        resume.signal()
        source.stop()
        #expect(!push(2))
        #expect(source.takeDecodeMetrics().queueFull == 15)
    }

    @Test("HEVC SPS chroma_format_idc parser distinguishes 4:2:0 and 4:4:4 and probes hardware decode")
    func hevcChromaParsingAndHardwareProbe() throws {
        // Real 4:2:0 SPS encoded by VideoToolbox must parse as chroma_format_idc == 1.
        let frames420 = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 320, height: 180, frameCount: 1)
        let first420 = try #require(frames420.first)
        let nalus420 = NetworkVideoSource.splitAnnexBNALUs(first420.data)
        let sps420 = try #require(nalus420.first { (($0[0] >> 1) & 0x3F) == 33 })
        #expect(NetworkVideoSource.hevcSpsChromaFormatIDC(sps420) == 1)

        // Synthetic Main 4:4:4 8-bit SPS must parse as chroma_format_idc == 3.
        let (_, sps444, _) = NetworkVideoSource.syntheticHevc444ParameterSets()
        #expect(NetworkVideoSource.hevcSpsChromaFormatIDC(sps444) == 3)

        // Malformed / non-SPS inputs must return nil safely.
        #expect(NetworkVideoSource.hevcSpsChromaFormatIDC(Data()) == nil)
        #expect(NetworkVideoSource.hevcSpsChromaFormatIDC(Data([0x40, 0x01, 0x00, 0x00])) == nil)

        // On Apple Silicon, hardware HEVC 4:4:4 -> 444f IOSurface probe must match real VT support.
        #if arch(arm64)
        #expect(NetworkVideoSource.probeHevc444HardwareDecodeSupport())
        #endif
    }

    @Test("Failed 444 IDRs bypass the keyframe throttle and recover on a real 420 frame")
    func failed444IdrsFallBackTo420() throws {
        let frames = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 320, height: 180, frameCount: 1)
        let first = try #require(frames.first)
        let (vps, sps, pps) = NetworkVideoSource.syntheticHevc444ParameterSets()
        // Valid parameter sets open the decoder. The IDR has no usable slice payload.
        var broken = Data()
        for nal in [vps, sps, pps, Data([0x26, 0x01, 0xff])] {
            broken.append(contentsOf: [0, 0, 0, 1])
            broken.append(nal)
        }
        let source = NetworkVideoSource(streamId: 0, codec: .hevc)
        var reasons: [String] = []
        var formats: [OSType] = []
        source.onNeedKeyFrame = { reasons.append($0) }
        source.onFrame = { formats.append(CVPixelBufferGetPixelFormatType($0.pixelBuffer)) }
        source.start()
        defer { source.stop() }
        source.pushAccessUnit(Data([1]), ptsUs: 0, isIdr: true, frameTag: keyTag(1))
        source.flushAndWait()
        #expect(reasons == ["decode_drop"])
        for n in 1...3 {
            source.pushAccessUnit(broken, ptsUs: UInt64(n), isIdr: true, frameTag: keyTag(1))
            source.flushAndWait()
            if n == 1 && source.sessionCreations > 0 {
                #expect(!reasons.contains("vt_444_unsupported"))
            }
        }
        #if arch(arm64)
        #expect(source.sessionCreations > 0)
        #endif
        #expect(reasons.filter { $0 == "vt_444_unsupported" }.count == 1)
        #expect(formats.isEmpty)
        source.pushAccessUnit(first.data, ptsUs: 1000, isIdr: true, frameTag: keyTag(2))
        source.flushAndWait()
        #expect(formats == [kCVPixelFormatType_420YpCbCr8BiPlanarFullRange])
    }

    @Test("Decoded 4:2:0 HEVC frames report actual 420f pixel format and half-resolution chroma plane")
    func decodedPixelFormatFollowsActualBufferAndNeverMislabels() throws {
        let frames = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 640, height: 360, frameCount: 2)
        let first = try #require(frames.first)
        let source = NetworkVideoSource(streamId: 0, codec: .hevc)
        var observedFourCC: OSType?
        var chromaPlaneSize: (Int, Int)?
        var signalFormats: [String] = []
        source.onSignalStateChange = { state in
            if case let .active(_, _, fmt) = state {
                signalFormats.append(fmt)
            }
        }
        source.onFrame = { frame in
            observedFourCC = CVPixelBufferGetPixelFormatType(frame.pixelBuffer)
            chromaPlaneSize = (
                CVPixelBufferGetWidthOfPlane(frame.pixelBuffer, 1),
                CVPixelBufferGetHeightOfPlane(frame.pixelBuffer, 1)
            )
        }
        source.start()
        defer { source.stop() }
        source.pushAccessUnit(first.data, ptsUs: first.ptsUs, isIdr: true, frameTag: keyTag(1))
        source.flushAndWait()

        #expect(observedFourCC == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange)
        #expect(chromaPlaneSize?.0 == 320 && chromaPlaneSize?.1 == 180)
        #expect(signalFormats.last == "HEVC · 420f")
    }

    @Test("Real Windows NVENC HEVC 4:4:4 fixture decodes to 444f IOSurface with full-resolution chroma fidelity",
          .enabled(if: ProcessInfo.processInfo.environment["DESKPANE_HEVC_444_FIXTURE"] != nil))
    func decodeNativeNvencHevc444Fixture() throws {
        let path = try #require(ProcessInfo.processInfo.environment["DESKPANE_HEVC_444_FIXTURE"])
        let annexB = try Data(contentsOf: URL(fileURLWithPath: path))
        let nalus = NetworkVideoSource.splitAnnexBNALUs(annexB)
        let sps = try #require(nalus.first { (($0[0] >> 1) & 0x3F) == 33 })
        #expect(NetworkVideoSource.hevcSpsChromaFormatIDC(sps) == 3)

        let source = NetworkVideoSource(streamId: 0, codec: .hevc)
        var decodedPB: CVPixelBuffer?
        var signalFormats: [String] = []
        source.onSignalStateChange = { state in
            if case let .active(_, _, fmt) = state {
                signalFormats.append(fmt)
            }
        }
        source.onFrame = { frame in
            decodedPB = frame.pixelBuffer
        }
        source.start()
        defer { source.stop() }
        source.pushAccessUnit(annexB, ptsUs: 1_000_000, isIdr: true, frameTag: keyTag(1))
        source.flushAndWait()

        let pb = try #require(decodedPB)
        #expect(CVPixelBufferGetPixelFormatType(pb) == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange)
        #expect(CVPixelBufferGetIOSurface(pb) != nil)
        let width = CVPixelBufferGetWidth(pb)
        let height = CVPixelBufferGetHeight(pb)
        #expect(width == 1920 && height == 1080)
        #expect(CVPixelBufferGetWidthOfPlane(pb, 0) == width)
        #expect(CVPixelBufferGetHeightOfPlane(pb, 0) == height)
        #expect(CVPixelBufferGetWidthOfPlane(pb, 1) == width)
        #expect(CVPixelBufferGetHeightOfPlane(pb, 1) == height)
        #expect(signalFormats.last == "HEVC · 444f")

        // Pixel-by-pixel BT.601 Full-Range RGB verification matching GPUI Metal surface_fragment.
        CVPixelBufferLockBaseAddress(pb, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pb, .readOnly) }
        let yBase = try #require(CVPixelBufferGetBaseAddressOfPlane(pb, 0)).assumingMemoryBound(to: UInt8.self)
        let yStride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0)
        let uvBase = try #require(CVPixelBufferGetBaseAddressOfPlane(pb, 1)).assumingMemoryBound(to: UInt8.self)
        let uvStride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1)

        func sampleRGB(_ x: Int, _ y: Int) -> (r: Double, g: Double, b: Double) {
            let yv = Double(yBase[y * yStride + x]) / 255.0
            let cb = Double(uvBase[y * uvStride + x * 2]) / 255.0 - 0.5
            let cr = Double(uvBase[y * uvStride + x * 2 + 1]) / 255.0 - 0.5
            let r = min(max(yv + 1.402 * cr, 0.0), 1.0) * 255.0
            let g = min(max(yv - 0.3441 * cb - 0.7141 * cr, 0.0), 1.0) * 255.0
            let b = min(max(yv + 1.772 * cb, 0.0), 1.0) * 255.0
            return (r, g, b)
        }

        // 1. Solid quadrants (y = 270): Red, Green, Blue, Cyan.
        let redPx = sampleRGB(240, 270)
        let greenPx = sampleRGB(720, 270)
        let bluePx = sampleRGB(1200, 270)
        let cyanPx = sampleRGB(1680, 270)
        #expect(redPx.r > 240 && redPx.g < 15 && redPx.b < 15)
        #expect(greenPx.r < 15 && greenPx.g > 240 && greenPx.b < 15)
        #expect(bluePx.r < 15 && bluePx.g < 15 && bluePx.b > 240)
        #expect(cyanPx.r < 15 && cyanPx.g > 240 && cyanPx.b > 240)

        // 2. Bottom-half 1-pixel alternating vertical Red (even x) / Cyan (odd x) stripes:
        // 4:2:0 subsampling destroys chroma separation here; true 4:4:4 preserves per-pixel color!
        var evenRedSum = 0.0
        var oddRedSum = 0.0
        var evenBlueSum = 0.0
        var oddBlueSum = 0.0
        let sampleCount = 32
        for i in 0..<sampleCount {
            let evenX = 400 + i * 2
            let oddX = evenX + 1
            let e = sampleRGB(evenX, 810)
            let o = sampleRGB(oddX, 810)
            evenRedSum += e.r
            oddRedSum += o.r
            evenBlueSum += e.b
            oddBlueSum += o.b
        }
        let avgEvenR = evenRedSum / Double(sampleCount)
        let avgOddR = oddRedSum / Double(sampleCount)
        let avgEvenB = evenBlueSum / Double(sampleCount)
        let avgOddB = oddBlueSum / Double(sampleCount)
        #expect(avgEvenR - avgOddR > 150.0, "expected strong 1px red/cyan separation, got evenR=\(avgEvenR) oddR=\(avgOddR)")
        #expect(avgOddB - avgEvenB > 150.0, "expected strong 1px blue separation, got evenB=\(avgEvenB) oddB=\(avgOddB)")
    }

    @Test("An independent HEVC IDR keeps VT warm in either arrival order and fences old callbacks")
    func warmEpochFence() throws {
        let frames = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 640, height: 360, frameCount: 2)
        let first = try #require(frames.first)
        for controlFirst in [true, false] {
            let source = NetworkVideoSource()
            source.start()
            defer { source.stop() }
            var tags: [UInt64] = []
            source.onFrame = { tags.append($0.sequence) }
            let old = keyTag(0xff_ffff)
            let next = keyTag(1) | (UInt64(1) << 44)
            // Retire the old generation between decode and frame delivery.
            source.onSignalStateChange = { [weak source] state in
                guard case .active = state, let source else { return }
                source.onSignalStateChange = nil
                if controlFirst { source.discardNetworkFrames(keeping: 1) }
                source.pushAccessUnit(first.data, ptsUs: 2, isIdr: true, frameTag: next)
                if !controlFirst { source.discardNetworkFrames(keeping: 1) }
            }
            source.pushAccessUnit(first.data, ptsUs: 1, isIdr: true, frameTag: old)
            source.flushAndWait()
            source.flushAndWait() // The callback queued the second IDR.
            #expect(tags == [next])
            #expect(source.sessionCreations == 1)
            source.discardNetworkFrames(keeping: 0xff_ffff)
            #expect(!source.pushAccessUnit(first.data, ptsUs: 3, isIdr: true, frameTag: old))
            source.pushAccessUnit(first.data, ptsUs: 4, isIdr: true, frameTag: keyTag(2))
            source.flushAndWait()
            #expect(tags == [next, keyTag(2)])
            #expect(source.sessionCreations == 1)
            let delta = try #require(frames.last)
            let deltaTag: UInt64 = (2 << 16) | 2
            source.pushAccessUnit(delta.data, ptsUs: 5, isIdr: false, frameTag: deltaTag)
            source.flushAndWait()
            #expect(tags == [next, keyTag(2), deltaTag])
        }
    }

    @Test("A warm decoder cannot lend references or parameter sets to another epoch")
    func warmEpochColdFallback() throws {
        let frames = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 640, height: 360, frameCount: 2)
        let first = try #require(frames.first)
        let delta = try #require(frames.last)
        let source = NetworkVideoSource()
        source.start()
        defer { source.stop() }
        var tags: [UInt64] = []
        source.onFrame = { tags.append($0.sequence) }
        func submit(_ data: Data, _ tag: UInt64, key: Bool = true) {
            source.pushAccessUnit(data, ptsUs: UInt64(tags.count + 1), isIdr: key, frameTag: tag)
            source.flushAndWait()
        }
        submit(first.data, keyTag(1))
        submit(delta.data, (1 << 62) | (1 << 16) | 2, key: false)
        #expect(tags.count == 2)
        source.discardNetworkFrames(keeping: 2)
        submit(delta.data, (1 << 61) | (2 << 16) | 3, key: false)
        #expect(tags.count == 2)
        submit(first.data, keyTag(2))
        #expect(source.sessionCreations == 2)
        let slices = NetworkVideoSource.splitAnnexBNALUs(first.data).filter { ($0[0] >> 1) & 63 < 32 }
        let incomplete = slices.reduce(Data()) { $0 + Data([0, 0, 0, 1]) + $1 }
        submit(incomplete, keyTag(3))
        #expect(tags.count == 3)
        submit(first.data, keyTag(3))
        #expect(source.sessionCreations == 3)
        source.discardNetworkFrames(keeping: 0)
        submit(first.data, keyTag(4))
        #expect(source.sessionCreations == 4)
        let resized = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 1280, height: 720, frameCount: 1)
        submit(try #require(resized.first).data, keyTag(5))
        #expect(tags.count == 6)
        #expect(source.sessionCreations == 5)
        // A failed decoder must be retired even for a matching IDR.
        submit(Data([0]), (5 << 16) | 2, key: false)
        submit(try #require(resized.first).data, keyTag(6))
        #expect(tags.count == 7)
        #expect(source.sessionCreations == 6)
    }

    @Test("A new decoder must never accept a long-term P frame without its marked reference")
    func missingLongTermReference() throws {
        let frames = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 640, height: 360, frameCount: 2)
        let first = try #require(frames.first)
        let source = NetworkVideoSource(streamId: 0, codec: .hevc)
        var received = 0
        source.onFrame = { _ in received += 1 }
        source.start()
        defer { source.stop() }
        source.pushAccessUnit(first.data, ptsUs: 1, isIdr: true, frameTag: (1 << 62) | 1)
        source.flushAndWait()
        source.discardNetworkFrames(keeping: 0)
        source.pushAccessUnit(first.data, ptsUs: 2, isIdr: true, frameTag: 2)
        source.pushAccessUnit(first.data, ptsUs: 3, isIdr: false, frameTag: (1 << 61) | 3)
        source.flushAndWait()
        #expect(received == 2)
        #expect(source.takeDecodeMetrics().0 == 1)
    }

    // Optional generated, synthetic-only probe fixtures. Do not store user media in tests.
    @Test("AMD 4K HEVC LTR after four missing frames and isolated low-size IDR",
          .enabled(if: ProcessInfo.processInfo.environment["DESKPANE_LTR_FIXTURES"] != nil))
    func amdLongTermRecovery() throws {
        let dir = try #require(ProcessInfo.processInfo.environment["DESKPANE_LTR_FIXTURES"])
        func decode(_ indices: [Int]) throws -> [Int: Data] {
            let source = NetworkVideoSource(streamId: 0, codec: .hevc)
            var pixels = [Int: Data]()
            var delivered = [Int]()
            var start: UInt64 = 0
            source.onFrame = { frame in
                let i = Int(frame.sequence & 0xffff)
                delivered.append(i)
                guard [8, 9, 10, 11].contains(i) else { return }
                print("fixture index=\(i) push_to_decode_us=\((DispatchTime.now().uptimeNanoseconds - start) / 1000)")
                let pb = frame.pixelBuffer
                CVPixelBufferLockBaseAddress(pb, .readOnly)
                defer { CVPixelBufferUnlockBaseAddress(pb, .readOnly) }
                var bytes = Data()
                for plane in 0..<CVPixelBufferGetPlaneCount(pb) {
                    let base = CVPixelBufferGetBaseAddressOfPlane(pb, plane)!
                    for row in 0..<CVPixelBufferGetHeightOfPlane(pb, plane) {
                        let offset = row * CVPixelBufferGetBytesPerRowOfPlane(pb, plane)
                        bytes.append(base.advanced(by: offset).assumingMemoryBound(to: UInt8.self), count: 3840)
                    }
                }
                pixels[i] = bytes
            }
            source.start()
            defer { source.stop() }
            for i in indices {
                let file = URL(fileURLWithPath: dir).appendingPathComponent(String(format: "synth-%02d.hevc", i))
                let data = try Data(contentsOf: file)
                var tag = (UInt64(1) << 63) | (1 << 16) | UInt64(i)
                if i == 3 || i == 9 { tag |= 1 << 62 }
                if i == 8 { tag |= 1 << 61 }
                start = DispatchTime.now().uptimeNanoseconds
                source.pushAccessUnit(data, ptsUs: UInt64(i) * 16667, isIdr: i == 1 || i == 11, frameTag: tag)
                source.flushAndWait()
            }
            #expect(delivered == indices)
            return pixels
        }
        let full = try decode(Array(1...12))
        let recovered = try decode([1, 2, 3, 8, 9, 10])
        let standalone = try decode([11])
        for i in 8...11 {
            let baseline = try #require(full[i])
            #expect(baseline.count == 12441600)
            let actual = i == 11 ? standalone[i] : recovered[i]
            #expect(actual == baseline)
        }
    }

    @Test("Discarding the network generation drops old dependencies and preserves a new IDR tag")
    func networkGenerationFence() throws {
        let frames = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 640, height: 360, frameCount: 2)
        let first = try #require(frames.first)
        let source = NetworkVideoSource(streamId: 0, codec: .hevc)
        var tags: [UInt64] = []
        source.onFrame = { tags.append($0.sequence) }
        source.start()
        let tag: UInt64 = (1 << 63) | (2 << 16) | 1
        source.pushAccessUnit(first.data, ptsUs: 1, isIdr: true, frameTag: tag)
        source.flushAndWait()
        source.discardNetworkFrames(keeping: 0)
        source.pushAccessUnit(first.data, ptsUs: 2, isIdr: false, frameTag: tag + 1)
        source.flushAndWait()
        #expect(tags == [tag])
        #expect(source.takeDecodeMetrics().0 == 1)
        source.pushAccessUnit(first.data, ptsUs: 3, isIdr: true, frameTag: tag + 65536)
        source.discardNetworkFrames(keeping: 3)
        source.flushAndWait()
        #expect(tags == [tag, tag + 65536])
        source.stop()
    }

    /// Encodes `frameCount` synthetic 420f frames using Apple Silicon's real `VTCompressionSession`
    /// and converts each encoded sample buffer into an Annex-B bitstream (including inline VPS/SPS/PPS
    /// on keyframes), mirroring what Windows NVENC/MFT sends over iroh QUIC.
    private func encodeSyntheticAnnexBFrames(
        codec: NetworkVideoCodec,
        width: Int,
        height: Int,
        frameCount: Int
    ) throws -> [(data: Data, ptsUs: UInt64, isIdr: Bool)] {
        let cmCodec: CMVideoCodecType = codec == .hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264
        var session: VTCompressionSession?
        let encoderSpec: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: kCFBooleanTrue as Any
        ]
        let createStatus = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: Int32(width),
            height: Int32(height),
            codecType: cmCodec,
            encoderSpecification: encoderSpec as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: nil,
            refcon: nil,
            compressionSessionOut: &session
        )
        #expect(createStatus == noErr)
        guard let session else {
            throw NSError(domain: "NetworkVideoSourceTests", code: Int(createStatus))
        }
        defer {
            VTCompressionSessionInvalidate(session)
        }

        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: NSNumber(value: 60))
        VTCompressionSessionPrepareToEncodeFrames(session)

        let lock = NSLock()
        var results: [(data: Data, ptsUs: UInt64, isIdr: Bool)] = []

        for idx in 0..<frameCount {
            var pb: CVPixelBuffer?
            let attrs: [CFString: Any] = [
                kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary
            ]
            let pbStatus = CVPixelBufferCreate(
                kCFAllocatorDefault,
                width,
                height,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                attrs as CFDictionary,
                &pb
            )
            #expect(pbStatus == kCVReturnSuccess)
            guard let pixelBuffer = pb else { continue }

            CVPixelBufferLockBaseAddress(pixelBuffer, [])
            if let yBase = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 0) {
                let yStride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 0)
                let yVal = UInt8((40 + idx * 35) % 220)
                memset(yBase, Int32(yVal), yStride * height)
            }
            if let uvBase = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 1) {
                let uvStride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 1)
                memset(uvBase, 128, uvStride * (height / 2))
            }
            CVPixelBufferUnlockBaseAddress(pixelBuffer, [])

            let ptsUs = UInt64(idx) * 16_667
            let pts = CMTime(value: Int64(ptsUs), timescale: 1_000_000)
            let dur = CMTime(value: 16_667, timescale: 1_000_000)
            let frameProps: CFDictionary? = idx == 0
                ? ([kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue as Any] as CFDictionary)
                : nil

            let encStatus = VTCompressionSessionEncodeFrame(
                session,
                imageBuffer: pixelBuffer,
                presentationTimeStamp: pts,
                duration: dur,
                frameProperties: frameProps,
                infoFlagsOut: nil
            ) { status, _, sampleBuffer in
                guard status == noErr, let sb = sampleBuffer else { return }
                let (annexB, isIdr) = Self.sampleBufferToAnnexB(sb, codec: codec)
                if !annexB.isEmpty {
                    lock.lock()
                    results.append((data: annexB, ptsUs: ptsUs, isIdr: isIdr))
                    lock.unlock()
                }
            }
            #expect(encStatus == noErr)
        }

        VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
        return results
    }

    private static func sampleBufferToAnnexB(
        _ sampleBuffer: CMSampleBuffer,
        codec: NetworkVideoCodec
    ) -> (Data, Bool) {
        let startCode: [UInt8] = [0x00, 0x00, 0x00, 0x01]
        var out = Data()

        var isKeyFrame = true
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false),
           CFArrayGetCount(attachments) > 0 {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFDictionary.self)
            if let raw = CFDictionaryGetValue(dict, Unmanaged.passUnretained(kCMSampleAttachmentKey_NotSync).toOpaque()) {
                let notSync = Unmanaged<CFBoolean>.fromOpaque(raw).takeUnretainedValue()
                isKeyFrame = !CFBooleanGetValue(notSync)
            }
        }

        if isKeyFrame, let fmtDesc = CMSampleBufferGetFormatDescription(sampleBuffer) {
            switch codec {
            case .hevc:
                var count = 0
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    fmtDesc,
                    parameterSetIndex: 0,
                    parameterSetPointerOut: nil,
                    parameterSetSizeOut: nil,
                    parameterSetCountOut: &count,
                    nalUnitHeaderLengthOut: nil
                )
                for idx in 0..<count {
                    var ptr: UnsafePointer<UInt8>?
                    var size = 0
                    let st = CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        fmtDesc,
                        parameterSetIndex: idx,
                        parameterSetPointerOut: &ptr,
                        parameterSetSizeOut: &size,
                        parameterSetCountOut: nil,
                        nalUnitHeaderLengthOut: nil
                    )
                    if st == noErr, let ptr, size > 0 {
                        out.append(contentsOf: startCode)
                        out.append(ptr, count: size)
                    }
                }
            case .h264:
                var count = 0
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmtDesc,
                    parameterSetIndex: 0,
                    parameterSetPointerOut: nil,
                    parameterSetSizeOut: nil,
                    parameterSetCountOut: &count,
                    nalUnitHeaderLengthOut: nil
                )
                for idx in 0..<count {
                    var ptr: UnsafePointer<UInt8>?
                    var size = 0
                    let st = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmtDesc,
                        parameterSetIndex: idx,
                        parameterSetPointerOut: &ptr,
                        parameterSetSizeOut: &size,
                        parameterSetCountOut: nil,
                        nalUnitHeaderLengthOut: nil
                    )
                    if st == noErr, let ptr, size > 0 {
                        out.append(contentsOf: startCode)
                        out.append(ptr, count: size)
                    }
                }
            }
        }

        guard let dataBuffer = CMSampleBufferGetDataBuffer(sampleBuffer) else {
            return (out, isKeyFrame)
        }
        var lengthAtOffset = 0
        var totalLength = 0
        var rawPtr: UnsafeMutablePointer<Int8>?
        let status = CMBlockBufferGetDataPointer(
            dataBuffer,
            atOffset: 0,
            lengthAtOffsetOut: &lengthAtOffset,
            totalLengthOut: &totalLength,
            dataPointerOut: &rawPtr
        )
        guard status == kCMBlockBufferNoErr, let rawPtr else {
            return (out, isKeyFrame)
        }

        let bytes = UnsafeRawPointer(rawPtr).assumingMemoryBound(to: UInt8.self)
        var offset = 0
        while offset + 4 <= totalLength {
            let naluLen =
                (Int(bytes[offset]) << 24)
                | (Int(bytes[offset + 1]) << 16)
                | (Int(bytes[offset + 2]) << 8)
                | Int(bytes[offset + 3])
            offset += 4
            guard naluLen > 0, offset + naluLen <= totalLength else { break }
            out.append(contentsOf: startCode)
            out.append(bytes.advanced(by: offset), count: naluLen)
            offset += naluLen
        }
        return (out, isKeyFrame)
    }

    @Test("Real VideoToolbox hardware decode for HEVC (H.265) outputs zero-copy 420f IOSurface frames and handles dynamic resize")
    func realHardwareVideoToolboxHEVCDecodeAndResize() throws {
        let frames640 = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 640, height: 360, frameCount: 4)
        let frames1280 = try encodeSyntheticAnnexBFrames(codec: .hevc, width: 1280, height: 720, frameCount: 3)
        #expect(frames640.count == 4)
        #expect(frames1280.count == 3)

        weak var weakSource: NetworkVideoSource?
        autoreleasepool {
            let source = NetworkVideoSource(streamId: 0, codec: .hevc, sourceName: "Test HEVC")
            weakSource = source

            let lock = NSLock()
            var decodedDims: [VideoDimensions] = []
            var all420f = true
            var allIOSurface = true
            var needIdrTriggered = false

            source.onNeedKeyFrame = { _ in
                lock.lock()
                needIdrTriggered = true
                lock.unlock()
            }
            source.onFrame = { frame in
                let fmt = CVPixelBufferGetPixelFormatType(frame.pixelBuffer)
                let hasSurface = CVPixelBufferGetIOSurface(frame.pixelBuffer) != nil
                lock.lock()
                decodedDims.append(frame.dimensions)
                if fmt != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange {
                    all420f = false
                }
                if !hasSurface {
                    allIOSurface = false
                }
                lock.unlock()
            }

            source.start()

            // Feeding a non-IDR slice before parameter sets arrive must trigger onNeedKeyFrame.
            let orphanSlice = Data([0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xAA, 0xBB])
            source.pushAccessUnit(orphanSlice, ptsUs: 0, isIdr: false)
            source.flushAndWait()
            #expect(needIdrTriggered == true)

            // Push 4 HEVC 640x360 frames.
            for f in frames640 {
                source.pushAccessUnit(f.data, ptsUs: f.ptsUs, isIdr: f.isIdr)
            }
            source.flushAndWait()

            // Seamlessly switch to 1280x720 HEVC parameter sets without recreating NetworkVideoSource.
            for f in frames1280 {
                source.pushAccessUnit(f.data, ptsUs: f.ptsUs + 100_000, isIdr: f.isIdr)
            }
            source.flushAndWait()

            lock.lock()
            let count = decodedDims.count
            let has640 = decodedDims.contains(VideoDimensions(width: 640, height: 360))
            let has1280 = decodedDims.contains(VideoDimensions(width: 1280, height: 720))
            lock.unlock()

            #expect(count == frames640.count + frames1280.count)
            #expect(has640)
            #expect(has1280)
            #expect(all420f == true)
            #expect(allIOSurface == true)

            source.stop()
        }
        #expect(weakSource == nil)
    }

    @Test("Real VideoToolbox hardware decode for H.264 outputs zero-copy 420f IOSurface frames without leaks")
    func realHardwareVideoToolboxH264Decode() throws {
        let frames = try encodeSyntheticAnnexBFrames(codec: .h264, width: 960, height: 540, frameCount: 4)
        #expect(frames.count == 4)

        weak var weakSource: NetworkVideoSource?
        autoreleasepool {
            let source = NetworkVideoSource(streamId: 2, codec: .h264, sourceName: "Test H.264")
            weakSource = source

            let lock = NSLock()
            var decodedCount = 0
            var all420f = true
            var allIOSurface = true
            var lastDims: VideoDimensions?

            source.onFrame = { frame in
                let fmt = CVPixelBufferGetPixelFormatType(frame.pixelBuffer)
                let hasSurface = CVPixelBufferGetIOSurface(frame.pixelBuffer) != nil
                lock.lock()
                decodedCount += 1
                lastDims = frame.dimensions
                if fmt != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange {
                    all420f = false
                }
                if !hasSurface {
                    allIOSurface = false
                }
                lock.unlock()
            }

            source.start()
            for f in frames {
                source.pushAccessUnit(f.data, ptsUs: f.ptsUs, isIdr: f.isIdr)
            }
            source.flushAndWait()

            #expect(decodedCount == frames.count)
            #expect(lastDims == VideoDimensions(width: 960, height: 540))
            #expect(all420f == true)
            #expect(allIOSurface == true)
            if case let .active(dims, _, fmt) = source.currentSignalState {
                #expect(dims == VideoDimensions(width: 960, height: 540))
                #expect(fmt.contains("H.264"))
                #expect(fmt.contains("420f"))
            } else {
                Issue.record("Expected active signal state after H.264 decode, got \(source.currentSignalState)")
            }

            source.stop()
        }
        #expect(weakSource == nil)
    }
}
