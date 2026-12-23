//! Translate GPUI's Linux key names without reading composed text.
use crate::model::input::ChordOutcome;
use deskpane_protocol::KeyCode;
use gpui_kit::Modifiers;

fn key(name: &str) -> Option<KeyCode> {
    use KeyCode::*;
    Some(match name {
        "a" => KeyA,
        "b" => KeyB,
        "c" => KeyC,
        "d" => KeyD,
        "e" => KeyE,
        "f" => KeyF,
        "g" => KeyG,
        "h" => KeyH,
        "i" => KeyI,
        "j" => KeyJ,
        "k" => KeyK,
        "l" => KeyL,
        "m" => KeyM,
        "n" => KeyN,
        "o" => KeyO,
        "p" => KeyP,
        "q" => KeyQ,
        "r" => KeyR,
        "s" => KeyS,
        "t" => KeyT,
        "u" => KeyU,
        "v" => KeyV,
        "w" => KeyW,
        "x" => KeyX,
        "y" => KeyY,
        "z" => KeyZ,
        "0" | ")" => Digit0,
        "1" | "!" => Digit1,
        "2" | "@" => Digit2,
        "3" | "#" => Digit3,
        "4" | "$" => Digit4,
        "5" | "%" => Digit5,
        "6" | "^" => Digit6,
        "7" | "&" => Digit7,
        "8" | "*" => Digit8,
        "9" | "(" => Digit9,
        "f1" => F1,
        "f2" => F2,
        "f3" => F3,
        "f4" => F4,
        "f5" => F5,
        "f6" => F6,
        "f7" => F7,
        "f8" => F8,
        "f9" => F9,
        "f10" => F10,
        "f11" => F11,
        "f12" => F12,
        "escape" => Escape,
        "tab" | "iso_left_tab" => Tab,
        "space" => Space,
        "enter" | "return" => Enter,
        "backspace" => Backspace,
        "delete" => Delete,
        "insert" => Insert,
        "home" => Home,
        "end" => End,
        "pageup" | "prior" => PageUp,
        "pagedown" | "next" => PageDown,
        "left" => ArrowLeft,
        "right" => ArrowRight,
        "up" => ArrowUp,
        "down" => ArrowDown,
        "-" | "_" => Minus,
        "=" | "+" => Equal,
        "[" | "{" => BracketLeft,
        "]" | "}" => BracketRight,
        "\\" | "|" => Backslash,
        ";" | ":" => Semicolon,
        "'" | "\"" => Quote,
        "`" | "~" => Backquote,
        "," | "<" => Comma,
        "." | ">" => Period,
        "/" | "?" => Slash,
        _ => return None,
    })
}

use super::controller::AppController;
use crate::bridge::{BridgeEvent, RawKeyEvent};
use gpui_kit::Context;

impl AppController {
    pub(super) fn linux_input(
        &mut self,
        modifiers: Modifiers,
        event: Option<(&str, bool, bool)>,
        cx: &mut Context<Self>,
    ) {
        if gpui_linux::keymap_lost() {
            if self.paste_gate.is_active() {
                // Buffered releases may already be absent from the local held keys.
                self.send_release_all("linux_keymap_lost");
            } else {
                self.host_client.send_batch(self.input_controller.linux_keymap_lost());
            }
            return;
        }
        if self.hud_visible || self.status_open || !self.input_controller.is_forwarding_active() {
            return;
        }
        use KeyCode::*;
        for (code, down) in [
            (ShiftLeft, modifiers.shift),
            (ControlLeft, modifiers.control),
            (AltLeft, modifiers.alt),
            (
                MetaLeft,
                modifiers.platform && self.forward_system_shortcuts,
            ),
        ] {
            if self.input_controller.key_held(code) != down {
                self.linux_key(code, down, false, cx);
            }
        }
        if let Some((name, down, repeat)) = event {
            if let Some(physical) = gpui_linux::current_keycode()
                && let Some(code) =
                    self.input_controller
                        .linux_keycode(physical, key(name), down, repeat)
            {
                self.linux_key(code, down, repeat, cx);
            }
        }
    }

    pub(super) fn release_linux_input(&mut self, reason: &str) {
        if self.input_controller.is_forwarding_active() {
            self.send_release_all(reason);
        }
    }

    fn linux_key(&mut self, code: KeyCode, down: bool, repeat: bool, cx: &mut Context<Self>) {
        if !self.input_controller.is_forwarding_active()
            || (!down && !self.input_controller.key_held(code))
        {
            return;
        }
        let (repeat, chord) = self.input_controller.linux_transition(code, down, repeat);
        if chord == ChordOutcome::Release {
            self.handle_bridge_event(BridgeEvent::LocalShortcut("release_control".into()), cx);
            return;
        }
        self.handle_bridge_event(
            BridgeEvent::RawKey(RawKeyEvent {
                captured: std::time::Instant::now(),
                key: code,
                pressed: down,
                is_repeat: repeat,
                modifier_bits: 0,
            }),
            cx,
        );
    }
}

#[test]
fn shifted_symbols_release_the_same_key() {
    for (shifted, plain) in [("!", "1"), ("?", "/"), ("{", "["), ("+", "=")] {
        assert!(key(plain).is_some());
        assert_eq!(key(shifted), key(plain));
    }
    assert_eq!(key("a"), Some(KeyCode::KeyA));
    assert_eq!(key("unknown"), None);
}
