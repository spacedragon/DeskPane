use super::*;

#[test]
fn revoked_text_is_not_an_empty_selection_after_same_session_regrant() {
    let (changes, mut received) = broadcast::channel(2);
    let (images, _) = broadcast::channel(1);
    for cached in [true, false] {
        let mut snapshot = Snapshot::default();
        let (old, grant) = watch::channel(());
        let (current, grants) = watch::channel(grant);
        let mut access = Access {
            grants: Some(grants),
            ..Default::default()
        };
        access.new_selection();
        snapshot.apply(1, Change::Busy, &changes, &images);
        let (_, count) = snapshot.pending.unwrap();
        let copy = || Change::Text(b"B".to_vec(), access.text.clone());
        if cached {
            snapshot.apply(1, copy(), &changes, &images);
            assert_eq!(received.try_recv().unwrap(), "B");
        }

        // Cancelling A replaces the text grant without closing this session.
        drop(old);
        let (_fresh, permission) = watch::channel(());
        current.send_replace(permission);
        if !cached {
            snapshot.apply(1, copy(), &changes, &images);
        }
        assert_eq!(snapshot.count, count);
        assert!(snapshot.pending.is_none());
        assert!(received.try_recv().is_err());
        assert_ne!(snapshot.read_text(), TextRead::None);
        assert_ne!(snapshot.read_text(), TextRead::Busy);
        assert!(!matches!(snapshot.read_text(), TextRead::Text(_)));

        snapshot.apply(2, Change::Other, &changes, &images);
        assert_eq!(snapshot.read_text(), TextRead::None);
        access.new_selection();
        let fresh = Change::Text(b"C".to_vec(), access.text.clone());
        snapshot.apply(3, fresh, &changes, &images);
        assert_eq!(snapshot.read_text(), TextRead::Text("C".into()));
        assert_eq!(received.try_recv().unwrap(), "C");
    }
}

