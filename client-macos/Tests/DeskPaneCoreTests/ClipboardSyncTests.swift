import DeskPaneCore
import Testing

private final class MockPasteboardAdapter: PasteboardAdapter {
    var changeCount: Int = 0
    var currentString: String?

    func readString() -> String? {
        currentString
    }

    func writeString(_ text: String) {
        currentString = text
        changeCount += 1
    }

    func simulateUserCopy(_ text: String) {
        currentString = text
        changeCount += 1
    }
}

@Suite("Clipboard Sync Manager")
struct ClipboardSyncTests {
    @Test("Echo suppression, Host monotonic sequence ordering, Unicode/empty text, and sync-before-paste")
    func echoSuppressionHostSeqReconciliationUnicodeAndSyncBeforePaste() {
        let pb = MockPasteboardAdapter()
        pb.simulateUserCopy("pre-existing secret before connect")

        let manager = ClipboardSyncManager(localDeviceId: "mac-1", adapter: pb)
        var sent: [WireMessage] = []
        manager.onSendMessage = { sent.append($0) }

        manager.setSessionConnected(true, initialClipboardEnabled: true)
        #expect(manager.pollLocalPasteboard() == nil)
        #expect(sent.isEmpty)

        let remoteText = "你好 Windows\r\nLine 2 🚀"
        let ack = manager.handleRemoteUpdate(ClipboardUpdate(
            updateId: "win-1",
            sourceDeviceId: "win-host",
            hostSeq: 5,
            text: remoteText
        ))
        #expect(ack.applied)
        #expect(pb.currentString == remoteText)
        #expect(manager.lastConfirmedHostSeq == 5)

        sent.removeAll()
        #expect(manager.pollLocalPasteboard() == nil)
        #expect(sent.isEmpty)

        let staleAck = manager.handleRemoteUpdate(ClipboardUpdate(
            updateId: "win-stale",
            sourceDeviceId: "win-host",
            hostSeq: 4,
            text: "stale"
        ))
        #expect(!staleAck.applied)
        #expect(pb.currentString == remoteText)

        let emptyAck = manager.handleRemoteUpdate(ClipboardUpdate(
            updateId: "win-empty",
            sourceDeviceId: "win-host",
            hostSeq: 6,
            text: ""
        ))
        #expect(emptyAck.applied)
        #expect(pb.currentString == "")

        sent.removeAll()
        pb.simulateUserCopy("Copied on Mac")
        var pasteProceeded = false
        manager.syncBeforePaste(timeout: 1.0) {
            pasteProceeded = true
        }
        #expect(!pasteProceeded)
        guard case let .clipboardUpdate(outgoing) = sent.first?.body else {
            Issue.record("Expected outgoing clipboard update")
            return
        }
        #expect(outgoing.text == "Copied on Mac")

        manager.handleHostAck(ClipboardAck(
            updateId: outgoing.updateId,
            hostSeq: 7,
            applied: true,
            reason: nil
        ))
        #expect(pasteProceeded)
        #expect(manager.lastConfirmedHostSeq == 7)
    }

    @Test("Oversized clipboard text (> 64 KiB) is ignored")
    func oversizedClipboardTextIsIgnored() {
        let pb = MockPasteboardAdapter()
        let manager = ClipboardSyncManager(localDeviceId: "mac-1", adapter: pb)
        manager.setSessionConnected(true, initialClipboardEnabled: true)

        pb.simulateUserCopy(String(repeating: "x", count: ProtocolConstants.maxClipboardTextBytes + 1))
        #expect(manager.pollLocalPasteboard() == nil)
    }
}
