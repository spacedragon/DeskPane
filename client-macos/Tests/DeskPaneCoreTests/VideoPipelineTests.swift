import CoreGraphics
import CoreMedia
import CoreVideo
@testable import DeskPaneCore
import Foundation
import Testing

@Suite("Video Pipeline & NV12 Source")
struct VideoPipelineTests {
    @Test("BoundedFrameSlot drops older unconsumed frames")
    func boundedFrameSlotDropsOlderFrames() {
        let slot = BoundedFrameSlot<Int>()
        #expect(slot.push(1) == false)
        #expect(slot.push(2) == true)
        #expect(slot.push(3) == true)
        #expect(slot.droppedCount == 2)
        #expect(slot.takeLatest() == 3)
        #expect(slot.takeLatest() == nil)
    }

    @Test("Synthetic NV12 video source emits 60fps CVPixelBuffers and transitions on signal loss")
    func syntheticNV12VideoSourceEmitsFramesAndHandlesSignalLoss() {
        let source = TestPatternVideoSource(
            dimensions: VideoDimensions(width: 640, height: 360),
            targetFPS: 60.0
        )

        let framesSem = DispatchSemaphore(value: 0)
        let lostSem = DispatchSemaphore(value: 0)
        var frameCount = 0
        var pixelFormat: OSType = 0
        var lastSeq: UInt64 = 0

        source.onFrame = { frame in
            frameCount += 1
            pixelFormat = CVPixelBufferGetPixelFormatType(frame.pixelBuffer)
            #expect(frame.sequence > lastSeq)
            lastSeq = frame.sequence
            if frameCount == 5 {
                framesSem.signal()
            }
        }

        source.onSignalStateChange = { state in
            if case .signalLost = state {
                lostSem.signal()
            }
        }

        source.start()
        #expect(framesSem.wait(timeout: .now() + 2.0) == .success)
        #expect(pixelFormat == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)

        source.simulateSignalLoss(reason: "HDMI unplugged")
        #expect(lostSem.wait(timeout: .now() + 1.0) == .success)
        source.stop()
    }

    @Test("TestPatternVideoSource and CaptureVideoSource support optional 420f Full-Range output for GPUI zero-copy")
    func fullRange420fOutputPixelFormatSupport() {
        let captureDefault = CaptureVideoSource(deviceId: "mock-default", deviceName: "Mock")
        #expect(captureDefault.outputPixelFormat == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)

        let captureFull = CaptureVideoSource(
            deviceId: "mock-full",
            deviceName: "Mock",
            outputPixelFormat: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        )
        #expect(captureFull.outputPixelFormat == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange)

        let source = TestPatternVideoSource(
            dimensions: VideoDimensions(width: 640, height: 360),
            targetFPS: 60.0,
            outputPixelFormat: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        )
        let sem = DispatchSemaphore(value: 0)
        var capturedFormat: OSType = 0
        var hasIOSurface = false
        source.onFrame = { frame in
            if capturedFormat == 0 {
                capturedFormat = CVPixelBufferGetPixelFormatType(frame.pixelBuffer)
                hasIOSurface = CVPixelBufferGetIOSurface(frame.pixelBuffer) != nil
                sem.signal()
            }
        }
        source.start()
        #expect(sem.wait(timeout: .now() + 2.0) == .success)
        #expect(capturedFormat == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange)
        #expect(hasIOSurface == true)
        source.stop()
    }

