import CoreAudio
import Foundation

/// Normalized transport classification derived from CoreAudio's `kAudioDevicePropertyTransportType`.
public enum AudioTransportType: String, Codable, Equatable, Hashable, Sendable {
    case unknown
    case builtIn
    case usb
    case displayPort
    case hdmi
    case bluetooth
    case bluetoothLE
    case aggregate
    case virtual
    case pci
    case thunderbolt
    case other

    public init(coreAudioTransportType: UInt32) {
        switch coreAudioTransportType {
        case kAudioDeviceTransportTypeBuiltIn:
            self = .builtIn
        case kAudioDeviceTransportTypeUSB:
            self = .usb
        case kAudioDeviceTransportTypeDisplayPort:
            self = .displayPort
        case kAudioDeviceTransportTypeHDMI:
            self = .hdmi
        case kAudioDeviceTransportTypeBluetooth:
            self = .bluetooth
        case kAudioDeviceTransportTypeBluetoothLE:
            self = .bluetoothLE
        case kAudioDeviceTransportTypeAggregate:
            self = .aggregate
        case kAudioDeviceTransportTypeVirtual:
            self = .virtual
        case kAudioDeviceTransportTypePCI:
            self = .pci
        case kAudioDeviceTransportTypeThunderbolt:
            self = .thunderbolt
        case kAudioDeviceTransportTypeUnknown:
            self = .unknown
        default:
            self = .other
        }
    }
}

/// Parsed USB Vendor ID / Product ID pair used to correlate UVC video capture cards with their UAC audio input.
public struct USBVendorProductID: Equatable, Hashable, Sendable {
    public let vendorID: UInt16
    public let productID: UInt16

    public init(vendorID: UInt16, productID: UInt16) {
        self.vendorID = vendorID
        self.productID = productID
    }

    /// Uppercase 4-hex-digit `VID:PID` representation (e.g. `048D:9335`).
    public var hexColonString: String {
        String(format: "%04X:%04X", vendorID, productID)
    }
}

/// Snapshot of a CoreAudio HAL device's identity, transport, channel layout, and nominal sample rate.
public struct AudioDeviceDescriptor: Equatable, Hashable, Identifiable, Sendable {
    public let id: AudioDeviceID
    public let uid: String
    public let modelUID: String
    public let name: String
    public let manufacturer: String
    public let transportType: AudioTransportType
    public let inputChannels: Int
    public let outputChannels: Int
    public let nominalSampleRate: Double

    public var hasInput: Bool { inputChannels > 0 }
    public var hasOutput: Bool { outputChannels > 0 }
    public var isUSB: Bool { transportType == .usb }
    public var isBuiltIn: Bool { transportType == .builtIn }

    public init(
        id: AudioDeviceID,
        uid: String,
        modelUID: String,
        name: String,
        manufacturer: String,
        transportType: AudioTransportType,
        inputChannels: Int,
        outputChannels: Int,
        nominalSampleRate: Double
    ) {
        self.id = id
        self.uid = uid
        self.modelUID = modelUID
        self.name = name
        self.manufacturer = manufacturer
        self.transportType = transportType
        self.inputChannels = inputChannels
        self.outputChannels = outputChannels
        self.nominalSampleRate = nominalSampleRate
    }
}

/// Abstraction over CoreAudio HAL device discovery so matching and controller logic are fully testable.
public protocol AudioDeviceProviding: AnyObject {
    func allDevices() -> [AudioDeviceDescriptor]
    func defaultOutputDeviceID() -> AudioDeviceID?
}

public extension AudioDeviceProviding {
    func inputDevices() -> [AudioDeviceDescriptor] {
        allDevices()
            .filter(\.hasInput)
            .sorted { lhs, rhs in
                let order = lhs.name.localizedCaseInsensitiveCompare(rhs.name)
                if order != .orderedSame { return order == .orderedAscending }
                return lhs.uid < rhs.uid
            }
    }

    func outputDevices() -> [AudioDeviceDescriptor] {
        allDevices()
            .filter(\.hasOutput)
            .sorted { lhs, rhs in
                let order = lhs.name.localizedCaseInsensitiveCompare(rhs.name)
                if order != .orderedSame { return order == .orderedAscending }
                return lhs.uid < rhs.uid
            }
    }
}

/// CoreAudio HAL enumerator for macOS input and output devices.
public final class CoreAudioDeviceEnumerator: AudioDeviceProviding {
    public init() {
        #if DESKPANE_ISOLATED_TESTS
        fatalError("local device access in an isolated test")
        #endif
    }

    public func allDevices() -> [AudioDeviceDescriptor] {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )

        var dataSize: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(
            AudioObjectID(kAudioObjectSystemObject),
            &address,
            0,
            nil,
            &dataSize
        ) == noErr, dataSize > 0 else {
            return []
        }

