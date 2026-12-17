import CoreAudio
@testable import DeskPaneCore
import Foundation
import Testing

// MARK: - Test Doubles

private final class MockAudioDeviceProvider: AudioDeviceProviding {
    private let lock = NSLock()
    private var _devices: [AudioDeviceDescriptor]
    private var _defaultOutputID: AudioDeviceID?

    init(devices: [AudioDeviceDescriptor], defaultOutputID: AudioDeviceID?) {
        self._devices = devices
        self._defaultOutputID = defaultOutputID
    }

    func update(devices: [AudioDeviceDescriptor]? = nil, defaultOutputID: AudioDeviceID?? = nil) {
        lock.lock()
        if let devices { _devices = devices }
        if let defaultOutputID { _defaultOutputID = defaultOutputID }
        lock.unlock()
    }

    func allDevices() -> [AudioDeviceDescriptor] {
        lock.lock()
        defer { lock.unlock() }
        return _devices
    }

    func defaultOutputDeviceID() -> AudioDeviceID? {
        lock.lock()
        defer { lock.unlock() }
        return _defaultOutputID
    }
}

private final class MockAudioPermissionAuthorizer: AudioPermissionAuthorizing {
    private let lock = NSLock()
    private var _status: AudioAuthorizationStatus
    private var _requestCount: Int = 0
    private var _nextGrantResult: Bool = true
    private var _pendingCompletion: ((Bool) -> Void)?
    private var _deferCompletion: Bool

    init(status: AudioAuthorizationStatus, nextGrantResult: Bool = true, deferCompletion: Bool = false) {
        self._status = status
        self._nextGrantResult = nextGrantResult
        self._deferCompletion = deferCompletion
    }

    var requestCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return _requestCount
    }

    func setStatus(_ status: AudioAuthorizationStatus) {
        lock.lock()
        _status = status
        lock.unlock()
    }

    func completePendingRequest(granted: Bool) {
        lock.lock()
        _status = granted ? .authorized : .denied
        let completion = _pendingCompletion
        _pendingCompletion = nil
        lock.unlock()
        completion?(granted)
    }

    func authorizationStatus() -> AudioAuthorizationStatus {
        lock.lock()
        defer { lock.unlock() }
        return _status
    }

    func requestAccess(completion: @escaping @Sendable (Bool) -> Void) {
        lock.lock()
        _requestCount += 1
        if _deferCompletion {
            _pendingCompletion = completion
            lock.unlock()
            return
        }
        let granted = _nextGrantResult
        _status = granted ? .authorized : .denied
        lock.unlock()
        completion(granted)
    }
}

private final class MockAudioPassthroughEngine: AudioPassthroughEngine {
    private let lock = NSLock()
    private var _isRunning = false
    private var _activeConfig: AudioEngineConfiguration?
    private var _volume: Float = 1.0
    private var _isMuted = false
    private var _onHardwareChange: ((AudioHardwareChangeEvent) -> Void)?
    private var _onEngineError: ((String) -> Void)?

    var startHistory: [AudioEngineConfiguration] {
        lock.lock()
        defer { lock.unlock() }
        return _startHistory
    }
    var stopCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return _stopCount
    }
    var monitoringActive: Bool {
        lock.lock()
        defer { lock.unlock() }
        return _monitoringActive
    }

    private var _startHistory: [AudioEngineConfiguration] = []
    private var _stopCount = 0
    private var _monitoringActive = false
    var nextStartError: Error?

    var isRunning: Bool {
        lock.lock()
        defer { lock.unlock() }
        return _isRunning
    }

    var activeConfiguration: AudioEngineConfiguration? {
        lock.lock()
        defer { lock.unlock() }
        return _activeConfig
    }

    var volume: Float {
        get {
            lock.lock()
            defer { lock.unlock() }
            return _volume
        }
        set {
            lock.lock()
            _volume = newValue
            lock.unlock()
        }
    }

    var isMuted: Bool {
        get {
            lock.lock()
            defer { lock.unlock() }
            return _isMuted
        }
        set {
            lock.lock()
            _isMuted = newValue
            lock.unlock()
        }
    }

    var onHardwareChange: ((AudioHardwareChangeEvent) -> Void)? {
        get {
            lock.lock()
            defer { lock.unlock() }
            return _onHardwareChange
        }
        set {
            lock.lock()
            _onHardwareChange = newValue
            lock.unlock()
        }
    }

    var onEngineError: ((String) -> Void)? {
        get {
            lock.lock()
            defer { lock.unlock() }
            return _onEngineError
        }
        set {
            lock.lock()
            _onEngineError = newValue
            lock.unlock()
        }
    }

    func startHardwareMonitoring() {
        lock.lock()
        _monitoringActive = true
        lock.unlock()
    }

    func stopHardwareMonitoring() {
        lock.lock()
        _monitoringActive = false
        lock.unlock()
    }

    func start(configuration: AudioEngineConfiguration) throws {
        lock.lock()
        if let err = nextStartError {
            lock.unlock()
            throw err
        }
        _isRunning = true
        _activeConfig = configuration
        _startHistory.append(configuration)
        lock.unlock()
    }

    func stop() {
        lock.lock()
        _isRunning = false
        _activeConfig = nil
        _stopCount += 1
        lock.unlock()
    }

    func currentTelemetry() -> AudioEngineTelemetry? {
        nil
    }

    func simulateHardwareChange(_ event: AudioHardwareChangeEvent) {
        onHardwareChange?(event)
    }
}

