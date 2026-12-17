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

    public func load() -> ClientStoreData {
        guard let data = try? Data(contentsOf: fileURL),
              let decoded = try? JSONDecoder().decode(ClientStoreData.self, from: data) else {
            let fresh = ClientStoreData()
            try? save(fresh)
            return fresh
        }
        return decoded
    }

    public func save(_ storeData: ClientStoreData) throws {
        let dir = fileURL.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(storeData)
        try data.write(to: fileURL, options: .atomic)
    }

    public func upsertHost(_ record: PairedHostRecord) throws -> ClientStoreData {
        var data = load()
        data.hosts.removeAll { $0.hostId == record.hostId }
        data.hosts.append(record)
        try save(data)
        return data
    }

    public func removeHost(hostId: String) throws -> ClientStoreData {
        var data = load()
        data.hosts.removeAll { $0.hostId == hostId }
        try save(data)
        return data
    }
}
