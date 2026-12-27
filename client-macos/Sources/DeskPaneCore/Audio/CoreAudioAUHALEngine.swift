import AudioToolbox
import CoreAudio
import DeskPaneAudioAtomics
import Foundation
import os

private struct OutputClockAtomics {
    var seq = DeskPaneAtomicUInt64()
    var hostTsUs = DeskPaneAtomicUInt64()
    var macHostNs = DeskPaneAtomicUInt64()
    var generation = DeskPaneAtomicUInt64()
    var validFlag = DeskPaneAtomicUInt32()
}

/// Realtime-owned context referenced via `Unmanaged.takeUnretainedValue()` from CoreAudio IO threads.
/// Owned exclusively by `CoreAudioAUHALEngine` and released ONLY after both AudioUnits are stopped,
/// uninitialized, and disposed.
private final class RealtimeAudioContext {
    let inputUnit: AudioUnit?
    let outputUnit: AudioUnit
    let ringBuffer: SPSCAudioRingBuffer
    let inputChannels: Int
    let outputChannels: Int
    let maxInputFrames: Int
    let inputSampleRate: Double
    let outputSampleRate: Double
    let inputBufferFrames: UInt32
    let outputBufferFrames: UInt32
    let hwOutputLatencyNs: UInt64
    let hwOutputLatencyMs: Double
    let inputScratchBuffer: UnsafeMutablePointer<Float>?
    let lastInputErrorBits: UnsafeMutablePointer<DeskPaneAtomicUInt32>
    let outputClock: UnsafeMutablePointer<OutputClockAtomics>

    init(
        inputUnit: AudioUnit?,
        outputUnit: AudioUnit,
        ringBuffer: SPSCAudioRingBuffer,
        inputChannels: Int,
        outputChannels: Int,
        maxInputFrames: Int,
        inputSampleRate: Double,
        outputSampleRate: Double,
        inputBufferFrames: UInt32,
        outputBufferFrames: UInt32,
        hwOutputLatencyNs: UInt64
    ) {
        self.inputUnit = inputUnit
        self.outputUnit = outputUnit
        self.ringBuffer = ringBuffer
        self.inputChannels = inputChannels
        self.outputChannels = outputChannels
        self.maxInputFrames = maxInputFrames
        self.inputSampleRate = inputSampleRate
        self.outputSampleRate = outputSampleRate
        self.inputBufferFrames = inputBufferFrames
        self.outputBufferFrames = outputBufferFrames
        self.hwOutputLatencyNs = hwOutputLatencyNs
        self.hwOutputLatencyMs = Double(hwOutputLatencyNs) / 1_000_000.0

        if inputUnit != nil {
            let scratchCount = max(1, maxInputFrames * inputChannels)
            let buf = UnsafeMutablePointer<Float>.allocate(capacity: scratchCount)
            buf.initialize(repeating: 0.0, count: scratchCount)
            self.inputScratchBuffer = buf
        } else {
            self.inputScratchBuffer = nil
        }

        self.lastInputErrorBits = UnsafeMutablePointer<DeskPaneAtomicUInt32>.allocate(capacity: 1)
        self.lastInputErrorBits.initialize(to: DeskPaneAtomicUInt32())
        dp_atomic_u32_init(self.lastInputErrorBits, 0)

        self.outputClock = UnsafeMutablePointer<OutputClockAtomics>.allocate(capacity: 1)
        self.outputClock.initialize(to: OutputClockAtomics())
        dp_atomic_u64_init(&self.outputClock.pointee.seq, 0)
        dp_atomic_u64_init(&self.outputClock.pointee.hostTsUs, 0)
        dp_atomic_u64_init(&self.outputClock.pointee.macHostNs, 0)
        dp_atomic_u64_init(&self.outputClock.pointee.generation, 0)
        dp_atomic_u32_init(&self.outputClock.pointee.validFlag, 0)
    }

    deinit {
        if let scratch = inputScratchBuffer {
            let scratchCount = max(1, maxInputFrames * inputChannels)
            scratch.deinitialize(count: scratchCount)
            scratch.deallocate()
        }
        lastInputErrorBits.deinitialize(count: 1)
        lastInputErrorBits.deallocate()
        outputClock.deinitialize(count: 1)
        outputClock.deallocate()
    }
}

private let coreAudioInputRenderCallback: AURenderCallback = {
    inRefCon, ioActionFlags, inTimeStamp, _, inNumberFrames, _ in
    let ctx = Unmanaged<RealtimeAudioContext>.fromOpaque(inRefCon).takeUnretainedValue()
    guard inNumberFrames > 0, let inputUnit = ctx.inputUnit, let scratch = ctx.inputScratchBuffer else {
        return noErr
    }

    let frames = Int(inNumberFrames)
    guard frames <= ctx.maxInputFrames else { return noErr }

    let byteSize = UInt32(frames * ctx.inputChannels * MemoryLayout<Float>.size)
    var bufferList = AudioBufferList(
        mNumberBuffers: 1,
        mBuffers: AudioBuffer(
            mNumberChannels: UInt32(ctx.inputChannels),
            mDataByteSize: byteSize,
            mData: UnsafeMutableRawPointer(scratch)
        )
    )

    let status = AudioUnitRender(
        inputUnit,
        ioActionFlags,
        inTimeStamp,
        1,
        inNumberFrames,
        &bufferList
    )
    if status == noErr {
        ctx.ringBuffer.writeInterleavedMultiChannel(
            scratch,
            frameCount: frames,
            channelCount: ctx.inputChannels
        )
    } else {
        dp_atomic_u32_store_relaxed(ctx.lastInputErrorBits, UInt32(bitPattern: status))
    }
    return status
}