// MARK: - Test Fixtures

private enum AudioTestFixtures {
    static let lccVideo = VideoDeviceDescriptor(
        id: "0x14200000048d9335",
        name: "LCC5046B",
        supports4K60NV12: true,
        isTestPattern: false,
        kind: .external,
        modelID: "UVC Camera VendorID_1165 ProductID_37685",
        manufacturer: "ITE Tech. Inc."
    )

    static let builtInCamera = VideoDeviceDescriptor(
        id: "builtin-facetime",
        name: "FaceTime HD Camera",
        supports4K60NV12: false,
        isTestPattern: false,
        kind: .builtIn,
        modelID: "FaceTime HD Camera",
        manufacturer: "Apple Inc."
    )

    static let testPattern = VideoDeviceDescriptor(
        id: TestPatternVideoSource.deviceId,
        name: "Synthetic 4K60 NV12 Test Pattern",
        supports4K60NV12: true,
        isTestPattern: true,
        kind: .testPattern
    )

    static let lccAudioInput = AudioDeviceDescriptor(
        id: 101,
        uid: "AppleUSBAudioEngine:ITE:LCC5046B:048D:9335:2",
        modelUID: "LCC5046B:048D:9335",
        name: "LCC5046B",
        manufacturer: "ITE Tech. Inc.",
        transportType: .usb,
        inputChannels: 2,
        outputChannels: 0,
        nominalSampleRate: 48_000.0
    )

    static let builtInMic = AudioDeviceDescriptor(
        id: 102,
        uid: "BuiltInMicrophoneDevice",
        modelUID: "Digital Mic",
        name: "MacBook Pro Microphone",
        manufacturer: "Apple Inc.",
        transportType: .builtIn,
        inputChannels: 1,
        outputChannels: 0,
        nominalSampleRate: 48_000.0
    )

    static let usbHeadsetMic = AudioDeviceDescriptor(
        id: 103,
        uid: "USBHeadsetMic:1234:5678",
        modelUID: "Headset:1234:5678",
        name: "USB Headset",
        manufacturer: "Other Corp",
        transportType: .usb,
        inputChannels: 1,
        outputChannels: 2,
        nominalSampleRate: 48_000.0
    )

    static let dpMonitorOutput = AudioDeviceDescriptor(
        id: 201,
        uid: "AppleGFXHDAEngineOutputDP:PHL288P6L",
        modelUID: "PHL 288P6L",
        name: "PHL 288P6L",
        manufacturer: "Philips Consumer Electronics Company",
        transportType: .displayPort,
        inputChannels: 0,
        outputChannels: 2,
        nominalSampleRate: 48_000.0
    )

    static let macSpeakersOutput = AudioDeviceDescriptor(
        id: 202,
        uid: "BuiltInSpeakerDevice",
        modelUID: "Speaker",
        name: "MacBook Pro Speakers",
        manufacturer: "Apple Inc.",
        transportType: .builtIn,
        inputChannels: 0,
        outputChannels: 2,
        nominalSampleRate: 48_000.0
    )
}

// MARK: - AudioDeviceMatcher Tests

