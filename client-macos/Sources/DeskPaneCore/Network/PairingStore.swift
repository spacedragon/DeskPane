import Darwin
import Foundation

public struct PairedHostRecord: Codable, Equatable, Identifiable, Sendable {
    public var id: String { hostId }
    public let hostId: String
    public var hostName: String
    public var address: String
    public var port: UInt16
    public var certFingerprint: String
    public var authToken: String
    public var clipboardEnabled: Bool
    public var selectedDisplayId: String?

    public init(
        hostId: String,
        hostName: String,
        address: String,
        port: UInt16,
        certFingerprint: String,
        authToken: String,
        clipboardEnabled: Bool = false,
        selectedDisplayId: String? = nil
    ) {
        self.hostId = hostId
        self.hostName = hostName
        self.address = address
        self.port = port
        self.certFingerprint = TLSFingerprint.normalize(certFingerprint)
        self.authToken = authToken
        self.clipboardEnabled = clipboardEnabled
        self.selectedDisplayId = selectedDisplayId
    }
}

public struct ClientStoreData: Codable, Equatable, Sendable {
    public var clientId: String
    public var clientName: String
    public var hosts: [PairedHostRecord]

    public init(
        clientId: String = UUID().uuidString,
        clientName: String = Host.current().localizedName ?? "Mac",
        hosts: [PairedHostRecord] = []
    ) {
        self.clientId = clientId
        self.clientName = clientName
        self.hosts = hosts
    }
}

public final class PairingStore {
    private let fileURL: URL

    public init(fileURL: URL = PairingStore.defaultFileURL()) {
        self.fileURL = fileURL
    }

    public static func defaultFileURL() -> URL {
        let home = FileManager.default.homeDirectoryForCurrentUser
        return home.appendingPathComponent(".deskpane/client_hosts.json")
    }

    private enum StoreError: Error {
        case changed, busy
    }

    // The shared Rust client uses the same permanent sidecar. Locking the
    // JSON itself would stop protecting it after the first atomic rename.
    private func withLock<T>(_ body: () throws -> T) throws -> T {
        let dir = fileURL.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let lockURL = fileURL.appendingPathExtension("lock")
        let fd = open(lockURL.path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0o600)
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        defer { close(fd) }
        guard flock(fd, LOCK_EX | LOCK_NB) == 0 else { throw StoreError.busy }
        defer { flock(fd, LOCK_UN) }
        return try body()
    }

    private func read() throws -> ClientStoreData {
        try JSONDecoder().decode(ClientStoreData.self, from: Data(contentsOf: fileURL))
    }

    public func load() -> ClientStoreData {
        do {
            return try read()
        } catch CocoaError.fileReadNoSuchFile {
            return (try? withLock {
                do {
                    return try read()
                } catch CocoaError.fileReadNoSuchFile {
                    let fresh = ClientStoreData()
                    try save(fresh)
                    return fresh
                }
            }) ?? ClientStoreData()
        } catch {
            // Do not overwrite an unreadable or malformed file with a new profile.
            return ClientStoreData()
        }
    }

    private func save(_ storeData: ClientStoreData) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(storeData)
        try data.write(to: fileURL, options: .atomic)
    }

    private func edit(
        hostId: String,
        expected: ClientStoreData,
        change: (inout [PairedHostRecord], Int?) throws -> Void
    ) throws -> ClientStoreData {
        try withLock {
            var data = try read()
            guard data == expected else { throw StoreError.changed }
            let indices = data.hosts.indices.filter { data.hosts[$0].hostId == hostId }
            guard indices.count <= 1 else { throw StoreError.changed }
            try change(&data.hosts, indices.first)
            try save(data)
            return data
        }
    }

    public func upsertHost(_ record: PairedHostRecord, expected: ClientStoreData) throws -> ClientStoreData {
        try edit(hostId: record.hostId, expected: expected) { hosts, index in
            if let index {
                hosts[index] = record
            } else {
                hosts.append(record)
            }
        }
    }

    public func updateSettings(_ record: PairedHostRecord, expected: ClientStoreData) throws -> ClientStoreData {
        try edit(hostId: record.hostId, expected: expected) { hosts, index in
            guard let index, hosts[index].authToken == record.authToken,
                  hosts[index].certFingerprint == record.certFingerprint else { throw StoreError.changed }
            hosts[index].clipboardEnabled = record.clipboardEnabled
            hosts[index].selectedDisplayId = record.selectedDisplayId
        }
    }

    public func removeHost(hostId: String, expected: ClientStoreData) throws -> ClientStoreData {
        try edit(hostId: hostId, expected: expected) { hosts, index in
            guard let index else { throw StoreError.changed }
            hosts.remove(at: index)
        }
    }
}
