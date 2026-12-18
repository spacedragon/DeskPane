import Foundation
import Testing
@testable import DeskPaneCore

@Suite("External network audio recovery")
struct NetworkAudioRecoveryTests {
    private func replay(recover: Bool, interrupt: Bool) -> (Int, [Int], [Int]) {
        let ring = SPSCAudioRingBuffer(
            capacityFrames: 16_384,
            targetLatencyMs: 24, primingFrames: 1152,
            networkRecovery: recover
        )
        let pcm = [Float](repeating: 0.006, count: 480)
        var out = [Float](repeating: 0, count: 256)
        var packet = 0
        var events = [Int]()
        var levels = [Int]()
        // First packet yields 120 frames on the test decoder. Deliver in pairs
        // and coalesce four bursts without dropping any PCM.
        func delivery(_ n: Int) -> Int {
            let pair = 5000 + (n / 2) * 10000
            if interrupt {
                for t in [1705000, 3905000, 6105000, 8255000] where pair >= t && pair < t + 19000 {
                    return t + 19000
                }
            }
            return pair
        }
        for cb in 0..<3750 {
            let now = (cb * 128 * 1000000 + 24000) / 48000 - 66900
            while delivery(packet) <= now {
                let n = packet == 0 ? 120 : 240
                let wrote = ring.writeInterleavedStereo(pcm, frameCount: n)
                precondition(wrote == n)
                packet += 1
            }
            _ = ring.readInterleavedStereo(&out, frameCount: 128)
            if ring.stats().underrunCount > events.count { events.append(cb) }
            levels.append(ring.availableFrames)
        }
        let final = ring.stats()
        #expect(final.outputFramesRead == 480000)
        #expect(final.inputFramesWritten == UInt64(packet * 240 - 120))
        #expect(final.overrunCount == 0)
        return (Int(final.underrunCount), events, levels)
    }

    @Test("The initial shortage is counted, repeated jitter costs fewer interruptions")
    func boundedRecovery() {
        let before = replay(recover: false, interrupt: true)
        let after = replay(recover: true, interrupt: true)
        #expect(before.0 == 4)
        #expect(after.0 > 0 && after.0 < before.0)
        #expect(after.1.first == before.1.first)
        #expect(after.2.max()! < 2400)
    }

    @Test("Healthy paired arrivals have identical startup, fill and consumption")
    func unchangedHealthy() {
        let before = replay(recover: false, interrupt: false)
        let after = replay(recover: true, interrupt: false)
        #expect(before.0 == 0 && after.0 == 0)
        #expect(after.2 == before.2)
    }

    @Test("Recovery neither stacks on a larger sync target nor survives a reset")
    func targetAndReset() {
        for reset in [false, true] {
            let ring = SPSCAudioRingBuffer(
                capacityFrames: 16_384,
                targetLatencyMs: 24,
                primingFrames: 1152,
                networkRecovery: true
            )
            var out = [Float](repeating: 0, count: 256)
            let pcm = [Float](repeating: 0.006, count: 2 * 2112)
            _ = ring.writeInterleavedStereo(pcm, frameCount: 1152)
            for _ in 0..<10 { _ = ring.readInterleavedStereo(&out, frameCount: 128) }
            #expect(ring.stats().underrunCount == 1)
            #expect(ring.lastRenderedSampleHostTimestamp() == nil)
            if reset {
                ring.reset()
            } else {
                ring.setDynamicTargetFillFrames(2112)
            }
            let target = reset ? 1152 : 2112
            _ = ring.writeInterleavedStereo(pcm, frameCount: target)
            _ = ring.readInterleavedStereo(&out, frameCount: 128)
            #expect(ring.currentTargetFillFrames == target)
            #expect(ring.stats().driftCorrectionPPM == 0)
            #expect(ring.stats().underrunCount == (reset ? 0 : 1))
        }
    }

    /// Plays Host audio from a virtual clock: 10 ms blocks of two packets, 1 ms of jitter,
    /// a Host clock 80 ppm fast and, on average every `stallEvery` seconds, a stall that
    /// holds packets for 10 to `longest` ms and then releases them together.
    private struct Link {
        let ring: SPSCAudioRingBuffer
        var underruns = [Double]()
        var levels = [Double]()
        var silentRuns = 0
        private let frames: Int
        private var random: UInt64
        private var out: [Float]
        private var callback = 0
        private var block = 0
        private var arrival = 0.0
        private var stall = (start: 0.0, end: 0.0)
        private let pcm = [Float](repeating: 0.5, count: 960)

        /// `outputFrames` is what the output device asks for each time.
        init(seed: UInt64, outputFrames: Int = 128) {
            let targetMs = max(24, Double(outputFrames) * 1.5 / 48)
            ring = SPSCAudioRingBuffer(
                capacityFrames: 16_384,
                targetLatencyMs: targetMs,
                primingFrames: Int(targetMs * 48),
                networkRecovery: true
            )
            frames = outputFrames
            random = seed
            out = [Float](repeating: 0, count: outputFrames * 2)
        }

