//! Window frames, shortcuts and wording that differ between platforms. Every
//! view is shared; only what the desktop itself dictates belongs here.

use deskpane_i18n as tr;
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
    use windows::Win32::UI::WindowsAndMessaging::*;
    let Some(hwnd) = native_handle(window) else {
        return;
    };
    unsafe {
        if IsWindowVisible(hwnd).as_bool() != visible {
            let _ = ShowWindowAsync(hwnd, if visible { SW_SHOW } else { SW_HIDE });
        }
    }
}

#[cfg(windows)]
fn native_handle(window: &Window) -> Option<windows::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    Some(windows::Win32::Foundation::HWND(handle.hwnd.get() as _))
}

#[cfg(windows)]
pub fn hide_minimized(window: &Window) -> bool {
    native_handle(window)
        .is_some_and(|hwnd| unsafe { deskpane_host::local::tray::hide_minimized(hwnd.0) })
}

#[cfg(windows)]
pub fn recover_minimized(window: &Window) {
    if let Some(hwnd) = native_handle(window) {
        unsafe { deskpane_host::local::tray::recover_minimized(hwnd.0) }
    }
}

/// A local open request must restore an iconic window even if it is hidden.
/// GPUI's Windows activation also synthesizes Alt, which can reach a visitor.
pub fn restore_main(window: &Window) {
    #[cfg(windows)]
    if !hidden()
        && let Some(hwnd) = native_handle(window)
    {
        unsafe { deskpane_host::local::tray::restore_main(hwnd.0) }
    }
    #[cfg(not(windows))]
    activate(window);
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
pub fn system_keys_note() -> &'static str { if MAC {
    tr::system_keys_note_mac()
} else {
    tr::system_keys_note()
} }
pub fn terminal_keys() -> &'static str { if MAC {
    tr::terminal_keys_mac()
} else {
    tr::terminal_keys()
} }
pub fn this_computer() -> &'static str { if MAC { "Mac" } else { tr::this_computer() } }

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
