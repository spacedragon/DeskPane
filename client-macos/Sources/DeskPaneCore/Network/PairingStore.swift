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
    /// The name of this device at a Host that another client paired with a
    /// code over TLS. Other pairings use the `clientId` of the whole store.
    public var clientId: String?

    public init(
        hostId: String,
        hostName: String,
        address: String,
        port: UInt16,
        certFingerprint: String,
        authToken: String,
        clipboardEnabled: Bool = false,
        selectedDisplayId: String? = nil,
        clientId: String? = nil
    ) {
        self.hostId = hostId
        self.hostName = hostName
        self.address = address
        self.port = port
        self.certFingerprint = TLSFingerprint.normalize(certFingerprint)
        self.authToken = authToken
        self.clipboardEnabled = clipboardEnabled
        self.selectedDisplayId = selectedDisplayId
        self.clientId = clientId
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

    /// Devices whose clipboard was turned off while saving failed. The file
    /// still says on until some later save, so no reload may believe it.
    /// Only the pairing that the user saw is changed in the file.
    private var unsavedOff: [String: PairedHostRecord] = [:]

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

    private func readFile() throws -> ClientStoreData {
        try JSONDecoder().decode(ClientStoreData.self, from: Data(contentsOf: fileURL))
    }

    /// What is saved now. Unlike `load`, never creates a file or hides an error.
    public func reload() throws -> ClientStoreData {
        keepingOff(try readFile())
    }

    private func keepingOff(_ storeData: ClientStoreData) -> ClientStoreData {
        var data = storeData
        for index in data.hosts.indices where unsavedOff[data.hosts[index].hostId] != nil {
            data.hosts[index].clipboardEnabled = false
        }
        return data
    }

    public func load() -> ClientStoreData {
        do {
            return try reload()
        } catch CocoaError.fileReadNoSuchFile {
            return (try? withLock {
                do {
                    return try reload()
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

    /// `expected` rejects a list that changed since the user saw it. Without
    /// it, `change` has to check the pairing that it changes. `decided` is the
    /// device whose clipboard switch this edit settles.
    private func edit(
        expected: ClientStoreData? = nil,
        decided: String? = nil,
        change: (inout [PairedHostRecord]) throws -> Void
    ) throws -> ClientStoreData {
        try withLock {
            var data = try readFile()
            if let expected, keepingOff(data) != expected { throw StoreError.changed }
            // Every save also makes up for the closes that could not be saved.
            var written = Set<String>()
            for (index, host) in data.hosts.enumerated() {
                guard let off = unsavedOff[host.hostId], Self.samePairing(off, host) else { continue }
                data.hosts[index].clipboardEnabled = false
                written.insert(host.hostId)
            }
            try change(&data.hosts)
            try save(data)
            unsavedOff = unsavedOff.filter { $0.key != decided && !written.contains($0.key) }
            return keepingOff(data)
        }
    }

    private static func samePairing(_ a: PairedHostRecord, _ b: PairedHostRecord) -> Bool {
        a.hostId == b.hostId && a.authToken == b.authToken && a.certFingerprint == b.certFingerprint
    }

    private static func position(of hostId: String, in hosts: [PairedHostRecord]) throws -> Int? {
        let indices = hosts.indices.filter { hosts[$0].hostId == hostId }
        guard indices.count <= 1 else { throw StoreError.changed }
        return indices.first
    }

    /// A late change must neither create a pairing nor touch a replacement.
    private static func position(ofSame record: PairedHostRecord, in hosts: [PairedHostRecord]) throws -> Int {
        guard let index = try position(of: record.hostId, in: hosts), samePairing(hosts[index], record) else {
            throw StoreError.changed
        }
        return index
    }

    public func upsertHost(_ record: PairedHostRecord, expected: ClientStoreData) throws -> ClientStoreData {
        try edit(expected: expected, decided: record.hostId) { hosts in
            if let index = try Self.position(of: record.hostId, in: hosts) {
                hosts[index] = record
            } else {
                hosts.append(record)
            }
        }
    }

    public func setDisplay(_ displayId: String, for record: PairedHostRecord) throws -> ClientStoreData {
        try edit { hosts in
            hosts[try Self.position(ofSame: record, in: hosts)].selectedDisplayId = displayId
        }
    }

    /// Turning it off counts until the app quits, even if this throws.
    public func setClipboard(_ enabled: Bool, for record: PairedHostRecord) throws -> ClientStoreData {
        do {
            return try edit(decided: record.hostId) { hosts in
                hosts[try Self.position(ofSame: record, in: hosts)].clipboardEnabled = enabled
            }
        } catch {
            if !enabled { unsavedOff[record.hostId] = record }
            throw error
        }
    }

    /// Tries again to save what `setClipboard` could not.
    public func retryUnsavedOff() {
        if !unsavedOff.isEmpty { _ = try? edit { _ in } }
    }

    public func removeHost(hostId: String, expected: ClientStoreData) throws -> ClientStoreData {
        try edit(expected: expected, decided: hostId) { hosts in
            guard let index = try Self.position(of: hostId, in: hosts) else { throw StoreError.changed }
            hosts.remove(at: index)
        }
    }
}