@Suite("Audio Device Matcher")
struct AudioDeviceMatcherTests {
    @Test("Matches LCC5046B capture card by exact USB VID/PID (1165/37685 -> 048D:9335)")
    func matchesLCC5046BByUSBVidPid() {
        let parsed = AudioDeviceMatcher.parseVideoModelID("UVC Camera VendorID_1165 ProductID_37685")
        #expect(parsed == USBVendorProductID(vendorID: 0x048D, productID: 0x9335))
        #expect(parsed?.hexColonString == "048D:9335")
        #expect(AudioDeviceMatcher.audioModelUID("LCC5046B:048D:9335", matches: parsed!) == true)
        #expect(AudioDeviceMatcher.audioModelUID("lcc5046b:048d:9335", matches: parsed!) == true)
        #expect(AudioDeviceMatcher.audioModelUID("Other:048D:93351", matches: parsed!) == false)

        let result = AudioDeviceMatcher.matchInput(
            selection: .auto,
            activeVideoDevice: AudioTestFixtures.lccVideo,
            availableInputs: [
                AudioTestFixtures.builtInMic,
                AudioTestFixtures.usbHeadsetMic,
                AudioTestFixtures.lccAudioInput
            ]
        )

        #expect(
            result == .matched(
                AudioTestFixtures.lccAudioInput,
                reason: .usbVendorProductID(USBVendorProductID(vendorID: 0x048D, productID: 0x9335))
            )
        )
    }

    @Test("Falls back to exact localizedName + manufacturer + USB transport when VID/PID is unavailable")
    func fallsBackToNameManufacturerUSBMatch() {
        let customCardVideo = VideoDeviceDescriptor(
            id: "ext-card-2",
            name: "Cam Link 4K",
            supports4K60NV12: true,
            isTestPattern: false,
            kind: .external,
            modelID: "UVC Generic Capture",
            manufacturer: "Elgato"
        )
        let matchingAudio = AudioDeviceDescriptor(
            id: 301,
            uid: "elgato-camlink-audio",
            modelUID: "CamLinkAudio",
            name: "Cam Link 4K",
            manufacturer: "Elgato",
            transportType: .usb,
            inputChannels: 2,
            outputChannels: 0,
            nominalSampleRate: 48_000.0
        )
        let wrongTransportAudio = AudioDeviceDescriptor(
            id: 302,
            uid: "fake-builtin-camlink",
            modelUID: "CamLinkAudio",
            name: "Cam Link 4K",
            manufacturer: "Elgato",
            transportType: .builtIn,
            inputChannels: 2,
            outputChannels: 0,
            nominalSampleRate: 48_000.0
        )

        let result = AudioDeviceMatcher.matchInput(
            selection: .auto,
            activeVideoDevice: customCardVideo,
            availableInputs: [AudioTestFixtures.builtInMic, wrongTransportAudio, matchingAudio]
        )
        #expect(result == .matched(matchingAudio, reason: .nameManufacturerUSB))
    }

    @Test("Auto mode pauses on Synthetic Test Pattern, built-in camera, or nil and NEVER captures Mac built-in mic")
    func autoModeNeverCapturesBuiltInMicOnNonCaptureSources() {
        let inputs = [AudioTestFixtures.builtInMic, AudioTestFixtures.lccAudioInput]

        #expect(
            AudioDeviceMatcher.matchInput(
                selection: .auto,
                activeVideoDevice: AudioTestFixtures.testPattern,
                availableInputs: inputs
            ) == .pausedNonCaptureVideoSource
        )
        #expect(
            AudioDeviceMatcher.matchInput(
                selection: .auto,
                activeVideoDevice: AudioTestFixtures.builtInCamera,
                availableInputs: inputs
            ) == .pausedNonCaptureVideoSource
        )
        #expect(
            AudioDeviceMatcher.matchInput(
                selection: .auto,
                activeVideoDevice: nil,
                availableInputs: inputs
            ) == .pausedNonCaptureVideoSource
        )

        // Even with an external video device whose audio is absent, Auto must NOT fall back to built-in mic.
        let unmatchedResult = AudioDeviceMatcher.matchInput(
            selection: .auto,
            activeVideoDevice: AudioTestFixtures.lccVideo,
            availableInputs: [AudioTestFixtures.builtInMic]
        )
        #expect(unmatchedResult == .noMatchingDevice)
    }

    @Test("Supports manual input override, Off mode, and output routing between DisplayPort and Speakers")
    func supportsManualOverrideOffAndOutputRouting() {
        let inputs = [AudioTestFixtures.builtInMic, AudioTestFixtures.lccAudioInput]

        #expect(
            AudioDeviceMatcher.matchInput(
                selection: .off,
                activeVideoDevice: AudioTestFixtures.lccVideo,
                availableInputs: inputs
            ) == .disabled
        )

        #expect(
            AudioDeviceMatcher.matchInput(
                selection: .device(uid: AudioTestFixtures.lccAudioInput.uid),
                activeVideoDevice: AudioTestFixtures.testPattern,
                availableInputs: inputs
            ) == .matched(AudioTestFixtures.lccAudioInput, reason: .manualSelection)
        )

        #expect(
            AudioDeviceMatcher.matchInput(
                selection: .device(uid: "missing-uid"),
                activeVideoDevice: AudioTestFixtures.lccVideo,
                availableInputs: inputs
            ) == .noMatchingDevice
        )

        let outputs = [AudioTestFixtures.dpMonitorOutput, AudioTestFixtures.macSpeakersOutput]
        #expect(
            AudioDeviceMatcher.resolveOutput(
                selection: .systemDefault,
                availableOutputs: outputs,
                defaultOutputDeviceID: AudioTestFixtures.dpMonitorOutput.id
            ) == AudioTestFixtures.dpMonitorOutput
        )
        #expect(
            AudioDeviceMatcher.resolveOutput(
                selection: .systemDefault,
                availableOutputs: outputs,
                defaultOutputDeviceID: AudioTestFixtures.macSpeakersOutput.id
            ) == AudioTestFixtures.macSpeakersOutput
        )
        #expect(
            AudioDeviceMatcher.resolveOutput(
                selection: .device(uid: AudioTestFixtures.macSpeakersOutput.uid),
                availableOutputs: outputs,
                defaultOutputDeviceID: AudioTestFixtures.dpMonitorOutput.id
            ) == AudioTestFixtures.macSpeakersOutput
        )
    }
}

// MARK: - SPSCAudioRingBuffer Tests

