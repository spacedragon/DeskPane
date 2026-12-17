//! Window frames, shortcuts and wording that differ between platforms. Every
//! view is shared; only what the desktop itself dictates belongs here.

use gpui_kit::*;

const MAC: bool = cfg!(target_os = "macos");

/// A fixed-width font every installation of the system has.
pub const MONOSPACE: &str = if MAC {
    "Menlo"
} else if cfg!(windows) {
    "Consolas"
} else {
    "monospace"
};

/// Set to create windows without showing them or taking the focus.
pub const HIDDEN_VAR: &str = "DESKPANE_HIDDEN_WINDOWS";

/// A window appearing on its own must not interrupt whoever is typing.
pub fn hidden() -> bool {
    std::env::var_os(HIDDEN_VAR).is_some_and(|value| value == "1")
}

/// Brings a window to the front unless this run must stay out of sight.
pub fn activate(window: &Window) {
    if !hidden() {
        #[cfg(windows)]
        show(window, true);
        window.activate_window();
    }
}

/// Takes a window off the screen without closing it. `activate` returns it.
pub fn hide(window: &Window) {
    #[cfg(windows)]
    show(window, false);
    #[cfg(not(windows))]
    let _ = window;
}

#[cfg(windows)]
fn show(window: &Window, visible: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{IsWindowVisible, SW_HIDE, SW_SHOW, ShowWindowAsync},
    };
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(handle.hwnd.get() as _);
    unsafe {
        if IsWindowVisible(hwnd).as_bool() != visible {
            let _ = ShowWindowAsync(hwnd, if visible { SW_SHOW } else { SW_HIDE });
        }
    }
}

/// macOS draws its buttons over our own title row. Elsewhere the system
/// caption stays above it, which keeps snapping, the system menu and
/// accessibility as the desktop provides them.
pub fn title_bar(title: impl Into<SharedString>, buttons: Point<Pixels>) -> TitlebarOptions {
    TitlebarOptions {
        title: Some(title.into()),
        appears_transparent: MAC,
        traffic_light_position: MAC.then_some(buttons),
    }
}

/// Space the macOS window buttons take from our own rows.
pub const fn button_space(mac: f32, other: f32) -> f32 {
    if MAC { mac } else { other }
}

pub struct Shortcut {
    /// Absent where the system already has its own key for it.
    pub binding: Option<&'static str>,
    pub label: &'static str,
}

const fn shortcut(binding: Option<&'static str>, label: &'static str) -> Shortcut {
    Shortcut { binding, label }
}

pub const QUIT: Shortcut = if MAC {
    shortcut(Some("cmd-q"), "⌘Q")
} else {
    shortcut(None, "Alt+F4")
};
pub const FULLSCREEN: Shortcut = if MAC {
    shortcut(Some("ctrl-cmd-f"), "⌃⌘F")
} else {
    shortcut(Some("f11"), "F11")
};
pub const CONTROLS: Shortcut = if MAC {
    shortcut(Some("alt-cmd-t"), "⌥⌘T")
} else {
    shortcut(Some("ctrl-alt-t"), "Ctrl+Alt+T")
};
pub const MUTE: Shortcut = if MAC {
    shortcut(Some("shift-cmd-m"), "⇧⌘M")
} else {
    shortcut(Some("ctrl-shift-m"), "Ctrl+Shift+M")
};

/// Keys that hand the mouse and keyboard back.
pub const RELEASE_KEYS: [&str; 2] = if MAC { ["⌃", "⌥"] } else { ["Ctrl", "Alt"] };
pub const RELEASE_LABEL: &str = if MAC { "⌃⌥" } else { "Ctrl+Alt" };
pub const SYSTEM_KEYS: &str = if MAC {
    "⌘Tab · ⌘Space"
} else {
    "Win · Alt+Tab · Ctrl+Esc"
};
pub const SYSTEM_KEYS_NOTE: &str = if MAC {
    "远控激活时绕过中文 IME 直传物理 CGKeyCode，本机保留 ⌃⌥/⌃⌘F/⌥⌘T/⇧⌘M"
} else {
    "远控激活时绕过中文 IME 直传物理按键。先按 Ctrl+Alt 释放，再使用本机快捷键"
};
pub const TERMINAL_KEYS: &str = if MAC {
    "Ctrl+C 中断 · ⌘C 复制 · ⌘V 粘贴 · ⌘T 新标签 · ⌘W 关闭"
} else {
    "Ctrl+C 中断 · Ctrl+Shift+C 复制 · Ctrl+Shift+V 粘贴 · Ctrl+Shift+T 新标签 · Ctrl+Shift+W 关闭"
};
pub const THIS_COMPUTER: &str = if MAC { "Mac" } else { "本机" };

/// The modifier of the application's own shortcuts. In a terminal on Windows
/// and Linux plain Ctrl belongs to the shell, apart from the zoom keys.
pub fn is_terminal_shortcut(keystroke: &Keystroke) -> bool {
    let held = &keystroke.modifiers;
    if MAC {
        return held.platform && !held.control && !held.alt;
    }
    held.control
        && !held.alt
        && !held.platform
        && (held.shift || matches!(keystroke.key.as_str(), "=" | "-" | "0" | "tab"))
}

/// Closes a window that is not forwarding keys. Alt+F4 does it elsewhere.
pub fn is_close_shortcut(keystroke: &Keystroke) -> bool {
    let held = &keystroke.modifiers;
    MAC && keystroke.key == "w" && held.platform && !held.control && !held.alt
}

#[cfg(test)]
mod tests {
    use super::{CONTROLS, FULLSCREEN, Keystroke, MAC, MUTE, QUIT, is_terminal_shortcut};

    fn pressed(key: &'static str) -> bool {
        is_terminal_shortcut(&Keystroke::parse(key).unwrap())
    }

    #[test]
    fn shells_keep_their_control_keys() {
        for key in [
            "ctrl-c", "ctrl-w", "ctrl-t", "ctrl-v", "ctrl-d", "alt-c", "c",
        ] {
            assert!(!pressed(key), "{key}");
        }
        assert!(pressed(if MAC { "cmd-c" } else { "ctrl-shift-c" }));
        assert!(pressed(if MAC { "cmd-0" } else { "ctrl-0" }));
    }

    #[test]
    fn every_binding_parses() {
        for shortcut in [QUIT, FULLSCREEN, CONTROLS, MUTE] {
            if let Some(binding) = shortcut.binding {
                Keystroke::parse(binding).unwrap();
            }
        }
    }
}
