import Foundation

/// Maps macOS virtual key codes (`CGKeyCode` / `NSEvent.keyCode`) to cross-platform protocol
/// `KeyCode` values and handles macOS-to-Windows shortcut translation (e.g. `⌘C` -> `Ctrl+C`,
/// `⌘V` -> `Ctrl+V`).
public enum KeyCodeMapper {
    /// Common macOS Command shortcuts mapped onto Windows Control equivalents.
    public static let commandToControlShortcutKeys: Set<KeyCode> = [
        .keyA, .keyC, .keyV, .keyX, .keyZ, .keyY, .keyS, .keyF, .keyW, .keyT, .keyR, .keyL
    ]

    public static func mapMacKeyCode(_ macKeyCode: UInt16) -> KeyCode? {
        switch macKeyCode {
        case 0x00: return .keyA
        case 0x0B: return .keyB
        case 0x08: return .keyC
        case 0x02: return .keyD
        case 0x0E: return .keyE
        case 0x03: return .keyF
        case 0x05: return .keyG
        case 0x04: return .keyH
        case 0x22: return .keyI
        case 0x26: return .keyJ
        case 0x28: return .keyK
        case 0x25: return .keyL
        case 0x2E: return .keyM
        case 0x2D: return .keyN
        case 0x1F: return .keyO
        case 0x23: return .keyP
        case 0x0C: return .keyQ
        case 0x0F: return .keyR
        case 0x01: return .keyS
        case 0x11: return .keyT
        case 0x20: return .keyU
        case 0x09: return .keyV
        case 0x0D: return .keyW
        case 0x07: return .keyX
        case 0x10: return .keyY
        case 0x06: return .keyZ

        case 0x1D: return .digit0
        case 0x12: return .digit1
        case 0x13: return .digit2
        case 0x14: return .digit3
        case 0x15: return .digit4
        case 0x17: return .digit5
        case 0x16: return .digit6
        case 0x1A: return .digit7
        case 0x1C: return .digit8
        case 0x19: return .digit9

        case 0x7A: return .f1
        case 0x78: return .f2
        case 0x63: return .f3
        case 0x76: return .f4
        case 0x60: return .f5
        case 0x61: return .f6
        case 0x62: return .f7
        case 0x64: return .f8
        case 0x65: return .f9
        case 0x6D: return .f10
        case 0x67: return .f11
        case 0x6F: return .f12

        case 0x35: return .escape
        case 0x30: return .tab
        case 0x39: return .capsLock
        case 0x31: return .space
        case 0x24: return .enter
        case 0x33: return .backspace
        case 0x75: return .delete
        case 0x72: return .insert
        case 0x73: return .home
        case 0x77: return .end
        case 0x74: return .pageUp
        case 0x79: return .pageDown

        case 0x7E: return .arrowUp
        case 0x7D: return .arrowDown
        case 0x7B: return .arrowLeft
        case 0x7C: return .arrowRight

        case 0x1B: return .minus
        case 0x18: return .equal
        case 0x21: return .bracketLeft
        case 0x1E: return .bracketRight
        case 0x2A: return .backslash
        case 0x29: return .semicolon
        case 0x27: return .quote
        case 0x32: return .backquote
        case 0x2B: return .comma
        case 0x2F: return .period
        case 0x2C: return .slash

        case 0x38: return .shiftLeft
        case 0x3C: return .shiftRight
        case 0x3B: return .controlLeft
        case 0x3E: return .controlRight
        case 0x3A: return .altLeft
        case 0x3D: return .altRight
        case 0x37: return .metaLeft
        case 0x36: return .metaRight
        default: return nil
        }
    }

    public static func isPasteShortcut(key: KeyCode, commandHeld: Bool, controlHeld: Bool) -> Bool {
        key == .keyV && (commandHeld || controlHeld)
    }
}
