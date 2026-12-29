import Darwin
import DeskPaneCore
import Foundation
import Testing

@Suite("Shared pairing file")
struct PairingStoreTests {
    @Test
    func sharedLockAndStaleWrites() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let url = dir.appendingPathComponent("client_hosts.json")
        let store = PairingStore(fileURL: url)
        let host = PairedHostRecord(
            hostId: "idle", hostName: "Twin", address: "192.0.2.1", port: 1,
            certFingerprint: "", authToken: "fixture"
        )
        let initial = try store.upsertHost(host, expected: store.load())
        var replacement = host
        replacement.authToken = "replacement"

        // Use the same persistent path and lock primitive as the Rust client.
        let fd = open(dir.appendingPathComponent("client_hosts.json.lock").path, O_RDWR)
        try #require(fd >= 0)
        defer { close(fd) }
        try #require(flock(fd, LOCK_EX | LOCK_NB) == 0)
        #expect(throws: (any Error).self) { try store.removeHost(hostId: host.hostId, expected: initial) }
        #expect(throws: (any Error).self) { try store.upsertHost(replacement, expected: initial) }
        #expect(throws: (any Error).self) { try store.setDisplay("screen", for: host) }
        try #require(flock(fd, LOCK_UN) == 0)

        let replaced = try store.upsertHost(replacement, expected: initial)
        #expect(throws: (any Error).self) { try store.removeHost(hostId: host.hostId, expected: initial) }
        #expect(throws: (any Error).self) { try store.setDisplay("screen", for: host) }
        #expect(throws: (any Error).self) { try store.setClipboard(true, for: host) }
        let empty = try store.removeHost(hostId: host.hostId, expected: replaced)
        #expect(throws: (any Error).self) { try store.upsertHost(host, expected: replaced) }
        #expect(throws: (any Error).self) { try store.setClipboard(true, for: replacement) }
        #expect(PairingStore(fileURL: url).load().hosts.isEmpty)

        let invalid = Data("{".utf8)
        try invalid.write(to: url)
        _ = store.load()
        #expect(throws: (any Error).self) { try store.reload() }
        #expect(throws: (any Error).self) { try store.upsertHost(host, expected: empty) }
        #expect(try Data(contentsOf: url) == invalid)
    }

    /// The Rust client writes the same file, and only some pairings name the
    /// device by themselves.
    @Test
    func namesOfTheDeviceSurviveAChange() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let url = dir.appendingPathComponent("client_hosts.json")
        let pairing = { (id: String, name: String) in
            """
            {"hostId": "\(id)", "hostName": "Office", "address": "192.0.2.1", "port": 1,\(name)
             "certFingerprint": "ab", "authToken": "token", "clipboardEnabled": false}
            """
        }
        let hosts = pairing("tls:ab", #""clientId": "tls:device","#) + "," + pairing("old", "")
        let file = #"{"clientId": "app", "clientName": "Client", "hosts": ["# + hosts + "]}"
        try Data(file.utf8).write(to: url)

        let store = PairingStore(fileURL: url)
        #expect(store.load().hosts.map(\.clientId) == ["tls:device", nil])
        for host in store.load().hosts {
            _ = try store.setClipboard(true, for: host)
        }
        let json = try JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any]
        let saved = try #require(json?["hosts"] as? [[String: Any]])
        #expect(saved.map { $0["clientId"] as? String } == ["tls:device", nil])
        #expect(saved.allSatisfy { $0["clipboardEnabled"] as? Bool == true })
        #expect(!saved[1].keys.contains("clientId"))
    }

    @Test
    func unsavedCloseSurvivesReconnect() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let url = dir.appendingPathComponent("client_hosts.json")
        let store = PairingStore(fileURL: url)
        let other = PairingStore(fileURL: url)
        let host = PairedHostRecord(
            hostId: "a", hostName: "a", address: "192.0.2.1", port: 1,
            certFingerprint: "", authToken: "fixture", clipboardEnabled: true
        )
        _ = try store.upsertHost(host, expected: store.load())
        let board = NoPasteboard()
        let sync = ClipboardSyncManager(localDeviceId: "test", adapter: board)
        var sent: [WireMessage] = []
        sync.onSendMessage = { sent.append($0) }
        func connect() -> Bool {
            sync.setSessionConnected(false, initialClipboardEnabled: false)
            sent.removeAll()
            store.retryUnsavedOff()
            // The window takes the record from the list that it loaded again.
            let on = sync.beginSession(saved: store.load().hosts[0].clipboardEnabled, host: true)
            board.changeCount += 1
            #expect((sync.pollLocalPasteboard() == nil) == !on)
            return on
        }
        #expect(connect())

        // Another client is saving while the user turns it off.
        let fd = open(dir.appendingPathComponent("client_hosts.json.lock").path, O_RDWR)
        try #require(fd >= 0)
        defer { close(fd) }
        try #require(flock(fd, LOCK_EX | LOCK_NB) == 0)
        #expect(throws: (any Error).self) { try store.setClipboard(false, for: host) }
        #expect(!connect())
        guard case let .clipboardToggle(toggle) = sent.first?.body else {
            Issue.record("the Host was not told")
            return
        }
        #expect(!toggle.enabled && other.load().hosts[0].clipboardEnabled)
        try #require(flock(fd, LOCK_UN) == 0)

        // The next connection saves it and keeps what the other client added.
        var extra = PairedHostRecord(
            hostId: "b", hostName: "b", address: "192.0.2.2", port: 1,
            certFingerprint: "", authToken: "fixture", clipboardEnabled: true
        )
        _ = try other.upsertHost(extra, expected: other.load())
        #expect(!connect())
        #expect(other.load().hosts.map(\.clipboardEnabled) == [false, true])

        // A replaced pairing is left alone, but stays off here.
        extra = try other.setClipboard(true, for: host).hosts[0]
        extra.authToken = "replacement"
        try #require(flock(fd, LOCK_EX | LOCK_NB) == 0)
        #expect(throws: (any Error).self) { try store.setClipboard(false, for: host) }
        try #require(flock(fd, LOCK_UN) == 0)
        let replaced = try other.upsertHost(extra, expected: other.load())
        #expect(!connect())
        #expect(throws: (any Error).self) { try store.setClipboard(false, for: host) }
        #expect(other.load() == replaced)
        #expect(try store.setClipboard(true, for: extra) == replaced)
        #expect(connect())
    }
}

private final class NoPasteboard: PasteboardAdapter {
    var changeCount = 0
    func readString() -> String? { "copied here" }
    func writeString(_ text: String) {}
}
