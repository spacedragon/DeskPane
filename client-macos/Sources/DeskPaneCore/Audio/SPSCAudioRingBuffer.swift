import DeskPaneAudioAtomics
import Foundation

/// Lock-free telemetry snapshot exported from `SPSCAudioRingBuffer`.
public struct SPSCAudioRingBufferStats: Equatable, Sendable {
    public let availableFrames: Int
    public let capacityFrames: Int
    public let targetFillFrames: Int
    public let estimatedLatencyMs: Double
    public let underrunCount: UInt64
    public let overrunCount: UInt64
    public let driftCorrectionPPM: Double
    public let inputFramesWritten: UInt64
    public let outputFramesRead: UInt64
    public let inputPeakLinear: Float
    public let outputPeakLinear: Float

    /// Peak input signal level in dBFS (clamped to `-96.0` for silence).
    public var inputPeakDBFS: Double {
        Self.linearToDBFS(inputPeakLinear)
    }

    /// Peak output signal level in dBFS after gain/mute (clamped to `-96.0` for silence).
    public var outputPeakDBFS: Double {
        Self.linearToDBFS(outputPeakLinear)
    }

    /// True when incoming capture card audio exceeds the `-60 dBFS` digital noise floor.
    public var hasActiveInputSignal: Bool {
        inputPeakDBFS > -60.0
    }

    public static func linearToDBFS(_ linear: Float) -> Double {
        guard linear.isFinite, linear > 1.5848932e-5 else { return -96.0 } // <= -96 dBFS
        return max(-96.0, 20.0 * log10(Double(linear)))
    }

    public init(
        availableFrames: Int,
        capacityFrames: Int,
        targetFillFrames: Int,
        estimatedLatencyMs: Double,
        underrunCount: UInt64,
        overrunCount: UInt64,
        driftCorrectionPPM: Double,
        inputFramesWritten: UInt64,
        outputFramesRead: UInt64,
        inputPeakLinear: Float = 0.0,
        outputPeakLinear: Float = 0.0
    ) {
        self.availableFrames = availableFrames
        self.capacityFrames = capacityFrames
        self.targetFillFrames = targetFillFrames
        self.estimatedLatencyMs = estimatedLatencyMs
        self.underrunCount = underrunCount
        self.overrunCount = overrunCount
        self.driftCorrectionPPM = driftCorrectionPPM
        self.inputFramesWritten = inputFramesWritten
        self.outputFramesRead = outputFramesRead
        self.inputPeakLinear = inputPeakLinear
        self.outputPeakLinear = outputPeakLinear
    }
}

private struct RingBufferAtomics {
    var writeIndex = DeskPaneAtomicUInt64()
    var readIndex = DeskPaneAtomicUInt64()
    var dynamicTargetFillFrames = DeskPaneAtomicUInt32()
    var targetGainBits = DeskPaneAtomicUInt32()
    var mutedFlag = DeskPaneAtomicUInt32()
    var underrunCount = DeskPaneAtomicUInt64()
    var producerOverrunCount = DeskPaneAtomicUInt64()
    var consumerTrimCount = DeskPaneAtomicUInt64()
    var driftCorrectionPPMBits = DeskPaneAtomicUInt32()
    var inputFramesWritten = DeskPaneAtomicUInt64()
    var outputFramesRead = DeskPaneAtomicUInt64()
    var inputPeakBits = DeskPaneAtomicUInt32()
    var outputPeakBits = DeskPaneAtomicUInt32()
    // Lock-free seqlock anchoring producer writeIndex to unwrapped 64-bit Host QPC microseconds.
    var tsSeq = DeskPaneAtomicUInt64()
    var tsAnchorWriteIndex = DeskPaneAtomicUInt64()
    var tsAnchorHostUs = DeskPaneAtomicUInt64()
    var tsAnchorGen = DeskPaneAtomicUInt64()
}

/// Real-time-safe, lock-free Single-Producer Single-Consumer (SPSC) stereo audio ring buffer
/// with integrated sample-rate conversion, PI clock-drift compensation, overrun/underrun
/// click suppression, and smooth floating-point gain / soft-mute ramping.
///
/// Realtime IO Thread Guarantees:
/// - `writeInterleaved*` (Producer thread) and `readInterleaved*` (Consumer thread) perform
///   ZERO locks, ZERO heap allocations, ZERO Objective-C/Swift runtime locks, and ZERO logging.
/// - Strict SPSC ownership: `writeIndex` is modified exclusively by the producer; `readIndex`
///   is modified exclusively by the consumer.
public final class SPSCAudioRingBuffer {
    public let capacityFrames: Int
    public let inputSampleRate: Double
    public let outputSampleRate: Double
    public let targetFillFrames: Int
    public let maxFillFrames: Int
    public let primingFrames: Int
    public let driftCompensationEnabled: Bool
    public let maxDriftRatio: Double
    public let gainRampDurationSeconds: Double

    private let mask: UInt64
    private let nominalRatio: Double
    private let gainStepPerFrame: Float
    private let fadeInFrames: Int
    private let underrunFadeFrames: Int
    private let piKp: Double
    private let piKi: Double
    private let enableStartupFadeIn: Bool

    // Pre-allocated raw buffers (zero runtime allocation after init).
    private let samples: UnsafeMutablePointer<Float>
    private let atomics: UnsafeMutablePointer<RingBufferAtomics>

    // Producer-thread-only metering state.
    private var smoothedInputPeak: Float = 0.0

