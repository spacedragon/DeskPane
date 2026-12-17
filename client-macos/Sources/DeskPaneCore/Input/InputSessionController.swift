import CoreGraphics
import Foundation

/// Central client-side gatekeeper for keyboard and mouse forwarding.
///
/// Guarantees:
/// - Only emits input events when preview window has focus, user control is enabled, Host is
///   connected & accepting control, AND video signal is active.
/// - Maps `⌘C`/`⌘V`/etc. to Windows `Ctrl+...` cleanly without leaking a stuck Windows `Win` key.
/// - Emits `release_all_input` whenever window blurs, control is paused, video signal drops, or
///   target display changes.
/// - Coordinates cross-device paste (`⌘V`) by asking the clipboard barrier to flush/confirm sync
///   before emitting the paste keystroke.
public final class InputSessionController {
    public var onEmitMessage: ((WireMessage) -> Void)?
    public var onBeforePaste: ((@escaping () -> Void) -> Void)?

    public private(set) var windowFocused: Bool = false
    public private(set) var userControlEnabled: Bool = false
    public private(set) var hostConnected: Bool = false
    public private(set) var hostControlEnabled: Bool = false
    public private(set) var videoSignalActive: Bool = false

    private var seq: UInt64 = 0
    private var heldKeys: Set<KeyCode> = []
    private var heldButtons: Set<MouseButton> = []
    private var commandHeldLocally: Bool = false
    private var controlHeldLocally: Bool = false
    private var syntheticControlForCommand: Bool = false

    public init() {}

    public var isForwardingActive: Bool {
        windowFocused && userControlEnabled && hostConnected && hostControlEnabled && videoSignalActive
    }

    public func setWindowFocused(_ focused: Bool) {
        let wasActive = isForwardingActive
        windowFocused = focused
        if wasActive && !isForwardingActive {
            releaseAll(reason: "window_blur")
        }
    }

    public func setUserControlEnabled(_ enabled: Bool) {
        let wasActive = isForwardingActive
        userControlEnabled = enabled
        if hostConnected {
            emit(.controlState(ControlState(active: enabled && videoSignalActive, reason: "user_toggle")))
        }
        if wasActive && !isForwardingActive {
            releaseAll(reason: "control_paused")
        }
    }

    public func setHostState(connected: Bool, hostControlEnabled: Bool) {
        let wasActive = isForwardingActive
        self.hostConnected = connected
        self.hostControlEnabled = hostControlEnabled
        if wasActive && !isForwardingActive {
            if connected {
                releaseAll(reason: "host_paused")
            } else {
                clearLocalHeldState()
            }
        }
    }

    public func setVideoSignalActive(_ active: Bool) {
        let wasActive = isForwardingActive
        videoSignalActive = active
        if !active && hostConnected {
            emit(.controlState(ControlState(active: false, reason: "signal_lost")))
            if wasActive {
                releaseAll(reason: "signal_lost")
            }
        } else if active && hostConnected && userControlEnabled {
            emit(.controlState(ControlState(active: true, reason: "ready")))
        }
    }

    public func notifyDisplayChanged() {
        if hostConnected {
            releaseAll(reason: "display_changed")
        } else {
            clearLocalHeldState()
        }
    }

    public func handleKey(key: KeyCode, pressed: Bool, isRepeat: Bool = false) {
        guard isForwardingActive else { return }

        if key == .metaLeft || key == .metaRight {
            commandHeldLocally = pressed
            if !pressed && syntheticControlForCommand {
                syntheticControlForCommand = false
                emitKey(.controlLeft, pressed: false, isRepeat: false)
            }
            return
        }
        if key == .controlLeft || key == .controlRight {
            controlHeldLocally = pressed
        }

        // Translate macOS Command+C/V/X/A/Z... into Windows Control+...
        if commandHeldLocally && KeyCodeMapper.commandToControlShortcutKeys.contains(key) {
            if pressed && !isRepeat && KeyCodeMapper.isPasteShortcut(key: key, commandHeld: true, controlHeld: controlHeldLocally) {
                if let beforePaste = onBeforePaste {
                    beforePaste { [weak self] in
                        self?.emitCommandMappedKey(key, pressed: true, isRepeat: false)
                    }
                    return
                }
            }
            emitCommandMappedKey(key, pressed: pressed, isRepeat: isRepeat)
            return
        }

        if pressed && !isRepeat && KeyCodeMapper.isPasteShortcut(key: key, commandHeld: false, controlHeld: controlHeldLocally) {
            if let beforePaste = onBeforePaste {
                beforePaste { [weak self] in
                    self?.emitKey(key, pressed: true, isRepeat: false)
                }
                return
            }
        }

        emitKey(key, pressed: pressed, isRepeat: isRepeat)
    }

