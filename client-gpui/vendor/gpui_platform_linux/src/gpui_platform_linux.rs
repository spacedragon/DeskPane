#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

pub use linux::{copy_local_text, current_platform, linux_platform, local_clipboard_text};

// DeskPane: keep hardware identity separate from composed text and key bindings.
thread_local! {
    static DISPATCH: std::cell::Cell<Option<KeyboardDispatch>> = const { std::cell::Cell::new(None) };
}

#[derive(Clone, Copy)]
enum KeyboardDispatch {
    Key(u32),
    KeymapLost,
}

/// The XKB keycode during synchronous Wayland or X11 keyboard dispatch.
pub fn current_keycode() -> Option<u32> {
    match DISPATCH.get() {
        Some(KeyboardDispatch::Key(code)) => Some(code),
        _ => None,
    }
}

/// True during the modifiers reset sent when Wayland loses its XKB map.
pub fn keymap_lost() -> bool {
    matches!(DISPATCH.get(), Some(KeyboardDispatch::KeymapLost))
}

fn dispatch_key(code: u32, dispatch: impl FnOnce()) {
    dispatch_keyboard(KeyboardDispatch::Key(code), dispatch);
}

fn dispatch_keyboard(event: KeyboardDispatch, dispatch: impl FnOnce()) {
    struct Restore(Option<KeyboardDispatch>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DISPATCH.set(self.0);
        }
    }
    let _restore = Restore(DISPATCH.replace(Some(event)));
    dispatch();
}
