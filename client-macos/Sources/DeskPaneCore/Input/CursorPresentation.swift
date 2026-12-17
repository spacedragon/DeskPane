import Foundation

/// Strategy for rendering the pointer while remote control is active.
public enum CursorMode: String, Codable, Equatable, Hashable, CaseIterable, Sendable {
    /// Plan 1 (implemented): Hide the local macOS cursor inside the active video display rect
    /// while controlling the remote Host, so only the remote Windows cursor visible in the
    /// captured HDMI stream is shown. Ideal for gaming and 3D/full-screen apps without Host-side
    /// cursor suppression.
    case remoteOnly = "remote_only"

    /// Plan 2 (architecturally reserved for future desktop/office mode): The Host suppresses
    /// the remote cursor in the video stream and sends cursor shape changes (`RemoteCursorShape`),
    /// allowing the macOS client to render the cursor locally with zero display-pipeline latency.
    case localSynced = "local_synced"

    /// Default cursor mode used on launch when Control is enabled.
    public static let defaultMode: CursorMode = .remoteOnly
}

/// Semantic system cursor shapes for future Plan 2 (`CursorMode.localSynced`) Host cursor sync.
///
/// Using semantic names lets a future Host extension avoid transmitting raw RGBA bitmap bytes
/// for standard Windows cursors (arrow, I-beam, hand, resize handles, etc.).
public enum RemoteCursorSystemShape: String, Codable, Equatable, Hashable, Sendable {
    case arrow
    case iBeam = "i_beam"
    case pointingHand = "pointing_hand"
    case crosshair
    case resizeHorizontal = "resize_horizontal"
    case resizeVertical = "resize_vertical"
    case resizeDiagonalNWSE = "resize_diagonal_nwse"
    case resizeDiagonalNESW = "resize_diagonal_nesw"
    case move
    case wait
    case notAllowed = "not_allowed"
}

/// Raw RGBA8888 cursor bitmap payload reserved for future Plan 2 (`CursorMode.localSynced`)
/// custom remote cursor shapes.
public struct RemoteCursorBitmap: Equatable, Hashable, Sendable {
    public let width: Int
    public let height: Int
    public let hotspotX: Int
    public let hotspotY: Int
    /// Tightly packed RGBA8888 pixel data (`width * height * 4` bytes).
    public let rgbaData: Data
    /// Display scale factor of the bitmap (e.g. `1.0` for 96 DPI, `2.0` for HiDPI).
    public let scale: Double

    public init(
        width: Int,
        height: Int,
        hotspotX: Int,
        hotspotY: Int,
        rgbaData: Data,
        scale: Double = 1.0
    ) {
        self.width = width
        self.height = height
        self.hotspotX = hotspotX
        self.hotspotY = hotspotY
        self.rgbaData = rgbaData
        self.scale = scale
    }

    public var isValid: Bool {
        width > 0
            && height > 0
            && scale.isFinite
            && scale > 0
            && rgbaData.count == width * height * 4
    }
}

/// Lightweight client-side representation of a remote cursor shape synced from the Windows Host.
///
/// Reserved for Plan 2 (`CursorMode.localSynced`). Intentionally decoupled from the v0.1.0 wire
/// protocol so existing `deskpane-host.exe` handshakes and messages remain 100% compatible.
public struct RemoteCursorShape: Equatable, Hashable, Sendable {
    public enum Payload: Equatable, Hashable, Sendable {
        case system(RemoteCursorSystemShape)
        case bitmap(RemoteCursorBitmap)
    }

    /// Monotonic revision or content identifier supplied by the Host for caching `NSCursor` instances.
    public let shapeId: UInt64
    public let payload: Payload
    /// Whether the remote cursor is currently visible on the Host (`false` if a remote app hides it).
    public let isVisible: Bool

    public init(shapeId: UInt64, payload: Payload, isVisible: Bool = true) {
        self.shapeId = shapeId
        self.payload = payload
        self.isVisible = isVisible
    }
}

/// Resolved presentation for the local macOS cursor.
public enum LocalCursorAppearance: Equatable, Hashable, Sendable {
    /// Normal macOS system arrow cursor. Always returned whenever disconnected, Control is off,
    /// the preview window is not Key, or the pointer is outside the effective video display rect.
    case systemDefault