    // Consumer-thread-only state (strictly owned by consumer IO thread).
    private var smoothedOutputPeak: Float = 0.0
    private var fractionalPhase: Double = 0.0
    private var prevL: Float = 0.0
    private var prevR: Float = 0.0
    private var lastOutL: Float = 0.0
    private var lastOutR: Float = 0.0
    private var currentGain: Float
    // Extra fill that absorbs the arrival stalls seen on this stream. Consumer-owned.
    // Only the network output path opts in. Frames are input frames.
    private let networkRecovery: Bool
    private let stallMarginFrames: Int
    private let maxStallReserveFrames: Int
    private var stallReserve = 0
    /// How far the current stall has cut into the margin, so that it counts once. Cleared
    /// after a second with the margin intact, by when the drift loop has added the reserve.
    private var stallShortfall = 0
    private var marginHeldSeconds = 0.0
    /// Silence played since the last underrun.
    private var silentFrames = 0
    private var lowestFill = Int.max
    private var lowestFillWindow = 0.0
    /// `stallReserve` and `lowestFill` from before the current stall, in case it proves
    /// to be an outage.
    private var beforeStall = (reserve: 0, lowestFill: Int.max)
    private var isPrimed: Bool
    private var needsFadeIn: Bool
    private var fadeInProgress: Int = 0
    private var smoothedFillFrames: Double
    private var fillIntegrator: Double = 0.0
    private var currentDriftAdjustment: Double = 0.0
    private var lastReadValidAudio: Bool = false
    private var lastReadStartIndex: UInt64 = 0
    private var lastReadStartPhase: Double = 0.0

    /// Creates a new lock-free stereo SPSC ring buffer.
    ///
    /// - Parameters:
    ///   - capacityFrames: Minimum capacity in stereo frames; rounded up to a power of two (min 256).
    ///   - inputSampleRate: Input stream sample rate in Hz (e.g. 48000).
    ///   - outputSampleRate: Output stream sample rate in Hz (e.g. 48000 or 44100).
    ///   - targetLatencyMs: Target buffer fill level in milliseconds (default 12 ms, within 10-16 ms).
    ///   - maxFillFrames: Optional high-water mark above which consumer smoothly crossfade-trims back to `targetFillFrames`.
    ///   - primingFrames: Frames required before consumer begins outputting audio (default 0; live engine typically uses `targetFillFrames`).
    ///   - driftCompensationEnabled: Enables smooth PI clock-drift resampling around `targetFillFrames`.
    ///   - maxDriftRatio: Maximum drift rate adjustment fraction (default 0.005 = ±0.5% / ±5000 ppm).
    ///   - gainRampDurationSeconds: Smooth gain/mute ramp time in seconds (default 5 ms).
    ///   - initialGain: Initial linear gain (`0.0...2.0`, default `1.0`).
    ///   - initialMuted: Initial mute state (default `false`).
    ///   - enableStartupFadeIn: Applies a short fade-in on startup and after underrun recovery (default `true`).
    public init(
        capacityFrames: Int = 8192,
        inputSampleRate: Double = 48_000.0,
        outputSampleRate: Double = 48_000.0,
        targetLatencyMs: Double = 12.0,
        maxFillFrames: Int? = nil,
        primingFrames: Int = 0,
        driftCompensationEnabled: Bool = true,
        maxDriftRatio: Double = 0.005,
        gainRampDurationSeconds: Double = 0.005,
        initialGain: Float = 1.0,
        initialMuted: Bool = false,
        enableStartupFadeIn: Bool = true,
        networkRecovery: Bool = false
    ) {
        let clampedInputRate = max(8_000.0, inputSampleRate.isFinite ? inputSampleRate : 48_000.0)
        let clampedOutputRate = max(8_000.0, outputSampleRate.isFinite ? outputSampleRate : 48_000.0)
        let pow2Capacity = Self.nextPowerOfTwo(max(256, capacityFrames))

        self.capacityFrames = pow2Capacity
        self.mask = UInt64(pow2Capacity - 1)
        self.inputSampleRate = clampedInputRate
        self.outputSampleRate = clampedOutputRate
        self.nominalRatio = clampedInputRate / clampedOutputRate

        let computedTarget = Int((clampedInputRate * max(1.0, targetLatencyMs) / 1000.0).rounded())
        let safeTarget = min(max(32, computedTarget), pow2Capacity / 2)
        self.targetFillFrames = safeTarget

        let defaultMaxFill = min(pow2Capacity - 64, max(safeTarget * 3, safeTarget + 512))
        if let maxFillFrames {
            self.maxFillFrames = min(pow2Capacity - 16, max(safeTarget + 32, maxFillFrames))
        } else {
            self.maxFillFrames = max(safeTarget + 32, defaultMaxFill)
        }

        self.primingFrames = min(max(0, primingFrames), pow2Capacity / 2)
        self.driftCompensationEnabled = driftCompensationEnabled
        self.maxDriftRatio = max(0.0, min(0.05, maxDriftRatio))
        self.gainRampDurationSeconds = max(0.0005, gainRampDurationSeconds)
        self.networkRecovery = networkRecovery
        self.stallMarginFrames = Int(clampedInputRate * 0.006)
        self.maxStallReserveFrames = Int(clampedInputRate * 0.020)
        self.enableStartupFadeIn = enableStartupFadeIn

        let rampFrames = max(1.0, clampedOutputRate * self.gainRampDurationSeconds)
        self.gainStepPerFrame = Float(1.0 / rampFrames)
        self.fadeInFrames = max(16, Int((clampedOutputRate * 0.004).rounded()))
        self.underrunFadeFrames = max(16, min(128, Int((clampedOutputRate * 0.002).rounded())))

        // Critically damped (zeta = 1.0, omega_n = 0.5 rad/s) PI loop normalized to input sample rate:
        // R * kp = 2 * zeta * omega_n = 1.0, R * ki = omega_n^2 = 0.25.
        self.piKp = 1.0 / clampedInputRate
        self.piKi = 0.25 / clampedInputRate

        let clampedGain = Self.clampGain(initialGain)
        self.currentGain = initialMuted ? 0.0 : clampedGain
        self.isPrimed = self.primingFrames == 0
        self.needsFadeIn = enableStartupFadeIn
        self.smoothedFillFrames = Double(safeTarget)

        let totalFloats = pow2Capacity * 2
        self.samples = UnsafeMutablePointer<Float>.allocate(capacity: totalFloats)
        self.samples.initialize(repeating: 0.0, count: totalFloats)

        self.atomics = UnsafeMutablePointer<RingBufferAtomics>.allocate(capacity: 1)
        self.atomics.initialize(to: RingBufferAtomics())
        dp_atomic_u64_init(&atomics.pointee.writeIndex, 0)
        dp_atomic_u64_init(&atomics.pointee.readIndex, 0)
        dp_atomic_u32_init(&atomics.pointee.dynamicTargetFillFrames, UInt32(safeTarget))
        dp_atomic_u32_init(&atomics.pointee.targetGainBits, clampedGain.bitPattern)
        dp_atomic_u32_init(&atomics.pointee.mutedFlag, initialMuted ? 1 : 0)
        dp_atomic_u64_init(&atomics.pointee.underrunCount, 0)
        dp_atomic_u64_init(&atomics.pointee.producerOverrunCount, 0)
        dp_atomic_u64_init(&atomics.pointee.consumerTrimCount, 0)
        dp_atomic_u32_init(&atomics.pointee.driftCorrectionPPMBits, Float(0.0).bitPattern)
        dp_atomic_u64_init(&atomics.pointee.inputFramesWritten, 0)
        dp_atomic_u64_init(&atomics.pointee.outputFramesRead, 0)
        dp_atomic_u32_init(&atomics.pointee.inputPeakBits, Float(0.0).bitPattern)
        dp_atomic_u32_init(&atomics.pointee.outputPeakBits, Float(0.0).bitPattern)
        dp_atomic_u64_init(&atomics.pointee.tsSeq, 0)
        dp_atomic_u64_init(&atomics.pointee.tsAnchorWriteIndex, 0)
        dp_atomic_u64_init(&atomics.pointee.tsAnchorHostUs, 0)
        dp_atomic_u64_init(&atomics.pointee.tsAnchorGen, 0)
    }