    public func handleMouseMove(
        viewPoint: CGPoint,
        containerSize: CGSize,
        videoDimensions: VideoDimensions,
        isFlippedView: Bool = false,
        dragging: Bool = false
    ) {
        guard isForwardingActive else { return }
        guard let norm = ViewportLayout.normalizedPoint(
            viewPoint: viewPoint,
            containerSize: containerSize,
            videoDimensions: videoDimensions,
            isFlippedView: isFlippedView,
            clampToEdge: dragging
        ) else {
            return
        }
        emitInput(.mouseMoveAbs(x: Double(norm.x), y: Double(norm.y)))
    }

    public func handleMouseButton(
        button: MouseButton,
        pressed: Bool,
        viewPoint: CGPoint? = nil,
        containerSize: CGSize? = nil,
        videoDimensions: VideoDimensions? = nil,
        isFlippedView: Bool = false
    ) {
        guard isForwardingActive else { return }
        if let vp = viewPoint, let cs = containerSize, let dims = videoDimensions {
            guard let norm = ViewportLayout.normalizedPoint(
                viewPoint: vp,
                containerSize: cs,
                videoDimensions: dims,
                isFlippedView: isFlippedView,
                clampToEdge: !pressed
            ) else {
                // Ignore clicks inside black letterbox bars when pressing down.
                if pressed { return }
                return
            }
            emitInput(.mouseMoveAbs(x: Double(norm.x), y: Double(norm.y)))
        }

        if pressed {
            heldButtons.insert(button)
        } else {
            heldButtons.remove(button)
        }
        emitInput(.mouseButton(button: button, pressed: pressed))
    }

    public func handleMouseWheel(deltaX: Int32, deltaY: Int32) {
        guard isForwardingActive else { return }
        if deltaX == 0 && deltaY == 0 { return }
        emitInput(.mouseWheel(deltaX: deltaX, deltaY: deltaY))
    }

    public func releaseAll(reason: String) {
        clearLocalHeldState()
        if hostConnected {
            emit(.releaseAllInput(ReleaseAllInput(reason: reason)))
        }
    }

    private func emitCommandMappedKey(_ key: KeyCode, pressed: Bool, isRepeat: Bool) {
        if pressed && !syntheticControlForCommand && !controlHeldLocally {
            syntheticControlForCommand = true
            emitKey(.controlLeft, pressed: true, isRepeat: false)
        }
        emitKey(key, pressed: pressed, isRepeat: isRepeat)
    }

    private func emitKey(_ key: KeyCode, pressed: Bool, isRepeat: Bool) {
        if pressed {
            heldKeys.insert(key)
        } else {
            heldKeys.remove(key)
        }
        emitInput(.key(key: key, pressed: pressed, repeat: isRepeat))
    }

    private func emitInput(_ event: InputEvent) {
        seq &+= 1
        emit(.inputEvent(InputEventMessage(seq: seq, event: event)))
    }

    private func emit(_ body: MessageBody) {
        onEmitMessage?(WireMessage.v1(body))
    }

    private func clearLocalHeldState() {
        heldKeys.removeAll()
        heldButtons.removeAll()
        commandHeldLocally = false
        controlHeldLocally = false
        syntheticControlForCommand = false
    }
}
