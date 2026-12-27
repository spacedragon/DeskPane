import CoreAudio
import Foundation
import os

/// Telemetry snapshot combining network Opus packet/decode counters with Output-Only AUHAL metrics.
public struct NetworkAudioTelemetry: Equatable, Sendable {
    public let streamId: UInt16
    public let sampleRate: Double
    public let channels: Int
    public let frameDurationMs: Int
    public let rxPackets: UInt64
    public let decodedPackets: UInt64
    public let decodeErrors: UInt64
    public let lostPackets: UInt64
    public let outOfOrderPackets: UInt64
    public let rxPacketsPerSec: Double
    public let rxBitrateKbps: Double
    public let engineTelemetry: AudioEngineTelemetry?

    public init(
        streamId: UInt16,
        sampleRate: Double,
        channels: Int,
        frameDurationMs: Int,
        rxPackets: UInt64,
        decodedPackets: UInt64,
        decodeErrors: UInt64,
        lostPackets: UInt64,
        outOfOrderPackets: UInt64,
        rxPacketsPerSec: Double,
        rxBitrateKbps: Double,
        engineTelemetry: AudioEngineTelemetry?
    ) {
        self.streamId = streamId
        self.sampleRate = sampleRate
        self.channels = channels
        self.frameDurationMs = frameDurationMs
        self.rxPackets = rxPackets
        self.decodedPackets = decodedPackets
        self.decodeErrors = decodeErrors
        self.lostPackets = lostPackets
        self.outOfOrderPackets = outOfOrderPackets
        self.rxPacketsPerSec = rxPacketsPerSec
        self.rxBitrateKbps = rxBitrateKbps
        self.engineTelemetry = engineTelemetry
    }
}

/// Combined network audio + realtime AUHAL acoustic output clock snapshot for AV sync.
public struct NetworkAudioClockSnapshot: Equatable, Sendable {
    public let valid: Bool
    public let isActive: Bool
    public let isMuted: Bool
    public let hasActiveSignal: Bool
    public let generation: UInt64
    public let hostTimestampUs: UInt64
    public let macHostTimeNs: UInt64
    public let ringLatencyMs: Double
    public let hwOutputLatencyMs: Double
    public let driftPPM: Double
    public let inputPeakDBFS: Double
    public let underrunCount: UInt64
    public let overrunCount: UInt64
    public let rxPackets: UInt64
    public let lostPackets: UInt64
}

/// Low-latency remote network audio player:
/// `iroh` QUIC Opus Datagrams -> Apple `AudioToolbox` `OpusAudioDecoder` ->
/// lock-free `SPSCAudioRingBuffer` -> Output-Only `CoreAudioAUHALEngine`.
///
/// Opens ONLY an Output AUHAL (zero microphone TCC permission required) while preserving
/// volume/mute soft ramping, PI clock-drift compensation, output device hot-switching, and
/// real-time dBFS peak metering.
public final class NetworkAudioPlayer {
    private static let logger = Logger(subsystem: "com.deskpane.client", category: "NetworkAudioPlayer")

    private let engine: CoreAudioAUHALEngine?
    private let deviceProvider: AudioDeviceProviding?
    private let lock = NSLock()
    private let reconcileQueue = DispatchQueue(label: "com.deskpane.audio.network-reconcile", qos: .userInitiated)

    private var pcm = false
    public var isPCM: Bool {
        lock.lock()
        defer { lock.unlock() }
        return pcm
    }

    static func unpackS16LE(_ bytes: UnsafeRawPointer, into samples: UnsafeMutablePointer<Float>) {
        for i in 0..<480 {
            let raw = bytes.loadUnaligned(fromByteOffset: i * 2, as: Int16.self)
            samples[i] = Float(Int16(littleEndian: raw)) / 32768
        }
    }

    private var decoder: OpusAudioDecoder?
    private let decodeScratchCapacityFrames = 1920 // up to 40 ms @ 48 kHz
    private let decodeScratch: UnsafeMutablePointer<Float>

