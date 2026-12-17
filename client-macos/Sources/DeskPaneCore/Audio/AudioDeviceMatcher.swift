import CoreAudio
import Foundation

/// User preference for selecting the audio capture input device.
public enum AudioInputSelection: Codable, Equatable, Hashable, Sendable {
    /// Automatically pair with the active external capture card (pauses on test pattern or built-in camera).
    case auto
    /// Explicitly disable audio passthrough.
    case off
    /// Manually pin to a specific CoreAudio input device UID.
    case device(uid: String)
}

/// User preference for selecting the audio playback output device.
public enum AudioOutputSelection: Codable, Equatable, Hashable, Sendable {
    /// Follow macOS `kAudioHardwarePropertyDefaultOutputDevice`.
    case systemDefault
    /// Manually pin to a specific CoreAudio output device UID.
    case device(uid: String)
}

/// Explains how an input device was paired with the active video source.
public enum AudioInputMatchReason: Equatable, Sendable {
    case usbVendorProductID(USBVendorProductID)
    case nameManufacturerUSB
    case manualSelection
}

/// Deterministic outcome of resolving the active audio input device.
public enum AudioInputMatchResult: Equatable, Sendable {
    case matched(AudioDeviceDescriptor, reason: AudioInputMatchReason)
    case pausedNonCaptureVideoSource
    case disabled
    case noMatchingDevice
}

/// Pure, deterministic matcher pairing a UVC capture card with its corresponding UAC audio input
/// and resolving output routing without ever accidentally capturing the Mac's built-in microphone.
public enum AudioDeviceMatcher {
    /// Parses `VendorID_<dec>` and `ProductID_<dec>` from an AVFoundation video `modelID`,
    /// e.g. `"UVC Camera VendorID_1165 ProductID_37685"` -> `USBVendorProductID(0x048D, 0x9335)`.
    public static func parseVideoModelID(_ modelID: String?) -> USBVendorProductID? {
        guard let modelID, !modelID.isEmpty else { return nil }

        guard let vid = extractIntegerToken(after: "VendorID_", in: modelID),
              let pid = extractIntegerToken(after: "ProductID_", in: modelID) else {
            return nil
        }
        return USBVendorProductID(vendorID: vid, productID: pid)
    }

    /// Returns true if an audio device's `modelUID` contains `:<VID>:<PID>` (case-insensitive 4-hex-digit),
    /// e.g. `"LCC5046B:048D:9335"` matches `048D:9335`.
    public static func audioModelUID(_ modelUID: String, matches vidPid: USBVendorProductID) -> Bool {
        guard !modelUID.isEmpty else { return false }
        let target = ":\(vidPid.hexColonString)".uppercased()
        let upper = modelUID.uppercased()

        var searchStart = upper.startIndex
        while let range = upper.range(of: target, range: searchStart..<upper.endIndex) {
            let afterEnd = range.upperBound
            if afterEnd == upper.endIndex || !upper[afterEnd].isHexDigit {
                return true
            }
            searchStart = range.upperBound
        }
        return false
    }