        let count = Int(dataSize) / MemoryLayout<AudioDeviceID>.size
        guard count > 0 else { return [] }

        var deviceIDs = [AudioDeviceID](repeating: 0, count: count)
        var mutableSize = dataSize
        let status = deviceIDs.withUnsafeMutableBufferPointer { buf -> OSStatus in
            guard let baseAddress = buf.baseAddress else { return kAudioHardwareUnspecifiedError }
            return AudioObjectGetPropertyData(
                AudioObjectID(kAudioObjectSystemObject),
                &address,
                0,
                nil,
                &mutableSize,
                baseAddress
            )
        }
        guard status == noErr else { return [] }

        let actualCount = Int(mutableSize) / MemoryLayout<AudioDeviceID>.size
        return deviceIDs.prefix(actualCount).compactMap(Self.describeDevice(id:))
    }

    public func defaultOutputDeviceID() -> AudioDeviceID? {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultOutputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        var deviceID: AudioDeviceID = kAudioObjectUnknown
        var size = UInt32(MemoryLayout<AudioDeviceID>.size)
        let status = AudioObjectGetPropertyData(
            AudioObjectID(kAudioObjectSystemObject),
            &address,
            0,
            nil,
            &size,
            &deviceID
        )
        guard status == noErr, deviceID != kAudioObjectUnknown else {
            return nil
        }
        return deviceID
    }

    public static func describeDevice(id: AudioDeviceID) -> AudioDeviceDescriptor? {
        guard id != kAudioObjectUnknown else { return nil }
        guard let uid = copyStringProperty(deviceID: id, selector: kAudioDevicePropertyDeviceUID),
              !uid.isEmpty else {
            return nil
        }

        let modelUID = copyStringProperty(deviceID: id, selector: kAudioDevicePropertyModelUID) ?? ""
        let name = copyStringProperty(deviceID: id, selector: kAudioObjectPropertyName) ?? uid
        let manufacturer = copyStringProperty(deviceID: id, selector: kAudioObjectPropertyManufacturer) ?? ""
        let transportRaw = getUInt32Property(deviceID: id, selector: kAudioDevicePropertyTransportType) ?? kAudioDeviceTransportTypeUnknown
        let inputChannels = channelCount(deviceID: id, scope: kAudioDevicePropertyScopeInput)
        let outputChannels = channelCount(deviceID: id, scope: kAudioDevicePropertyScopeOutput)
        let sampleRate = getFloat64Property(deviceID: id, selector: kAudioDevicePropertyNominalSampleRate) ?? 48_000.0

        return AudioDeviceDescriptor(
            id: id,
            uid: uid,
            modelUID: modelUID,
            name: name,
            manufacturer: manufacturer,
            transportType: AudioTransportType(coreAudioTransportType: transportRaw),
            inputChannels: inputChannels,
            outputChannels: outputChannels,
            nominalSampleRate: sampleRate
        )
    }

    /// Queries the supported hardware IO buffer frame size range for a device and scope.
    public static func bufferFrameSizeRange(
        deviceID: AudioDeviceID,
        scope: AudioObjectPropertyScope
    ) -> ClosedRange<UInt32>? {
        for candidateScope in [scope, kAudioObjectPropertyScopeGlobal] {
            var address = AudioObjectPropertyAddress(
                mSelector: kAudioDevicePropertyBufferFrameSizeRange,
                mScope: candidateScope,
                mElement: kAudioObjectPropertyElementMain
            )
            guard AudioObjectHasProperty(deviceID, &address) else { continue }
            var range = AudioValueRange(mMinimum: 0, mMaximum: 0)
            var size = UInt32(MemoryLayout<AudioValueRange>.size)
            if AudioObjectGetPropertyData(deviceID, &address, 0, nil, &size, &range) == noErr,
               range.mMinimum.isFinite, range.mMaximum.isFinite,
               range.mMinimum >= 1, range.mMaximum >= range.mMinimum {
                let minVal = UInt32(max(1.0, range.mMinimum.rounded(.up)))
                let maxVal = UInt32(max(Double(minVal), min(Double(UInt32.max), range.mMaximum.rounded(.down))))
                return minVal...maxVal
            }
        }
        return nil
    }

    /// Queries the current hardware IO buffer frame size for a device.
    public static func currentBufferFrameSize(
        deviceID: AudioDeviceID,
        scope: AudioObjectPropertyScope
    ) -> UInt32? {
        for candidateScope in [scope, kAudioObjectPropertyScopeGlobal] {
            var address = AudioObjectPropertyAddress(
                mSelector: kAudioDevicePropertyBufferFrameSize,
                mScope: candidateScope,
                mElement: kAudioObjectPropertyElementMain
            )
            guard AudioObjectHasProperty(deviceID, &address) else { continue }
            var frames: UInt32 = 0
            var size = UInt32(MemoryLayout<UInt32>.size)
            if AudioObjectGetPropertyData(deviceID, &address, 0, nil, &size, &frames) == noErr,
               frames > 0 {
                return frames
            }
        }
        return nil
    }

    /// Attempts to configure the hardware IO buffer frame size clamped to the device's supported range.
    /// Returns the effective hardware buffer frame size read back from CoreAudio.
    @discardableResult
    public static func setClampedBufferFrameSize(
        deviceID: AudioDeviceID,
        scope: AudioObjectPropertyScope,
        preferredFrames: UInt32
    ) -> UInt32 {
        let clamped: UInt32
        if let range = bufferFrameSizeRange(deviceID: deviceID, scope: scope) {
            clamped = min(max(preferredFrames, range.lowerBound), range.upperBound)
        } else {
            clamped = min(max(preferredFrames, 32), 1024)
        }

        for candidateScope in [scope, kAudioObjectPropertyScopeGlobal] {
            var address = AudioObjectPropertyAddress(
                mSelector: kAudioDevicePropertyBufferFrameSize,
                mScope: candidateScope,
                mElement: kAudioObjectPropertyElementMain
            )
            guard AudioObjectHasProperty(deviceID, &address) else { continue }
            var isSettable: DarwinBoolean = false
            if AudioObjectIsPropertySettable(deviceID, &address, &isSettable) == noErr,
               isSettable.boolValue {
                var target = clamped
                let size = UInt32(MemoryLayout<UInt32>.size)
                _ = AudioObjectSetPropertyData(deviceID, &address, 0, nil, size, &target)
                break
            }
        }

        return currentBufferFrameSize(deviceID: deviceID, scope: scope) ?? clamped
    }

    /// Queries the nominal sample rate of a device.
    public static func nominalSampleRate(deviceID: AudioDeviceID) -> Double? {
        getFloat64Property(deviceID: deviceID, selector: kAudioDevicePropertyNominalSampleRate)
    }

    // MARK: - Private CoreAudio Property Helpers

    private static func copyStringProperty(
        deviceID: AudioDeviceID,
        selector: AudioObjectPropertySelector
    ) -> String? {
        var address = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        guard AudioObjectHasProperty(deviceID, &address) else { return nil }
        var unmanagedString: Unmanaged<CFString>?
        var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        let status = withUnsafeMutablePointer(to: &unmanagedString) { ptr in
            AudioObjectGetPropertyData(deviceID, &address, 0, nil, &size, ptr)
        }
        guard status == noErr, let cfString = unmanagedString?.takeRetainedValue() else {
            return nil
        }
        return cfString as String
    }

    private static func getUInt32Property(
        deviceID: AudioDeviceID,
        selector: AudioObjectPropertySelector
    ) -> UInt32? {
        var address = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        guard AudioObjectHasProperty(deviceID, &address) else { return nil }
        var value: UInt32 = 0
        var size = UInt32(MemoryLayout<UInt32>.size)
        guard AudioObjectGetPropertyData(deviceID, &address, 0, nil, &size, &value) == noErr else {
            return nil
        }
        return value
    }

    private static func getFloat64Property(
        deviceID: AudioDeviceID,
        selector: AudioObjectPropertySelector
    ) -> Double? {
        var address = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        guard AudioObjectHasProperty(deviceID, &address) else { return nil }
        var value: Float64 = 0
        var size = UInt32(MemoryLayout<Float64>.size)
        guard AudioObjectGetPropertyData(deviceID, &address, 0, nil, &size, &value) == noErr else {
            return nil
        }
        return value
    }

    private static func channelCount(
        deviceID: AudioDeviceID,
        scope: AudioObjectPropertyScope
    ) -> Int {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyStreamConfiguration,
            mScope: scope,
            mElement: kAudioObjectPropertyElementMain
        )
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(deviceID, &address, 0, nil, &size) == noErr,
              size >= UInt32(MemoryLayout<AudioBufferList>.size) else {
            return 0
        }

        let rawBuffer = UnsafeMutableRawPointer.allocate(
            byteCount: Int(size),
            alignment: MemoryLayout<AudioBufferList>.alignment
        )
        defer { rawBuffer.deallocate() }

        var mutableSize = size
        guard AudioObjectGetPropertyData(deviceID, &address, 0, nil, &mutableSize, rawBuffer) == noErr else {
            return 0
        }

        let listPointer = rawBuffer.assumingMemoryBound(to: AudioBufferList.self)
        let buffers = UnsafeMutableAudioBufferListPointer(listPointer)
        return buffers.reduce(0) { $0 + Int($1.mNumberChannels) }
    }
}
