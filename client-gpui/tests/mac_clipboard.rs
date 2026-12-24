//! Uses a private pasteboard. The user's clipboard is never read or changed.
#![cfg(target_os = "macos")]

use deskpane_gpui::{
    bridge::{ClipboardText, NativeBridge},
    model::{
        clipboard::{ClipboardSyncController, LocalClipboard},
        paste::{Paste, Undelivered},
    },
};

struct Pasteboard;

impl LocalClipboard for Pasteboard {
    fn pending(&mut self) -> Option<i64> {
        NativeBridge::clipboard_pending()
    }
    fn change_count(&mut self) -> i64 {
        NativeBridge::clipboard_change_count()
    }
    fn read_text(&mut self) -> ClipboardText {
        NativeBridge::clipboard_read_text()
    }
}

/// Another program copies text that a C string cannot carry.
fn copy_text_with_nul(name: &str) {
    let script = format!(
        r#"ObjC.import("AppKit");
        const board = $.NSPasteboard.pasteboardWithName("{name}");
        board.clearContents;
        board.setStringForType("prefix\u0000rest", "public.utf8-plain-text")"#
    );
    let output = std::process::Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", &script])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "true", "{output:?}");
}

// One test, because the pasteboard is chosen once per process.
#[test]
fn local_copies_work_without_a_session() {
    let name = format!("com.deskpane.test.{}", std::process::id());
    // No other thread of this process has started yet.
    unsafe { std::env::set_var("DESKPANE_PASTEBOARD", &name) };

    let before = NativeBridge::clipboard_change_count();
    assert_eq!(NativeBridge::local_clipboard_read_string(), None);
    let text = "address 中文 😀\nsecond line";
    assert!(NativeBridge::local_clipboard_write_string(text));
    assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some(text));
    assert!(NativeBridge::clipboard_change_count() > before);
    // A C string cannot carry this. The previous copy stays.
    assert!(!NativeBridge::local_clipboard_write_string("a\0b"));
    assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some(text));

    // Sync never takes a part of such text for the whole copy.
    let mut clip = ClipboardSyncController::new("client".into(), 0);
    clip.set_session_connected(true, true, NativeBridge::clipboard_change_count());
    copy_text_with_nul(&name);
    assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::Text("prefix\0rest".into()));
    assert_eq!(clip.poll(&mut Pasteboard), None);
    assert_eq!(clip.paste.paste(0), Paste::Refuse(Undelivered::Failed));
    assert!(NativeBridge::local_clipboard_write_string("complete"));
    assert!(matches!(clip.poll(&mut Pasteboard), Some(Ok(_))));
}