    deinit {
        samples.deinitialize(count: capacityFrames * 2)
        samples.deallocate()
        atomics.deinitialize(count: 1)
        atomics.deallocate()
    }

    // MARK: - Lock-Free Control API (Safe from any thread)

    /// Sets linear playback gain (`0.0...2.0`), smoothly ramped on the consumer thread.
    public func setGain(_ gain: Float) {
        let clamped = Self.clampGain(gain)
        dp_atomic_u32_store_release(&atomics.pointee.targetGainBits, clamped.bitPattern)
    }

    /// Returns the currently configured target gain.
    public var targetGain: Float {
        Float(bitPattern: dp_atomic_u32_load_acquire(&atomics.pointee.targetGainBits))
    }

    /// Enables or disables soft mute, smoothly ramped on the consumer thread to prevent clicks.
    public func setMuted(_ muted: Bool) {
        dp_atomic_u32_store_release(&atomics.pointee.mutedFlag, muted ? 1 : 0)
    }

    /// Returns the currently configured mute state.
    public var isMuted: Bool {
        dp_atomic_u32_load_acquire(&atomics.pointee.mutedFlag) != 0
    }

    /// Dynamically adjusts the PI loop's target fill level within safe bounds without restarting audio.
    /// Clamped between base `targetFillFrames` and `capacityFrames / 2` so headroom is always preserved.
    public func setDynamicTargetFillFrames(_ frames: Int) {
        let upper = max(targetFillFrames, min(capacityFrames / 2, capacityFrames - 512))
        let clamped = max(targetFillFrames, min(upper, frames))
        dp_atomic_u32_store_release(&atomics.pointee.dynamicTargetFillFrames, UInt32(clamped))
    }

    /// Returns the currently active dynamic target fill level in input frames.
    public var currentTargetFillFrames: Int {
        Int(dp_atomic_u32_load_acquire(&atomics.pointee.dynamicTargetFillFrames))
    }

    /// Producer-thread-only: anchors the current `writeIndex` (end of the latest written packet)
    /// to an unwrapped 64-bit Host QPC microsecond timestamp via a lock-free seqlock.
    public func publishHostTimestampAnchor(hostTsUs: UInt64, generation: UInt64) {
        guard hostTsUs > 0 else { return }
        let curW = dp_atomic_u64_load_relaxed(&atomics.pointee.writeIndex)
        let seq = dp_atomic_u64_load_relaxed(&atomics.pointee.tsSeq)
        dp_atomic_u64_store_release(&atomics.pointee.tsSeq, seq &+ 1)
        dp_atomic_u64_store_relaxed(&atomics.pointee.tsAnchorWriteIndex, curW)
        dp_atomic_u64_store_relaxed(&atomics.pointee.tsAnchorHostUs, hostTsUs)
        dp_atomic_u64_store_relaxed(&atomics.pointee.tsAnchorGen, generation)
        dp_atomic_u64_store_release(&atomics.pointee.tsSeq, seq &+ 2)
    }