    @Test("CaptureVideoSource deinit and rapid stop/switch lifecycle never triggers objc_initWeak SIGABRT")
    func captureVideoSourceDeinitAndRapidSwitchIsSafe() {
        // 1. Direct deinit without calling stop() (previously crashed via deinit -> stop() -> [weak self]).
        weak var weakUnstarted: CaptureVideoSource?
        autoreleasepool {
            let source = CaptureVideoSource(deviceId: "nonexistent-uvc-device-1", deviceName: "Mock UVC Card")
            weakUnstarted = source
        }
        #expect(weakUnstarted == nil)

        // 2. Simulates PreviewWindowController.selectVideoDevice rapid switching:
        //    start -> detach callbacks -> stop -> immediately replace & deallocate.
        for i in 0..<15 {
            weak var weakCapture: CaptureVideoSource?
            weak var weakPattern: TestPatternVideoSource?
            var captureQueue: DispatchQueue?
            var patternQueue: DispatchQueue?
            autoreleasepool {
                var active: VideoSource? = CaptureVideoSource(
                    deviceId: "nonexistent-uvc-device-\(i)",
                    deviceName: "LCC5046B"
                )
                if let capture = active as? CaptureVideoSource {
                    weakCapture = capture
                    captureQueue = capture.testingCaptureQueue
                }
                active?.onFrame = { _ in }
                active?.onSignalStateChange = { _ in }
                active?.start()

                if i % 3 == 0 {
                    // Let captureQueue begin processing on some iterations before switching.
                    Thread.sleep(forTimeInterval: 0.005)
                }

                // Switch to TestPatternVideoSource
                active?.onFrame = nil
                active?.onSignalStateChange = nil
                active?.stop()
                active = nil

                do {
                    let pattern = TestPatternVideoSource(
                        dimensions: VideoDimensions(width: 320, height: 180),
                        targetFPS: 60.0
                    )
                    patternQueue = pattern.testingQueue
                    weakPattern = pattern
                    active = pattern
                }
                active?.start()

                // Switch away from TestPatternVideoSource
                active?.onFrame = nil
                active?.onSignalStateChange = nil
                active?.stop()
                active = nil
            }
            // Deterministically drain both serial queues (a second barrier also drains any
            // stopSession/timer cleanup enqueued by `deinit` if the final strong reference
            // dropped on the background queue) before asserting deallocation.
            captureQueue?.sync {}
            captureQueue?.sync {}
            patternQueue?.sync {}
            patternQueue?.sync {}
            #expect(weakCapture == nil)
            #expect(weakPattern == nil)
        }

        // 3. Deallocate a started CaptureVideoSource without calling stop() explicitly.
        weak var weakStarted: CaptureVideoSource?
        var startedQueue: DispatchQueue?
        autoreleasepool {
            let source = CaptureVideoSource(deviceId: "nonexistent-uvc-device-nostop", deviceName: "Mock UVC")
            startedQueue = source.testingCaptureQueue
            weakStarted = source
            source.start()
        }
        startedQueue?.sync {}
        startedQueue?.sync {}
        #expect(weakStarted == nil)

        // 4. Verify HostConnection deinit without explicit disconnect() is also clean.
        weak var weakConn: HostConnection?
        autoreleasepool {
            let conn = HostConnection()
            weakConn = conn
        }
        #expect(weakConn == nil)
    }

    @Test("CaptureVideoSource selects exact discrete hardware CMTime for UVC cards like 1000000/60000240")
    func selectFrameRateConfigurationPreservesDiscreteHardwareCMTime() {
        // Real-world UVC capture card (e.g. LCC5046B): discrete 1000000/60000240 (~60.00024 fps).
        let discrete60 = CMTime(value: 1_000_000, timescale: 60_000_240)
        let discrete30 = CMTime(value: 1_000_000, timescale: 30_000_120)
        let discrete120 = CMTime(value: 1_000_000, timescale: 120_000_480)

        let ranges = [
            FrameRateRangeDescriptor(
                minFrameRate: 30.00012,
                maxFrameRate: 30.00012,
                minFrameDuration: discrete30,
                maxFrameDuration: discrete30
            ),
            FrameRateRangeDescriptor(
                minFrameRate: 60.00024,
                maxFrameRate: 60.00024,
                minFrameDuration: discrete60,
                maxFrameDuration: discrete60
            ),
            FrameRateRangeDescriptor(
                minFrameRate: 120.00048,
                maxFrameRate: 120.00048,
                minFrameDuration: discrete120,
                maxFrameDuration: discrete120
            )
        ]

        let selected = CaptureVideoSource.selectFrameRateConfiguration(from: ranges)
        #expect(selected != nil)
        guard let selected else { return }

        #expect(selected.rangeIndex == 1)
        #expect(selected.frameDuration.value == 1_000_000)
        #expect(selected.frameDuration.timescale == 60_000_240)
        // Must NOT synthesize 1/60, which falls outside [1000000/60000240, 1000000/60000240].
        #expect(CMTimeCompare(selected.frameDuration, CMTime(value: 1, timescale: 60)) != 0)
        #expect(CMTimeCompare(selected.frameDuration, ranges[1].minFrameDuration) >= 0)
        #expect(CMTimeCompare(selected.frameDuration, ranges[1].maxFrameDuration) <= 0)
        #expect(abs(selected.nominalFPS - 60.00024) < 0.001)
    }