    private static let baseTargetLatencyMs: Double = 24.0
    private static let maxExtraLatencyMs: Double = 60.0

    private var _isActive = false
    private var _streamId: UInt16 = UInt16.max
    private var _sampleRate: Double = 48_000.0
    private var _channels: Int = 2
    private var _frameDurationMs: Int = 5
    private var _outputSelection: AudioOutputSelection = .systemDefault
    private var _activeOutputDevice: AudioDeviceDescriptor?
    private var _lastError: String?
    private var _extraBufferLatencyMs: Double = 0.0
    private var clockGeneration: UInt64 = 0
    private var lastAcceptedHostTsUs: UInt64 = 0

    // Packet/decode telemetry (protected by `lock`).
    private var lastArrivalNs: UInt64 = 0
    private var lastSeq: UInt16?
    private var rxPackets: UInt64 = 0
    private var decodedPackets: UInt64 = 0
    private var decodeErrors: UInt64 = 0
    private var lostPackets: UInt64 = 0
    private var outOfOrderPackets: UInt64 = 0
    private var rateWindowStartNs: UInt64 = 0
    private var rateWindowPackets: UInt64 = 0
    private var rateWindowBytes: UInt64 = 0
    private var rxPacketsPerSec: Double = 0.0
    private var rxBitrateKbps: Double = 0.0

    public var onStateChange: (() -> Void)?

    public convenience init(
        engine: CoreAudioAUHALEngine = CoreAudioAUHALEngine(),
        deviceProvider: AudioDeviceProviding = CoreAudioDeviceEnumerator()
    ) {
        self.init(output: engine, deviceProvider: deviceProvider)
    }

    /// Preserve packet decoding and loss tracking without creating a HAL
    /// engine, enumerating outputs or registering hardware listeners.
    public static func decodeOnly() -> NetworkAudioPlayer {
        NetworkAudioPlayer(output: nil, deviceProvider: nil)
    }

    private init(output engine: CoreAudioAUHALEngine?, deviceProvider: AudioDeviceProviding?) {
        self.engine = engine
        self.deviceProvider = deviceProvider
        let scratchCount = decodeScratchCapacityFrames * 2
        self.decodeScratch = UnsafeMutablePointer<Float>.allocate(capacity: scratchCount)
        self.decodeScratch.initialize(repeating: 0.0, count: scratchCount)

        self.engine?.onHardwareChange = { [weak self] _ in
            self?.handleHardwareChange()
        }
        self.engine?.startHardwareMonitoring()
    }

    deinit {
        engine?.onHardwareChange = nil
        engine?.stopHardwareMonitoring()
        engine?.stop()
        let scratchCount = decodeScratchCapacityFrames * 2
        decodeScratch.deinitialize(count: scratchCount)
        decodeScratch.deallocate()
    }

    public var isActive: Bool {
        lock.lock()
        defer { lock.unlock() }
        return _isActive
    }

    public var isEngineRunning: Bool {
        engine?.isRunning ?? false
    }

    public var activeOutputDevice: AudioDeviceDescriptor? {
        lock.lock()
        defer { lock.unlock() }
        return _activeOutputDevice
    }

    public var lastError: String? {
        lock.lock()
        defer { lock.unlock() }
        return _lastError
    }

    public func setVolume(_ volume: Float) {
        engine?.volume = volume
    }

    public func setMuted(_ muted: Bool) {
        engine?.isMuted = muted
    }

    /// Sets bounded extra target buffer latency (0...60 ms) for Media AV sync.
    /// Adjusts only the SPSC ring buffer's PI target setpoint without restarting AUHAL.
    public func setExtraBufferLatencyMs(_ extraMs: Double) {
        let clamped = extraMs.isFinite ? max(0.0, min(Self.maxExtraLatencyMs, extraMs)) : 0.0
        lock.lock()
        _extraBufferLatencyMs = clamped
        let active = _isActive
        lock.unlock()
        if active {
            engine?.setDynamicTargetBufferLatencyMs(Self.baseTargetLatencyMs + clamped)
        }
    }