    /// Consumer-thread-only: resolves the Host QPC timestamp (microseconds) of the first sample
    /// rendered by the most recent `readInterleaved*` call, if that block played valid primed audio.
    public func lastRenderedSampleHostTimestamp() -> (hostTsUs: UInt64, generation: UInt64)? {
        guard lastReadValidAudio else { return nil }
        for _ in 0..<2 {
            let s1 = dp_atomic_u64_load_acquire(&atomics.pointee.tsSeq)
            if (s1 & 1) != 0 || s1 == 0 { return nil }
            let anchorW = dp_atomic_u64_load_relaxed(&atomics.pointee.tsAnchorWriteIndex)
            let anchorTs = dp_atomic_u64_load_relaxed(&atomics.pointee.tsAnchorHostUs)
            let anchorGen = dp_atomic_u64_load_relaxed(&atomics.pointee.tsAnchorGen)
            let s2 = dp_atomic_u64_load_acquire(&atomics.pointee.tsSeq)
            if s1 == s2 {
                guard anchorTs > 0 else { return nil }
                let diffFrames = Double(Int64(bitPattern: anchorW &- lastReadStartIndex)) - lastReadStartPhase
                if abs(diffFrames) > Double(capacityFrames) { return nil }
                let deltaUs = (diffFrames / inputSampleRate) * 1_000_000.0
                let sampleTs = Double(anchorTs) - deltaUs
                guard sampleTs.isFinite && sampleTs > 0 else { return nil }
                return (UInt64(sampleTs.rounded()), anchorGen)
            }
        }
        return nil
    }

    /// Returns the instantaneous number of stereo frames currently queued in the ring buffer.
    public var availableFrames: Int {
        let w = dp_atomic_u64_load_acquire(&atomics.pointee.writeIndex)
        let r = dp_atomic_u64_load_acquire(&atomics.pointee.readIndex)
        return Int(w &- r)
    }

    /// Returns a lock-free telemetry snapshot safe to call from UI / stats timers.
    public func stats() -> SPSCAudioRingBufferStats {
        let w = dp_atomic_u64_load_acquire(&atomics.pointee.writeIndex)
        let r = dp_atomic_u64_load_acquire(&atomics.pointee.readIndex)
        let avail = Int(w &- r)
        let underruns = dp_atomic_u64_load_relaxed(&atomics.pointee.underrunCount)
        let prodOverruns = dp_atomic_u64_load_relaxed(&atomics.pointee.producerOverrunCount)
        let consTrims = dp_atomic_u64_load_relaxed(&atomics.pointee.consumerTrimCount)
        let ppmBits = dp_atomic_u32_load_relaxed(&atomics.pointee.driftCorrectionPPMBits)
        let driftPPM = Double(Float(bitPattern: ppmBits))
        let written = dp_atomic_u64_load_relaxed(&atomics.pointee.inputFramesWritten)
        let read = dp_atomic_u64_load_relaxed(&atomics.pointee.outputFramesRead)
        let inPeak = Float(bitPattern: dp_atomic_u32_load_relaxed(&atomics.pointee.inputPeakBits))
        let outPeak = Float(bitPattern: dp_atomic_u32_load_relaxed(&atomics.pointee.outputPeakBits))

        let activeTarget = Int(dp_atomic_u32_load_acquire(&atomics.pointee.dynamicTargetFillFrames))

        return SPSCAudioRingBufferStats(
            availableFrames: avail,
            capacityFrames: capacityFrames,
            targetFillFrames: activeTarget,
            estimatedLatencyMs: (Double(avail) / inputSampleRate) * 1000.0,
            underrunCount: underruns,
            overrunCount: prodOverruns &+ consTrims,
            driftCorrectionPPM: driftPPM,
            inputFramesWritten: written,
            outputFramesRead: read,
            inputPeakLinear: inPeak,
            outputPeakLinear: outPeak
        )
    }

    /// Resets indices and consumer DSP state. Call only when both producer and consumer are stopped.
    public func reset() {
        dp_atomic_u64_store_relaxed(&atomics.pointee.writeIndex, 0)
        dp_atomic_u64_store_relaxed(&atomics.pointee.readIndex, 0)
        dp_atomic_u32_store_relaxed(&atomics.pointee.dynamicTargetFillFrames, UInt32(targetFillFrames))
        dp_atomic_u64_store_relaxed(&atomics.pointee.underrunCount, 0)
        dp_atomic_u64_store_relaxed(&atomics.pointee.producerOverrunCount, 0)
        dp_atomic_u64_store_relaxed(&atomics.pointee.consumerTrimCount, 0)
        dp_atomic_u32_store_relaxed(&atomics.pointee.driftCorrectionPPMBits, Float(0.0).bitPattern)
        dp_atomic_u64_store_relaxed(&atomics.pointee.inputFramesWritten, 0)
        dp_atomic_u64_store_relaxed(&atomics.pointee.outputFramesRead, 0)
        dp_atomic_u32_store_relaxed(&atomics.pointee.inputPeakBits, Float(0.0).bitPattern)
        dp_atomic_u32_store_relaxed(&atomics.pointee.outputPeakBits, Float(0.0).bitPattern)
        dp_atomic_u64_store_relaxed(&atomics.pointee.tsSeq, 0)
        dp_atomic_u64_store_relaxed(&atomics.pointee.tsAnchorWriteIndex, 0)
        dp_atomic_u64_store_relaxed(&atomics.pointee.tsAnchorHostUs, 0)
        dp_atomic_u64_store_relaxed(&atomics.pointee.tsAnchorGen, 0)

        smoothedInputPeak = 0.0
        smoothedOutputPeak = 0.0

        fractionalPhase = 0.0
        prevL = 0.0
        prevR = 0.0
        lastOutL = 0.0
        lastOutR = 0.0
        stallReserve = 0
        stallShortfall = 0
        marginHeldSeconds = 0.0
        silentFrames = 0
        lowestFill = Int.max
        lowestFillWindow = 0.0
        beforeStall = (0, Int.max)
        isPrimed = primingFrames == 0
        needsFadeIn = enableStartupFadeIn
        fadeInProgress = 0
        smoothedFillFrames = Double(targetFillFrames)
        fillIntegrator = 0.0
        currentDriftAdjustment = 0.0
        lastReadValidAudio = false
        lastReadStartIndex = 0
        lastReadStartPhase = 0.0
    }

