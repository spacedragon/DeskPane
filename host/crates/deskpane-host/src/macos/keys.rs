//! USB HID / US ANSI physical keys to macOS virtual key codes.
//!
//! Insert has no dedicated virtual key on this layout. It posts Help (0x72).

use deskpane_protocol::KeyCode;

pub fn virtual_key(key: KeyCode) -> u16 {
    match key {
        KeyCode::KeyA => 0x00,
        KeyCode::KeyS => 0x01,
        KeyCode::KeyD => 0x02,
        KeyCode::KeyF => 0x03,
        KeyCode::KeyH => 0x04,
        KeyCode::KeyG => 0x05,
        KeyCode::KeyZ => 0x06,
        KeyCode::KeyX => 0x07,
        KeyCode::KeyC => 0x08,
        KeyCode::KeyV => 0x09,
        KeyCode::KeyB => 0x0B,
        KeyCode::KeyQ => 0x0C,
        KeyCode::KeyW => 0x0D,
        KeyCode::KeyE => 0x0E,
        KeyCode::KeyR => 0x0F,
        KeyCode::KeyY => 0x10,
        KeyCode::KeyT => 0x11,
        KeyCode::Digit1 => 0x12,
        KeyCode::Digit2 => 0x13,
        KeyCode::Digit3 => 0x14,
        KeyCode::Digit4 => 0x15,
        KeyCode::Digit6 => 0x16,
        KeyCode::Digit5 => 0x17,
        KeyCode::Equal => 0x18,
        KeyCode::Digit9 => 0x19,
        KeyCode::Digit7 => 0x1A,
        KeyCode::Minus => 0x1B,
        KeyCode::Digit8 => 0x1C,
        KeyCode::Digit0 => 0x1D,
        KeyCode::BracketRight => 0x1E,
        KeyCode::KeyO => 0x1F,
        KeyCode::KeyU => 0x20,
        KeyCode::BracketLeft => 0x21,
        KeyCode::KeyI => 0x22,
        KeyCode::KeyP => 0x23,
        KeyCode::Enter => 0x24,
        KeyCode::KeyL => 0x25,
        KeyCode::KeyJ => 0x26,
        KeyCode::Quote => 0x27,
        KeyCode::KeyK => 0x28,
        KeyCode::Semicolon => 0x29,
        KeyCode::Backslash => 0x2A,
        KeyCode::Comma => 0x2B,
        KeyCode::Slash => 0x2C,
        KeyCode::KeyN => 0x2D,
        KeyCode::KeyM => 0x2E,
        KeyCode::Period => 0x2F,
        KeyCode::Tab => 0x30,
        KeyCode::Space => 0x31,
        KeyCode::Backquote => 0x32,
        KeyCode::Backspace => 0x33,
        KeyCode::Escape => 0x35,
        KeyCode::MetaRight => 0x36,
        KeyCode::MetaLeft => 0x37,
        KeyCode::ShiftLeft => 0x38,
        KeyCode::CapsLock => 0x39,
        KeyCode::AltLeft => 0x3A,
        KeyCode::ControlLeft => 0x3B,
        KeyCode::ShiftRight => 0x3C,
        KeyCode::AltRight => 0x3D,
        KeyCode::ControlRight => 0x3E,
        KeyCode::F5 => 0x60,
        KeyCode::F6 => 0x61,
        KeyCode::F7 => 0x62,
        KeyCode::F3 => 0x63,
        KeyCode::F8 => 0x64,
        KeyCode::F9 => 0x65,
        KeyCode::F11 => 0x67,
        KeyCode::F10 => 0x6D,
        KeyCode::F12 => 0x6F,
        KeyCode::Insert => 0x72,
        KeyCode::Home => 0x73,
        KeyCode::PageUp => 0x74,
        KeyCode::Delete => 0x75,
        KeyCode::F4 => 0x76,
        KeyCode::End => 0x77,
        KeyCode::F2 => 0x78,
        KeyCode::PageDown => 0x79,
        KeyCode::F1 => 0x7A,
        KeyCode::ArrowLeft => 0x7B,
        KeyCode::ArrowRight => 0x7C,
        KeyCode::ArrowDown => 0x7D,
        KeyCode::ArrowUp => 0x7E,
    }
}