@Suite("SPSC Lock-Free Audio Ring Buffer")
struct SPSCAudioRingBufferTests {
    @Test("Preserves exact stereo frames across multiple ring wraparounds")
    func wraparoundPreservesExactStereoSamples() {
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 256,
            inputSampleRate: 48_000,
            outputSampleRate: 48_000,
            targetLatencyMs: 2.0,
            primingFrames: 0,
            driftCompensationEnabled: false,
            initialGain: 1.0,
            initialMuted: false,
            enableStartupFadeIn: false
        )

        let chunkFrames = 96
        var writeBuf = [Float](repeating: 0, count: chunkFrames * 2)
        var readBuf = [Float](repeating: 0, count: chunkFrames * 2)

        for iteration in 0..<12 {
            for f in 0..<chunkFrames {
                let sampleIndex = iteration * chunkFrames + f
                writeBuf[f * 2] = Float(sin(Double(sampleIndex) * 0.05)) * 0.8
                writeBuf[f * 2 + 1] = Float(cos(Double(sampleIndex) * 0.07)) * 0.6
            }

            let written = writeBuf.withUnsafeBufferPointer {
                ring.writeInterleavedStereo($0.baseAddress!, frameCount: chunkFrames)
            }
            #expect(written == chunkFrames)

            let read = readBuf.withUnsafeMutableBufferPointer {
                ring.readInterleavedStereo($0.baseAddress!, frameCount: chunkFrames)
            }
            #expect(read == chunkFrames)

            for i in 0..<(chunkFrames * 2) {
                #expect(abs(readBuf[i] - writeBuf[i]) < 1e-6)
            }
        }