    @Test("CaptureVideoSource handles NTSC 59.94/29.97, continuous ranges, and empty/invalid ranges safely")
    func selectFrameRateConfigurationHandlesEdgeCases() {
        // NTSC 59.94 fps (1001/60000)
        let ntsc5994 = CMTime(value: 1001, timescale: 60_000)
        let ntscRange = FrameRateRangeDescriptor(
            minFrameRate: 59.94005994,
            maxFrameRate: 59.94005994,
            minFrameDuration: ntsc5994,
            maxFrameDuration: ntsc5994
        )
        let ntscSelected = CaptureVideoSource.selectFrameRateConfiguration(from: [ntscRange])
        #expect(ntscSelected?.rangeIndex == 0)
        #expect(ntscSelected?.frameDuration.value == 1001)
        #expect(ntscSelected?.frameDuration.timescale == 60_000)

        // Continuous range (e.g. FaceTime HD Camera 15..30 fps)
        let continuous = FrameRateRangeDescriptor(
            minFrameRate: 15.0,
            maxFrameRate: 30.0,
            minFrameDuration: CMTime(value: 1, timescale: 30),
            maxFrameDuration: CMTime(value: 1, timescale: 15)
        )
        let contSelected = CaptureVideoSource.selectFrameRateConfiguration(from: [continuous])
        #expect(contSelected?.rangeIndex == 0)
        #expect(contSelected?.frameDuration == continuous.minFrameDuration)
        if let dur = contSelected?.frameDuration {
            #expect(CMTimeCompare(dur, continuous.minFrameDuration) >= 0)
            #expect(CMTimeCompare(dur, continuous.maxFrameDuration) <= 0)
        }

        // Empty range list returns nil instead of fabricating a synthetic CMTime.
        #expect(CaptureVideoSource.selectFrameRateConfiguration(from: []) == nil)

        // Invalid / malformed ranges are skipped; valid range retains original index.
        let malformed = FrameRateRangeDescriptor(
            minFrameRate: 60.0,
            maxFrameRate: 60.0,
            minFrameDuration: .invalid,
            maxFrameDuration: .invalid
        )
        let inverted = FrameRateRangeDescriptor(
            minFrameRate: 60.0,
            maxFrameRate: 60.0,
            minFrameDuration: CMTime(value: 1, timescale: 15),
            maxFrameDuration: CMTime(value: 1, timescale: 60)
        )
        let ntsc2997 = CMTime(value: 1001, timescale: 30_000)
        let valid2997 = FrameRateRangeDescriptor(
            minFrameRate: 29.97,
            maxFrameRate: 29.97,
            minFrameDuration: ntsc2997,
            maxFrameDuration: ntsc2997
        )
        #expect(CaptureVideoSource.selectFrameRateConfiguration(from: [malformed, inverted]) == nil)

        let mixedSelected = CaptureVideoSource.selectFrameRateConfiguration(
            from: [malformed, inverted, valid2997]
        )
        #expect(mixedSelected?.rangeIndex == 2)
        #expect(mixedSelected?.frameDuration.value == 1001)
        #expect(mixedSelected?.frameDuration.timescale == 30_000)
    }

    // MARK: - Helper

    private func makeNV12PixelBuffer(width: Int, height: Int) -> CVPixelBuffer? {
        var pb: CVPixelBuffer?
        let attrs: [CFString: Any] = [
            kCVPixelBufferIOSurfacePropertiesKey: [:]
        ]
        let status = CVPixelBufferCreate(
            kCFAllocatorDefault,
            width,
            height,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            attrs as CFDictionary,
            &pb
        )
        guard status == kCVReturnSuccess else { return nil }
        return pb
    }

    // MARK: - VideoSampleBufferBuilder / -12743 Regression Tests

