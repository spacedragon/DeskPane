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
            let pcm = [Float](repeating: 0.006, count: 2 * 1440)
            _ = ring.writeInterleavedStereo(pcm, frameCount: 1152)
            for _ in 0..<10 { _ = ring.readInterleavedStereo(&out, frameCount: 128) }
            #expect(ring.stats().underrunCount == 1)
            #expect(ring.lastRenderedSampleHostTimestamp() == nil)
            if reset {
                ring.reset()
            } else {
                ring.setDynamicTargetFillFrames(1440)
            }
            let target = reset ? 1152 : 1440
            _ = ring.writeInterleavedStereo(pcm, frameCount: target)
            _ = ring.readInterleavedStereo(&out, frameCount: 128)
            #expect(ring.currentTargetFillFrames == target)
            #expect(ring.stats().driftCorrectionPPM == 0)
            #expect(ring.stats().underrunCount == (reset ? 0 : 1))
        }
    }
}
