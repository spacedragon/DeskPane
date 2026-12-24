use super::*;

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