    public func setOutputSelection(_ selection: AudioOutputSelection) {
        lock.lock()
        _outputSelection = selection
        let active = _isActive
        lock.unlock()
        if active {
            reconcileOutputDevice()
        }
    }

    public func start(
        streamId: UInt16 = UInt16.max,
        sampleRate: Double = 48_000.0,
        channels: Int = 2,
        frameDurationMs: Int = 5,
        outputSelection: AudioOutputSelection = .systemDefault,
        volume: Float = 1.0,
        muted: Bool = false,
        pcm: Bool = false
    ) throws {
        let framesPerPacket = max(120, Int((sampleRate * Double(frameDurationMs) / 1000.0).rounded()))
        let newDecoder = pcm ? nil : try OpusAudioDecoder(
            sampleRate: sampleRate,
            channels: channels,
            framesPerPacket: framesPerPacket
        )

        lock.lock()
        self.pcm = pcm
        self.decoder = newDecoder
        self._isActive = true
        self._streamId = streamId
        self._sampleRate = sampleRate
        self._channels = channels
        self._frameDurationMs = frameDurationMs
        self._outputSelection = outputSelection
        self._lastError = nil
        self.lastArrivalNs = 0
        self.lastSeq = nil
        self.clockGeneration &+= 1
        self.lastAcceptedHostTsUs = 0
        self._extraBufferLatencyMs = 0.0
        self.rxPackets = 0
        self.decodedPackets = 0
        self.decodeErrors = 0
        self.lostPackets = 0
        self.outOfOrderPackets = 0
        self.rateWindowStartNs = DispatchTime.now().uptimeNanoseconds
        self.rateWindowPackets = 0
        self.rateWindowBytes = 0
        self.rxPacketsPerSec = 0.0
        self.rxBitrateKbps = 0.0
        lock.unlock()

        engine?.volume = volume
        engine?.isMuted = muted
        reconcileOutputDevice()
    }

    public func stop() {
        lock.lock()
        let wasActive = _isActive
        _isActive = false
        decoder = nil
        _activeOutputDevice = nil
        _lastError = nil
        lastSeq = nil
        lastAcceptedHostTsUs = 0
        _extraBufferLatencyMs = 0.0
        clockGeneration &+= 1
        lock.unlock()

        engine?.stop()
        if wasActive {
            onStateChange?()
        }
    }

    public func pushOpusPacket(streamId: UInt16, seq: UInt16, timestampUs: UInt64,
                               dataPtr: UnsafeRawPointer, byteCount: Int) -> Int32 {
        pushPacket(isPCM: false, streamId: streamId, seq: seq, timestampUs: timestampUs,
                   dataPtr: dataPtr, byteCount: byteCount)
    }

