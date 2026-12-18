import Foundation

/// Persisted user preferences for DeskPane audio passthrough.
public struct AudioPreferences: Codable, Equatable, Sendable {
    public var isMuted: Bool
    public var volume: Float
    public var inputSelection: AudioInputSelection
    public var outputSelection: AudioOutputSelection
    public var muteWhenWindowInactive: Bool

    public init(
        isMuted: Bool = false,
        volume: Float = 1.0,
        inputSelection: AudioInputSelection = .auto,
        outputSelection: AudioOutputSelection = .systemDefault,
        muteWhenWindowInactive: Bool = false
    ) {
        self.isMuted = isMuted
        self.volume = volume.isFinite ? max(0.0, min(1.0, volume)) : 1.0
        self.inputSelection = inputSelection
        self.outputSelection = outputSelection
        self.muteWhenWindowInactive = muteWhenWindowInactive
    }
}

/// JSON file store matching `PairingStore` conventions (`~/.deskpane/audio_preferences.json`).
public final class AudioPreferencesStore {
    private let fileURL: URL

    public init(fileURL: URL = AudioPreferencesStore.defaultFileURL()) {
        self.fileURL = fileURL
    }

    public static func defaultFileURL() -> URL {
        if let path = ProcessInfo.processInfo.environment["DESKPANE_PROFILE_DIR"], !path.isEmpty {
            return URL(fileURLWithPath: path, isDirectory: true).appendingPathComponent("audio_preferences.json")
        }
        let home = FileManager.default.homeDirectoryForCurrentUser
        return home.appendingPathComponent(".deskpane/audio_preferences.json")
    }

    public func load() -> AudioPreferences {
        guard let data = try? Data(contentsOf: fileURL),
              let decoded = try? JSONDecoder().decode(AudioPreferences.self, from: data) else {
            return AudioPreferences()
        }
        return AudioPreferences(
            isMuted: decoded.isMuted,
            volume: decoded.volume,
            inputSelection: decoded.inputSelection,
            outputSelection: decoded.outputSelection,
            muteWhenWindowInactive: decoded.muteWhenWindowInactive
        )
    }

    public func save(_ preferences: AudioPreferences) throws {
        let dir = fileURL.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(preferences)
        try data.write(to: fileURL, options: .atomic)
    }
}
