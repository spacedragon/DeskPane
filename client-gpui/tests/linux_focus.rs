#![cfg(target_os = "linux")]

#[path = "../vendor/gpui_platform_linux/src/linux/x11/focus_keys.rs"]
mod focus_keys;

use focus_keys::FocusKeys;

#[test]
fn held_keys_repeat_until_their_own_release() {
    // X11 keycodes 55 (V) and 118 (Insert) on the test keyboard.
    let mut keys = refocused();
    for _ in 0..2 {
        assert!(keys.held(55));
        assert!(keys.held(118));
        assert!(!keys.held(38));
    }
    keys.release(1, 55, 7, true);
    assert!(!keys.held(55));
    assert!(keys.held(118));
    keys.release(1, 118, 8, true);
    assert!(!keys.held(118));
}

#[test]
fn returning_after_a_background_release_allows_the_first_press() {
    let mut keys = FocusKeys::default();
    keys.focus_in(1);
    keys.snapshot([0xff; 31]);
    keys.focus_in(1);
    keys.snapshot([0; 31]);
    // An unrelated pointer entry must not replace the focus snapshot.
    keys.snapshot([0xff; 31]);
    assert!(!keys.held(55));
    assert!(!keys.held(118));
}

fn refocused() -> FocusKeys {
    let mut keys = FocusKeys::default();
    keys.focus_in(1);
    let mut snapshot = [0; 31];
    snapshot[5] = 0x80;
    snapshot[13] = 0x40;
    keys.snapshot(snapshot);
    keys
}

#[test]
fn a_split_legacy_repeat_restores_only_an_inherited_hold() {
    for code in [55, 118] {
        let mut keys = refocused();
        for time in [100, 135, 170] {
            // The release was already dispatched before the poll returned empty.
            keys.release(1, code, time, false);
            assert!(!keys.held(code));
            assert!(keys.press(1, code, time));
        }
        keys.release(1, code, 200, false);
        assert!(!keys.press(1, code, 201));
    }
    let mut keys = refocused();
    keys.release(1, 38, 100, false);
    assert!(!keys.press(1, 38, 100));
}

#[test]
fn detectable_repeat_and_different_windows_never_join_events() {
    let mut keys = refocused();
    keys.release(1, 55, 100, true);
    assert!(!keys.press(1, 55, 100));
    keys.release(1, 118, 110, false);
    assert!(!keys.press(2, 118, 110));
    assert!(!keys.press(1, 118, 110));
}

#[test]
fn a_new_focus_or_an_intervening_key_ends_the_pair() {
    let mut keys = refocused();
    keys.release(1, 55, 100, false);
    assert!(!keys.press(1, 38, 100));
    assert!(!keys.press(1, 55, 100));
    keys.release(1, 118, u32::MAX, false);
    assert!(!keys.press(1, 118, 0));

    let mut keys = refocused();
    keys.release(1, 55, 100, false);
    keys.focus_in(1);
    keys.snapshot([0; 31]);
    assert!(!keys.press(1, 55, 100));
}