    /// Decodes a single incoming audio datagram and writes PCM directly into Output-Only AUHAL's
    /// lock-free `SPSCAudioRingBuffer`. Thread-safe (serialized under `lock`).
    @discardableResult
    public func pushPacket(
        isPCM: Bool,
        streamId: UInt16,
        seq: UInt16,
        timestampUs: UInt64,
        dataPtr: UnsafeRawPointer,
        byteCount: Int
    ) -> Int32 {
        guard byteCount > 0 else { return -1 }

        lock.lock()
        defer { lock.unlock() }

        guard _isActive, isPCM == pcm else { return -2 }
        guard !pcm || (byteCount == 960 && _channels == 2 && _sampleRate == 48000 && _frameDurationMs == 5) else { decodeErrors &+= 1; return -1 }
        if streamId != _streamId {
            return 0
        }

        rxPackets &+= 1
        rateWindowPackets &+= 1
        rateWindowBytes &+= UInt64(byteCount)
        let nowNs = DispatchTime.now().uptimeNanoseconds
        let elapsedNs = nowNs &- rateWindowStartNs
        if elapsedNs >= 500_000_000 {
            let secs = Double(elapsedNs) / 1_000_000_000.0
            rxPacketsPerSec = Double(rateWindowPackets) / secs
            rxBitrateKbps = (Double(rateWindowBytes) * 8.0) / (secs * 1000.0)
            rateWindowStartNs = nowNs
            rateWindowPackets = 0
            rateWindowBytes = 0
        }

        // A suspended receiver may miss more than half the sequence space.
        // Discard the old clock anchor instead of concealing a stale burst.
        if lastArrivalNs != 0 && nowNs &- lastArrivalNs > 1_000_000_000 {
            lastSeq = nil
            clockGeneration &+= 1
            lastAcceptedHostTsUs = 0
        }
        lastArrivalNs = nowNs

        // Sequence tracking with 16-bit wraparound and bounded concealment.
        if let prev = lastSeq {
            let diff = seq &- prev
            if diff == 0 || diff >= 0x8000 {
                outOfOrderPackets &+= 1
                return 0
            } else if diff > 1 {
                let missing = Int(diff - 1)
                lostPackets &+= UInt64(missing)
                let concealCount = min(missing, 5) // cap concealment burst to 25 ms
                for _ in 0..<concealCount {
                    let frames = decoder?.concealLostPacket(into: decodeScratch) ?? 240
                    if pcm { decodeScratch.update(repeating: 0, count: 480) }
                    engine?.enqueueExternalPCM(decodeScratch, frameCount: frames, channelCount: _channels)
                }
            }
        }
        lastSeq = seq

        if timestampUs > 0 && lastAcceptedHostTsUs > 0 {
            let delta = Int64(bitPattern: timestampUs &- lastAcceptedHostTsUs)
            if delta.magnitude > 150_000 {
                // Large audio timestamp jump (e.g., Host device rebuild or long stall).
                clockGeneration &+= 1
            }
        }

        do {
            let frames: Int
            if let decoder {
                frames = try decoder.decodePacket(
                    dataPtr,
                    byteCount: byteCount,
                    into: decodeScratch,
                    maxOutputFrames: decodeScratchCapacityFrames
                )
            } else {
                Self.unpackS16LE(dataPtr, into: decodeScratch)
                frames = 240
            }
            if frames > 0 {
                decodedPackets &+= 1
                let written = engine?.enqueueExternalPCM(decodeScratch, frameCount: frames, channelCount: _channels) ?? 0
                if written > 0 && timestampUs > 0 {
                    engine?.publishExternalPCMHostTimestamp(hostTsUs: timestampUs, generation: clockGeneration)
                    lastAcceptedHostTsUs = timestampUs
                }
            }
            return Int32(frames)
        } catch {
            decodeErrors &+= 1
            guard let decoder else { return -3 }
            let frames = decoder.concealLostPacket(into: decodeScratch)
            engine?.enqueueExternalPCM(decodeScratch, frameCount: frames, channelCount: _channels)
            return -3
        }
    }

    public func currentClockSnapshot() -> NetworkAudioClockSnapshot {
        lock.lock()
        let active = _isActive
        let rx = rxPackets
        let lost = lostPackets
        let gen = clockGeneration
        lock.unlock()

        let muted = engine?.isMuted ?? true
        guard active, let clk = engine?.currentOutputClockSnapshot() else {
            return NetworkAudioClockSnapshot(
                valid: false,
                isActive: active,
                isMuted: muted,
                hasActiveSignal: false,
                generation: gen,
                hostTimestampUs: 0,
                macHostTimeNs: 0,
                ringLatencyMs: 0.0,
                hwOutputLatencyMs: 0.0,
                driftPPM: 0.0,
                inputPeakDBFS: -96.0,
                underrunCount: 0,
                overrunCount: 0,
                rxPackets: rx,
                lostPackets: lost
            )
        }
        return NetworkAudioClockSnapshot(
            valid: clk.valid,
            isActive: active,
            isMuted: muted,
            hasActiveSignal: clk.hasActiveInputSignal,
            generation: clk.generation,
            hostTimestampUs: clk.hostTimestampUs,
            macHostTimeNs: clk.macHostTimeNs,
            ringLatencyMs: clk.ringLatencyMs,
            hwOutputLatencyMs: clk.hwOutputLatencyMs,
            driftPPM: clk.driftPPM,
            inputPeakDBFS: clk.inputPeakDBFS,
            underrunCount: clk.underrunCount,
            overrunCount: clk.overrunCount,
            rxPackets: rx,
            lostPackets: lost
        )
    }

