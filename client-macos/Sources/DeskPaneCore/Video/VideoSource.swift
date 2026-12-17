import CoreMedia
import CoreVideo
import Foundation

public struct VideoDimensions: Equatable, Sendable {
    public let width: Int
    public let height: Int

    public init(width: Int, height: Int) {
        self.width = width
        self.height = height
    }

    public var aspectRatio: Double {
        guard height > 0 else { return 16.0 / 9.0 }
        return Double(width) / Double(height)
    }
}

public enum VideoSignalState: Equatable, Sendable {
    case idle
    case searching(deviceName: String)
    case active(dimensions: VideoDimensions, nominalFPS: Double, pixelFormat: String)
    case signalLost(reason: String)
    case deviceDisconnected(deviceName: String)
    case error(String)

    public var isReceivingSignal: Bool {
        if case .active = self { return true }
        return false
    }

    public var statusDescription: String {
        switch self {
        case .idle:
            return "No Video Source"
        case let .searching(name):
            return "Waiting for signal (\(name))..."
        case let .active(dims, fps, fmt):
            return "\(dims.width)×\(dims.height) @ \(Int(fps.rounded()))fps (\(fmt))"
        case let .signalLost(reason):
            return "Signal Lost: \(reason)"
        case let .deviceDisconnected(name):
            return "Disconnected: \(name) (waiting for reconnect)"
        case let .error(msg):
            return "Video Error: \(msg)"
        }
    }
}

public struct VideoFrame {
    public let sequence: UInt64
    public let pixelBuffer: CVPixelBuffer
    public let presentationTime: CMTime
    public let captureHostTimeNs: UInt64
    public let dimensions: VideoDimensions

    public init(
        sequence: UInt64,
        pixelBuffer: CVPixelBuffer,
        presentationTime: CMTime,
        captureHostTimeNs: UInt64,
        dimensions: VideoDimensions
    ) {
        self.sequence = sequence
        self.pixelBuffer = pixelBuffer
        self.presentationTime = presentationTime
        self.captureHostTimeNs = captureHostTimeNs
        self.dimensions = dimensions
    }
}

public struct VideoStats: Equatable, Sendable {
    public var receivedFrames: UInt64 = 0
    public var presentedFrames: UInt64 = 0
    public var droppedFrames: UInt64 = 0
    public var measuredFPS: Double = 0.0
    public var lastDimensions: VideoDimensions?

    public init() {}
}

public enum VideoDeviceKind: Int, Equatable, Comparable, Sendable {
    case external = 0
    case builtIn = 1
    case testPattern = 2
    case network = 3

    public static func < (lhs: VideoDeviceKind, rhs: VideoDeviceKind) -> Bool {
        lhs.rawValue < rhs.rawValue
    }
}

public struct VideoDeviceDescriptor: Equatable, Identifiable, Sendable {
    public let id: String
    public let name: String
    public let supports4K60NV12: Bool
    public let isTestPattern: Bool
    public let kind: VideoDeviceKind
    public let modelID: String?
    public let manufacturer: String?

    public var isExternal: Bool { kind == .external }

    public init(
        id: String,
        name: String,
        supports4K60NV12: Bool,
        isTestPattern: Bool = false,
        kind: VideoDeviceKind? = nil,
        modelID: String? = nil,
        manufacturer: String? = nil
    ) {
        self.id = id
        self.name = name
        self.supports4K60NV12 = supports4K60NV12
        self.isTestPattern = isTestPattern
        if let kind {
            self.kind = kind
        } else {
            self.kind = isTestPattern ? .testPattern : .builtIn
        }
        self.modelID = modelID
        self.manufacturer = manufacturer
    }
}

/// Shared video source abstraction so both UVC capture cards (v1) and future network/WebRTC
/// decoders feed the exact same preview window, viewport layout, and control gate.
public protocol VideoSource: AnyObject {
    var onFrame: ((VideoFrame) -> Void)? { get set }
    var onSignalStateChange: ((VideoSignalState) -> Void)? { get set }
    var currentSignalState: VideoSignalState { get }
    var stats: VideoStats { get }

    func start()
    func stop()
}

/// Bounded single-slot latest-frame buffer: if rendering cannot keep up with 60fps capture,
/// older unconsumed frames are immediately dropped and counted.
public final class BoundedFrameSlot<T> {
    private let lock = NSLock()
    private var latest: T?
    public private(set) var droppedCount: UInt64 = 0

    public init() {}

    /// Stores the newest frame, dropping any unconsumed older frame. Returns true if an older frame was dropped.
    @discardableResult
    public func push(_ frame: T) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        let dropped = latest != nil
        if dropped {
            droppedCount += 1
        }
        latest = frame
        return dropped
    }

    public func takeLatest() -> T? {
        lock.lock()
        defer { lock.unlock() }
        let value = latest
        latest = nil
        return value
    }

    public func clear() {
        lock.lock()
        defer { lock.unlock() }
        latest = nil
    }
}