    /// Resolves the target audio input device according to strict priority:
    /// 1. `.off` -> `.disabled`
    /// 2. `.device(uid)` -> manual match by exact UID
    /// 3. `.auto`:
    ///    - If active video is `nil`, `.testPattern`, or `.builtIn` -> `.pausedNonCaptureVideoSource`
    ///      (never captures the Mac's built-in microphone).
    ///    - Priority 1: USB VID/PID exact match (`VendorID_<dec> ProductID_<dec>` -> `:VID:PID` in audio `modelUID`).
    ///    - Priority 2: Exact `localizedName` + `manufacturer` + `.usb` transport match.
    ///    - Otherwise -> `.noMatchingDevice`.
    public static func matchInput(
        selection: AudioInputSelection,
        activeVideoDevice: VideoDeviceDescriptor?,
        availableInputs: [AudioDeviceDescriptor]
    ) -> AudioInputMatchResult {
        let validInputs = availableInputs.filter(\.hasInput)

        switch selection {
        case .off:
            return .disabled

        case let .device(uid):
            if let manual = validInputs.first(where: { $0.uid == uid }) {
                return .matched(manual, reason: .manualSelection)
            }
            return .noMatchingDevice

        case .auto:
            guard let video = activeVideoDevice,
                  !video.isTestPattern,
                  video.kind == .external else {
                return .pausedNonCaptureVideoSource
            }

            // Priority 1: Exact USB VID:PID match against audio ModelUID (`:VID:PID`), never built-in mic.
            if let vidPid = parseVideoModelID(video.modelID) {
                let vidPidCandidates = validInputs.filter { dev in
                    !dev.isBuiltIn && audioModelUID(dev.modelUID, matches: vidPid)
                }
                if let best = selectBestCandidate(vidPidCandidates, preferredVideoName: video.name) {
                    return .matched(best, reason: .usbVendorProductID(vidPid))
                }
            }

            // Priority 2: Exact localizedName + manufacturer + USB transport type match.
            let targetName = normalizedIdentifier(video.name)
            let targetManufacturer = normalizedIdentifier(video.manufacturer ?? "")
            if !targetName.isEmpty && !targetManufacturer.isEmpty {
                let nameMfrCandidates = validInputs.filter { dev in
                    dev.transportType == .usb
                        && normalizedIdentifier(dev.name) == targetName
                        && normalizedIdentifier(dev.manufacturer) == targetManufacturer
                }
                if let best = selectBestCandidate(nameMfrCandidates, preferredVideoName: video.name) {
                    return .matched(best, reason: .nameManufacturerUSB)
                }
            }

            return .noMatchingDevice
        }
    }

    /// Resolves the target CoreAudio output device for `System Default` or a manual device UID.
    public static func resolveOutput(
        selection: AudioOutputSelection,
        availableOutputs: [AudioDeviceDescriptor],
        defaultOutputDeviceID: AudioDeviceID?
    ) -> AudioDeviceDescriptor? {
        let validOutputs = availableOutputs.filter(\.hasOutput)

        switch selection {
        case .systemDefault:
            guard let defaultID = defaultOutputDeviceID else { return nil }
            return validOutputs.first(where: { $0.id == defaultID })

        case let .device(uid):
            return validOutputs.first(where: { $0.uid == uid })
        }
    }

    // MARK: - Helpers

    private static func selectBestCandidate(
        _ candidates: [AudioDeviceDescriptor],
        preferredVideoName: String
    ) -> AudioDeviceDescriptor? {
        guard !candidates.isEmpty else { return nil }
        let normalizedVideoName = normalizedIdentifier(preferredVideoName)
        return candidates.sorted { lhs, rhs in
            if lhs.isUSB != rhs.isUSB {
                return lhs.isUSB
            }
            let lhsNameMatch = normalizedIdentifier(lhs.name) == normalizedVideoName
            let rhsNameMatch = normalizedIdentifier(rhs.name) == normalizedVideoName
            if lhsNameMatch != rhsNameMatch {
                return lhsNameMatch
            }
            if lhs.inputChannels != rhs.inputChannels {
                return lhs.inputChannels > rhs.inputChannels
            }
            return lhs.uid < rhs.uid
        }.first
    }

    private static func normalizedIdentifier(_ raw: String) -> String {
        raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    }

    private static func extractIntegerToken(after prefix: String, in text: String) -> UInt16? {
        guard let prefixRange = text.range(of: prefix, options: .caseInsensitive) else {
            return nil
        }
        let remainder = text[prefixRange.upperBound...]
        if remainder.hasPrefix("0x") || remainder.hasPrefix("0X") {
            let hexStart = remainder.index(remainder.startIndex, offsetBy: 2)
            let hexDigits = remainder[hexStart...].prefix(while: \.isHexDigit)
            guard !hexDigits.isEmpty else { return nil }
            return UInt16(hexDigits, radix: 16)
        }
        let digits = remainder.prefix(while: { $0.isNumber && $0.isASCII })
        guard !digits.isEmpty else { return nil }
        return UInt16(digits, radix: 10)
    }
}
