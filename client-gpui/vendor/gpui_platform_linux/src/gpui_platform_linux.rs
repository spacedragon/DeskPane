#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

pub use linux::{current_platform, linux_platform};

// DeskPane: keep hardware identity separate from composed text and key bindings.
thread_local! {
    static KEYCODE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The XKB keycode during synchronous Wayland or X11 keyboard dispatch.
pub fn current_keycode() -> Option<u32> {
    KEYCODE.get()
}

fn dispatch_key(code: u32, dispatch: impl FnOnce()) {
    struct Restore(Option<u32>);
    impl Drop for Restore {
        fn drop(&mut self) {
            KEYCODE.set(self.0);
        }
    }
    let _restore = Restore(KEYCODE.replace(Some(code)));
    dispatch();
}