        private mutating func uniform() -> Double {
            random = random &* 6_364_136_223_846_793_005 &+ 1_442_695_040_888_963_407
            return Double(random >> 33) / Double(UInt32.max / 2)
        }

        private mutating func nextArrival(_ stallEvery: Double?, _ longest: Double) -> Double {
            var at = Double(block) * 10 * (1 - 80e-6) + uniform()
            if let stallEvery {
                while at >= stall.end {
                    let start = stall.end - stallEvery * 1000 * log(max(1e-9, uniform()))
                    stall = (start, start + 10 + uniform() * (longest - 10))
                }
                if at >= stall.start { at = stall.end }
            }
            return max(at, arrival)
        }

        mutating func play(seconds: Double, stallEvery: Double?, longest: Double = 27) {
            let end = callback + Int(seconds * 48_000) / frames
            if arrival == 0 { arrival = nextArrival(stallEvery, longest) }
            while callback < end {
                let now = Double(callback * frames) / 48
                while arrival <= now {
                    _ = ring.writeInterleavedStereo(pcm, frameCount: 480)
                    block += 1
                    arrival = nextArrival(stallEvery, longest)
                }
                _ = ring.readInterleavedStereo(&out, frameCount: frames)
                if ring.stats().underrunCount > underruns.count { underruns.append(now / 1000) }
                if now > 1000, out.contains(0) { silentRuns += 1 }
                levels.append(Double(ring.availableFrames) / 48)
                callback += 1
            }
        }

        /// The output keeps asking while nothing arrives and nothing is owed later.
        mutating func pause(milliseconds: Int) {
            for _ in 0..<milliseconds * 48 / frames {
                _ = ring.readInterleavedStereo(&out, frameCount: frames)
            }
            underruns.append(Double(callback * frames) / 48_000)
        }

        func medianLevel(last seconds: Int) -> Double {
            let count = seconds * 48_000 / frames
            return levels.suffix(count).sorted()[count / 2]
        }
    }

    @Test("Recurring stalls stop interrupting playback after start-up", arguments: [1, 3])
    func stallsAreLearned(seed: UInt64) {
        var link = Link(seed: seed)
        link.play(seconds: 60, stallEvery: 3)
        let startup = link.underruns.count
        let silent = link.silentRuns
        #expect(startup <= 3)
        link.play(seconds: 300, stallEvery: 3)
        #expect(link.underruns.count == startup, "underruns at \(link.underruns)")
        #expect(link.silentRuns == silent)
        #expect(link.ring.stats().overrunCount == 0)
        #expect(link.medianLevel(last: 200) < 40)
    }

    @Test("Devices with large buffers learn from stalls too")
    func largeOutputBuffer() {
        var link = Link(seed: 1, outputFrames: 1024)
        link.play(seconds: 60, stallEvery: 3)
        let startup = link.underruns.count
        link.play(seconds: 300, stallEvery: 3)
        #expect(link.underruns.count == startup, "underruns at \(link.underruns)")
    }

    @Test("A steady link keeps its low latency, and a recovered one gets it back")
    func latencyIsReturned() {
        var steady = Link(seed: 1)
        steady.play(seconds: 60, stallEvery: nil)
        let base = steady.medianLevel(last: 30)
        #expect(steady.underruns.isEmpty && base < 25)

        var link = Link(seed: 1)
        link.play(seconds: 60, stallEvery: 3)
        let raised = link.medianLevel(last: 10)
        #expect(raised > base + 3)
        // 1 ms for each steady minute after the first.
        link.play(seconds: 390, stallEvery: nil)
        #expect(link.medianLevel(last: 10) < raised - 4)
        #expect(link.medianLevel(last: 10) > base - 1)
    }

    @Test("Outages and restarts on the same buffer neither raise the latency nor keep it raised")
    func outagesAreNotLearned() {
        var link = Link(seed: 1)
        link.play(seconds: 60, stallEvery: 3)
        link.play(seconds: 30, stallEvery: nil)
        let before = link.medianLevel(last: 10)
        #expect(before > 24 + 5)
        // The Host sends nothing for 300 ms and those packets never arrive, as in a
        // restart that keeps the output running.
        for _ in 0..<6 {
            link.pause(milliseconds: 300)
            link.play(seconds: 30, stallEvery: nil)
        }
        #expect(link.medianLevel(last: 10) < before + 1)
        // The next steady minutes still give latency back.
        link.play(seconds: 150, stallEvery: nil)
        #expect(link.medianLevel(last: 10) < before - 1)
    }

    @Test("The reserve is bounded")
    func reserveIsBounded() {
        var bad = Link(seed: 1)
        bad.play(seconds: 60, stallEvery: 0.5, longest: 80)
        bad.play(seconds: 30, stallEvery: nil)
        #expect(bad.medianLevel(last: 10) < 24 + 20 + 1)
    }
}