        let stats = ring.stats()
        #expect(stats.underrunCount == 0)
        #expect(stats.overrunCount == 0)
        #expect(stats.availableFrames == 0)
    }

    @Test("Outputs silence on underrun and enforces high-water overrun protection")
    func underrunSilenceAndOverrunHighWaterProtection() {
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 1024,
            inputSampleRate: 48_000,
            outputSampleRate: 48_000,
            targetLatencyMs: 4.0, // ~192 frames
            maxFillFrames: 512,
            primingFrames: 0,
            driftCompensationEnabled: false,
            initialGain: 1.0,
            initialMuted: false,
            enableStartupFadeIn: false
        )

        // 1. Reading from an empty buffer outputs exact silence and records underrun.
        var outBuf = [Float](repeating: 0.99, count: 128 * 2)
        _ = outBuf.withUnsafeMutableBufferPointer {
            ring.readInterleavedStereo($0.baseAddress!, frameCount: 128)
        }
        #expect(outBuf.allSatisfy { $0 == 0.0 })
        #expect(ring.stats().underrunCount == 1)

        // 2. Writing past capacity triggers producer overrun without corrupting indices.
        let bigChunk = [Float](repeating: 0.5, count: 1200 * 2)
        let written = bigChunk.withUnsafeBufferPointer {
            ring.writeInterleavedStereo($0.baseAddress!, frameCount: 1200)
        }
        #expect(written == ring.capacityFrames)
        #expect(ring.stats().overrunCount >= 1)

        // 3. Consumer high-water trim brings fill level back down near targetFillFrames.
        let prevOverruns = ring.stats().overrunCount
        _ = outBuf.withUnsafeMutableBufferPointer {
            ring.readInterleavedStereo($0.baseAddress!, frameCount: 64)
        }
        let afterStats = ring.stats()
        #expect(afterStats.overrunCount > prevOverruns)
        #expect(afterStats.availableFrames <= ring.targetFillFrames)
        #expect(outBuf.allSatisfy { $0.isFinite && abs($0) <= 1.0 })
    }

    @Test("Soft volume scaling and mute ramp smoothly without abrupt step clicks")
    func softVolumeAndMuteRampEliminatesClicks() {
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 4096,
            inputSampleRate: 48_000,
            outputSampleRate: 48_000,
            targetLatencyMs: 12.0,
            primingFrames: 0,
            driftCompensationEnabled: false,
            gainRampDurationSeconds: 0.005, // 240 frames at 48kHz
            initialGain: 1.0,
            initialMuted: false,
            enableStartupFadeIn: false
        )

        let dcInput = [Float](repeating: 0.8, count: 1024 * 2)
        _ = dcInput.withUnsafeBufferPointer {
            ring.writeInterleavedStereo($0.baseAddress!, frameCount: 1024)
        }

        // Trigger mute: output should smoothly ramp from ~0.8 down to exact 0.0 over ~240 frames.
        ring.setMuted(true)
        var muteOut = [Float](repeating: 0, count: 400 * 2)
        _ = muteOut.withUnsafeMutableBufferPointer {
            ring.readInterleavedStereo($0.baseAddress!, frameCount: 400)
        }

        #expect(muteOut[0] > 0.75) // Starts near previous gain, not an instant jump to 0
        #expect(muteOut[399 * 2] == 0.0) // Fully muted after ramp completes
        var maxStepMute: Float = 0
        for f in 1..<400 {
            let delta = abs(muteOut[f * 2] - muteOut[(f - 1) * 2])
            maxStepMute = max(maxStepMute, delta)
            #expect(muteOut[f * 2] <= muteOut[(f - 1) * 2] + 1e-5) // Monotonic decay
        }
        #expect(maxStepMute < 0.01) // No click discontinuity

        // Unmute with 0.5 volume (DisplayPort software gain control): smooth ramp to 0.4 (= 0.8 * 0.5).
        ring.setGain(0.5)
        ring.setMuted(false)
        var unmuteOut = [Float](repeating: 0, count: 400 * 2)
        _ = unmuteOut.withUnsafeMutableBufferPointer {
            ring.readInterleavedStereo($0.baseAddress!, frameCount: 400)
        }

        #expect(unmuteOut[0] < 0.02)
        #expect(abs(unmuteOut[399 * 2] - 0.4) < 1e-4)
        for f in 1..<400 {
            #expect(abs(unmuteOut[f * 2] - unmuteOut[(f - 1) * 2]) < 0.01)
            #expect(unmuteOut[f * 2] >= unmuteOut[(f - 1) * 2] - 1e-5) // Monotonic rise
        }
    }

    @Test("PI clock drift compensation tracks +/-1000 ppm skew with zero underruns or overruns")
    func clockDriftCompensationTracksSkewWithoutGlitches() {
        for skewSign in [1.0, -1.0] {
            let ring = SPSCAudioRingBuffer(
                capacityFrames: 8192,
                inputSampleRate: 48_000,
                outputSampleRate: 48_000,
                targetLatencyMs: 12.0, // 576 frames
                primingFrames: 0,
                driftCompensationEnabled: true,
                maxDriftRatio: 0.005,
                initialGain: 1.0,
                initialMuted: false,
                enableStartupFadeIn: false
            )

            // Pre-fill to target watermark.
            let prefill = [Float](repeating: 0.25, count: ring.targetFillFrames * 2)
            _ = prefill.withUnsafeBufferPointer {
                ring.writeInterleavedStereo($0.baseAddress!, frameCount: ring.targetFillFrames)
            }

            // Simulate 8 seconds at 128-frame output blocks with +/-1000 ppm input clock skew.
            let skewRatio = 1.0 + skewSign * 0.001 // +/-1000 ppm
            let outBlock = 128
            let totalBlocks = 3000 // ~8 seconds at 48kHz
            var inputAccumulator = 0.0
            let inBuf = [Float](repeating: 0.25, count: 256 * 2)
            var outBuf = [Float](repeating: 0, count: outBlock * 2)

            for _ in 0..<totalBlocks {
                inputAccumulator += Double(outBlock) * skewRatio
                let produceFrames = Int(inputAccumulator)
                inputAccumulator -= Double(produceFrames)

                _ = inBuf.withUnsafeBufferPointer {
                    ring.writeInterleavedStereo($0.baseAddress!, frameCount: produceFrames)
                }
                _ = outBuf.withUnsafeMutableBufferPointer {
                    ring.readInterleavedStereo($0.baseAddress!, frameCount: outBlock)
                }
            }

            let stats = ring.stats()
            #expect(stats.underrunCount == 0)
            #expect(stats.overrunCount == 0)
            // Fill level remains tightly regulated around targetFillFrames (576 +/- 150 frames).
            #expect(abs(stats.availableFrames - ring.targetFillFrames) < 150)
            // Drift compensation converged to the expected sign and magnitude (~+/-1000 ppm).
            let expectedPPM = skewSign * 1000.0
            #expect(abs(stats.driftCorrectionPPM - expectedPPM) < 250.0)
        }
    }

    @Test("Sample-rate conversion (48kHz -> 44.1kHz and 44.1kHz -> 48kHz) preserves exact pitch")
    func sampleRateConversionPreservesToneFrequency() {
        for (inRate, outRate) in [(48_000.0, 44_100.0), (44_100.0, 48_000.0)] {
            let ring = SPSCAudioRingBuffer(
                capacityFrames: 8192,
                inputSampleRate: inRate,
                outputSampleRate: outRate,
                targetLatencyMs: 12.0,
                primingFrames: 0,
                driftCompensationEnabled: false,
                initialGain: 1.0,
                initialMuted: false,
                enableStartupFadeIn: false
            )

            let toneHz = 1000.0
            let outputFrames = Int(outRate * 0.12) // 120 ms of continuous streaming
            let outBlock = 128
            let nominalRatio = inRate / outRate

            var producedInputIndex = 0
            var inBlock = [Float](repeating: 0, count: 1024 * 2)
            func pushInputFrames(_ count: Int) {
                for f in 0..<count {
                    let s = Float(sin(2.0 * Double.pi * toneHz * Double(producedInputIndex) / inRate)) * 0.75
                    inBlock[f * 2] = s
                    inBlock[f * 2 + 1] = -s
                    producedInputIndex += 1
                }
                _ = inBlock.withUnsafeBufferPointer {
                    ring.writeInterleavedStereo($0.baseAddress!, frameCount: count)
                }
            }

            // Pre-fill to target watermark (~12 ms), then stream realistically in 128-frame output blocks.
            pushInputFrames(ring.targetFillFrames)

            var outStereo = [Float](repeating: 0, count: outputFrames * 2)
            var inputAccumulator = 0.0
            var offset = 0
            while offset < outputFrames {
                let n = min(outBlock, outputFrames - offset)
                inputAccumulator += Double(n) * nominalRatio
                let toProduce = Int(inputAccumulator)
                inputAccumulator -= Double(toProduce)
                if toProduce > 0 {
                    pushInputFrames(toProduce)
                }
                _ = outStereo.withUnsafeMutableBufferPointer { buf in
                    ring.readInterleavedStereo(buf.baseAddress!.advanced(by: offset * 2), frameCount: n)
                }
                offset += n
            }

            let stats = ring.stats()
            #expect(stats.underrunCount == 0)
            #expect(stats.overrunCount == 0)

            // Estimate frequency via positive-going zero crossings on the left channel (skipping first 100 frames).
            var crossings: [Double] = []
            for i in 101..<outputFrames {
                let prev = Double(outStereo[(i - 1) * 2])
                let curr = Double(outStereo[i * 2])
                if prev < 0.0 && curr >= 0.0 {
                    let frac = -prev / (curr - prev)
                    crossings.append(Double(i - 1) + frac)
                }
            }
            #expect(crossings.count >= 100)

            let avgPeriodSamples = (crossings.last! - crossings.first!) / Double(crossings.count - 1)
            let measuredHz = outRate / avgPeriodSamples
            #expect(abs(measuredHz - toneHz) < 1.5)

            // Verify inverted right channel polarity is preserved.
            for i in 100..<(outputFrames - 10) {
                #expect(abs(outStereo[i * 2] + outStereo[i * 2 + 1]) < 1e-3)
            }
        }
    }

    @Test("Handles mono upmix, multichannel input, and concurrent SPSC stress cleanly")
    func multiChannelAndConcurrentStress() {
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 2048,
            inputSampleRate: 48_000,
            outputSampleRate: 48_000,
            targetLatencyMs: 10.0,
            primingFrames: 0,
            driftCompensationEnabled: false,
            initialGain: 1.0,
            initialMuted: false,
            enableStartupFadeIn: false
        )

        // Mono input -> stereo output
        let monoIn: [Float] = [0.2, 0.4, -0.3, 0.5]
        _ = monoIn.withUnsafeBufferPointer {
            ring.writeInterleavedMultiChannel($0.baseAddress!, frameCount: 4, channelCount: 1)
        }
        var stereoOut = [Float](repeating: 0, count: 8)
        _ = stereoOut.withUnsafeMutableBufferPointer {
            ring.readInterleavedStereo($0.baseAddress!, frameCount: 4)
        }
        for i in 0..<4 {
            #expect(abs(stereoOut[i * 2] - monoIn[i]) < 1e-6)
            #expect(abs(stereoOut[i * 2 + 1] - monoIn[i]) < 1e-6)
        }

        // Concurrent SPSC producer + consumer + control thread stress
        let group = DispatchGroup()
        let producerQueue = DispatchQueue(label: "test.spsc.producer")
        let consumerQueue = DispatchQueue(label: "test.spsc.consumer")
        let controlQueue = DispatchQueue(label: "test.spsc.control")

        var observedInvalidSample = false
        let invalidLock = NSLock()

        group.enter()
        producerQueue.async {
            let block = [Float](repeating: 0.3, count: 128 * 2)
            for _ in 0..<400 {
                _ = block.withUnsafeBufferPointer {
                    ring.writeInterleavedStereo($0.baseAddress!, frameCount: 128)
                }
            }
            group.leave()
        }

        group.enter()
        consumerQueue.async {
            var out = [Float](repeating: 0, count: 128 * 2)
            for _ in 0..<400 {
                _ = out.withUnsafeMutableBufferPointer {
                    ring.readInterleavedStereo($0.baseAddress!, frameCount: 128)
                }
                if out.contains(where: { !$0.isFinite || abs($0) > 1.001 }) {
                    invalidLock.lock()
                    observedInvalidSample = true
                    invalidLock.unlock()
                }
            }
            group.leave()
        }

        group.enter()
        controlQueue.async {
            for i in 0..<200 {
                ring.setGain(Float(i % 10) / 10.0)
                ring.setMuted(i % 7 == 0)
            }
            group.leave()
        }

        #expect(group.wait(timeout: .now() + 5.0) == .success)
        #expect(observedInvalidSample == false)
    }

    @Test("Lock-free peak metering distinguishes -84 dBFS HDMI silence floor from active audio and muted output")
    func peakMeteringDistinguishesSilenceFromActiveSignal() {
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 2048,
            inputSampleRate: 48_000,
            outputSampleRate: 48_000,
            targetLatencyMs: 10.0,
            primingFrames: 0,
            driftCompensationEnabled: false,
            initialGain: 0.5,
            initialMuted: false,
            enableStartupFadeIn: false
        )

        // 1. Feed -84.3 dBFS constant DC noise floor (matching LCC5046B silent HDMI input: -2/32768).
        let noiseFloor = [Float](repeating: -6.1035156e-5, count: 256 * 2)
        var out = [Float](repeating: 0, count: 256 * 2)
        _ = noiseFloor.withUnsafeBufferPointer {
            ring.writeInterleavedStereo($0.baseAddress!, frameCount: 256)
        }
        _ = out.withUnsafeMutableBufferPointer {
            ring.readInterleavedStereo($0.baseAddress!, frameCount: 256)
        }
        let silentStats = ring.stats()
        #expect(silentStats.hasActiveInputSignal == false)
        #expect(silentStats.inputPeakDBFS < -80.0)

        // 2. Feed active 0.5 amplitude (-6 dBFS) audio -> inputPeakDBFS ~ -6 dBFS, outputPeakDBFS ~ -12 dBFS (gain 0.5).
        let active = [Float](repeating: 0.5, count: 256 * 2)
        _ = active.withUnsafeBufferPointer {
            ring.writeInterleavedStereo($0.baseAddress!, frameCount: 256)
        }
        _ = out.withUnsafeMutableBufferPointer {
            ring.readInterleavedStereo($0.baseAddress!, frameCount: 256)
        }
        let activeStats = ring.stats()
        #expect(activeStats.hasActiveInputSignal == true)
        #expect(abs(activeStats.inputPeakDBFS - (-6.02)) < 0.2)
        #expect(abs(activeStats.outputPeakDBFS - (-12.04)) < 0.2)
    }
}

