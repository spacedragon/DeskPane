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
        #expect(throws: (any Error).self) { try store.updateSettings(host, expected: initial) }
        try #require(flock(fd, LOCK_UN) == 0)

        let replaced = try store.upsertHost(replacement, expected: initial)
        #expect(throws: (any Error).self) { try store.removeHost(hostId: host.hostId, expected: initial) }
        #expect(throws: (any Error).self) { try store.updateSettings(host, expected: replaced) }
        let empty = try store.removeHost(hostId: host.hostId, expected: replaced)
        #expect(throws: (any Error).self) { try store.upsertHost(host, expected: replaced) }
        #expect(throws: (any Error).self) { try store.updateSettings(host, expected: empty) }
        #expect(PairingStore(fileURL: url).load().hosts.isEmpty)

        let invalid = Data("{".utf8)
        try invalid.write(to: url)
        _ = store.load()
        #expect(throws: (any Error).self) { try store.upsertHost(host, expected: empty) }
        #expect(try Data(contentsOf: url) == invalid)
    }
}