    @Test("VideoSampleBufferBuilder rebuilds CMVideoFormatDescription when frame 1 has SD tags and frame 2+ omit them (0 -12743 failures)")
    func sampleBufferBuilderPreventsInvalidMediaFormatDrops() {
        let dims = VideoDimensions(width: 1920, height: 1080)
        guard let frame1 = makeNV12PixelBuffer(width: dims.width, height: dims.height) else {
            Issue.record("Failed to allocate frame 1 CVPixelBuffer")
            return
        }

        // Simulate LCC5046B frame 1: SD ITU_R_601_4 / SMPTE_C / Composite NTSC attachments.
        CVBufferSetAttachment(frame1, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4, .shouldPropagate)
        CVBufferSetAttachment(frame1, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_SMPTE_C, .shouldPropagate)
        CVBufferSetAttachment(frame1, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_SMPTE_240M_1995, .shouldPropagate)
        if let srgb = CGColorSpace(name: CGColorSpace.sRGB) {
            CVBufferSetAttachment(frame1, kCVImageBufferCGColorSpaceKey, srgb, .shouldPropagate)
        }

        // Simulate LCC5046B frames 2..10: same 1920x1080 NV12 dimensions, but missing color attachments.
        var subsequentFrames: [CVPixelBuffer] = []
        for _ in 0..<9 {
            guard let pb = makeNV12PixelBuffer(width: dims.width, height: dims.height) else {
                Issue.record("Failed to allocate subsequent CVPixelBuffer")
                return
            }
            subsequentFrames.append(pb)
        }

        // Confirm the underlying CoreMedia mismatch that previously caused silent -12743 drops.
        var rawDesc1: CMVideoFormatDescription?
        let rawStatus = CMVideoFormatDescriptionCreateForImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: frame1,
            formatDescriptionOut: &rawDesc1
        )
        #expect(rawStatus == noErr)
        if let rawDesc1 {
            #expect(CMVideoFormatDescriptionMatchesImageBuffer(rawDesc1, imageBuffer: subsequentFrames[0]) == false)
        }

        // Now exercise VideoSampleBufferBuilder across frame 1 + frames 2..10.
        var builder = VideoSampleBufferBuilder()
        var failures = 0

        if case let .failure(err) = builder.makeSampleBuffer(for: frame1, dimensions: dims) {
            failures += 1
            Issue.record("Frame 1 failed unexpectedly with OSStatus \(err)")
        }
        #expect(builder.formatRebuildCount == 1)

        for (idx, pb) in subsequentFrames.enumerated() {
            if case let .failure(err) = builder.makeSampleBuffer(for: pb, dimensions: dims) {
                failures += 1
                Issue.record("Frame \(idx + 2) failed unexpectedly with OSStatus \(err)")
            }
        }

        #expect(failures == 0)
        // Rebuilt once for frame 1 and once for frame 2 when attachments changed, then reused for frames 3..10.
        #expect(builder.formatRebuildCount == 2)

        // reset() clears cached formatDescription and lastDimensions.
        builder.reset()
        #expect(builder.formatDescription == nil)
        #expect(builder.lastDimensions == nil)