    /// Local cursor hidden via a reusable 1x1 fully transparent `NSCursor` (never global
    /// `NSCursor.hide()`). Used by Plan 1 (`.remoteOnly`), or by Plan 2 when the synced remote
    /// cursor explicitly reports `isVisible == false`.
    case hidden

    /// Locally rendered cursor matching a remote cursor shape synced from the Host
    /// (reserved for Plan 2: `.localSynced`).
    case custom(RemoteCursorShape)
}

/// Combined output of `CursorPresentationState` covering both the immediate cursor appearance
/// at the current pointer location and the appearance to install on `VideoCanvasView`'s
/// `videoDisplayRect` cursor rect.
public struct CursorPresentationOutput: Equatable, Sendable {
    public let appearance: LocalCursorAppearance
    public let videoRectAppearance: LocalCursorAppearance

    public init(appearance: LocalCursorAppearance, videoRectAppearance: LocalCursorAppearance) {
        self.appearance = appearance
        self.videoRectAppearance = videoRectAppearance
    }
}

/// Pure, deterministic state machine governing local macOS cursor presentation.
///
/// Safety invariants:
/// - Whenever `!isConnected || !controlEnabled || !isWindowKey || !isPointerInVideoRect`,
///   `appearance` is guaranteed to be `.systemDefault`.
/// - Under `.remoteOnly` (Plan 1), `appearance` becomes `.hidden` only when connected,
///   Control is enabled, the window is Key, the pointer is inside the effective video rect,
///   and `hideLocalCursorEnabled` is `true`.
/// - Under `.localSynced` (Plan 2 reservation), a visible synced `RemoteCursorShape` resolves
///   to `.custom(shape)`, an explicitly hidden synced shape (`isVisible == false`) resolves to
///   `.hidden` (when `hideLocalCursorEnabled` is `true`), and a missing shape (`nil`) safely
///   falls back to `.systemDefault` so the user never loses a visible local pointer before
///   Host-side cursor synchronization is available.
public struct CursorPresentationState: Equatable, Sendable {
    public var mode: CursorMode
    public var isConnected: Bool
    public var controlEnabled: Bool
    public var isWindowKey: Bool
    public var isPointerInVideoRect: Bool
    public var remoteCursorShape: RemoteCursorShape?
    /// Optional user/debug toggle controlling whether local cursor hiding is active in
    /// `.remoteOnly` mode (and for invisible remote shapes in `.localSynced`). Defaults to `true`
    /// so Plan 1 takes effect automatically once Control is enabled.
    public var hideLocalCursorEnabled: Bool

    public init(
        mode: CursorMode = .defaultMode,
        isConnected: Bool = false,
        controlEnabled: Bool = false,
        isWindowKey: Bool = false,
        isPointerInVideoRect: Bool = false,
        remoteCursorShape: RemoteCursorShape? = nil,
        hideLocalCursorEnabled: Bool = true
    ) {
        self.mode = mode
        self.isConnected = isConnected
        self.controlEnabled = controlEnabled
        self.isWindowKey = isWindowKey
        self.isPointerInVideoRect = isPointerInVideoRect
        self.remoteCursorShape = remoteCursorShape
        self.hideLocalCursorEnabled = hideLocalCursorEnabled
    }

    /// True when the active session prerequisites (connected + Control enabled + Key window)
    /// allow installing a non-default cursor rect on the effective video display area.
    public var isSessionEligibleForVideoRectCursor: Bool {
        isConnected && controlEnabled && isWindowKey
    }

    /// Cursor appearance to register for `VideoCanvasView`'s `videoDisplayRect` cursor rect
    /// (i.e. the appearance that applies whenever the pointer enters `videoDisplayRect`).
    public var videoRectAppearance: LocalCursorAppearance {
        guard isSessionEligibleForVideoRectCursor else {
            return .systemDefault
        }
        switch mode {
        case .remoteOnly:
            return hideLocalCursorEnabled ? .hidden : .systemDefault
        case .localSynced:
            guard let shape = remoteCursorShape else {
                // Safe fallback when no remote cursor shape has been synced yet.
                return .systemDefault
            }
            if !shape.isVisible {
                return hideLocalCursorEnabled ? .hidden : .systemDefault
            }
            return .custom(shape)
        }
    }

