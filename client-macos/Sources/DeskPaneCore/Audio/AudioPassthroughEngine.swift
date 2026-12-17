import CoreAudio
import Foundation

/// CoreAudio HAL topology change notifications observed by the audio passthrough engine.
public enum AudioHardwareChangeEvent: Equatable, Sendable {
    case devicesChanged
    case defaultOutputDeviceChanged
}

/// Input source mode for `CoreAudioAUHALEngine`.
/// - `.hardwareInput`: dual-AUHAL capture-card passthrough (requires mic TCC permission).
/// - `.externalPCM`: Output-Only AUHAL reading decoded network PCM from `SPSCAudioRingBuffer`
///   without opening any hardware input device or requesting microphone permission.
public enum AudioEngineInputMode: Equatable, Sendable {
    case hardwareInput(deviceID: AudioDeviceID)
    case externalPCM(sampleRate: Double, channels: Int)
}

/// Configuration for starting an AUHAL audio session (dual-AUHAL passthrough or Output-Only external PCM).
public struct AudioEngineConfiguration: Equatable, Sendable {
    public let inputMode: AudioEngineInputMode
    public let inputDeviceID: AudioDeviceID
    public let outputDeviceID: AudioDeviceID
    public let preferredIOBufferFrames: UInt32
    public let targetBufferLatencyMs: Double

    public init(
        inputDeviceID: AudioDeviceID,
        outputDeviceID: AudioDeviceID,
        preferredIOBufferFrames: UInt32 = 128,
        targetBufferLatencyMs: Double = 12.0
    ) {
        self.inputMode = .hardwareInput(deviceID: inputDeviceID)
        self.inputDeviceID = inputDeviceID
        self.outputDeviceID = outputDeviceID
        self.preferredIOBufferFrames = preferredIOBufferFrames
        self.targetBufferLatencyMs = targetBufferLatencyMs
    }

    public init(
        externalSampleRate: Double = 48_000.0,
        externalChannels: Int = 2,
        outputDeviceID: AudioDeviceID,
        preferredIOBufferFrames: UInt32 = 128,
        targetBufferLatencyMs: Double = 18.0
    ) {
        self.inputMode = .externalPCM(sampleRate: externalSampleRate, channels: externalChannels)
        self.inputDeviceID = AudioDeviceID(kAudioObjectUnknown)
        self.outputDeviceID = outputDeviceID
        self.preferredIOBufferFrames = preferredIOBufferFrames
        self.targetBufferLatencyMs = targetBufferLatencyMs
    }
}

/// Live runtime telemetry from the active audio passthrough engine.
public struct AudioEngineTelemetry: Equatable, Sendable {
    public let inputSampleRate: Double
    public let outputSampleRate: Double
    public let inputBufferFrames: UInt32
    public let outputBufferFrames: UInt32
    public let ringStats: SPSCAudioRingBufferStats
    public let lastInputRenderError: OSStatus

    public var estimatedTotalLatencyMs: Double {
        let inputBufMs = (Double(inputBufferFrames) / max(1.0, inputSampleRate)) * 1000.0
        let outputBufMs = (Double(outputBufferFrames) / max(1.0, outputSampleRate)) * 1000.0
        return inputBufMs + outputBufMs + ringStats.estimatedLatencyMs
    }

    public init(
        inputSampleRate: Double,
        outputSampleRate: Double,
        inputBufferFrames: UInt32,
        outputBufferFrames: UInt32,
        ringStats: SPSCAudioRingBufferStats,
        lastInputRenderError: OSStatus = noErr
    ) {
        self.inputSampleRate = inputSampleRate
        self.outputSampleRate = outputSampleRate
        self.inputBufferFrames = inputBufferFrames
        self.outputBufferFrames = outputBufferFrames
        self.ringStats = ringStats
        self.lastInputRenderError = lastInputRenderError
    }
}

/// Realtime audio output sample clock observation anchored to macOS `mach_absolute_time()`
/// and Windows Host QPC microseconds.
public struct AudioOutputClockSnapshot: Equatable, Sendable {
    public let valid: Bool
    public let hostTimestampUs: UInt64
    public let macHostTimeNs: UInt64
    public let generation: UInt64
    public let ringLatencyMs: Double
    public let hwOutputLatencyMs: Double
    public let driftPPM: Double
    public let inputPeakDBFS: Double
    public let hasActiveInputSignal: Bool
    public let underrunCount: UInt64
    public let overrunCount: UInt64

    public init(
        valid: Bool,
        hostTimestampUs: UInt64,
        macHostTimeNs: UInt64,
        generation: UInt64,
        ringLatencyMs: Double,
        hwOutputLatencyMs: Double,
        driftPPM: Double,
        inputPeakDBFS: Double,
        hasActiveInputSignal: Bool,
        underrunCount: UInt64,
        overrunCount: UInt64
    ) {
        self.valid = valid
        self.hostTimestampUs = hostTimestampUs
        self.macHostTimeNs = macHostTimeNs
        self.generation = generation
        self.ringLatencyMs = ringLatencyMs
        self.hwOutputLatencyMs = hwOutputLatencyMs
        self.driftPPM = driftPPM
        self.inputPeakDBFS = inputPeakDBFS
        self.hasActiveInputSignal = hasActiveInputSignal
        self.underrunCount = underrunCount
        self.overrunCount = overrunCount
    }
}

/// Errors produced when configuring or starting CoreAudio AUHAL streams.
public enum AudioEngineError: Error, LocalizedError, Equatable, Sendable {
    case componentNotFound
    case coreAudioFailure(stage: String, status: OSStatus)
    case invalidDeviceFormat(String)

    public var errorDescription: String? {
        switch self {
        case .componentNotFound:
            return "CoreAudio AUHAL component not found"
        case let .coreAudioFailure(stage, status):
            return "CoreAudio \(stage) failed (OSStatus=\(status))"
        case let .invalidDeviceFormat(detail):
            return "Invalid audio device format: \(detail)"
        }
    }
}

/// Abstraction over the audio passthrough engine for dependency injection and deterministic testing.
public protocol AudioPassthroughEngine: AnyObject {
    var isRunning: Bool { get }
    var activeConfiguration: AudioEngineConfiguration? { get }
    var volume: Float { get set }
    var isMuted: Bool { get set }
    var onHardwareChange: ((AudioHardwareChangeEvent) -> Void)? { get set }
    var onEngineError: ((String) -> Void)? { get set }

    func startHardwareMonitoring()
    func stopHardwareMonitoring()
    func start(configuration: AudioEngineConfiguration) throws
    func stop()
    func currentTelemetry() -> AudioEngineTelemetry?
}