#[test]
fn text_limits() {
    assert!(valid(""));
    assert!(valid(&"😀".repeat(LIMIT / 4)));
    assert!(!valid(&"😀".repeat(LIMIT / 4 + 1)));
    assert!(!valid("a\0b"));
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh"]
fn isolated_no_display() {
    assert!(std::env::var_os("DISPLAY").is_none());
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    assert!(!Clipboard::supported());
    assert!(Clipboard::open().is_none());
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh"]
fn isolated_wayland_denied() {
    assert_eq!(
        std::env::var("WAYLAND_DISPLAY").as_deref(),
        Ok("wayland-not-granted")
    );
    assert!(!Clipboard::supported());
    assert!(Clipboard::open().is_none());
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh"]
fn isolated_native_text() {
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(Clipboard::supported());
    let first = Clipboard::open().unwrap();
    let mut a = first.subscribe();
    assert!(first.write("before connect"));
    let second = Clipboard::open().unwrap();
    let mut b = second.subscribe();
    std::thread::sleep(Duration::from_millis(100));
    assert!(b.try_recv().is_err());
    assert_eq!(second.count(), 0);
    let receive = |rx: &mut broadcast::Receiver<String>| {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(text) = rx.try_recv() {
                break text;
            }
            assert!(Instant::now() < until, "no clipboard change");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    for value in ["你好 😀\n\r\n", "next", "next", "", &"🦀".repeat(LIMIT / 4)] {
        let old = second.count();
        assert!(first.write(value));
        assert_eq!(receive(&mut b), value);
        assert_ne!(second.count(), old);
        assert_eq!(second.read().as_deref(), Some(value));
        assert!(a.try_recv().is_err());
    }
    // Intermediate offers may be superseded before their bytes arrive.
    for n in 0..24 {
        assert!(first.write(&format!("burst {n}")));
    }
    while receive(&mut b) != "burst 23" {}
    assert_eq!(second.read().as_deref(), Some("burst 23"));
    assert!(!first.write("a\0b"));
    assert!(!first.write(&"a".repeat(LIMIT + 1)));
    assert!(second.write("回传 🦀"));
    assert_eq!(receive(&mut a), "回传 🦀");
    assert!(b.try_recv().is_err());
    let mut first = first;
    first.set_paused(true);
    first.set_paused(true);
    let count = first.count();
    assert!(first.read().is_none());
    assert!(!first.write("paused"));
    first.set_paused(false);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(first.count(), count);
    first.set_paused(true);
    assert!(second.write("while blurred"));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(first.count(), count);
    assert!(a.try_recv().is_err());
    first.set_paused(false);
    first.set_paused(false);
    assert_eq!(first.read().as_deref(), Some("while blurred"));
    assert_eq!(receive(&mut a), "while blurred");
    first.set_paused(true);
    assert!(second.write("revoked while blurred"));
    drop(first);
    assert!(second.write("during pause"));
    let mut third = Clipboard::open_with_pause(true).unwrap();
    let mut c = third.subscribe();
    std::thread::sleep(Duration::from_millis(100));
    third.set_paused(false);
    assert_eq!(third.read(), None);
    assert!(c.try_recv().is_err());
    assert!(second.write("after resume 你好 😀"));
    assert_eq!(receive(&mut c), "after resume 你好 😀");
    {
        let paste = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                r#"
import gi, os, subprocess
gi.require_version('Gtk', '3.0')
gi.require_version('Gdk', '3.0')
from gi.repository import Gdk, GLib, Gtk
window = Gtk.Window()
entry = Gtk.Entry()
window.add(entry)
window.show_all()
def paste():
    if 'DISPLAY' not in os.environ:
        Gtk.bindings_activate(entry, Gdk.KEY_v, Gdk.ModifierType.CONTROL_MASK)
        return
    xid = str(window.get_window().get_xid())
    subprocess.run(['xdotool', 'windowfocus', xid, 'key', 'ctrl+v'], check=True)
def copy():
    assert entry.get_text() == 'after resume 你好 😀', entry.get_text()
    entry.set_text("from GTK 你好 😀")
    entry.select_region(0, -1)
    Gtk.bindings_activate(entry, Gdk.KEY_c, Gdk.ModifierType.CONTROL_MASK)
GLib.timeout_add(100, paste)
GLib.timeout_add(500, copy)
GLib.timeout_add(900, Gtk.main_quit)
Gtk.main()
assert entry.get_text() == 'from GTK 你好 😀', entry.get_text()
"#,
            ])
            .status()
            .unwrap();
        assert!(paste.success());
        assert_eq!(receive(&mut c), "from GTK 你好 😀");
    }
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh"]
fn isolated_native_read_states() {
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    // The raw desktop owner can advertise text a DeskPane sender would reject.
    let mut owner = connect(true).unwrap();
    let mut reader = Clipboard::open().unwrap();
    let mut notifications = reader.subscribe();
    let pump = |owner: &mut dyn Backend, reader: &Clipboard, expected: TextRead| {
        let until = Instant::now() + Duration::from_secs(3);
        while reader.read_text() != expected {
            assert!(Instant::now() < until, "native selection did not settle");
            owner.poll(false).unwrap();
            std::thread::sleep(Duration::from_millis(3));
        }
    };
    assert_eq!(reader.read_text(), TextRead::None);
    owner.write("previous".into()).unwrap();
    pump(&mut *owner, &reader, TextRead::Text("previous".into()));
    assert_eq!(notifications.try_recv().unwrap(), "previous");
    let mut count = reader.count();
    {
        let _busy = reader.latest.lock().unwrap();
        assert_eq!(reader.read_text(), TextRead::Busy);
    }
    assert_eq!(reader.count(), count);
    assert_eq!(reader.read_text(), TextRead::Text("previous".into()));
    let exact = "中".repeat(LIMIT / 3 - 1) + "🦀";
    assert_eq!(exact.len(), LIMIT);
    for text in [
        format!("{exact}!"),
        format!("{exact}!"),
        "🦀".repeat(LIMIT / 4 + 1),
    ] {
        owner.write(text).unwrap();
        // The owner is deliberately not servicing any requests yet.
        assert_eq!(reader.read_text(), TextRead::Busy);
        assert_eq!(reader.read(), None);
        assert_eq!(reader.count(), count);
        pump(&mut *owner, &reader, TextRead::TooLarge);
        count += 1;
        for _ in 0..4 {
            owner.poll(false).unwrap();
            assert_eq!(reader.read_text(), TextRead::TooLarge);
            assert_eq!(reader.count(), count);
            assert_eq!(reader.read(), None);
            assert!(notifications.try_recv().is_err());
        }
    }
    owner.write(exact.clone()).unwrap();
    pump(&mut *owner, &reader, TextRead::Text(exact.clone()));
    assert_eq!(notifications.try_recv().unwrap(), exact);
    count += 1;
    assert_eq!(reader.count(), count);

    // Hold the owner's event loop past the transfer deadline. An old value
    // must not be visible, and a later read of the same selection can retry.
    owner.write("retry after timeout 🦀".into()).unwrap();
    let retry = reader.pending_count().unwrap();
    assert!(retry > count);
    assert_eq!(reader.read_text(), TextRead::Busy);
    std::thread::sleep(TIMEOUT + Duration::from_millis(70));
    assert_eq!(reader.read_text(), TextRead::Busy);
    assert_eq!(reader.count(), count);
    assert_eq!(reader.read(), None);
    assert_eq!(reader.pending_count(), Some(retry));
    pump(
        &mut *owner,
        &reader,
        TextRead::Text("retry after timeout 🦀".into()),
    );
    assert_eq!(notifications.try_recv().unwrap(), "retry after timeout 🦀");
    count += 1;
    assert_eq!(reader.count(), count);

    // A replacement cancels retries. Answering the old request later must
    // neither republish it nor consume an extra count.
    owner.write("late owner".into()).unwrap();
    let old = reader.pending_count().unwrap();
    assert_eq!(reader.read_text(), TextRead::Busy);
    std::thread::sleep(TIMEOUT + Duration::from_millis(70));
    assert_eq!(reader.read_text(), TextRead::Busy);
    owner.write("new offer".into()).unwrap();
    let new = reader.pending_count().unwrap();
    assert!(new > old);
    pump(&mut *owner, &reader, TextRead::Text("new offer".into()));
    assert_eq!(notifications.try_recv().unwrap(), "new offer");
    assert!(notifications.try_recv().is_err());
    count = new;
    assert_eq!(reader.count(), count);
    assert_eq!(reader.pending_count(), None);

    owner.write("withheld".into()).unwrap();
    assert_eq!(reader.read_text(), TextRead::Busy);
    reader.set_paused(true);
    assert_eq!(reader.read_text(), TextRead::Busy);
    assert_eq!(reader.count(), count);
    drop(reader);
    let fresh = Clipboard::open().unwrap();
    owner.poll(false).unwrap();
    assert_eq!(fresh.read_text(), TextRead::None);
    assert!(notifications.try_recv().is_err());
    owner.write("fresh grant 中文".into()).unwrap();
    pump(
        &mut *owner,
        &fresh,
        TextRead::Text("fresh grant 中文".into()),
    );
    assert!(fresh.count() > count + 1);
    assert!(notifications.try_recv().is_err());
    drop(owner);
    let deadline = Instant::now() + Duration::from_secs(2);
    while fresh.read_text() != TextRead::None {
        assert!(Instant::now() < deadline, "lost selection still has text");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fresh.read(), None);
}

// The GPUI regression controls this native owner through a pipe. Waiting for
// the next command holds the selection without answering transfer requests.
#[test]
#[ignore = "only as a child of the isolated Linux GPUI clipboard tests"]
fn isolated_controlled_owner() {
    use std::io::{self, BufRead, Write};
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    let mut owner = connect(true).unwrap();
    for command in io::stdin().lock().lines() {
        match command.unwrap().as_str() {
            "pump" => {
                owner.poll(false).unwrap();
            }
            "oversized" => owner.write("🦀".repeat(LIMIT / 4) + "x").unwrap(),
            text => owner.write(text.to_owned()).unwrap(),
        }
        println!("owner ready");
        io::stdout().flush().unwrap();
    }
}

#[test]
#[ignore = "only on the private clipboard displays"]
fn isolated_native_png_selection() {
    use crate::clipboard_image::{ClipboardImage, EncodedImage};
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    let image =
        EncodedImage::encode(&ClipboardImage::new(1, 1, vec![1, 2, 3, 128]).unwrap()).unwrap();
    let recipient = Clipboard::session(false).unwrap();
    let owner = Clipboard::open().unwrap();
    let initial = recipient.count();
    assert!(owner.write("replacement"));
    let wait = |condition: &dyn Fn() -> bool| {
        let until = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait(&|| recipient.read().is_some());
    assert!(recipient.write_png(&image, initial).is_none());
    let before = recipient.count();
    drop(owner);
    wait(&|| recipient.read().is_none());
    let advanced = recipient.count() != before;
    let stale = recipient.write_png(&image, before).is_some();
    println!("CHECK replacement_blocked=true clear_advanced={advanced} stale_write={stale}");
    assert!(advanced && !stale);
}

#[test]
#[ignore = "only on private clipboard displays"]
fn isolated_native_png_commit() {
    use crate::clipboard_image::{ClipboardImage, EncodedImage};
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    let image =
        EncodedImage::encode(&ClipboardImage::new(1, 1, vec![4, 5, 6, 128]).unwrap()).unwrap();
    let (closed, rx) = tokio::sync::watch::channel(false);
    let clipboard = Clipboard::portal(rx.clone(), None).unwrap();
    let owner = Clipboard::open().unwrap();
    let original = clipboard.selection(rx.clone()).unwrap();
    assert!(original.write(&image, &|| false).is_err());
    // A second connection replaces the selection while the writer makes
    // its final decision. The second native drain must see the new owner.
    assert!(original
        .write(&image, &|| owner.write("new owner"))
        .is_err());
    assert!(!original.current());
    let until = Instant::now() + Duration::from_secs(2);
    while clipboard.read().as_deref() != Some("new owner") {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    let selection = clipboard.selection(rx).unwrap();
    assert!(selection
        .write(&image, &|| {
            closed.send_replace(true);
            true
        })
        .is_err());
    assert!(!selection.current());
    println!("CHECK cancelled_write=false replaced_write=false closed_write=false");
}

#[tokio::test]
#[ignore = "only on private clipboard displays"]
async fn isolated_native_png_chunks() {
    use crate::linux::image::Checked;
    use tokio::io::AsyncWriteExt;
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    let (closed, rx) = tokio::sync::watch::channel(false);
    let (_slot, alive) = tokio::sync::watch::channel(());
    let clipboard = Clipboard::portal(rx.clone(), None).unwrap();
    let mut bytes = Vec::new();
    let mut stream = Checked {
        stream: &mut bytes,
        selection: clipboard.selection(rx.clone()),
        alive,
    };
    assert!(stream.selection.is_some());
    stream.write_all(b"prefix").await.unwrap();
    let owner = Clipboard::open().unwrap();
    assert!(owner.write("replacement"));
    tokio::time::timeout(Duration::from_secs(2), async {
        while clipboard.read().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(stream.write_all(b"late").await.is_err());
    stream.selection = clipboard.selection(rx);
    assert!(stream.selection.is_some());
    closed.send_replace(true);
    assert!(stream.write_all(b"closed").await.is_err());
    assert_eq!(bytes, b"prefix");
    println!("CHECK prefix_retained=true post_replacement_bytes=0 post_close_bytes=0");
}