pub fn modifier_bit(key: KeyCode) -> u64 {
    match key {
        KeyCode::ShiftLeft | KeyCode::ShiftRight => 0x0002_0000,
        KeyCode::ControlLeft | KeyCode::ControlRight => 0x0004_0000,
        KeyCode::AltLeft | KeyCode::AltRight => 0x0008_0000,
        KeyCode::MetaLeft | KeyCode::MetaRight => 0x0010_0000,
        _ => 0,
    }
}

pub fn modifier_flags(held: &[KeyCode]) -> u64 {
    held.iter().fold(0, |flags, key| flags | modifier_bit(*key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_and_modifiers_use_the_ansi_virtual_keys() {
        assert_eq!(virtual_key(KeyCode::KeyA), 0x00);
        assert_eq!(virtual_key(KeyCode::KeyZ), 0x06);
        assert_eq!(virtual_key(KeyCode::Digit5), 0x17);
        assert_eq!(virtual_key(KeyCode::Enter), 0x24);
        assert_eq!(virtual_key(KeyCode::ArrowLeft), 0x7B);
        assert_eq!(virtual_key(KeyCode::F1), 0x7A);
        assert_eq!(virtual_key(KeyCode::Insert), 0x72);
        assert_eq!(
            modifier_flags(&[KeyCode::ShiftLeft, KeyCode::MetaLeft, KeyCode::KeyA]),
            0x0002_0000 | 0x0010_0000
        );
    }

    #[test]
    fn every_protocol_key_has_a_virtual_code() {
        let keys = [
            KeyCode::KeyA, KeyCode::KeyB, KeyCode::KeyC, KeyCode::KeyD, KeyCode::KeyE,
            KeyCode::KeyF, KeyCode::KeyG, KeyCode::KeyH, KeyCode::KeyI, KeyCode::KeyJ,
            KeyCode::KeyK, KeyCode::KeyL, KeyCode::KeyM, KeyCode::KeyN, KeyCode::KeyO,
            KeyCode::KeyP, KeyCode::KeyQ, KeyCode::KeyR, KeyCode::KeyS, KeyCode::KeyT,
            KeyCode::KeyU, KeyCode::KeyV, KeyCode::KeyW, KeyCode::KeyX, KeyCode::KeyY,
            KeyCode::KeyZ, KeyCode::Digit0, KeyCode::Digit1, KeyCode::Digit2, KeyCode::Digit3,
            KeyCode::Digit4, KeyCode::Digit5, KeyCode::Digit6, KeyCode::Digit7, KeyCode::Digit8,
            KeyCode::Digit9, KeyCode::F1, KeyCode::F2, KeyCode::F3, KeyCode::F4, KeyCode::F5,
            KeyCode::F6, KeyCode::F7, KeyCode::F8, KeyCode::F9, KeyCode::F10, KeyCode::F11,
            KeyCode::F12, KeyCode::Escape, KeyCode::Tab, KeyCode::CapsLock, KeyCode::Space,
            KeyCode::Enter, KeyCode::Backspace, KeyCode::Delete, KeyCode::Insert, KeyCode::Home,
            KeyCode::End, KeyCode::PageUp, KeyCode::PageDown, KeyCode::ArrowUp, KeyCode::ArrowDown,
            KeyCode::ArrowLeft, KeyCode::ArrowRight, KeyCode::Minus, KeyCode::Equal,
            KeyCode::BracketLeft, KeyCode::BracketRight, KeyCode::Backslash, KeyCode::Semicolon,
            KeyCode::Quote, KeyCode::Backquote, KeyCode::Comma, KeyCode::Period, KeyCode::Slash,
            KeyCode::ShiftLeft, KeyCode::ShiftRight, KeyCode::ControlLeft, KeyCode::ControlRight,
            KeyCode::AltLeft, KeyCode::AltRight, KeyCode::MetaLeft, KeyCode::MetaRight,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for key in keys {
            assert!(seen.insert(virtual_key(key)), "{key:?}");
        }
    }
}