    // MARK: - Producer API (Input Realtime IO Thread Only)

    /// Writes interleaved stereo Float32 frames into the ring buffer.
    /// Returns the number of frames actually written (less than `frameCount` only on buffer overrun).
    @discardableResult
    public func writeInterleavedStereo(_ src: UnsafePointer<Float>, frameCount: Int) -> Int {
        writeInterleavedMultiChannel(src, frameCount: frameCount, channelCount: 2)
    }

    /// Writes interleaved Float32 frames with arbitrary channel count (`1` mono upmixed to stereo,
    /// `2` stereo, or `>2` taking channels 0 and 1). Lock-free and allocation-free.
    @discardableResult
    public func writeInterleavedMultiChannel(
        _ src: UnsafePointer<Float>,
        frameCount: Int,
        channelCount: Int
    ) -> Int {
        guard frameCount > 0 && channelCount > 0 else { return 0 }

        let w = dp_atomic_u64_load_relaxed(&atomics.pointee.writeIndex)
        let r = dp_atomic_u64_load_acquire(&atomics.pointee.readIndex)
        let used = Int(w &- r)
        let freeFrames = max(0, capacityFrames - used)

        let framesToWrite: Int
        if frameCount > freeFrames {
            framesToWrite = freeFrames
            _ = dp_atomic_u64_fetch_add_relaxed(&atomics.pointee.producerOverrunCount, 1)
        } else {
            framesToWrite = frameCount
        }

        // Track lock-free input peak level (fast attack, gentle per-block decay).
        var blockInputPeak: Float = 0.0
        let inspectSamples = frameCount * channelCount
        if channelCount == 2 {
            for i in 0..<inspectSamples {
                let a = abs(src[i])
                if a.isFinite && a > blockInputPeak { blockInputPeak = a }
            }
        } else if channelCount == 1 {
            for i in 0..<frameCount {
                let a = abs(src[i])
                if a.isFinite && a > blockInputPeak { blockInputPeak = a }
            }
        } else {
            var idx = 0
            for _ in 0..<frameCount {
                let a0 = abs(src[idx])
                let a1 = abs(src[idx + 1])
                if a0.isFinite && a0 > blockInputPeak { blockInputPeak = a0 }
                if a1.isFinite && a1 > blockInputPeak { blockInputPeak = a1 }
                idx += channelCount
            }
        }
        smoothedInputPeak = max(blockInputPeak, smoothedInputPeak * 0.88)
        dp_atomic_u32_store_relaxed(&atomics.pointee.inputPeakBits, smoothedInputPeak.bitPattern)

        guard framesToWrite > 0 else { return 0 }

        let startIndex = Int(w & mask)
        let firstPart = min(framesToWrite, capacityFrames - startIndex)
        let secondPart = framesToWrite - firstPart

        if channelCount == 2 {
            // Fast path: memcpy-backed contiguous stereo copy (at most two segments across wraparound).
            samples.advanced(by: startIndex * 2).update(from: src, count: firstPart * 2)
            if secondPart > 0 {
                samples.update(from: src.advanced(by: firstPart * 2), count: secondPart * 2)
            }
        } else if channelCount == 1 {
            writeMonoSegment(src: src, dstStartFrame: startIndex, count: firstPart)
            if secondPart > 0 {
                writeMonoSegment(src: src.advanced(by: firstPart), dstStartFrame: 0, count: secondPart)
            }
        } else {
            writeMultiChannelSegment(
                src: src,
                stride: channelCount,
                dstStartFrame: startIndex,
                count: firstPart
            )
            if secondPart > 0 {
                writeMultiChannelSegment(
                    src: src.advanced(by: firstPart * channelCount),
                    stride: channelCount,
                    dstStartFrame: 0,
                    count: secondPart
                )
            }
        }

        dp_atomic_u64_store_release(&atomics.pointee.writeIndex, w &+ UInt64(framesToWrite))
        _ = dp_atomic_u64_fetch_add_relaxed(&atomics.pointee.inputFramesWritten, UInt64(framesToWrite))
        return framesToWrite
    }

    // MARK: - Consumer API (Output Realtime IO Thread Only)

    /// Reads interleaved stereo Float32 frames into `dst`, applying sample-rate conversion,
    /// clock-drift compensation, overrun/underrun protection, and smooth gain/mute ramping.
    /// Always fills all `frameCount` output frames (with click-free silence on underrun).
    @discardableResult
    public func readInterleavedStereo(_ dst: UnsafeMutablePointer<Float>, frameCount: Int) -> Int {
        readInterleavedMultiChannel(dst, frameCount: frameCount, channelCount: 2)
    }

