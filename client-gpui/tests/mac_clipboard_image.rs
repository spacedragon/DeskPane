//! Uses a private pasteboard. The user's clipboard is never read or changed.
#![cfg(target_os = "macos")]

use std::{path::Path, process::Command};

use deskpane_gpui::bridge::{ClipboardText, NativeBridge};
use deskpane_host::clipboard_image::{ClipboardImage, EncodedImage, ImageError};

fn run(program: &str, args: &[&str]) -> String {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Another program copies the content of a file, with text next to it if asked.
fn copy_file(board: &str, file: &Path, kind: &str, text: bool) {
    let types = if text { r#"["public.utf8-plain-text", kind]"# } else { "[kind]" };
    let script = format!(
        r#"ObjC.import("AppKit");
        const kind = "{kind}", board = $.NSPasteboard.pasteboardWithName("{board}");
        board.declareTypesOwner({types}, null);
        if ({text}) board.setStringForType("text", "public.utf8-plain-text");
        board.setDataForType($.NSData.dataWithContentsOfFile("{}"), kind)"#,
        file.display()
    );
    let done = run("/usr/bin/osascript", &["-l", "JavaScript", "-e", &script]);
    assert_eq!(done.trim(), "true");
}

fn read() -> Option<Result<ClipboardImage, ImageError>> {
    NativeBridge::clipboard_read_image().unwrap().map(|decode| std::thread::spawn(decode).join().unwrap())
}

fn close(a: &ClipboardImage, b: &ClipboardImage) -> bool {
    (a.width(), a.height()) == (b.width(), b.height())
        && a.rgba().iter().zip(b.rgba()).all(|(a, b)| a.abs_diff(*b) <= 2)
}

#[path = "support/private_board.rs"]
mod private_board;

#[test]
fn images_keep_their_pixels_and_never_replace_a_newer_copy() {
    let Some(board) = private_board::in_child("images_keep_their_pixels_and_never_replace_a_newer_copy") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name);
    let sips = |args: &[&str], from: &str, to: &str| {
        let (from, to) = (file(from), file(to));
        let mut all = args.to_vec();
        all.extend([from.to_str().unwrap(), "--out", to.to_str().unwrap()]);
        run("/usr/bin/sips", &all);
    };
    assert!(NativeBridge::clipboard_image_supported());
    assert!(read().is_none());

    // Exact, also where it is partly or fully transparent.
    let pixels = [[200, 30, 60, 255], [200, 30, 60, 128], [1, 2, 3, 1], [255, 255, 255, 77], [0; 4], [0, 90, 255, 254]];
    let image = ClipboardImage::new(3, 2, pixels.concat()).unwrap();
    let encoded = EncodedImage::encode(&image).unwrap();
    let write = |image: &EncodedImage, expected| {
        NativeBridge::clipboard_write_image(NativeBridge::clipboard_prepare_image(image.clone()).unwrap(), expected)
    };
    let before = NativeBridge::clipboard_change_count();
    let after = write(&encoded, before).unwrap();
    assert!(after > before);
    assert_eq!(NativeBridge::clipboard_change_count(), after);
    assert_eq!(read().unwrap().unwrap(), image);
    assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::None);

    // The user copied since the image was announced. Theirs stays.
    assert!(NativeBridge::local_clipboard_write_string("newer"));
    let newer = NativeBridge::clipboard_change_count();
    assert_eq!(write(&encoded, after), None);
    assert_eq!(NativeBridge::clipboard_change_count(), newer);
    assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some("newer"));
    assert!(read().is_none());

    // What other programs copy: a TIFF, and a screenshot in display colors.
    let solid = ClipboardImage::new(4, 4, [180, 60, 40, 255].repeat(16)).unwrap();
    std::fs::write(file("solid.png"), &**EncodedImage::encode(&solid).unwrap().png()).unwrap();
    sips(&["-s", "format", "tiff"], "solid.png", "solid.tiff");
    copy_file(&board, &file("solid.tiff"), "public.tiff", false);
    assert!(close(&read().unwrap().unwrap(), &solid));
    sips(&["-m", "/System/Library/ColorSync/Profiles/Display P3.icc"], "solid.png", "p3.png");
    let raw = ClipboardImage::from_png(&std::fs::read(file("p3.png")).unwrap()).unwrap();
    assert!(!close(&raw, &solid), "the file has other numbers for the same color");
    copy_file(&board, &file("p3.png"), "public.png", false);
    assert!(close(&read().unwrap().unwrap(), &solid));

    // An image next to text is only a picture of that text.
    copy_file(&board, &file("solid.png"), "public.png", true);
    assert!(read().is_none());
    assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::Text("text".into()));

    // Too wide, cut off, and no image at all.
    sips(&["-z", "1", "20000"], "solid.png", "wide.png");
    copy_file(&board, &file("wide.png"), "public.png", false);
    assert_eq!(read(), Some(Err(ImageError::TooLarge)));
    let whole = std::fs::read(file("solid.png")).unwrap();
    for bad in [&whole[..whole.len() / 2], b"not an image"] {
        std::fs::write(file("bad.png"), bad).unwrap();
        copy_file(&board, &file("bad.png"), "public.png", false);
        assert!(matches!(read(), Some(Err(ImageError::Invalid(_)))));
    }
    // Announced, but there is nothing to read. Not the same as no image.
    std::fs::write(file("empty.png"), b"").unwrap();
    copy_file(&board, &file("empty.png"), "public.png", false);
    assert!(NativeBridge::clipboard_read_image().is_err());
    run("/usr/bin/osascript", &["-l", "JavaScript", "-e",
        &format!(r#"ObjC.import("AppKit"); $.NSPasteboard.pasteboardWithName("{board}").releaseGlobally"#)]);
}
