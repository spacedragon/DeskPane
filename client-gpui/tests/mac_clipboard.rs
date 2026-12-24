//! Uses a private pasteboard. The user's clipboard is never read or changed.
#![cfg(target_os = "macos")]

use deskpane_gpui::bridge::NativeBridge;

// One test, because the pasteboard is chosen once per process.
#[test]
fn local_copies_work_without_a_session() {
    let name = format!("com.deskpane.test.{}", std::process::id());
    // No other thread of this process has started yet.
    unsafe { std::env::set_var("DESKPANE_PASTEBOARD", name) };

    let before = NativeBridge::clipboard_change_count();
    assert_eq!(NativeBridge::local_clipboard_read_string(), None);
    let text = "address 中文 😀\nsecond line";
    assert!(NativeBridge::local_clipboard_write_string(text));
    assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some(text));
    assert!(NativeBridge::clipboard_change_count() > before);
    // A C string cannot carry this. The previous copy stays.
    assert!(!NativeBridge::local_clipboard_write_string("a\0b"));
    assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some(text));
}