    /// Reads and writes output frames into an interleaved Float32 buffer of arbitrary channel count
    /// (`1` mono mixdown, `2` stereo, or `>2` stereo on ch0/1 with silence on remaining channels).
    @discardableResult
    public func readInterleavedMultiChannel(
        _ dst: UnsafeMutablePointer<Float>,
        frameCount: Int,
        channelCount: Int
    ) -> Int {
        guard frameCount > 0 && channelCount > 0 else { return 0 }

        let targetMuted = dp_atomic_u32_load_acquire(&atomics.pointee.mutedFlag) != 0
        let rawGain = Float(bitPattern: dp_atomic_u32_load_acquire(&atomics.pointee.targetGainBits))
        let targetGain: Float = targetMuted ? 0.0 : rawGain
        let activeTargetFill = Int(dp_atomic_u32_load_acquire(&atomics.pointee.dynamicTargetFillFrames))

        let w = dp_atomic_u64_load_acquire(&atomics.pointee.writeIndex)
        var r = dp_atomic_u64_load_relaxed(&atomics.pointee.readIndex)
        var available = Int(w &- r)

        // Priming gate: wait until buffer reaches primingFrames before unmuting initial output.
        if !isPrimed {
            if available >= primingFrames {
                keepStallSilence(activeTargetFill: activeTargetFill)
                isPrimed = true
                smoothedFillFrames = Double(available)
                fillIntegrator = 0.0
                currentDriftAdjustment = 0.0
            } else {
                lastReadValidAudio = false
                if silentFrames > 0 { silentFrames += frameCount }
                writeSilenceAndAdvanceGain(dst: dst, frameCount: frameCount, channelCount: channelCount, targetGain: targetGain)
                smoothedOutputPeak *= 0.88
                dp_atomic_u32_store_relaxed(&atomics.pointee.outputPeakBits, smoothedOutputPeak.bitPattern)
                _ = dp_atomic_u64_fetch_add_relaxed(&atomics.pointee.outputFramesRead, UInt64(frameCount))
                return frameCount
            }
        }

        // High-water overrun protection (strictly consumer-owned readIndex advance with short crossfade).
        var crossfadeOldRead: UInt64 = 0
        var crossfadeOldPhase: Double = 0.0
        var crossfadeOldPrevL: Float = 0.0
        var crossfadeOldPrevR: Float = 0.0
        var crossfadeRemaining: Int = 0
        var crossfadeTotal: Int = 0

        // The reserve overlaps a larger AV target instead of adding to it.
        let driftTarget = min(capacityFrames / 2, max(activeTargetFill, targetFillFrames + stallReserve))
        let effectiveMaxFill = min(
            capacityFrames - 64,
            max(maxFillFrames, driftTarget + max(targetFillFrames * 2, 1024))
        )

        if available > effectiveMaxFill {
            let framesToSkip = max(0, available - driftTarget)
            if framesToSkip > 0 {
                crossfadeOldRead = r
                crossfadeOldPhase = fractionalPhase
                crossfadeOldPrevL = prevL
                crossfadeOldPrevR = prevR

                r = r &+ UInt64(framesToSkip)
                available = Int(w &- r)
                fractionalPhase = 0.0

                let prevIdx = Int((r &- 1) & mask) * 2
                prevL = samples[prevIdx]
                prevR = samples[prevIdx + 1]

                crossfadeTotal = min(64, frameCount)
                crossfadeRemaining = crossfadeTotal

                smoothedFillFrames = Double(available)
                fillIntegrator = 0.0
                currentDriftAdjustment = 0.0
                dp_atomic_u32_store_relaxed(&atomics.pointee.driftCorrectionPPMBits, Float(0.0).bitPattern)
                _ = dp_atomic_u64_fetch_add_relaxed(&atomics.pointee.consumerTrimCount, 1)
            }
        } else if driftCompensationEnabled && available > 0 {
            updateDriftController(
                availableFrames: available,
                outputFrameCount: frameCount,
                targetFrames: driftTarget
            )
        }

        let blockStartReadIndex = r
        let blockStartPhase = fractionalPhase

        let step = nominalRatio * (1.0 + currentDriftAdjustment)
        var hitUnderrun = false
        var underrunDecayIndex = 0
        var fadeOutStartL: Float = lastOutL
        var fadeOutStartR: Float = lastOutR
        var blockOutputPeak: Float = 0.0

        for outFrame in 0..<frameCount {
            // Smooth linear gain / soft-mute ramp per output frame.
            if currentGain < targetGain {
                currentGain = min(targetGain, currentGain + gainStepPerFrame)
            } else if currentGain > targetGain {
                currentGain = max(targetGain, currentGain - gainStepPerFrame)
            }

            let remaining = Int(w &- r)
            var outL: Float = 0.0
            var outR: Float = 0.0

            if !hitUnderrun && remaining > 0 {
                let (sL, sR) = interpolateSample(
                    readIdx: r,
                    remaining: remaining,
                    phase: fractionalPhase,
                    prevL: prevL,
                    prevR: prevR
                )
                outL = sL
                outR = sR

                // Advance primary read pointer.
                fractionalPhase += step
                let advance = Int(fractionalPhase)
                if advance > 0 {
                    fractionalPhase -= Double(advance)
                    let clampedAdvance = min(advance, remaining)
                    let lastConsumedIdx = Int((r &+ UInt64(clampedAdvance - 1)) & mask) * 2
                    prevL = samples[lastConsumedIdx]
                    prevR = samples[lastConsumedIdx + 1]
                    r = r &+ UInt64(clampedAdvance)
                }

                // Apply crossfade blend if a high-water trim occurred at the start of this block.
                if crossfadeRemaining > 0 {
                    let oldRem = Int(w &- crossfadeOldRead)
                    if oldRem > 0 {
                        let (oldL, oldR) = interpolateSample(
                            readIdx: crossfadeOldRead,
                            remaining: oldRem,
                            phase: crossfadeOldPhase,
                            prevL: crossfadeOldPrevL,
                            prevR: crossfadeOldPrevR
                        )
                        let stepIndex = crossfadeTotal - crossfadeRemaining + 1
                        let alpha = Float(stepIndex) / Float(crossfadeTotal + 1)
                        outL = oldL * (1.0 - alpha) + outL * alpha
                        outR = oldR * (1.0 - alpha) + outR * alpha

                        crossfadeOldPhase += step
                        let oldAdv = Int(crossfadeOldPhase)
                        if oldAdv > 0 {
                            crossfadeOldPhase -= Double(oldAdv)
                            let clampedOldAdv = min(oldAdv, oldRem)
                            let oldPrevIdx = Int((crossfadeOldRead &+ UInt64(clampedOldAdv - 1)) & mask) * 2
                            crossfadeOldPrevL = samples[oldPrevIdx]
                            crossfadeOldPrevR = samples[oldPrevIdx + 1]
                            crossfadeOldRead = crossfadeOldRead &+ UInt64(clampedOldAdv)
                        }
                    }
                    crossfadeRemaining -= 1
                }

                // Short fade-in envelope on startup or after underrun recovery.
                if needsFadeIn {
                    let env = Float(fadeInProgress) / Float(fadeInFrames)
                    outL *= env
                    outR *= env
                    fadeInProgress += 1
                    if fadeInProgress >= fadeInFrames {
                        needsFadeIn = false
                    }
                }

                outL = sanitizeSample(outL * currentGain)
                outR = sanitizeSample(outR * currentGain)
                lastOutL = outL
                lastOutR = outR
            } else {
                if !hitUnderrun {
                    hitUnderrun = true
                    silentFrames = frameCount - outFrame
                    fadeOutStartL = lastOutL
                    fadeOutStartR = lastOutR
                    underrunDecayIndex = 0
                    _ = dp_atomic_u64_fetch_add_relaxed(&atomics.pointee.underrunCount, 1)
                    fractionalPhase = 0.0
                    prevL = 0.0
                    prevR = 0.0
                    if enableStartupFadeIn {
                        needsFadeIn = true
                        fadeInProgress = 0
                    }
                    if primingFrames > 0 {
                        isPrimed = false
                    }
                }

                if underrunDecayIndex < underrunFadeFrames {
                    let decay = 1.0 - (Float(underrunDecayIndex + 1) / Float(underrunFadeFrames))
                    outL = fadeOutStartL * decay
                    outR = fadeOutStartR * decay
                    underrunDecayIndex += 1
                } else {
                    outL = 0.0
                    outR = 0.0
                }
                lastOutL = outL
                lastOutR = outR
            }

            let absL = abs(outL)
            let absR = abs(outR)
            if absL > blockOutputPeak { blockOutputPeak = absL }
            if absR > blockOutputPeak { blockOutputPeak = absR }

            writeOutputFrame(dst: dst, frameIndex: outFrame, channelCount: channelCount, left: outL, right: outR)
        }

        if networkRecovery && !hitUnderrun {
            trackHeadroom(
                Int(w &- r),
                activeReserve: driftTarget - targetFillFrames,
                seconds: Double(frameCount) / outputSampleRate
            )
        }

        lastReadValidAudio = !hitUnderrun
        lastReadStartIndex = blockStartReadIndex
        lastReadStartPhase = blockStartPhase

        smoothedOutputPeak = max(blockOutputPeak, smoothedOutputPeak * 0.88)
        dp_atomic_u32_store_relaxed(&atomics.pointee.outputPeakBits, smoothedOutputPeak.bitPattern)
        dp_atomic_u64_store_release(&atomics.pointee.readIndex, r)
        _ = dp_atomic_u64_fetch_add_relaxed(&atomics.pointee.outputFramesRead, UInt64(frameCount))
        return frameCount
    }

