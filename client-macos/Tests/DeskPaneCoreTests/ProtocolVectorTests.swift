import DeskPaneCore
import Foundation
import Testing

private struct VectorFile: Decodable {
    let protocol_version: UInt16
    let max_frame_bytes: Int
    let max_clipboard_text_bytes: Int
    let vectors: [TestVector]
}

private struct TestVector: Decodable {
    let name: String
    let json: String
}

@Suite("Protocol Vectors & Framing")
struct ProtocolVectorTests {
    private func vectorsFileURL() -> URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("protocol/test-vectors/v1-messages.json")
    }

    @Test("Shared v1 test vectors roundtrip and chunked stream reassembly")
    func sharedTestVectorsRoundTripAndFraming() throws {
        let data = try Data(contentsOf: vectorsFileURL())
        let file = try JSONDecoder().decode(VectorFile.self, from: data)
        #expect(file.protocol_version == ProtocolConstants.version)
        #expect(file.max_frame_bytes == ProtocolConstants.maxFrameBytes)
        #expect(file.max_clipboard_text_bytes == ProtocolConstants.maxClipboardTextBytes)
        #expect(!file.vectors.isEmpty)

        for vec in file.vectors {
            let jsonData = Data(vec.json.utf8)
            let msg = try JSONDecoder().decode(WireMessage.self, from: jsonData)
            try msg.validate()

            let frame = try FrameCodec.encode(msg)
            let decoded = try FrameCodec.decode(frame)
            #expect(msg == decoded, "Roundtrip mismatch for vector \(vec.name)")

            var stream = FrameStreamBuffer()
            var extracted: [WireMessage] = []
            for byte in frame {
                stream.append(Data([byte]))
                extracted.append(contentsOf: try stream.drainMessages())
            }
            #expect(extracted == [msg], "Chunked stream mismatch for vector \(vec.name)")
        }
    }

    @Test("Clipboard 64 KiB text limit is enforced")
    func clipboardSizeLimitEnforced() throws {
        let ok = WireMessage.v1(.clipboardUpdate(ClipboardUpdate(
            updateId: "ok",
            sourceDeviceId: "mac",
            hostSeq: nil,
            text: String(repeating: "a", count: ProtocolConstants.maxClipboardTextBytes)
        )))
        _ = try FrameCodec.encode(ok)

        let tooLarge = WireMessage.v1(.clipboardUpdate(ClipboardUpdate(
            updateId: "big",
            sourceDeviceId: "mac",
            hostSeq: nil,
            text: String(repeating: "a", count: ProtocolConstants.maxClipboardTextBytes + 1)
        )))
        #expect(throws: Error.self) {
            _ = try FrameCodec.encode(tooLarge)
        }
    }

    @Test("Prioritized queue prioritizes control/input over clipboard and coalesces mouse moves")
    func prioritizedQueueCoalescesMouseMoveAndPrioritizesControl() {
        var q = PrioritizedOutboundQueue(maxTotal: 8)
        q.push(WireMessage.v1(.clipboardUpdate(ClipboardUpdate(
            updateId: "c1", sourceDeviceId: "mac", hostSeq: nil, text: "hello"
        ))))
        q.push(WireMessage.v1(.inputEvent(InputEventMessage(seq: 1, event: .mouseMoveAbs(x: 0.1, y: 0.1)))))
        q.push(WireMessage.v1(.inputEvent(InputEventMessage(seq: 2, event: .mouseMoveAbs(x: 0.2, y: 0.2)))))
        q.push(WireMessage.v1(.inputEvent(InputEventMessage(seq: 3, event: .mouseButton(button: .left, pressed: true)))))
        q.push(WireMessage.v1(.ping(Ping(seq: 9, sentAtMs: 500))))

        #expect(q.count == 4)

        let first = q.pop()?.body
        if case .ping = first {} else { Issue.record("Expected ping first") }

        let second = q.pop()?.body
        if case let .inputEvent(ev) = second {
            #expect(ev.seq == 2)
        } else { Issue.record("Expected coalesced mouse move") }

        let third = q.pop()?.body
        if case let .inputEvent(ev) = third {
            #expect(ev.seq == 3)
        } else { Issue.record("Expected mouse click") }

        let fourth = q.pop()?.body
        if case .clipboardUpdate = fourth {} else { Issue.record("Expected clipboard last") }
    }
}
