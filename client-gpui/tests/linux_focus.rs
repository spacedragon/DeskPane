#![cfg(target_os = "linux")]

#[path = "../vendor/gpui_platform_linux/src/linux/x11/focus_keys.rs"]
mod focus_keys;

use focus_keys::FocusKeys;

#[test]
fn held_keys_repeat_until_their_own_release() {
    // X11 keycodes 55 (V) and 118 (Insert) on the test keyboard.
    let mut keys = FocusKeys::default();
    keys.focus_in();
    let mut snapshot = [0; 31];
    snapshot[5] = 0x80;
    snapshot[13] = 0x40;
    keys.snapshot(snapshot);
    for _ in 0..2 {
        assert!(keys.held(55));
        assert!(keys.held(118));
        assert!(!keys.held(38));
    }
    keys.release(55);
    assert!(!keys.held(55));
    assert!(keys.held(118));
    keys.release(118);
    assert!(!keys.held(118));
}

#[test]
fn returning_after_a_background_release_allows_the_first_press() {
    let mut keys = FocusKeys::default();
    keys.focus_in();
    keys.snapshot([0xff; 31]);
    keys.focus_in();
    keys.snapshot([0; 31]);
    // An unrelated pointer entry must not replace the focus snapshot.
    keys.snapshot([0xff; 31]);
    assert!(!keys.held(55));
    assert!(!keys.held(118));
}