    // MARK: - Private Realtime DSP Helpers

    /// Packets that stall still arrive, so the silence played meanwhile leaves the buffer
    /// fuller by just what it lacked. Keep that level. Draining it back to the base target
    /// would let the next stall of the same length interrupt the sound again.
    @inline(__always)
    private func keepStallSilence(activeTargetFill: Int) {
        guard silentFrames > 0 else { return }
        let gained = Int(Double(silentFrames) * nominalRatio)
        silentFrames = 0
        if networkRecovery && gained <= maxStallReserveFrames {
            let reserve = max(stallReserve, activeTargetFill - targetFillFrames)
            stallReserve = min(maxStallReserveFrames, reserve + gained)
            lowestFill = Int.max
            lowestFillWindow = 0.0
        } else if stallShortfall > 0 {
            // An outage, which no acceptable latency could bridge. Learn nothing from it.
            (stallReserve, lowestFill) = beforeStall
        }
        stallShortfall = 0
    }

    /// Raises the reserve when a stall leaves less than the margin, before it can cause an
    /// underrun. Gives latency back 1 ms at a time after each minute that did not need it.
    @inline(__always)
    private func trackHeadroom(_ remaining: Int, activeReserve: Int, seconds: Double) {
        let shortfall = stallMarginFrames - remaining
        if shortfall > stallShortfall {
            if stallShortfall == 0 { beforeStall = (stallReserve, lowestFill) }
            let reserve = activeReserve + shortfall - stallShortfall
            stallReserve = max(stallReserve, min(maxStallReserveFrames, reserve))
            stallShortfall = shortfall
        }
        marginHeldSeconds = shortfall > 0 ? 0 : marginHeldSeconds + seconds
        if marginHeldSeconds >= 1 { stallShortfall = 0 }

        lowestFill = min(lowestFill, remaining)
        lowestFillWindow += seconds
        guard lowestFillWindow >= 60.0 else { return }
        let step = Int(inputSampleRate * 0.001)
        if lowestFill >= stallMarginFrames + 2 * step {
            stallReserve = max(0, stallReserve - step)
        }
        lowestFill = Int.max
        lowestFillWindow = 0.0
    }

