import Foundation

/// Resolved layout directives derived from `WindowChromeState` for `PreviewWindowController`.
public struct WindowChromeLayout: Equatable, Sendable {
    public let showsTopBar: Bool
    public let showsStatusBar: Bool
    public let fillsFullContentBounds: Bool
    public let usesBlackWindowBackground: Bool

    public init(
        showsTopBar: Bool,
        showsStatusBar: Bool,
        fillsFullContentBounds: Bool,
        usesBlackWindowBackground: Bool
    ) {
        self.showsTopBar = showsTopBar
        self.showsStatusBar = showsStatusBar
        self.fillsFullContentBounds = fillsFullContentBounds
        self.usesBlackWindowBackground = usesBlackWindowBackground
    }
}

/// Pure, deterministic state machine governing full-screen control chrome visibility.
///
/// Invariants:
/// - In normal windowed mode (`isFullScreen == false`), `controlsVisible` is always `true`.
/// - Entering full screen automatically hides all control chrome (`controlsVisible = false`) so
///   the video canvas can occupy 100% of the window's content bounds on a pure black background.
/// - While in full screen, the user can explicitly toggle or set `controlsVisible` via the
///   `View` menu or shortcut, and hide controls again when finished.
/// - Exiting full screen automatically restores `controlsVisible = true`.
public struct WindowChromeState: Equatable, Sendable {
    public private(set) var isFullScreen: Bool
    public private(set) var controlsVisible: Bool

    public init(isFullScreen: Bool = false, controlsVisible: Bool? = nil) {
        self.isFullScreen = isFullScreen
        if isFullScreen {
            self.controlsVisible = controlsVisible ?? false
        } else {
            self.controlsVisible = true
        }
    }

    /// True when the window is in full screen and all control chrome is hidden.
    public var controlsHiddenInFullScreen: Bool {
        isFullScreen && !controlsVisible
    }

    /// Control chrome visibility toggling is only available while in full screen.
    public var canToggleControls: Bool {
        isFullScreen
    }

    /// Menu title for the `View` menu item that toggles full-screen control bars.
    public var toggleControlsMenuTitle: String {
        controlsVisible ? "Hide Controls" : "Show Controls"
    }

    /// Resolved layout flags consumed by `PreviewWindowController`.
    public var layout: WindowChromeLayout {
        let showChrome = controlsVisible
        return WindowChromeLayout(
            showsTopBar: showChrome,
            showsStatusBar: showChrome,
            fillsFullContentBounds: !showChrome,
            usesBlackWindowBackground: !showChrome
        )
    }

    /// Transitions into full screen, automatically hiding controls by default.
    /// Idempotent when already in full screen.
    public mutating func enterFullScreen() {
        guard !isFullScreen else { return }
        isFullScreen = true
        controlsVisible = false
    }

    /// Transitions out of full screen, automatically restoring controls.
    public mutating func exitFullScreen() {
        isFullScreen = false
        controlsVisible = true
    }

    /// Toggles control bar visibility while in full screen. No-op in windowed mode.
    public mutating func toggleControls() {
        guard isFullScreen else { return }
        controlsVisible.toggle()
    }

    /// Explicitly sets control bar visibility while in full screen. No-op in windowed mode.
    public mutating func setControlsVisible(_ visible: Bool) {
        guard isFullScreen else { return }
        controlsVisible = visible
    }
}

/// Stateful coordinator wrapping `WindowChromeState` for `NSWindowDelegate` full-screen lifecycle
/// callbacks, including rollback if macOS aborts an enter or exit transition.
///
/// Emits `onStateChange` only when `state` transitions to a different value.
public final class WindowChromeController {
    public private(set) var state: WindowChromeState
    public var onStateChange: ((WindowChromeState) -> Void)?

    private var controlsVisibleBeforeExitAttempt: Bool?

    public init(initialState: WindowChromeState = WindowChromeState()) {
        self.state = initialState
    }

    public var isFullScreen: Bool { state.isFullScreen }
    public var controlsVisible: Bool { state.controlsVisible }
    public var layout: WindowChromeLayout { state.layout }

    @discardableResult
    public func willEnterFullScreen() -> WindowChromeState {
        controlsVisibleBeforeExitAttempt = nil
        return transition { $0.enterFullScreen() }
    }

    @discardableResult
    public func didEnterFullScreen() -> WindowChromeState {
        controlsVisibleBeforeExitAttempt = nil
        return transition { $0.enterFullScreen() }
    }

    @discardableResult
    public func didFailToEnterFullScreen() -> WindowChromeState {
        controlsVisibleBeforeExitAttempt = nil
        return transition { $0.exitFullScreen() }
    }

    @discardableResult
    public func willExitFullScreen() -> WindowChromeState {
        if state.isFullScreen {
            controlsVisibleBeforeExitAttempt = state.controlsVisible
        }
        return transition { $0.exitFullScreen() }
    }

    @discardableResult
    public func didExitFullScreen() -> WindowChromeState {
        controlsVisibleBeforeExitAttempt = nil
        return transition { $0.exitFullScreen() }
    }

    @discardableResult
    public func didFailToExitFullScreen() -> WindowChromeState {
        let previousVisible = controlsVisibleBeforeExitAttempt ?? false
        controlsVisibleBeforeExitAttempt = nil
        return transition { s in
            s.enterFullScreen()
            s.setControlsVisible(previousVisible)
        }
    }

    @discardableResult
    public func toggleControls() -> WindowChromeState {
        transition { $0.toggleControls() }
    }

    @discardableResult
    public func setControlsVisible(_ visible: Bool) -> WindowChromeState {
        transition { $0.setControlsVisible(visible) }
    }

    private func transition(_ mutate: (inout WindowChromeState) -> Void) -> WindowChromeState {
        let oldState = state
        mutate(&state)
        if state != oldState {
            onStateChange?(state)
        }
        return state
    }
}