// MARK: - AudioPassthroughController & Preferences Tests

@Suite("Audio Passthrough Controller & Lifecycle")
struct AudioPassthroughControllerTests {
    private func makeTempPrefsStore() -> (AudioPreferencesStore, URL) {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("deskpane-audio-tests-\(UUID().uuidString)")
        let file = dir.appendingPathComponent("audio_preferences.json")
        return (AudioPreferencesStore(fileURL: file), dir)
    }

    @Test("Persists and reloads AudioPreferences cleanly")
    func preferencesPersistenceRoundTrip() throws {
        let (store, dir) = makeTempPrefsStore()
        defer { try? FileManager.default.removeItem(at: dir) }

        #expect(store.load() == AudioPreferences())

        let custom = AudioPreferences(
            isMuted: true,
            volume: 0.42,
            inputSelection: .device(uid: AudioTestFixtures.lccAudioInput.uid),
            outputSelection: .device(uid: AudioTestFixtures.macSpeakersOutput.uid),
            muteWhenWindowInactive: true
        )
        try store.save(custom)
        #expect(store.load() == custom)
    }

    @Test("Transitions cleanly across capture card, Test Pattern, default output hot-switch, and unplug/replug")
    func stateTransitionsHotSwitchAndHotPlug() {
        let (store, dir) = makeTempPrefsStore()
        defer { try? FileManager.default.removeItem(at: dir) }

        let engine = MockAudioPassthroughEngine()
        let devices = MockAudioDeviceProvider(
            devices: [
                AudioTestFixtures.lccAudioInput,
                AudioTestFixtures.builtInMic,
                AudioTestFixtures.dpMonitorOutput,
                AudioTestFixtures.macSpeakersOutput
            ],
            defaultOutputID: AudioTestFixtures.dpMonitorOutput.id
        )
        let auth = MockAudioPermissionAuthorizer(status: .authorized)

        let controller = AudioPassthroughController(
            engine: engine,
            deviceProvider: devices,
            permissionAuthorizer: auth,
            preferencesStore: store
        )

        #expect(engine.monitoringActive == true)

        // 1. Select LCC5046B capture card -> starts AUHAL routing LCC5046B -> PHL 288P6L.
        controller.setActiveVideoDevice(AudioTestFixtures.lccVideo)
        #expect(
            controller.state == .running(
                inputDeviceName: "LCC5046B",
                outputDeviceName: "PHL 288P6L",
                effectiveMuted: false
            )
        )
        #expect(engine.activeConfiguration?.inputDeviceID == AudioTestFixtures.lccAudioInput.id)
        #expect(engine.activeConfiguration?.outputDeviceID == AudioTestFixtures.dpMonitorOutput.id)