    /// Immediate local cursor appearance accounting for pointer containment in `videoDisplayRect`.
    public var appearance: LocalCursorAppearance {
        guard isPointerInVideoRect else {
            return .systemDefault
        }
        return videoRectAppearance
    }

    public var output: CursorPresentationOutput {
        CursorPresentationOutput(
            appearance: appearance,
            videoRectAppearance: videoRectAppearance
        )
    }
}

/// Reserved receiver interface for future Plan 2 (`CursorMode.localSynced`) Host cursor
/// synchronization. A future protocol adapter can feed decoded `RemoteCursorShape` updates into
/// `CursorPresentationController` through this protocol without rewriting `VideoCanvasView` or
/// `PreviewWindowController`.
public protocol RemoteCursorShapeSink: AnyObject {
    func applyRemoteCursorShape(_ shape: RemoteCursorShape?)
}

/// Stateful coordinator wrapping `CursorPresentationState` for AppKit views and window controllers.
///
/// Emits `onOutputChange` whenever either `appearance` or `videoRectAppearance` transitions,
/// allowing `VideoCanvasView` to invalidate cursor rects and update the active `NSCursor`
/// immediately without redundant AppKit calls during steady-state mouse motion.
public final class CursorPresentationController: RemoteCursorShapeSink {
    public private(set) var state: CursorPresentationState
    public var onOutputChange: ((CursorPresentationOutput) -> Void)?

    public init(initialState: CursorPresentationState = CursorPresentationState()) {
        self.state = initialState
    }

    public var mode: CursorMode { state.mode }
    public var hideLocalCursorEnabled: Bool { state.hideLocalCursorEnabled }
    public var appearance: LocalCursorAppearance { state.appearance }
    public var videoRectAppearance: LocalCursorAppearance { state.videoRectAppearance }
    public var output: CursorPresentationOutput { state.output }

    @discardableResult
    public func setMode(_ mode: CursorMode) -> LocalCursorAppearance {
        update { $0.mode = mode }
    }

    @discardableResult
    public func setHideLocalCursorEnabled(_ enabled: Bool) -> LocalCursorAppearance {
        update { $0.hideLocalCursorEnabled = enabled }
    }

    @discardableResult
    public func setConnected(_ connected: Bool) -> LocalCursorAppearance {
        update {
            $0.isConnected = connected
            if !connected {
                // Clear stale synced shapes on disconnect so a later session starts clean.
                $0.remoteCursorShape = nil
            }
        }
    }

    @discardableResult
    public func setControlEnabled(_ enabled: Bool) -> LocalCursorAppearance {
        update { $0.controlEnabled = enabled }
    }

    @discardableResult
    public func setWindowKey(_ isKey: Bool) -> LocalCursorAppearance {
        update { $0.isWindowKey = isKey }
    }

    @discardableResult
    public func setPointerInVideoRect(_ isInside: Bool) -> LocalCursorAppearance {
        update { $0.isPointerInVideoRect = isInside }
    }

    /// Reserved entry point for future Plan 2 (`CursorMode.localSynced`) Host cursor shape sync.
    @discardableResult
    public func setRemoteCursorShape(_ shape: RemoteCursorShape?) -> LocalCursorAppearance {
        update { $0.remoteCursorShape = shape }
    }

    public func applyRemoteCursorShape(_ shape: RemoteCursorShape?) {
        _ = setRemoteCursorShape(shape)
    }

    /// Resets transient session, focus, and pointer state back to `.systemDefault` while
    /// preserving the user's configured `mode` and `hideLocalCursorEnabled` preference.
    @discardableResult
    public func resetTransientState() -> LocalCursorAppearance {
        update {
            $0.isConnected = false
            $0.controlEnabled = false
            $0.isWindowKey = false
            $0.isPointerInVideoRect = false
            $0.remoteCursorShape = nil
        }
    }

    /// Applies an atomic batch mutation to `state` and notifies `onOutputChange` once if the
    /// resolved `CursorPresentationOutput` changed.
    @discardableResult
    public func update(_ mutate: (inout CursorPresentationState) -> Void) -> LocalCursorAppearance {
        let oldOutput = state.output
        mutate(&state)
        let newOutput = state.output
        if newOutput != oldOutput {
            onOutputChange?(newOutput)
        }
        return newOutput.appearance
    }
}