    public func currentTelemetry() -> NetworkAudioTelemetry {
        lock.lock()
        let snap = NetworkAudioTelemetry(
            streamId: _streamId,
            sampleRate: _sampleRate,
            channels: _channels,
            frameDurationMs: _frameDurationMs,
            rxPackets: rxPackets,
            decodedPackets: decodedPackets,
            decodeErrors: decodeErrors,
            lostPackets: lostPackets,
            outOfOrderPackets: outOfOrderPackets,
            rxPacketsPerSec: rxPacketsPerSec,
            rxBitrateKbps: rxBitrateKbps,
            engineTelemetry: engine?.currentTelemetry()
        )
        lock.unlock()
        return snap
    }

    // MARK: - Output Device Lifecycle

    private func handleHardwareChange() {
        reconcileQueue.async { [weak self] in
            self?.reconcileOutputDevice()
        }
    }

    public func reconcileOutputDevice() {
        guard let engine, let deviceProvider else { return }
        lock.lock()
        guard _isActive else {
            lock.unlock()
            return
        }
        let selection = _outputSelection
        let sampleRate = _sampleRate
        let channels = _channels
        lock.unlock()

        let outputs = deviceProvider.outputDevices()
        let defaultOut = deviceProvider.defaultOutputDeviceID()
        guard let outputDevice = AudioDeviceMatcher.resolveOutput(
            selection: selection,
            availableOutputs: outputs,
            defaultOutputDeviceID: defaultOut
        ) else {
            engine.stop()
            lock.lock()
            _activeOutputDevice = nil
            _lastError = "No macOS audio output device available"
            lock.unlock()
            onStateChange?()
            return
        }

        // Target ~24 ms jitter buffer in Output-Only AUHAL (absorbs Windows 10 ms WASAPI bursts
        // and VM/Wi-Fi jitter while staying within the 15-25 ms LAN audio latency budget).
        let config = AudioEngineConfiguration(
            externalSampleRate: sampleRate,
            externalChannels: channels,
            outputDeviceID: outputDevice.id,
            preferredIOBufferFrames: 128,
            targetBufferLatencyMs: Self.baseTargetLatencyMs
        )

        if engine.isRunning && engine.activeConfiguration == config {
            lock.lock()
            _activeOutputDevice = outputDevice
            _lastError = nil
            lock.unlock()
            return
        }

        do {
            try engine.start(configuration: config)
            lock.lock()
            _activeOutputDevice = outputDevice
            _lastError = nil
            clockGeneration &+= 1
            let extraMs = _extraBufferLatencyMs
            lock.unlock()
            if extraMs > 0.0 {
                engine.setDynamicTargetBufferLatencyMs(Self.baseTargetLatencyMs + extraMs)
            }
            Self.logger.info("NetworkAudioPlayer bound Output-Only AUHAL to \(outputDevice.name, privacy: .public)")
        } catch {
            engine.stop()
            lock.lock()
            _activeOutputDevice = nil
            _lastError = error.localizedDescription
            lock.unlock()
            Self.logger.error("NetworkAudioPlayer AUHAL start failed: \(error.localizedDescription, privacy: .public)")
        }
        onStateChange?()
    }
}