        if case let .failure(err) = builder.makeSampleBuffer(for: subsequentFrames[0], dimensions: dims) {
            Issue.record("Post-reset frame failed unexpectedly with OSStatus \(err)")
        }
        #expect(builder.formatRebuildCount == 3)
    }

    // MARK: - selectBestFormat Scoring Tests

    @Test("selectBestFormat ranks 1080p60/4K60 non-NV12 above lower-res NV12, prefers 16:9 over 1:1, and preserves discrete 60fps CMTime")
    func selectBestFormatScoringRules() {
        let discrete60 = CMTime(value: 1_000_000, timescale: 60_000_240)
        let discrete30 = CMTime(value: 1_000_000, timescale: 30_000_030)
        let discrete25 = CMTime(value: 1_000_000, timescale: 25_000_000)

        let range60 = FrameRateRangeDescriptor(
            minFrameRate: 60.00024,
            maxFrameRate: 60.00024,
            minFrameDuration: discrete60,
            maxFrameDuration: discrete60
        )
        let range30 = FrameRateRangeDescriptor(
            minFrameRate: 30.00003,
            maxFrameRate: 30.00003,
            minFrameDuration: discrete30,
            maxFrameDuration: discrete30
        )
        let range25 = FrameRateRangeDescriptor(
            minFrameRate: 25.0,
            maxFrameRate: 25.0,
            minFrameDuration: discrete25,
            maxFrameDuration: discrete25
        )

        // 1. 1080p60 YUY2 / MJPEG must beat 720p60 NV12 and 640x480@60 NV12.
        let formats1080NonNV12 = [
            CaptureFormatDescriptor(
                width: 640,
                height: 480,
                mediaSubType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                frameRateRanges: [range60]
            ),
            CaptureFormatDescriptor(
                width: 1280,
                height: 720,
                mediaSubType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                frameRateRanges: [range60]
            ),
            CaptureFormatDescriptor(
                width: 1920,
                height: 1080,
                mediaSubType: kCVPixelFormatType_422YpCbCr8_yuvs,
                frameRateRanges: [range60, range30]
            )
        ]
        let pick1080 = CaptureVideoSource.selectBestFormatDescriptor(from: formats1080NonNV12)
        #expect(pick1080?.formatIndex == 2)
        #expect(pick1080?.frameRateConfiguration?.frameDuration == discrete60)

        // 2. 4K60 MJPEG must beat 1080p60 NV12.
        let formats4KNonNV12 = [
            CaptureFormatDescriptor(
                width: 1920,
                height: 1080,
                mediaSubType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                frameRateRanges: [range60]
            ),
            CaptureFormatDescriptor(
                width: 3840,
                height: 2160,
                mediaSubType: kCMVideoCodecType_JPEG_OpenDML,
                frameRateRanges: [range60, range30]
            )
        ]
        let pick4K = CaptureVideoSource.selectBestFormatDescriptor(from: formats4KNonNV12)
        #expect(pick4K?.formatIndex == 1)
        #expect(pick4K?.frameRateConfiguration?.frameDuration == discrete60)

        // 3. 16:9 1920x1080 must beat 1:1 1552x1552 and 4:3 1760x1328 (FaceTime HD Camera formats).
        let cont30 = FrameRateRangeDescriptor(
            minFrameRate: 15.0,
            maxFrameRate: 30.0,
            minFrameDuration: CMTime(value: 1, timescale: 30),
            maxFrameDuration: CMTime(value: 1, timescale: 15)
        )
        let faceTimeFormats = [
            CaptureFormatDescriptor(
                width: 1552,
                height: 1552,
                mediaSubType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                frameRateRanges: [cont30]
            ),
            CaptureFormatDescriptor(
                width: 1760,
                height: 1328,
                mediaSubType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                frameRateRanges: [cont30]
            ),
            CaptureFormatDescriptor(
                width: 1920,
                height: 1080,
                mediaSubType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                frameRateRanges: [cont30]
            )
        ]
        let pickFaceTime = CaptureVideoSource.selectBestFormatDescriptor(from: faceTimeFormats)
        #expect(pickFaceTime?.formatIndex == 2)

        // 4. LCC5046B-like table: selects 1920x1080 @ 60fps preserving exact discrete 1000000/60000240.
        let lccFormats = [
            CaptureFormatDescriptor(
                width: 1280,
                height: 720,
                mediaSubType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                frameRateRanges: [range60, range30, range25]
            ),
            CaptureFormatDescriptor(
                width: 1920,
                height: 1080,
                mediaSubType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                frameRateRanges: [range25, range30, range60]
            )
        ]
        let pickLCC = CaptureVideoSource.selectBestFormatDescriptor(from: lccFormats)
        #expect(pickLCC?.formatIndex == 1)
        #expect(pickLCC?.frameRateConfiguration?.frameDuration.value == 1_000_000)
        #expect(pickLCC?.frameRateConfiguration?.frameDuration.timescale == 60_000_240)
    }

    // MARK: - Device Priority Ordering & Hot-Plug Policy Tests

    @Test("CaptureVideoSource.sortDevices prioritizes external capture cards ahead of built-in cameras and test pattern last")
    func sortDevicesPrioritizesExternalOverBuiltInAndTestPattern() {
        let testPattern = VideoDeviceDescriptor(
            id: TestPatternVideoSource.deviceId,
            name: "Synthetic 4K60 NV12 Test Pattern",
            supports4K60NV12: true,
            isTestPattern: true,
            kind: .testPattern
        )
        let builtIn = VideoDeviceDescriptor(
            id: "builtin-facetime",
            name: "FaceTime HD Camera",
            supports4K60NV12: false,
            isTestPattern: false,
            kind: .builtIn
        )
        let external1080 = VideoDeviceDescriptor(
            id: "uvc-lcc5046b",
            name: "LCC5046B",
            supports4K60NV12: false,
            isTestPattern: false,
            kind: .external
        )
        let external4K = VideoDeviceDescriptor(
            id: "uvc-elgato4k",
            name: "Cam Link 4K",
            supports4K60NV12: true,
            isTestPattern: false,
            kind: .external
        )

        let sorted = CaptureVideoSource.sortDevices([testPattern, builtIn, external1080, external4K])
        #expect(sorted.map(\.id) == ["uvc-elgato4k", "uvc-lcc5046b", "builtin-facetime", TestPatternVideoSource.deviceId])

        let appDevices = CaptureVideoSource.listDevices()
        #expect(appDevices.contains { $0.isTestPattern } == CommandLine.arguments.contains("--test"))

        // Also verify live listDevices() invariants: external before built-in, test pattern last.
        let live = CaptureVideoSource.listDevices(includeTestPattern: true)
        #expect(live.last?.isTestPattern == true)
        let kinds = live.map(\.kind.rawValue)
        #expect(kinds == kinds.sorted())
    }

    @Test("Hot-plug selection policy keeps active external card, auto-switches to newly plugged external card, and recovers on unplug")
    func hotPlugSelectionPolicy() {
        let external1 = VideoDeviceDescriptor(
            id: "uvc-lcc5046b",
            name: "LCC5046B",
            supports4K60NV12: false,
            isTestPattern: false,
            kind: .external
        )
        let external2 = VideoDeviceDescriptor(
            id: "uvc-backup",
            name: "HDMI Capture 2",
            supports4K60NV12: false,
            isTestPattern: false,
            kind: .external
        )
        let builtIn = VideoDeviceDescriptor(
            id: "builtin-facetime",
            name: "FaceTime HD Camera",
            supports4K60NV12: false,
            isTestPattern: false,
            kind: .builtIn
        )
        let testPattern = VideoDeviceDescriptor(
            id: TestPatternVideoSource.deviceId,
            name: "Synthetic 4K60 NV12 Test Pattern",
            supports4K60NV12: true,
            isTestPattern: true,
            kind: .testPattern
        )

        // Initial load chooses index 0 (external card).
        #expect(
            CaptureVideoSource.resolveHotPlugSelection(
                previousDevices: [],
                newDevices: [external1, builtIn, testPattern],
                currentDeviceId: nil
            ) == .switchTo(index: 0)
        )

        // Active external card stays online when a second external card arrives -> keep active stream.
        #expect(
            CaptureVideoSource.resolveHotPlugSelection(
                previousDevices: [external1, builtIn, testPattern],
                newDevices: [external2, external1, builtIn, testPattern],
                currentDeviceId: external1.id
            ) == .keepCurrent(index: 1)
        )

        // Built-in camera active, new external capture card plugged in -> auto-switch to external card.
        #expect(
            CaptureVideoSource.resolveHotPlugSelection(
                previousDevices: [builtIn, testPattern],
                newDevices: [external1, builtIn, testPattern],
                currentDeviceId: builtIn.id
            ) == .switchTo(index: 0)
        )

        // Test pattern active, new external capture card plugged in -> auto-switch to external card.
        #expect(
            CaptureVideoSource.resolveHotPlugSelection(
                previousDevices: [testPattern],
                newDevices: [external1, testPattern],
                currentDeviceId: testPattern.id
            ) == .switchTo(index: 0)
        )

        // Active external card unplugged -> switch safely to next available device (index 0).
        #expect(
            CaptureVideoSource.resolveHotPlugSelection(
                previousDevices: [external1, builtIn, testPattern],
                newDevices: [builtIn, testPattern],
                currentDeviceId: external1.id
            ) == .switchTo(index: 0)
        )
    }

    // MARK: - HD BT.709 Color Attachment Normalization Tests

    @Test("HD >= 1280x720 frames normalize missing or SD-mislabeled attachments to BT.709 while preserving SD and HDR frames")
    func hdColorAttachmentNormalization() {
        // 1. Missing attachments on 1920x1080 -> normalized to BT.709.
        guard let hdMissing = makeNV12PixelBuffer(width: 1920, height: 1080) else {
            Issue.record("Failed to allocate HD missing buffer")
            return
        }
        #expect(CaptureVideoSource.normalizeHDColorAttachmentsIfNeeded(hdMissing) == true)
        #expect(
            (CVBufferCopyAttachment(hdMissing, kCVImageBufferYCbCrMatrixKey, nil) as? String)
                == (kCVImageBufferYCbCrMatrix_ITU_R_709_2 as String)
        )
        #expect(
            (CVBufferCopyAttachment(hdMissing, kCVImageBufferColorPrimariesKey, nil) as? String)
                == (kCVImageBufferColorPrimaries_ITU_R_709_2 as String)
        )
        #expect(
            (CVBufferCopyAttachment(hdMissing, kCVImageBufferTransferFunctionKey, nil) as? String)
                == (kCVImageBufferTransferFunction_ITU_R_709_2 as String)
        )
        // Second call is a fast no-op.
        #expect(CaptureVideoSource.normalizeHDColorAttachmentsIfNeeded(hdMissing) == false)

        // 2. SD-mislabeled attachments + conflicting CGColorSpace on 1920x1080 -> normalized to BT.709, CGColorSpace removed.
        guard let hdSDTagged = makeNV12PixelBuffer(width: 1920, height: 1080) else {
            Issue.record("Failed to allocate HD SD-tagged buffer")
            return
        }
        CVBufferSetAttachment(hdSDTagged, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4, .shouldPropagate)
        CVBufferSetAttachment(hdSDTagged, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_SMPTE_C, .shouldPropagate)
        CVBufferSetAttachment(hdSDTagged, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_SMPTE_240M_1995, .shouldPropagate)
        if let ntscLike = CGColorSpace(name: CGColorSpace.sRGB) {
            CVBufferSetAttachment(hdSDTagged, kCVImageBufferCGColorSpaceKey, ntscLike, .shouldPropagate)
        }

        #expect(CaptureVideoSource.normalizeHDColorAttachmentsIfNeeded(hdSDTagged) == true)
        #expect(
            (CVBufferCopyAttachment(hdSDTagged, kCVImageBufferYCbCrMatrixKey, nil) as? String)
                == (kCVImageBufferYCbCrMatrix_ITU_R_709_2 as String)
        )
        #expect(
            (CVBufferCopyAttachment(hdSDTagged, kCVImageBufferColorPrimariesKey, nil) as? String)
                == (kCVImageBufferColorPrimaries_ITU_R_709_2 as String)
        )
        #expect(
            (CVBufferCopyAttachment(hdSDTagged, kCVImageBufferTransferFunctionKey, nil) as? String)
                == (kCVImageBufferTransferFunction_ITU_R_709_2 as String)
        )
        #expect(CVBufferCopyAttachment(hdSDTagged, kCVImageBufferCGColorSpaceKey, nil) == nil)

        // After normalizing both frame 1 (SD-tagged) and frame 2 (missing), their format descriptions match!
        var descAfterNorm: CMVideoFormatDescription?
        let descStatus = CMVideoFormatDescriptionCreateForImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: hdSDTagged,
            formatDescriptionOut: &descAfterNorm
        )
        #expect(descStatus == noErr)
        if let descAfterNorm {
            #expect(CMVideoFormatDescriptionMatchesImageBuffer(descAfterNorm, imageBuffer: hdMissing) == true)
        }

        // 3. SD frame (640x480) must NOT be modified.
        guard let sdFrame = makeNV12PixelBuffer(width: 640, height: 480) else {
            Issue.record("Failed to allocate SD buffer")
            return
        }
        CVBufferSetAttachment(sdFrame, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4, .shouldPropagate)
        CVBufferSetAttachment(sdFrame, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_SMPTE_C, .shouldPropagate)
        #expect(CaptureVideoSource.normalizeHDColorAttachmentsIfNeeded(sdFrame) == false)
        #expect(
            (CVBufferCopyAttachment(sdFrame, kCVImageBufferYCbCrMatrixKey, nil) as? String)
                == (kCVImageBufferYCbCrMatrix_ITU_R_601_4 as String)
        )

        // 4. HDR / BT.2020 frame (3840x2160) must NOT be overwritten to BT.709.
        guard let hdrFrame = makeNV12PixelBuffer(width: 3840, height: 2160) else {
            Issue.record("Failed to allocate HDR buffer")
            return
        }
        CVBufferSetAttachment(hdrFrame, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_2020, .shouldPropagate)
        CVBufferSetAttachment(hdrFrame, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_2020, .shouldPropagate)
        CVBufferSetAttachment(hdrFrame, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ, .shouldPropagate)
        #expect(CaptureVideoSource.normalizeHDColorAttachmentsIfNeeded(hdrFrame) == false)
        #expect(
            (CVBufferCopyAttachment(hdrFrame, kCVImageBufferYCbCrMatrixKey, nil) as? String)
                == (kCVImageBufferYCbCrMatrix_ITU_R_2020 as String)
        )
    }
}