private let coreAudioOutputRenderCallback: AURenderCallback = {
    inRefCon, _, inTimeStamp, _, inNumberFrames, ioData in
    let ctx = Unmanaged<RealtimeAudioContext>.fromOpaque(inRefCon).takeUnretainedValue()
    guard let ioData, inNumberFrames > 0 else { return noErr }

    let frames = Int(inNumberFrames)
    let bufferList = UnsafeMutableAudioBufferListPointer(ioData)
    guard let firstBuffer = bufferList.first, let rawData = firstBuffer.mData else {
        return noErr
    }

    let floatPtr = rawData.assumingMemoryBound(to: Float.self)
    let maxFloats = Int(firstBuffer.mDataByteSize) / MemoryLayout<Float>.size
    let safeFrames = min(frames, maxFloats / max(1, ctx.outputChannels))
    if safeFrames > 0 {
        ctx.ringBuffer.readInterleavedMultiChannel(
            floatPtr,
            frameCount: safeFrames,
            channelCount: ctx.outputChannels
        )
        let clockPtr = ctx.outputClock
        let hasHostTime = (inTimeStamp.pointee.mFlags.contains(.hostTimeValid)) && inTimeStamp.pointee.mHostTime > 0
        if hasHostTime, let anchor = ctx.ringBuffer.lastRenderedSampleHostTimestamp() {
            let dmaNs = AudioConvertHostTimeToNanos(inTimeStamp.pointee.mHostTime)
            let acousticNs = dmaNs &+ ctx.hwOutputLatencyNs
            let seq = dp_atomic_u64_load_relaxed(&clockPtr.pointee.seq)
            dp_atomic_u64_store_release(&clockPtr.pointee.seq, seq &+ 1)
            dp_atomic_u64_store_relaxed(&clockPtr.pointee.hostTsUs, anchor.hostTsUs)
            dp_atomic_u64_store_relaxed(&clockPtr.pointee.macHostNs, acousticNs)
            dp_atomic_u64_store_relaxed(&clockPtr.pointee.generation, anchor.generation)
            dp_atomic_u32_store_relaxed(&clockPtr.pointee.validFlag, 1)
            dp_atomic_u64_store_release(&clockPtr.pointee.seq, seq &+ 2)
        } else {
            dp_atomic_u32_store_release(&clockPtr.pointee.validFlag, 0)
        }
    }
    return noErr
}

/// Low-latency macOS CoreAudio dual-AUHAL audio passthrough engine.
///
/// Architecture:
/// - Input `AUHAL` bound directly to the selected USB capture card (`kAudioOutputUnitProperty_CurrentDevice`),
///   completely decoupled from AVFoundation's video `AVCaptureSession`.
/// - Output `AUHAL` bound to the active output device (`System Default` or manually selected).
/// - Connected exclusively through a lock-free, allocation-free `SPSCAudioRingBuffer` handling
///   sample-rate conversion, PI clock-drift compensation, and soft gain/mute ramping.
/// - Observes `kAudioHardwarePropertyDevices` and `kAudioHardwarePropertyDefaultOutputDevice`.
/// - Safe teardown in both `stop()` and `deinit` (never forms `[weak self]` or `objc_initWeak` in `deinit`).
public final class CoreAudioAUHALEngine: AudioPassthroughEngine {
    private static let logger = Logger(subsystem: "com.deskpane.client", category: "CoreAudioAUHALEngine")

    private let controlLock = NSLock()
    private let listenerQueue = DispatchQueue(
        label: "com.deskpane.audio.hal-listeners",
        qos: .utility
    )

    private var _volume: Float = 1.0
    private var _isMuted: Bool = false
    private var _activeConfiguration: AudioEngineConfiguration?
    private var _onHardwareChange: ((AudioHardwareChangeEvent) -> Void)?
    private var _onEngineError: ((String) -> Void)?

    private var activeContext: RealtimeAudioContext?
    private var inputUnit: AudioUnit?
    private var outputUnit: AudioUnit?

    private var devicesListenerBlock: AudioObjectPropertyListenerBlock?
    private var defaultOutputListenerBlock: AudioObjectPropertyListenerBlock?

    public init() {
        #if DESKPANE_ISOLATED_TESTS
        fatalError("local device access in an isolated test")
        #endif
    }

    deinit {
        // Strictly synchronous teardown with zero `[weak self]` / `objc_initWeak`.
        teardownSynchronously(removeHardwareListeners: true)
    }

    public var isRunning: Bool {
        controlLock.lock()
        defer { controlLock.unlock() }
        return activeContext != nil
    }

