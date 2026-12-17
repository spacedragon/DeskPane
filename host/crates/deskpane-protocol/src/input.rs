use serde::{Deserialize, Serialize};

/// Represents a physical or logical Windows display monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    /// Left origin in Windows virtual screen coordinates (can be negative on secondary monitors).
    pub x: i32,
    /// Top origin in Windows virtual screen coordinates.
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi_scale: f64,
    pub is_primary: bool,
}

/// Target point in Windows virtual desktop coordinates and Win32 SendInput absolute space (0..=65535).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualPoint {
    pub desktop_x: i32,
    pub desktop_y: i32,
    /// Normalized to Win32 `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` range `0..=65535`.
    pub win32_abs_x: i32,
    pub win32_abs_y: i32,
}

/// Maps normalized `[0.0, 1.0]` coordinates within the effective capture frame to a target monitor
/// inside the Windows virtual desktop (handling multi-monitor origins, negative coordinates, and
/// non-primary monitors).
pub fn map_normalized_to_virtual_desktop(
    norm_x: f64,
    norm_y: f64,
    target: &DisplayInfo,
    all_displays: &[DisplayInfo],
) -> Option<VirtualPoint> {
    if target.width == 0 || target.height == 0 {
        return None;
    }

    let cx = norm_x.clamp(0.0, 1.0);
    let cy = norm_y.clamp(0.0, 1.0);

    let max_x = target.width.saturating_sub(1) as f64;
    let max_y = target.height.saturating_sub(1) as f64;

    let desktop_x = target.x + (cx * max_x).round() as i32;
    let desktop_y = target.y + (cy * max_y).round() as i32;

    // Compute virtual desktop bounding box across all active displays.
    let (v_min_x, v_min_y, v_max_x, v_max_y) = if all_displays.is_empty() {
        (
            target.x,
            target.y,
            target.x + target.width as i32,
            target.y + target.height as i32,
        )
    } else {
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_vx = i32::MIN;
        let mut max_vy = i32::MIN;
        for d in all_displays {
            min_x = min_x.min(d.x);
            min_y = min_y.min(d.y);
            max_vx = max_vx.max(d.x + d.width as i32);
            max_vy = max_vy.max(d.y + d.height as i32);
        }
        (min_x, min_y, max_vx, max_vy)
    };

    let v_width = (v_max_x - v_min_x).max(1) as f64;
    let v_height = (v_max_y - v_min_y).max(1) as f64;

    let rel_x = ((desktop_x - v_min_x) as f64 / (v_width - 1.0).max(1.0)).clamp(0.0, 1.0);
    let rel_y = ((desktop_y - v_min_y) as f64 / (v_height - 1.0).max(1.0)).clamp(0.0, 1.0);

    let win32_abs_x = (rel_x * 65535.0).round() as i32;
    let win32_abs_y = (rel_y * 65535.0).round() as i32;

    Some(VirtualPoint {
        desktop_x,
        desktop_y,
        win32_abs_x,
        win32_abs_y,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// Cross-platform physical key codes aligned with USB HID / standard US ANSI layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    // Letters
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,

    // Digits
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,

    // Function keys
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,

    // Controls & Editing
    Escape,
    Tab,
    CapsLock,
    Space,
    Enter,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,

    // Arrows
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,

    // Punctuation
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    Quote,
    Backquote,
    Comma,
    Period,
    Slash,

    // Modifiers
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    MetaLeft,
    MetaRight,
}

impl KeyCode {
    /// Converts a protocol `KeyCode` to its Windows Virtual-Key (`VK_*`) code.
    pub fn to_win32_vk(self) -> u16 {
        match self {
            Self::KeyA => 0x41,
            Self::KeyB => 0x42,
            Self::KeyC => 0x43,
            Self::KeyD => 0x44,
            Self::KeyE => 0x45,
            Self::KeyF => 0x46,
            Self::KeyG => 0x47,
            Self::KeyH => 0x48,
            Self::KeyI => 0x49,
            Self::KeyJ => 0x4A,
            Self::KeyK => 0x4B,
            Self::KeyL => 0x4C,
            Self::KeyM => 0x4D,
            Self::KeyN => 0x4E,
            Self::KeyO => 0x4F,
            Self::KeyP => 0x50,
            Self::KeyQ => 0x51,
            Self::KeyR => 0x52,
            Self::KeyS => 0x53,
            Self::KeyT => 0x54,
            Self::KeyU => 0x55,
            Self::KeyV => 0x56,
            Self::KeyW => 0x57,
            Self::KeyX => 0x58,
            Self::KeyY => 0x59,
            Self::KeyZ => 0x5A,
            Self::Digit0 => 0x30,
            Self::Digit1 => 0x31,
            Self::Digit2 => 0x32,
            Self::Digit3 => 0x33,
            Self::Digit4 => 0x34,
            Self::Digit5 => 0x35,
            Self::Digit6 => 0x36,
            Self::Digit7 => 0x37,
            Self::Digit8 => 0x38,
            Self::Digit9 => 0x39,
            Self::F1 => 0x70,
            Self::F2 => 0x71,
            Self::F3 => 0x72,
            Self::F4 => 0x73,
            Self::F5 => 0x74,
            Self::F6 => 0x75,
            Self::F7 => 0x76,
            Self::F8 => 0x77,
            Self::F9 => 0x78,
            Self::F10 => 0x79,
            Self::F11 => 0x7A,
            Self::F12 => 0x7B,
            Self::Escape => 0x1B,
            Self::Tab => 0x09,
            Self::CapsLock => 0x14,
            Self::Space => 0x20,
            Self::Enter => 0x0D,
            Self::Backspace => 0x08,
            Self::Delete => 0x2E,
            Self::Insert => 0x2D,
            Self::Home => 0x24,
            Self::End => 0x23,
            Self::PageUp => 0x21,
            Self::PageDown => 0x22,
            Self::ArrowUp => 0x26,
            Self::ArrowDown => 0x28,
            Self::ArrowLeft => 0x25,
            Self::ArrowRight => 0x27,
            Self::Minus => 0xBD,
            Self::Equal => 0xBB,
            Self::BracketLeft => 0xDB,
            Self::BracketRight => 0xDD,
            Self::Backslash => 0xDC,
            Self::Semicolon => 0xBA,
            Self::Quote => 0xDE,
            Self::Backquote => 0xC0,
            Self::Comma => 0xBC,
            Self::Period => 0xBE,
            Self::Slash => 0xBF,
            Self::ShiftLeft => 0xA0,
            Self::ShiftRight => 0xA1,
            Self::ControlLeft => 0xA2,
            Self::ControlRight => 0xA3,
            Self::AltLeft => 0xA4,
            Self::AltRight => 0xA5,
            Self::MetaLeft => 0x5B,
            Self::MetaRight => 0x5C,
        }
    }

    /// Returns true if Win32 `SendInput` requires `KEYEVENTF_EXTENDEDKEY`.
    pub fn is_win32_extended(self) -> bool {
        matches!(
            self,
            Self::Insert
                | Self::Delete
                | Self::Home
                | Self::End
                | Self::PageUp
                | Self::PageDown
                | Self::ArrowUp
                | Self::ArrowDown
                | Self::ArrowLeft
                | Self::ArrowRight
                | Self::ControlRight
                | Self::AltRight
                | Self::MetaLeft
                | Self::MetaRight
        )
    }
}