    @inline(__always)
    private func updateDriftController(availableFrames: Int, outputFrameCount: Int, targetFrames: Int) {
        let dt = Double(outputFrameCount) / outputSampleRate
        let emaAlpha = min(1.0, dt / 0.10) // 100 ms EMA smooths callback jitter without lagging PI loop.
        smoothedFillFrames += emaAlpha * (Double(availableFrames) - smoothedFillFrames)

        let error = smoothedFillFrames - Double(targetFrames)

        // Anti-windup integral accumulation.
        let maxIntegral = piKi > 0 ? (maxDriftRatio / piKi) : 0.0
        fillIntegrator = max(-maxIntegral, min(maxIntegral, fillIntegrator + error * dt))

        let control = piKp * error + piKi * fillIntegrator
        currentDriftAdjustment = max(-maxDriftRatio, min(maxDriftRatio, control))

        let ppm = Float(currentDriftAdjustment * 1_000_000.0)
        dp_atomic_u32_store_relaxed(&atomics.pointee.driftCorrectionPPMBits, ppm.bitPattern)
    }

    @inline(__always)
    private func interpolateSample(
        readIdx: UInt64,
        remaining: Int,
        phase: Double,
        prevL: Float,
        prevR: Float
    ) -> (Float, Float) {
        let idx1 = Int(readIdx & mask) * 2
        let p1L = samples[idx1]
        let p1R = samples[idx1 + 1]

        // Bit-exact fast path when fractional phase is effectively zero.
        if phase < 1e-9 {
            return (p1L, p1R)
        }

        let idx2 = (remaining >= 2) ? Int((readIdx &+ 1) & mask) * 2 : idx1
        let idx3 = (remaining >= 3) ? Int((readIdx &+ 2) & mask) * 2 : idx2

        let p2L = samples[idx2]
        let p2R = samples[idx2 + 1]
        let p3L = samples[idx3]
        let p3R = samples[idx3 + 1]

        let t = Float(phase)
        return (
            catmullRom(p0: prevL, p1: p1L, p2: p2L, p3: p3L, t: t),
            catmullRom(p0: prevR, p1: p1R, p2: p2R, p3: p3R, t: t)
        )
    }

    @inline(__always)
    private func catmullRom(p0: Float, p1: Float, p2: Float, p3: Float, t: Float) -> Float {
        let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3
        let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3
        let c = -0.5 * p0 + 0.5 * p2
        return ((a * t + b) * t + c) * t + p1
    }

    @inline(__always)
    private func sanitizeSample(_ x: Float) -> Float {
        guard x.isFinite else { return 0.0 }
        return max(-1.0, min(1.0, x))
    }

    @inline(__always)
    private func writeOutputFrame(
        dst: UnsafeMutablePointer<Float>,
        frameIndex: Int,
        channelCount: Int,
        left: Float,
        right: Float
    ) {
        let base = frameIndex * channelCount
        if channelCount == 2 {
            dst[base] = left
            dst[base + 1] = right
        } else if channelCount == 1 {
            dst[base] = 0.5 * (left + right)
        } else {
            dst[base] = left
            dst[base + 1] = right
            for ch in 2..<channelCount {
                dst[base + ch] = 0.0
            }
        }
    }

    @inline(__always)
    private func writeSilenceAndAdvanceGain(
        dst: UnsafeMutablePointer<Float>,
        frameCount: Int,
        channelCount: Int,
        targetGain: Float
    ) {
        for frame in 0..<frameCount {
            if currentGain < targetGain {
                currentGain = min(targetGain, currentGain + gainStepPerFrame)
            } else if currentGain > targetGain {
                currentGain = max(targetGain, currentGain - gainStepPerFrame)
            }
            let base = frame * channelCount
            for ch in 0..<channelCount {
                dst[base + ch] = 0.0
            }
        }
        lastOutL = 0.0
        lastOutR = 0.0
    }

    @inline(__always)
    private func writeMonoSegment(src: UnsafePointer<Float>, dstStartFrame: Int, count: Int) {
        var dstIdx = dstStartFrame * 2
        for i in 0..<count {
            let s = src[i]
            samples[dstIdx] = s
            samples[dstIdx + 1] = s
            dstIdx += 2
        }
    }

    @inline(__always)
    private func writeMultiChannelSegment(
        src: UnsafePointer<Float>,
        stride: Int,
        dstStartFrame: Int,
        count: Int
    ) {
        var dstIdx = dstStartFrame * 2
        var srcIdx = 0
        for _ in 0..<count {
            samples[dstIdx] = src[srcIdx]
            samples[dstIdx + 1] = src[srcIdx + 1]
            dstIdx += 2
            srcIdx += stride
        }
    }

    private static func nextPowerOfTwo(_ n: Int) -> Int {
        var v = 1
        while v < n {
            v <<= 1
        }
        return v
    }

    private static func clampGain(_ gain: Float) -> Float {
        guard gain.isFinite else { return 0.0 }
        return max(0.0, min(2.0, gain))
    }
}