        // 2. Switch to Synthetic Test Pattern -> immediately pauses audio, never touches built-in mic.
        controller.setActiveVideoDevice(AudioTestFixtures.testPattern)
        #expect(controller.state == .pausedForNonCaptureSource)
        #expect(engine.isRunning == false)

        // 3. Switch back to LCC5046B -> resumes automatically.
        controller.setActiveVideoDevice(AudioTestFixtures.lccVideo)
        #expect(engine.isRunning == true)

        // 4. macOS System Default Output switches from PHL 288P6L to MacBook Pro Speakers.
        devices.update(defaultOutputID: .some(AudioTestFixtures.macSpeakersOutput.id))
        controller.reconcile()
        #expect(
            controller.state == .running(
                inputDeviceName: "LCC5046B",
                outputDeviceName: "MacBook Pro Speakers",
                effectiveMuted: false
            )
        )
        #expect(engine.activeConfiguration?.outputDeviceID == AudioTestFixtures.macSpeakersOutput.id)

        // 5. Capture card unplugged -> stops safely and enters waitingForInputDevice.
        devices.update(devices: [
            AudioTestFixtures.builtInMic,
            AudioTestFixtures.dpMonitorOutput,
            AudioTestFixtures.macSpeakersOutput
        ])
        controller.reconcile()
        #expect(engine.isRunning == false)
        if case .waitingForInputDevice = controller.state {
            // Expected
        } else {
            Issue.record("Expected waitingForInputDevice, got \(controller.state)")
        }

        // 6. Capture card replugged -> automatically recovers passthrough.
        devices.update(devices: [
            AudioTestFixtures.lccAudioInput,
            AudioTestFixtures.builtInMic,
            AudioTestFixtures.dpMonitorOutput,
            AudioTestFixtures.macSpeakersOutput
        ])
        controller.reconcile()
        #expect(engine.isRunning == true)
        #expect(
            controller.state == .running(
                inputDeviceName: "LCC5046B",
                outputDeviceName: "MacBook Pro Speakers",
                effectiveMuted: false
            )
        )

        // 7. Mute when window inactive soft-mutes without restarting AUHAL.
        let startsBeforeWindowToggle = engine.startHistory.count
        controller.setWindowActive(false)
        #expect(engine.isMuted == false) // Default is OFF

        controller.setMuteWhenWindowInactive(true)
        #expect(engine.isMuted == true)
        #expect(engine.startHistory.count == startsBeforeWindowToggle)
        #expect(
            controller.state == .running(
                inputDeviceName: "LCC5046B",
                outputDeviceName: "MacBook Pro Speakers",
                effectiveMuted: true
            )
        )

        controller.setWindowActive(true)
        #expect(engine.isMuted == false)
        #expect(engine.startHistory.count == startsBeforeWindowToggle)

        controller.shutdown()
        #expect(engine.monitoringActive == false)
        #expect(engine.isRunning == false)
    }

    @Test("Handles microphone permission request, graceful denial, and post-grant retry without blocking")
    func permissionRequestDenialAndRetry() {
        let (store, dir) = makeTempPrefsStore()
        defer { try? FileManager.default.removeItem(at: dir) }

        let engine = MockAudioPassthroughEngine()
        let devices = MockAudioDeviceProvider(
            devices: [AudioTestFixtures.lccAudioInput, AudioTestFixtures.dpMonitorOutput],
            defaultOutputID: AudioTestFixtures.dpMonitorOutput.id
        )
        let auth = MockAudioPermissionAuthorizer(
            status: .notDetermined,
            nextGrantResult: false,
            deferCompletion: true
        )

        let controller = AudioPassthroughController(
            engine: engine,
            deviceProvider: devices,
            permissionAuthorizer: auth,
            preferencesStore: store
        )

        // Viewing Test Pattern must NOT prompt for microphone permission.
        controller.setActiveVideoDevice(AudioTestFixtures.testPattern)
        #expect(controller.state == .pausedForNonCaptureSource)
        #expect(auth.requestCount == 0)

        // Selecting capture card triggers on-demand authorization request.
        controller.setActiveVideoDevice(AudioTestFixtures.lccVideo)
        #expect(controller.state == .awaitingPermission)
        #expect(auth.requestCount == 1)
        #expect(engine.isRunning == false)

        // User denies microphone permission -> graceful degraded state.
        auth.completePendingRequest(granted: false)
        #expect(controller.state == .permissionDenied)
        #expect(engine.isRunning == false)

        // User later grants permission in System Settings and retries -> audio starts immediately.
        auth.setStatus(.authorized)
        controller.retryAuthorization()
        #expect(
            controller.state == .running(
                inputDeviceName: "LCC5046B",
                outputDeviceName: "PHL 288P6L",
                effectiveMuted: false
            )
        )
        #expect(engine.isRunning == true)

        controller.shutdown()
    }

    @Test("CoreAudioAUHALEngine and AudioPassthroughController deinit safely without objc_initWeak crashes")
    func engineAndControllerDeinitSafety() {
        let (store, dir) = makeTempPrefsStore()
        defer { try? FileManager.default.removeItem(at: dir) }

        for _ in 0..<10 {
            weak var weakEngine: CoreAudioAUHALEngine?
            weak var weakController: AudioPassthroughController?
            autoreleasepool {
                let engine = CoreAudioAUHALEngine()
                weakEngine = engine
                engine.startHardwareMonitoring()

                let devices = MockAudioDeviceProvider(devices: [], defaultOutputID: nil)
                let auth = MockAudioPermissionAuthorizer(status: .denied)
                let controller = AudioPassthroughController(
                    engine: engine,
                    deviceProvider: devices,
                    permissionAuthorizer: auth,
                    preferencesStore: store
                )
                weakController = controller
                controller.setActiveVideoDevice(AudioTestFixtures.lccVideo)
                // Deliberately drop strong references without explicit stop()/shutdown().
            }
            #expect(weakController == nil)
            #expect(weakEngine == nil)
        }
    }
}