    public var activeConfiguration: AudioEngineConfiguration? {
        controlLock.lock()
        defer { controlLock.unlock() }
        return _activeConfiguration
    }

    public var volume: Float {
        get {
            controlLock.lock()
            defer { controlLock.unlock() }
            return _volume
        }
        set {
            let clamped = newValue.isFinite ? max(0.0, min(1.0, newValue)) : 0.0
            controlLock.lock()
            _volume = clamped
            let ring = activeContext?.ringBuffer
            controlLock.unlock()
            ring?.setGain(clamped)
        }
    }

    public var isMuted: Bool {
        get {
            controlLock.lock()
            defer { controlLock.unlock() }
            return _isMuted
        }
        set {
            controlLock.lock()
            _isMuted = newValue
            let ring = activeContext?.ringBuffer
            controlLock.unlock()
            ring?.setMuted(newValue)
        }
    }

    public var onHardwareChange: ((AudioHardwareChangeEvent) -> Void)? {
        get {
            controlLock.lock()
            defer { controlLock.unlock() }
            return _onHardwareChange
        }
        set {
            controlLock.lock()
            _onHardwareChange = newValue
            controlLock.unlock()
        }
    }

    public var onEngineError: ((String) -> Void)? {
        get {
            controlLock.lock()
            defer { controlLock.unlock() }
            return _onEngineError
        }
        set {
            controlLock.lock()
            _onEngineError = newValue
            controlLock.unlock()
        }
    }

    public func startHardwareMonitoring() {
        controlLock.lock()
        defer { controlLock.unlock() }

        let systemObject = AudioObjectID(kAudioObjectSystemObject)

        if devicesListenerBlock == nil {
            var address = AudioObjectPropertyAddress(
                mSelector: kAudioHardwarePropertyDevices,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain
            )
            let block: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
                self?.emitHardwareChange(.devicesChanged)
            }
            let status = AudioObjectAddPropertyListenerBlock(systemObject, &address, listenerQueue, block)
            if status == noErr {
                devicesListenerBlock = block
            } else {
                Self.logger.error("Failed to register kAudioHardwarePropertyDevices listener (OSStatus=\(status))")
            }
        }

