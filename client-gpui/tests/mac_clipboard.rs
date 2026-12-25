//! Uses a private pasteboard. The user's clipboard is never read or changed.
#![cfg(target_os = "macos")]

use deskpane_gpui::{
    bridge::{ClipboardText, NativeBridge},
    model::{
        clipboard::{ClipboardSyncController, LocalClipboard, News},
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

#[path = "support/private_board.rs"]
mod private_board;

#[cfg(deskpane_isolated_tests)]
#[test]
fn rejects_invalid_private_board() {
    NativeBridge::isolate_test_process();
    assert!(!NativeBridge::clipboard_supported());
    assert!(!NativeBridge::clipboard_image_supported());
    assert_eq!(NativeBridge::clipboard_change_count(), 0);
    assert!(NativeBridge::local_clipboard_read_string().is_none());
    assert!(!NativeBridge::local_clipboard_write_string("blocked"));
    assert!(matches!(NativeBridge::clipboard_read_image(), Ok(None)));
    assert!(NativeBridge::clipboard_read_file_paths().is_none());
}

#[test]
fn files_never_replace_a_newer_copy() {
    let Some(name) = private_board::in_child("files_never_replace_a_newer_copy") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<_> = ["one 中文.txt", "two.txt"].map(|name| dir.path().join(name)).into();
    paths.iter().for_each(|path| std::fs::write(path, "synthetic").unwrap());
    let write = NativeBridge::clipboard_write_file_paths_if_unchanged;
    let count = NativeBridge::clipboard_change_count;

    let first = write(&paths, count()).unwrap();
    assert_eq!(count(), first, "nobody else copied, so this is the count of the files");
    assert_eq!(NativeBridge::clipboard_read_file_paths().as_ref(), Some(&paths));
    // Nothing to write, so nothing is cleared.
    assert_eq!(write(&[], first), None);
    assert_eq!(count(), first);

    // The user copied since. Theirs stays.
    assert!(NativeBridge::local_clipboard_write_string("newer"));
    let newer = count();
    assert!(newer > first);
    assert_eq!(write(&paths, first), None);
    assert_eq!(count(), newer);
    assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some("newer"));

    // The bridge clears and then writes, and nobody can lock the board. So see
    // what AppKit does if another process copies between the two, or after.
    let copy = dir.path().join("copy.js");
    let copied = format!(
        r#"ObjC.import("AppKit");
        const board = $.NSPasteboard.pasteboardWithName("{name}");
        board.clearContents;
        board.setStringForType("theirs", "public.utf8-plain-text")"#
    );
    std::fs::write(&copy, copied).unwrap();
    for (between, expected) in [(true, "false"), (false, "true")] {
        let script = format!(
            r#"ObjC.import("AppKit");
            const app = Application.currentApplication();
            app.includeStandardAdditions = true;
            const copy = () => app.doShellScript("/usr/bin/osascript -l JavaScript '{}'");
            const board = $.NSPasteboard.pasteboardWithName("{name}");
            const own = board.clearContents;
            if ({between}) copy();
            const written = board.writeObjects($([$.NSURL.fileURLWithPath("{}")]));
            const same = board.changeCount == own;
            if (!{between}) copy();
            [written, same, board.changeCount > own].join()"#,
            copy.display(),
            paths[1].display()
        );
        let output = std::process::Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", &script])
            .output()
            .unwrap();
        // A write that lost the board fails. One that succeeds keeps the count
        // of the clear, and the copy after it gets another one.
        let expected = format!("{expected},{},true", !between);
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected, "{output:?}");
        assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some("theirs"));
        assert!(NativeBridge::clipboard_read_file_paths().is_none());
    }
}

#[test]
fn local_copies_work_without_a_session() {
    let Some(name) = private_board::in_child("local_copies_work_without_a_session") else {
        return;
    };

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
    assert!(clip.poll(&mut Pasteboard).is_none());
    assert_eq!(clip.paste.paste(0), Paste::Refuse(Undelivered::Failed));
    assert!(NativeBridge::local_clipboard_write_string("complete"));
    assert!(matches!(clip.poll(&mut Pasteboard), Some(News::Text(Ok(_)))));
}
