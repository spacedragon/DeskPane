import Testing
@testable import DeskPaneCore

@Test("All signed 16-bit samples survive unaligned little-endian unpacking")
func pcmExact() {
    for start in stride(from: -32768, through: 32767, by: 480) {
        let values = (0..<480).map { Int16(truncatingIfNeeded: start + $0) }
        var bytes: [UInt8] = [0]
        for value in values {
            bytes.append(UInt8(truncatingIfNeeded: value))
            bytes.append(UInt8(truncatingIfNeeded: value >> 8))
        }
        var out = [Float](repeating: 0, count: 480)
        bytes.withUnsafeBytes {
            NetworkAudioPlayer.unpackS16LE($0.baseAddress!.advanced(by: 1), into: &out)
        }
        #expect(out.map { Int16($0 * 32768) } == values)
    }
}