        if defaultOutputListenerBlock == nil {
            var address = AudioObjectPropertyAddress(
                mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain
            )
            let block: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
                self?.emitHardwareChange(.defaultOutputDeviceChanged)
            }
            let status = AudioObjectAddPropertyListenerBlock(systemObject, &address, listenerQueue, block)
            if status == noErr {
                defaultOutputListenerBlock = block
            } else {
                Self.logger.error("Failed to register kAudioHardwarePropertyDefaultOutputDevice listener (OSStatus=\(status))")
            }
        }
    }

    public func stopHardwareMonitoring() {
        controlLock.lock()
        let devicesBlock = devicesListenerBlock
        let defaultOutBlock = defaultOutputListenerBlock
        devicesListenerBlock = nil
        defaultOutputListenerBlock = nil
        controlLock.unlock()

        Self.removeHardwareListeners(
            devicesBlock: devicesBlock,
            defaultOutputBlock: defaultOutBlock,
            queue: listenerQueue
        )
    }

    public func start(configuration: AudioEngineConfiguration) throws {
        controlLock.lock()
        defer { controlLock.unlock() }

        // Stop any existing streams cleanly before reconfiguring.
        teardownUnitsLocked()

        let initialGain = _volume
        let initialMuted = _isMuted

        let effectiveOutputBuffer = CoreAudioDeviceEnumerator.setClampedBufferFrameSize(
            deviceID: configuration.outputDeviceID,
            scope: kAudioDevicePropertyScopeOutput,
            preferredFrames: configuration.preferredIOBufferFrames
        )

        var createdInputUnit: AudioUnit?
        var createdOutputUnit: AudioUnit?
        var inputInitialized = false
        var outputInitialized = false
        var inputStarted = false
        var succeeded = false

        defer {
            if !succeeded {
                if inputStarted, let unit = createdInputUnit {
                    _ = AudioOutputUnitStop(unit)
                }
                if outputInitialized, let unit = createdOutputUnit {
                    _ = AudioUnitUninitialize(unit)
                }
                if inputInitialized, let unit = createdInputUnit {
                    _ = AudioUnitUninitialize(unit)
                }
                if let unit = createdOutputUnit {
                    _ = AudioComponentInstanceDispose(unit)
                }
                if let unit = createdInputUnit {
                    _ = AudioComponentInstanceDispose(unit)
                }
            }
        }

        // 1. Optional Input AUHAL (dual-AUHAL capture-card mode only; skipped in Output-Only network mode).
        let effectiveInputBuffer: UInt32
        let inputSampleRate: Double
        let inputChannels: Int

        switch configuration.inputMode {
        case let .hardwareInput(inDeviceID):
            effectiveInputBuffer = CoreAudioDeviceEnumerator.setClampedBufferFrameSize(
                deviceID: inDeviceID,
                scope: kAudioDevicePropertyScopeInput,
                preferredFrames: configuration.preferredIOBufferFrames
            )

            let inUnit = try Self.makeAUHALUnit()
            createdInputUnit = inUnit

            try Self.setUInt32Property(
                unit: inUnit,
                property: kAudioOutputUnitProperty_EnableIO,
                scope: kAudioUnitScope_Input,
                element: 1,
                value: 1,
                stage: "input EnableIO(in)"
            )
            try Self.setUInt32Property(
                unit: inUnit,
                property: kAudioOutputUnitProperty_EnableIO,
                scope: kAudioUnitScope_Output,
                element: 0,
                value: 0,
                stage: "input EnableIO(out)"
            )
            try Self.setDeviceIDProperty(
                unit: inUnit,
                deviceID: inDeviceID,
                stage: "input CurrentDevice"
            )

            let inHWFormat = try Self.getStreamFormat(
                unit: inUnit,
                scope: kAudioUnitScope_Input,
                element: 1,
                stage: "input HW StreamFormat"
            )
            inputSampleRate = inHWFormat.mSampleRate > 0
                ? inHWFormat.mSampleRate
                : (CoreAudioDeviceEnumerator.nominalSampleRate(deviceID: inDeviceID) ?? 48_000.0)
            inputChannels = Int(inHWFormat.mChannelsPerFrame)
            guard inputChannels > 0 && inputSampleRate > 0 else {
                throw AudioEngineError.invalidDeviceFormat(
                    "Input device reports \(inputChannels)ch @ \(inputSampleRate)Hz"
                )
            }

            var inClientFormat = Self.makeInterleavedFloat32ASBD(
                sampleRate: inputSampleRate,
                channels: UInt32(inputChannels)
            )
            try Self.setStreamFormat(
                unit: inUnit,
                scope: kAudioUnitScope_Output,
                element: 1,
                format: &inClientFormat,
                stage: "input Client StreamFormat"
            )

        case let .externalPCM(extSampleRate, extChannels):
            guard extSampleRate > 0 && extChannels > 0 else {
                throw AudioEngineError.invalidDeviceFormat(
                    "External PCM format reports \(extChannels)ch @ \(extSampleRate)Hz"
                )
            }
            effectiveInputBuffer = 0
            inputSampleRate = extSampleRate
            inputChannels = extChannels
        }

        // 2. Instantiate Output AUHAL
        let outUnit = try Self.makeAUHALUnit()
        createdOutputUnit = outUnit

        try Self.setUInt32Property(
            unit: outUnit,
            property: kAudioOutputUnitProperty_EnableIO,
            scope: kAudioUnitScope_Output,
            element: 0,
            value: 1,
            stage: "output EnableIO(out)"
        )
        try Self.setUInt32Property(
            unit: outUnit,
            property: kAudioOutputUnitProperty_EnableIO,
            scope: kAudioUnitScope_Input,
            element: 1,
            value: 0,
            stage: "output EnableIO(in)"
        )
        try Self.setDeviceIDProperty(
            unit: outUnit,
            deviceID: configuration.outputDeviceID,
            stage: "output CurrentDevice"
        )

        let outHWFormat = try Self.getStreamFormat(
            unit: outUnit,
            scope: kAudioUnitScope_Output,
            element: 0,
            stage: "output HW StreamFormat"
        )
        let outputSampleRate = outHWFormat.mSampleRate > 0
            ? outHWFormat.mSampleRate
            : (CoreAudioDeviceEnumerator.nominalSampleRate(deviceID: configuration.outputDeviceID) ?? 48_000.0)
        let hwOutputChannels = Int(outHWFormat.mChannelsPerFrame)
        guard hwOutputChannels > 0 && outputSampleRate > 0 else {
            throw AudioEngineError.invalidDeviceFormat(
                "Output device reports \(hwOutputChannels)ch @ \(outputSampleRate)Hz"
            )
        }

        // Prefer 2ch stereo on output input-scope; fall back to device native channel count if rejected.
        let desiredOutChannels: UInt32 = hwOutputChannels == 1 ? 1 : 2
        var outClientFormat = Self.makeInterleavedFloat32ASBD(
            sampleRate: outputSampleRate,
            channels: desiredOutChannels
        )
        let outputChannels: Int
        let setOutStatus = AudioUnitSetProperty(
            outUnit,
            kAudioUnitProperty_StreamFormat,
            kAudioUnitScope_Input,
            0,
            &outClientFormat,
            UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        )
        if setOutStatus == noErr {
            outputChannels = Int(desiredOutChannels)
        } else {
            var nativeOutFormat = Self.makeInterleavedFloat32ASBD(
                sampleRate: outputSampleRate,
                channels: UInt32(hwOutputChannels)
            )
            try Self.setStreamFormat(
                unit: outUnit,
                scope: kAudioUnitScope_Input,
                element: 0,
                format: &nativeOutFormat,
                stage: "output Native Client StreamFormat"
            )
            outputChannels = hwOutputChannels
        }

        // Ensure generous max frames per slice so CoreAudio never drops callbacks on transient buffer jumps.
        let maxFramesPerSlice = max(4096, max(effectiveInputBuffer, effectiveOutputBuffer) * 4)
        if let inUnit = createdInputUnit {
            _ = Self.trySetUInt32Property(
                unit: inUnit,
                property: kAudioUnitProperty_MaximumFramesPerSlice,
                scope: kAudioUnitScope_Global,
                element: 0,
                value: maxFramesPerSlice
            )
        }
        _ = Self.trySetUInt32Property(
            unit: outUnit,
            property: kAudioUnitProperty_MaximumFramesPerSlice,
            scope: kAudioUnitScope_Global,
            element: 0,
            value: maxFramesPerSlice
        )

        // 3. Build lock-free SPSC ring buffer sized for target fill and generous media sync headroom.
        let minTargetMs = max(
            configuration.targetBufferLatencyMs,
            (Double(max(effectiveInputBuffer, effectiveOutputBuffer)) * 1.5 / max(1.0, inputSampleRate)) * 1000.0
        )
        let targetFrames = Int((inputSampleRate * minTargetMs / 1000.0).rounded())
        let minRingCap: Int
        let networkRecovery: Bool
        if case .externalPCM = configuration.inputMode {
            networkRecovery = true
            minRingCap = 16_384 // ~341 ms @ 48 kHz: headroom for bounded Media AV sync without overrun trim
        } else {
            networkRecovery = false
            minRingCap = 8_192
        }
        let ringCapacity = max(minRingCap, Int(maxFramesPerSlice) * 2)
        let ringBuffer = SPSCAudioRingBuffer(
            capacityFrames: ringCapacity,
            inputSampleRate: inputSampleRate,
            outputSampleRate: outputSampleRate,
            targetLatencyMs: minTargetMs,
            primingFrames: targetFrames,
            driftCompensationEnabled: true,
            maxDriftRatio: 0.005,
            gainRampDurationSeconds: 0.005,
            initialGain: initialGain,
            initialMuted: initialMuted,
            enableStartupFadeIn: true,
            networkRecovery: networkRecovery
        )

        let hwOutputLatencyNs = Self.queryOutputHardwareLatencyNs(
            deviceID: configuration.outputDeviceID,
            outputUnit: outUnit,
            outputSampleRate: outputSampleRate
        )

        let context = RealtimeAudioContext(
            inputUnit: createdInputUnit,
            outputUnit: outUnit,
            ringBuffer: ringBuffer,
            inputChannels: inputChannels,
            outputChannels: outputChannels,
            maxInputFrames: Int(maxFramesPerSlice),
            inputSampleRate: inputSampleRate,
            outputSampleRate: outputSampleRate,
            inputBufferFrames: effectiveInputBuffer,
            outputBufferFrames: effectiveOutputBuffer,
            hwOutputLatencyNs: hwOutputLatencyNs
        )

        let contextOpaque = Unmanaged.passUnretained(context).toOpaque()

        if let inUnit = createdInputUnit {
            var inputCallbackStruct = AURenderCallbackStruct(
                inputProc: coreAudioInputRenderCallback,
                inputProcRefCon: contextOpaque
            )
            let setInCbStatus = AudioUnitSetProperty(
                inUnit,
                kAudioOutputUnitProperty_SetInputCallback,
                kAudioUnitScope_Global,
                0,
                &inputCallbackStruct,
                UInt32(MemoryLayout<AURenderCallbackStruct>.size)
            )
            guard setInCbStatus == noErr else {
                throw AudioEngineError.coreAudioFailure(stage: "SetInputCallback", status: setInCbStatus)
            }
        }

        var outputCallbackStruct = AURenderCallbackStruct(
            inputProc: coreAudioOutputRenderCallback,
            inputProcRefCon: contextOpaque
        )
        let setOutCbStatus = AudioUnitSetProperty(
            outUnit,
            kAudioUnitProperty_SetRenderCallback,
            kAudioUnitScope_Input,
            0,
            &outputCallbackStruct,
            UInt32(MemoryLayout<AURenderCallbackStruct>.size)
        )
        guard setOutCbStatus == noErr else {
            throw AudioEngineError.coreAudioFailure(stage: "SetRenderCallback", status: setOutCbStatus)
        }

        // 4. Initialize and start Input AUHAL (if present) first, then Output AUHAL.
        if let inUnit = createdInputUnit {
            let initInStatus = AudioUnitInitialize(inUnit)
            guard initInStatus == noErr else {
                throw AudioEngineError.coreAudioFailure(stage: "AudioUnitInitialize(input)", status: initInStatus)
            }
            inputInitialized = true
        }

        let initOutStatus = AudioUnitInitialize(outUnit)
        guard initOutStatus == noErr else {
            throw AudioEngineError.coreAudioFailure(stage: "AudioUnitInitialize(output)", status: initOutStatus)
        }
        outputInitialized = true

        if let inUnit = createdInputUnit {
            let startInStatus = AudioOutputUnitStart(inUnit)
            guard startInStatus == noErr else {
                throw AudioEngineError.coreAudioFailure(stage: "AudioOutputUnitStart(input)", status: startInStatus)
            }
            inputStarted = true
        }

        let startOutStatus = AudioOutputUnitStart(outUnit)
        guard startOutStatus == noErr else {
            throw AudioEngineError.coreAudioFailure(stage: "AudioOutputUnitStart(output)", status: startOutStatus)
        }

        self.inputUnit = createdInputUnit
        self.outputUnit = outUnit
        self.activeContext = context
        self._activeConfiguration = configuration
        succeeded = true

        let targetMsFormatted = String(format: "%.1f", minTargetMs)
        switch configuration.inputMode {
        case let .hardwareInput(inDeviceID):
            Self.logger.info(
                "Started AUHAL passthrough: in=\(inDeviceID) (\(inputSampleRate)Hz, \(inputChannels)ch, buf=\(effectiveInputBuffer)) -> out=\(configuration.outputDeviceID) (\(outputSampleRate)Hz, \(outputChannels)ch, buf=\(effectiveOutputBuffer)), target=\(targetMsFormatted, privacy: .public)ms"
            )
        case .externalPCM:
            Self.logger.info(
                "Started Output-Only AUHAL (external PCM): in=\(inputSampleRate)Hz \(inputChannels)ch -> out=\(configuration.outputDeviceID) (\(outputSampleRate)Hz, \(outputChannels)ch, buf=\(effectiveOutputBuffer)), target=\(targetMsFormatted, privacy: .public)ms"
            )
        }
    }

    /// Pushes decoded interleaved Float32 PCM frames into the active Output-Only `SPSCAudioRingBuffer`.
    /// Must be called from a single producer thread/queue (strict SPSC invariant).
    @discardableResult
    public func enqueueExternalPCM(
        _ samples: UnsafePointer<Float>,
        frameCount: Int,
        channelCount: Int = 2
    ) -> Int {
        controlLock.lock()
        let ring = activeContext?.ringBuffer
        controlLock.unlock()
        guard let ring else { return 0 }
        return ring.writeInterleavedMultiChannel(
            samples,
            frameCount: frameCount,
            channelCount: channelCount
        )
    }

    /// Anchors the latest written external PCM frame to an unwrapped 64-bit Host QPC timestamp.
    public func publishExternalPCMHostTimestamp(hostTsUs: UInt64, generation: UInt64) {
        controlLock.lock()
        let ring = activeContext?.ringBuffer
        controlLock.unlock()
        ring?.publishHostTimestampAnchor(hostTsUs: hostTsUs, generation: generation)
    }

    /// Smoothly updates the SPSC ring buffer's target fill latency setpoint (ms) without restarting AUHAL.
    public func setDynamicTargetBufferLatencyMs(_ targetMs: Double) {
        guard targetMs.isFinite else { return }
        controlLock.lock()
        let ctx = activeContext
        controlLock.unlock()
        guard let ctx else { return }
        let frames = Int((ctx.inputSampleRate * max(1.0, targetMs) / 1000.0).rounded())
        ctx.ringBuffer.setDynamicTargetFillFrames(frames)
    }

    /// Reads the latest realtime CoreAudio output sample clock snapshot (lock-free seqlock).
    public func currentOutputClockSnapshot() -> AudioOutputClockSnapshot? {
        controlLock.lock()
        let ctx = activeContext
        controlLock.unlock()
        guard let ctx else { return nil }

        let stats = ctx.ringBuffer.stats()
        let clockPtr = ctx.outputClock
        var valid = false
        var hostTsUs: UInt64 = 0
        var macHostNs: UInt64 = 0
        var generation: UInt64 = 0

        for _ in 0..<3 {
            let s1 = dp_atomic_u64_load_acquire(&clockPtr.pointee.seq)
            if (s1 & 1) != 0 { continue }
            let vFlag = dp_atomic_u32_load_acquire(&clockPtr.pointee.validFlag)
            let hTs = dp_atomic_u64_load_relaxed(&clockPtr.pointee.hostTsUs)
            let mNs = dp_atomic_u64_load_relaxed(&clockPtr.pointee.macHostNs)
            let gen = dp_atomic_u64_load_relaxed(&clockPtr.pointee.generation)
            let s2 = dp_atomic_u64_load_acquire(&clockPtr.pointee.seq)
            if s1 == s2 {
                valid = (vFlag != 0) && hTs > 0 && mNs > 0
                hostTsUs = hTs
                macHostNs = mNs
                generation = gen
                break
            }
        }

        return AudioOutputClockSnapshot(
            valid: valid,
            hostTimestampUs: hostTsUs,
            macHostTimeNs: macHostNs,
            generation: generation,
            ringLatencyMs: stats.estimatedLatencyMs,
            hwOutputLatencyMs: ctx.hwOutputLatencyMs,
            driftPPM: stats.driftCorrectionPPM,
            inputPeakDBFS: stats.inputPeakDBFS,
            hasActiveInputSignal: stats.hasActiveInputSignal,
            underrunCount: stats.underrunCount,
            overrunCount: stats.overrunCount
        )
    }

    public func stop() {
        teardownSynchronously(removeHardwareListeners: false)
    }

    public func currentTelemetry() -> AudioEngineTelemetry? {
        controlLock.lock()
        guard let ctx = activeContext else {
            controlLock.unlock()
            return nil
        }
        let inRate = ctx.inputSampleRate
        let outRate = ctx.outputSampleRate
        let inBuf = ctx.inputBufferFrames
        let outBuf = ctx.outputBufferFrames
        let stats = ctx.ringBuffer.stats()
        let lastErr = OSStatus(bitPattern: dp_atomic_u32_load_relaxed(ctx.lastInputErrorBits))
        controlLock.unlock()

        return AudioEngineTelemetry(
            inputSampleRate: inRate,
            outputSampleRate: outRate,
            inputBufferFrames: inBuf,
            outputBufferFrames: outBuf,
            ringStats: stats,
            lastInputRenderError: lastErr
        )
    }

    // MARK: - Private Lifecycle Helpers

    private func emitHardwareChange(_ event: AudioHardwareChangeEvent) {
        controlLock.lock()
        let callback = _onHardwareChange
        controlLock.unlock()
        callback?(event)
    }

    /// Synchronous teardown safe to call from both `stop()` and `deinit`.
    /// Never creates a weak reference (`[weak self]`) or dispatches async closures capturing `self`.
    private func teardownSynchronously(removeHardwareListeners: Bool) {
        controlLock.lock()
        let devicesBlock: AudioObjectPropertyListenerBlock?
        let defaultOutBlock: AudioObjectPropertyListenerBlock?
        if removeHardwareListeners {
            devicesBlock = devicesListenerBlock
            defaultOutBlock = defaultOutputListenerBlock
            devicesListenerBlock = nil
            defaultOutputListenerBlock = nil
            _onHardwareChange = nil
            _onEngineError = nil
        } else {
            devicesBlock = nil
            defaultOutBlock = nil
        }
        teardownUnitsLocked()
        controlLock.unlock()

        if removeHardwareListeners {
            Self.removeHardwareListeners(
                devicesBlock: devicesBlock,
                defaultOutputBlock: defaultOutBlock,
                queue: listenerQueue
            )
        }
    }

    /// Stops, uninitializes, and disposes both AudioUnits BEFORE releasing `activeContext`.
    /// Must be called with `controlLock` held.
    private func teardownUnitsLocked() {
        let inUnit = inputUnit
        let outUnit = outputUnit
        inputUnit = nil
        outputUnit = nil
        _activeConfiguration = nil

        // Stop both units first so CoreAudio guarantees all IO callbacks have completed.
        if let outUnit {
            _ = AudioOutputUnitStop(outUnit)
        }
        if let inUnit {
            _ = AudioOutputUnitStop(inUnit)
        }

        if let outUnit {
            _ = AudioUnitUninitialize(outUnit)
            _ = AudioComponentInstanceDispose(outUnit)
        }
        if let inUnit {
            _ = AudioUnitUninitialize(inUnit)
            _ = AudioComponentInstanceDispose(inUnit)
        }

        // Only release RealtimeAudioContext after both units are completely disposed.
        activeContext = nil
    }

    private static func removeHardwareListeners(
        devicesBlock: AudioObjectPropertyListenerBlock?,
        defaultOutputBlock: AudioObjectPropertyListenerBlock?,
        queue: DispatchQueue
    ) {
        let systemObject = AudioObjectID(kAudioObjectSystemObject)
        if let block = devicesBlock {
            var address = AudioObjectPropertyAddress(
                mSelector: kAudioHardwarePropertyDevices,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain
            )
            _ = AudioObjectRemovePropertyListenerBlock(systemObject, &address, queue, block)
        }
        if let block = defaultOutputBlock {
            var address = AudioObjectPropertyAddress(
                mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain
            )
            _ = AudioObjectRemovePropertyListenerBlock(systemObject, &address, queue, block)
        }
    }

    // MARK: - Private CoreAudio Unit Helpers

    private static func makeAUHALUnit() throws -> AudioUnit {
        var desc = AudioComponentDescription(
            componentType: kAudioUnitType_Output,
            componentSubType: kAudioUnitSubType_HALOutput,
            componentManufacturer: kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0
        )
        guard let component = AudioComponentFindNext(nil, &desc) else {
            throw AudioEngineError.componentNotFound
        }
        var unit: AudioUnit?
        let status = AudioComponentInstanceNew(component, &unit)
        guard status == noErr, let unit else {
            throw AudioEngineError.coreAudioFailure(stage: "AudioComponentInstanceNew", status: status)
        }
        return unit
    }

    private static func setUInt32Property(
        unit: AudioUnit,
        property: AudioUnitPropertyID,
        scope: AudioUnitScope,
        element: AudioUnitElement,
        value: UInt32,
        stage: String
    ) throws {
        var mutable = value
        let status = AudioUnitSetProperty(
            unit,
            property,
            scope,
            element,
            &mutable,
            UInt32(MemoryLayout<UInt32>.size)
        )
        guard status == noErr else {
            throw AudioEngineError.coreAudioFailure(stage: stage, status: status)
        }
    }

    private static func trySetUInt32Property(
        unit: AudioUnit,
        property: AudioUnitPropertyID,
        scope: AudioUnitScope,
        element: AudioUnitElement,
        value: UInt32
    ) -> OSStatus {
        var mutable = value
        return AudioUnitSetProperty(
            unit,
            property,
            scope,
            element,
            &mutable,
            UInt32(MemoryLayout<UInt32>.size)
        )
    }

    private static func setDeviceIDProperty(
        unit: AudioUnit,
        deviceID: AudioDeviceID,
        stage: String
    ) throws {
        var mutableID = deviceID
        let status = AudioUnitSetProperty(
            unit,
            kAudioOutputUnitProperty_CurrentDevice,
            kAudioUnitScope_Global,
            0,
            &mutableID,
            UInt32(MemoryLayout<AudioDeviceID>.size)
        )
        guard status == noErr else {
            throw AudioEngineError.coreAudioFailure(stage: stage, status: status)
        }
    }

    private static func getStreamFormat(
        unit: AudioUnit,
        scope: AudioUnitScope,
        element: AudioUnitElement,
        stage: String
    ) throws -> AudioStreamBasicDescription {
        var format = AudioStreamBasicDescription()
        var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        let status = AudioUnitGetProperty(
            unit,
            kAudioUnitProperty_StreamFormat,
            scope,
            element,
            &format,
            &size
        )
        guard status == noErr else {
            throw AudioEngineError.coreAudioFailure(stage: stage, status: status)
        }
        return format
    }

    private static func setStreamFormat(
        unit: AudioUnit,
        scope: AudioUnitScope,
        element: AudioUnitElement,
        format: inout AudioStreamBasicDescription,
        stage: String
    ) throws {
        let status = AudioUnitSetProperty(
            unit,
            kAudioUnitProperty_StreamFormat,
            scope,
            element,
            &format,
            UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        )
        guard status == noErr else {
            throw AudioEngineError.coreAudioFailure(stage: stage, status: status)
        }
    }

    /// Queries downstream CoreAudio hardware + stream + AU latency (beyond `inTimeStamp.mHostTime`).
    private static func queryOutputHardwareLatencyNs(
        deviceID: AudioDeviceID,
        outputUnit: AudioUnit,
        outputSampleRate: Double
    ) -> UInt64 {
        let rate = max(8_000.0, outputSampleRate)
        var totalFrames: UInt32 = 0

        var devLat: UInt32 = 0
        var devLatSize = UInt32(MemoryLayout<UInt32>.size)
        var devAddr = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyLatency,
            mScope: kAudioDevicePropertyScopeOutput,
            mElement: kAudioObjectPropertyElementMain
        )
        if AudioObjectGetPropertyData(deviceID, &devAddr, 0, nil, &devLatSize, &devLat) == noErr {
            totalFrames &+= devLat
        }

        var streamsAddr = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyStreams,
            mScope: kAudioDevicePropertyScopeOutput,
            mElement: kAudioObjectPropertyElementMain
        )
        var streamsSize: UInt32 = 0
        if AudioObjectGetPropertyDataSize(deviceID, &streamsAddr, 0, nil, &streamsSize) == noErr,
           streamsSize >= UInt32(MemoryLayout<AudioStreamID>.size) {
            let count = Int(streamsSize) / MemoryLayout<AudioStreamID>.size
            var streamIDs = [AudioStreamID](repeating: 0, count: count)
            if AudioObjectGetPropertyData(deviceID, &streamsAddr, 0, nil, &streamsSize, &streamIDs) == noErr,
               let firstStream = streamIDs.first {
                var streamLat: UInt32 = 0
                var streamLatSize = UInt32(MemoryLayout<UInt32>.size)
                var streamLatAddr = AudioObjectPropertyAddress(
                    mSelector: kAudioStreamPropertyLatency,
                    mScope: kAudioObjectPropertyScopeGlobal,
                    mElement: kAudioObjectPropertyElementMain
                )
                if AudioObjectGetPropertyData(firstStream, &streamLatAddr, 0, nil, &streamLatSize, &streamLat) == noErr {
                    totalFrames &+= streamLat
                }
            }
        }

        var unitLatencySec: Float64 = 0.0
        var unitLatSize = UInt32(MemoryLayout<Float64>.size)
        _ = AudioUnitGetProperty(
            outputUnit,
            kAudioUnitProperty_Latency,
            kAudioUnitScope_Global,
            0,
            &unitLatencySec,
            &unitLatSize
        )

        let totalSec = (Double(totalFrames) / rate) + max(0.0, unitLatencySec.isFinite ? unitLatencySec : 0.0)
        // Sanity clamp to 2.0 seconds in case a buggy virtual driver reports garbage.
        let clampedSec = max(0.0, min(2.0, totalSec))
        return UInt64((clampedSec * 1_000_000_000.0).rounded())
    }

    private static func makeInterleavedFloat32ASBD(
        sampleRate: Double,
        channels: UInt32
    ) -> AudioStreamBasicDescription {
        let bytesPerSample = UInt32(MemoryLayout<Float>.size)
        let bytesPerFrame = bytesPerSample * channels
        return AudioStreamBasicDescription(
            mSampleRate: sampleRate,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: bytesPerFrame,
            mFramesPerPacket: 1,
            mBytesPerFrame: bytesPerFrame,
            mChannelsPerFrame: channels,
            mBitsPerChannel: bytesPerSample * 8,
            mReserved: 0
        )
    }
}
