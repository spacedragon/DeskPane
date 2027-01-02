use std::{collections::HashSet, time::Instant};

use deskpane_protocol::{
    ControlState as WireControlState, InputEvent, InputEventMessage, KeyCode, MessageBody,
    MouseButton, ReleaseAllInput, WireMessage,
};

/// Maps macOS physical `CGKeyCode` (`NSEvent.keyCode`) to DeskPane protocol `KeyCode`.
/// Matches `client-macos/Sources/DeskPaneCore/Input/KeyCodeMapper.swift` 1:1.
pub fn map_mac_keycode(mac_key_code: u16) -> Option<KeyCode> {
    Some(match mac_key_code {
        0x00 => KeyCode::KeyA,
        0x0B => KeyCode::KeyB,
        0x08 => KeyCode::KeyC,
        0x02 => KeyCode::KeyD,
        0x0E => KeyCode::KeyE,
        0x03 => KeyCode::KeyF,
        0x05 => KeyCode::KeyG,
        0x04 => KeyCode::KeyH,
        0x22 => KeyCode::KeyI,
        0x26 => KeyCode::KeyJ,
        0x28 => KeyCode::KeyK,
        0x25 => KeyCode::KeyL,
        0x2E => KeyCode::KeyM,
        0x2D => KeyCode::KeyN,
        0x1F => KeyCode::KeyO,
        0x23 => KeyCode::KeyP,
        0x0C => KeyCode::KeyQ,
        0x0F => KeyCode::KeyR,
        0x01 => KeyCode::KeyS,
        0x11 => KeyCode::KeyT,
        0x20 => KeyCode::KeyU,
        0x09 => KeyCode::KeyV,
        0x0D => KeyCode::KeyW,
        0x07 => KeyCode::KeyX,
        0x10 => KeyCode::KeyY,
        0x06 => KeyCode::KeyZ,

        0x1D => KeyCode::Digit0,
        0x12 => KeyCode::Digit1,
        0x13 => KeyCode::Digit2,
        0x14 => KeyCode::Digit3,
        0x15 => KeyCode::Digit4,
        0x17 => KeyCode::Digit5,
        0x16 => KeyCode::Digit6,
        0x1A => KeyCode::Digit7,
        0x1C => KeyCode::Digit8,
        0x19 => KeyCode::Digit9,

        0x7A => KeyCode::F1,
        0x78 => KeyCode::F2,
        0x63 => KeyCode::F3,
        0x76 => KeyCode::F4,
        0x60 => KeyCode::F5,
        0x61 => KeyCode::F6,
        0x62 => KeyCode::F7,
        0x64 => KeyCode::F8,
        0x65 => KeyCode::F9,
        0x6D => KeyCode::F10,
        0x67 => KeyCode::F11,
        0x6F => KeyCode::F12,

        0x35 => KeyCode::Escape,
        0x30 => KeyCode::Tab,
        0x39 => KeyCode::CapsLock,
        0x31 => KeyCode::Space,
        0x24 => KeyCode::Enter,
        0x33 => KeyCode::Backspace,
        0x75 => KeyCode::Delete,
        0x72 => KeyCode::Insert,
        0x73 => KeyCode::Home,
        0x77 => KeyCode::End,
        0x74 => KeyCode::PageUp,
        0x79 => KeyCode::PageDown,

        0x7E => KeyCode::ArrowUp,
        0x7D => KeyCode::ArrowDown,
        0x7B => KeyCode::ArrowLeft,
        0x7C => KeyCode::ArrowRight,

        0x1B => KeyCode::Minus,
        0x18 => KeyCode::Equal,
        0x21 => KeyCode::BracketLeft,
        0x1E => KeyCode::BracketRight,
        0x2A => KeyCode::Backslash,
        0x29 => KeyCode::Semicolon,
        0x27 => KeyCode::Quote,
        0x32 => KeyCode::Backquote,
        0x2B => KeyCode::Comma,
        0x2F => KeyCode::Period,
        0x2C => KeyCode::Slash,

        0x38 => KeyCode::ShiftLeft,
        0x3C => KeyCode::ShiftRight,
        0x3B => KeyCode::ControlLeft,
        0x3E => KeyCode::ControlRight,
        0x3A => KeyCode::AltLeft,
        0x3D => KeyCode::AltRight,
        0x37 => KeyCode::MetaLeft,
        0x36 => KeyCode::MetaRight,
        _ => return None,
    })
}

/// Maps a Windows set 1 scan code to the same physical `KeyCode`.
pub fn map_windows_scancode(scan: u16, extended: bool) -> Option<KeyCode> {
    use KeyCode::*;
    if extended {
        return Some(match scan & 0xff {
            0x1c => Enter,
            0x1d => ControlRight,
            0x35 => Slash,
            0x38 => AltRight,
            0x47 => Home,
            0x48 => ArrowUp,
            0x49 => PageUp,
            0x4b => ArrowLeft,
            0x4d => ArrowRight,
            0x4f => End,
            0x50 => ArrowDown,
            0x51 => PageDown,
            0x52 => Insert,
            0x53 => Delete,
            0x5b => MetaLeft,
            0x5c => MetaRight,
            // The hook flags the right Shift key as extended.
            0x36 => ShiftRight,
            _ => return None,
        });
    }
    const ROW1: [KeyCode; 14] = [
        Escape, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Digit0,
        Minus, Equal, Backspace,
    ];
    const ROW2: [KeyCode; 14] = [
        Tab,
        KeyQ,
        KeyW,
        KeyE,
        KeyR,
        KeyT,
        KeyY,
        KeyU,
        KeyI,
        KeyO,
        KeyP,
        BracketLeft,
        BracketRight,
        Enter,
    ];
    const ROW3: [KeyCode; 12] = [
        KeyA, KeyS, KeyD, KeyF, KeyG, KeyH, KeyJ, KeyK, KeyL, Semicolon, Quote, Backquote,
    ];
    const ROW4: [KeyCode; 12] = [
        ShiftLeft, Backslash, KeyZ, KeyX, KeyC, KeyV, KeyB, KeyN, KeyM, Comma, Period, Slash,
    ];
    const FUNCTION: [KeyCode; 10] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10];
    let at = |row: &[KeyCode], base: u16| row.get(usize::from(scan - base)).copied();
    match scan {
        0x01..=0x0e => at(&ROW1, 0x01),
        0x0f..=0x1c => at(&ROW2, 0x0f),
        0x1d => Some(ControlLeft),
        0x1e..=0x29 => at(&ROW3, 0x1e),
        0x2a..=0x35 => at(&ROW4, 0x2a),
        0x36 => Some(ShiftRight),
        0x38 => Some(AltLeft),
        0x39 => Some(Space),
        0x3a => Some(CapsLock),
        0x3b..=0x44 => at(&FUNCTION, 0x3b),
        0x57 => Some(F11),
        0x58 => Some(F12),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordOutcome {
    None,
    Release,
}

/// Ctrl+Alt pressed and let go with no other key hands input back. Unlike
/// macOS, Windows uses Ctrl+Alt+key for shortcuts and AltGr for typing, so the
/// chord only counts once it ends untouched.
#[derive(Debug, Default)]
pub struct ReleaseChord {
    ctrl: bool,
    alt: bool,
    other: usize,
    armed: bool,
}

impl ReleaseChord {
    pub fn on_key(&mut self, key: KeyCode, pressed: bool) -> ChordOutcome {
        match key {
            KeyCode::ControlLeft => self.ctrl = pressed,
            KeyCode::AltLeft => self.alt = pressed,
            _ => {
                self.armed = false;
                self.other = if pressed {
                    self.other + 1
                } else {
                    self.other.saturating_sub(1)
                };
                return ChordOutcome::None;
            }
        }
        if pressed {
            self.armed = self.ctrl && self.alt && self.other == 0;
        } else if std::mem::take(&mut self.armed) {
            return ChordOutcome::Release;
        }
        ChordOutcome::None
    }
}

#[cfg(test)]
mod native_key_tests {
    use super::*;

    #[test]
    fn scan_codes_cover_the_layout_and_keep_left_and_right_apart() {
        for (scan, extended, key) in [
            (0x1e, false, KeyCode::KeyA),
            (0x2c, false, KeyCode::KeyZ),
            (0x35, false, KeyCode::Slash),
            (0x0b, false, KeyCode::Digit0),
            (0x29, false, KeyCode::Backquote),
            (0x2b, false, KeyCode::Backslash),
            (0x44, false, KeyCode::F10),
            (0x1d, false, KeyCode::ControlLeft),
            (0x1d, true, KeyCode::ControlRight),
            (0x38, true, KeyCode::AltRight),
            (0x36, true, KeyCode::ShiftRight),
            (0x48, true, KeyCode::ArrowUp),
            (0x5b, true, KeyCode::MetaLeft),
        ] {
            assert_eq!(map_windows_scancode(scan, extended), Some(key), "{scan:#x}");
        }
        assert_eq!(map_windows_scancode(0, false), None);
        assert_eq!(
            map_windows_scancode(0x48, false),
            None,
            "keypad is not an arrow"
        );
    }

    #[test]
    fn release_chord_ignores_shortcuts_and_altgr() {
        use KeyCode::*;
        let run = |keys: &[(KeyCode, bool)]| {
            let mut chord = ReleaseChord::default();
            keys.iter()
                .any(|&(k, p)| chord.on_key(k, p) == ChordOutcome::Release)
        };
        assert!(run(&[
            (ControlLeft, true),
            (AltLeft, true),
            (AltLeft, false)
        ]));
        assert!(run(&[
            (AltLeft, true),
            (ControlLeft, true),
            (AltLeft, true),
            (ControlLeft, false)
        ]));
        assert!(!run(&[
            (ControlLeft, true),
            (AltLeft, true),
            (Delete, true),
            (Delete, false),
            (AltLeft, false),
            (ControlLeft, false)
        ]));
        // AltGr arrives as left Ctrl plus right Alt.
        assert!(!run(&[
            (ControlLeft, true),
            (AltRight, true),
            (AltRight, false),
            (ControlLeft, false)
        ]));
        assert!(!run(&[(ControlLeft, true), (ControlLeft, false)]));
    }
}

pub fn is_command_to_control_shortcut_key(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::KeyA
            | KeyCode::KeyC
            | KeyCode::KeyV
            | KeyCode::KeyX
            | KeyCode::KeyZ
            | KeyCode::KeyY
            | KeyCode::KeyS
            | KeyCode::KeyF
            | KeyCode::KeyW
            | KeyCode::KeyT
            | KeyCode::KeyR
            | KeyCode::KeyL
    )
}

/// A paste that is sent once the Host has what it should insert.
#[derive(Debug)]
struct WaitingPaste {
    key: KeyCode,
    modifiers: Vec<KeyCode>,
    since: Instant,
}

fn is_modifier(key: KeyCode) -> bool {
    use KeyCode::*;
    matches!(key, ShiftLeft | ShiftRight | ControlLeft | ControlRight | AltLeft | AltRight | MetaLeft | MetaRight)
}

/// Client-side input gatekeeper guaranteeing zero stuck keys and clean macOS->Windows
/// shortcut translation (`⌘C`/`⌘V` -> `Ctrl+C`/`Ctrl+V`).
#[derive(Debug, Default)]
pub struct InputSessionController {
    pub window_focused: bool,
    pub user_control_enabled: bool,
    pub host_connected: bool,
    pub host_control_enabled: bool,
    /// The displays of the Host changed, so it ignores input until control is
    /// confirmed again. It has not taken control away.
    pub display_paused: bool,
    pub video_signal_active: bool,
    /// The picture stopped only because the session window was covered or
    /// minimized during control. The user looks away, as when another window
    /// has the focus, and control goes on with the next picture.
    picture_hidden: bool,
    pub video_epoch: Option<u32>,
    /// The local keyboard already has a Windows key and Ctrl shortcuts, so
    /// nothing is translated from Command.
    pub forward_meta: bool,

    seq: u64,
    #[cfg(target_os = "linux")]
    linux_chord: ReleaseChord,
    #[cfg(target_os = "linux")]
    linux_keys: std::collections::HashMap<u32, KeyCode>,
    held_keys: HashSet<KeyCode>,
    /// This press was not sent, so its release must not be either.
    withheld_key: Option<KeyCode>,
    waiting_paste: Option<WaitingPaste>,
    /// Another key or click came first, so the user has moved on.
    paste_overtaken: bool,
    held_buttons: HashSet<MouseButton>,
    command_held_locally: bool,
    control_held_locally: bool,
    synthetic_control_for_command: bool,
}

impl InputSessionController {
    // Pair by hardware identity even if the layout changes during a press.
    // Distinct physical keys can also map to the same protocol key.
    #[cfg(target_os = "linux")]
    pub(crate) fn linux_keycode(
        &mut self, physical: u32, symbol: Option<KeyCode>, down: bool, repeat: bool,
    ) -> Option<KeyCode> {
        if down {
            if let Some(&original) = self.linux_keys.get(&physical) {
                return Some(original);
            }
            if repeat {
                return None;
            }
            let code = symbol?;
            self.linux_keys.insert(physical, code);
            Some(code)
        } else {
            let code = self.linux_keys.remove(&physical)?;
            (!self.linux_keys.values().any(|held| *held == code)).then_some(code)
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_keymap_lost(&mut self) -> Vec<WireMessage> {
        // NoKeymap does not blur the window or stop a pointer drag. The
        // keyboard can no longer supply the releases for earlier presses.
        let keys = std::mem::take(&mut self.held_keys);
        self.clear_keyboard_state();
        if !self.is_forwarding_active() {
            return Vec::new();
        }
        keys.into_iter()
            .map(|key| self.emit_key(key, false, false))
            .collect()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_transition(&mut self, key: KeyCode, down: bool, repeat: bool) -> (bool, ChordOutcome) {
        // X11 can coalesce the synthetic release and omit the repeat flag.
        if down && (repeat || self.key_held(key) || self.withheld_key == Some(key)) {
            (true, ChordOutcome::None)
        } else {
            (false, self.linux_chord.on_key(key, down))
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn key_held(&self, key: KeyCode) -> bool {
        self.held_keys.contains(&key)
    }

    /// Translates shortcuts only where the local keyboard has a Command key.
    pub fn native() -> Self {
        Self {
            forward_meta: !cfg!(target_os = "macos"),
            ..Self::default()
        }
    }

    pub fn is_forwarding_active(&self) -> bool {
        self.window_focused && self.video_signal_active && self.has_control()
    }

    /// Whether the user controls the Host, wherever the focus is.
    pub fn has_control(&self) -> bool {
        self.user_control_enabled
            && self.host_connected
            && self.host_control_enabled
            && !self.display_paused
            && (self.video_signal_active || self.picture_hidden)
    }

    /// Call before the picture stops because the window can no longer be seen.
    pub fn hide_picture(&mut self) {
        self.picture_hidden = self.has_control();
    }

    /// There is no picture to come back to.
    pub fn picture_failed(&mut self) {
        self.picture_hidden = false;
    }

    /// The Host paused input because its displays changed. Any message that
    /// confirms control ends this, as it does on the Host.
    pub fn pause_for_displays(&mut self) -> Vec<WireMessage> {
        let was_active = self.is_forwarding_active();
        self.display_paused = true;
        self.picture_hidden = false;
        if was_active { self.release_all("display_changed") } else { Vec::new() }
    }

    pub fn set_window_focused(&mut self, focused: bool) -> Vec<WireMessage> {
        let was_active = self.is_forwarding_active();
        self.window_focused = focused;
        if was_active && !self.is_forwarding_active() {
            self.release_all("window_blur")
        } else {
            Vec::new()
        }
    }

    pub fn set_user_control_enabled(&mut self, enabled: bool) -> Vec<WireMessage> {
        self.declare_control(enabled, "user_toggle")
    }

    /// A reconnect can confirm an existing grant but cannot take it back.
    pub fn sync_user_control(&mut self, enabled: bool) -> Vec<WireMessage> {
        if enabled && !self.host_control_enabled {
            self.user_control_enabled = true;
            return Vec::new();
        }
        self.declare_control(enabled, "ready")
    }

    fn declare_control(&mut self, enabled: bool, active_reason: &str) -> Vec<WireMessage> {
        let was_active = self.is_forwarding_active();
        self.user_control_enabled = enabled;
        self.picture_hidden &= enabled;
        let mut out = Vec::new();
        if self.host_connected {
            if enabled && self.video_signal_active {
                self.display_paused = false;
            }
            out.push(WireMessage::v1(MessageBody::ControlState(
                WireControlState {
                    text_control_epoch: None,
                    active: enabled && self.video_signal_active,
                    // Control without a picture forwards no input, but lets
                    // the Host add a display to show one.
                    reason: if !enabled {
                        "user_toggle"
                    } else if self.video_signal_active {
                        active_reason
                    } else {
                        "awaiting_picture"
                    }.to_string(),
                },
            )));
        }
        if was_active && !self.is_forwarding_active() {
            out.extend(self.release_all("control_paused"));
        }
        out
    }

    pub fn set_host_state(
        &mut self,
        connected: bool,
        host_control_enabled: bool,
    ) -> Vec<WireMessage> {
        let was_active = self.is_forwarding_active();
        self.host_connected = connected;
        self.host_control_enabled = host_control_enabled;
        self.picture_hidden &= connected && host_control_enabled;
        if was_active && !self.is_forwarding_active() {
            if connected {
                self.release_all("host_paused")
            } else {
                self.clear_local_held_state();
                Vec::new()
            }
        } else {
            Vec::new()
        }
    }

    pub fn set_video_signal_active(&mut self, active: bool) -> Vec<WireMessage> {
        let was_active = self.is_forwarding_active();
        self.video_signal_active = active;
        self.picture_hidden &= !active;
        let mut out = Vec::new();
        if !active && self.host_connected {
            out.push(WireMessage::v1(MessageBody::ControlState(
                WireControlState {
                    text_control_epoch: None,
                    active: false,
                    // A covered window is still controlling and waiting for
                    // its picture. A failed picture ends clipboard access.
                    reason: if self.has_control() { "awaiting_picture" } else { "signal_lost" }.into(),
                },
            )));
            if was_active {
                out.extend(self.release_all("signal_lost"));
            }
        } else if active && self.host_connected && self.user_control_enabled && self.host_control_enabled {
            self.display_paused = false;
            out.push(WireMessage::v1(MessageBody::ControlState(
                WireControlState {
                    text_control_epoch: None,
                    active: true,
                    reason: "ready".to_string(),
                },
            )));
        }
        out
    }

    pub fn handle_key(
        &mut self,
        key: KeyCode,
        pressed: bool,
        is_repeat: bool,
    ) -> (Vec<WireMessage>, bool) {
        if !self.is_forwarding_active() {
            return (Vec::new(), false);
        }

        if is_repeat && !self.held_keys.contains(&key) {
            return (Vec::new(), false);
        }
        if pressed && !is_repeat && !is_modifier(key) {
            self.overtake_paste();
        }
        if self.withheld_key == Some(key) {
            self.withheld_key = None;
            if !pressed {
                return (Vec::new(), false);
            }
        }
        if !self.forward_meta && matches!(key, KeyCode::MetaLeft | KeyCode::MetaRight) {
            self.command_held_locally = pressed;
            let mut out = Vec::new();
            if !pressed && self.synthetic_control_for_command {
                self.synthetic_control_for_command = false;
                out.push(self.emit_key(KeyCode::ControlLeft, false, false));
            }
            return (out, false);
        }

        if matches!(key, KeyCode::ControlLeft | KeyCode::ControlRight) {
            self.control_held_locally = pressed;
        }

        let is_paste = pressed
            && !is_repeat
            && match key {
                KeyCode::KeyV => self.command_held_locally || self.control_held_locally,
                KeyCode::Insert => {
                    self.held_keys.contains(&KeyCode::ShiftLeft)
                        || self.held_keys.contains(&KeyCode::ShiftRight)
                }
                _ => false,
            };

        if self.command_held_locally && is_command_to_control_shortcut_key(key) {
            let mut out = Vec::new();
            if pressed && !self.synthetic_control_for_command && !self.control_held_locally {
                self.synthetic_control_for_command = true;
                out.push(self.emit_key(KeyCode::ControlLeft, true, false));
            }
            out.push(self.emit_key(key, pressed, is_repeat));
            return (out, is_paste);
        }

        (vec![self.emit_key(key, pressed, is_repeat)], is_paste)
    }

    /// Takes the key that would paste out of what `handle_key` just returned.
    /// Modifiers stay, so the rest of the keyboard works as before. If `wait`,
    /// `release_paste` can still send it. Losing focus or control forgets it.
    pub fn withhold_paste(&mut self, msgs: &mut Vec<WireMessage>, wait: bool) {
        if let Some(MessageBody::InputEvent(InputEventMessage {
            event: InputEvent::Key { key, pressed: true, .. },
            ..
        })) = msgs.pop().map(|msg| msg.body)
        {
            self.held_keys.remove(&key);
            self.withheld_key = Some(key);
            self.paste_overtaken = false;
            self.waiting_paste = wait.then(|| WaitingPaste {
                key,
                modifiers: self.held_keys.iter().copied().filter(|k| is_modifier(*k)).collect(),
                since: Instant::now(),
            });
        }
    }

    pub fn paste_waiting_since(&self) -> Option<Instant> {
        self.waiting_paste.as_ref().map(|paste| paste.since)
    }

    pub fn forget_paste(&mut self) {
        self.waiting_paste = None;
    }

    fn overtake_paste(&mut self) {
        self.paste_overtaken |= self.waiting_paste.take().is_some();
    }

    /// Whether a paste was given up since the last call, because the user
    /// went on with something else.
    pub fn take_overtaken_paste(&mut self) -> bool {
        std::mem::take(&mut self.paste_overtaken)
    }

    /// The waiting paste as one complete shortcut, whatever the user has let
    /// go of by now. Nothing if other modifiers would change its meaning.
    pub fn release_paste(&mut self) -> Vec<WireMessage> {
        let Some(paste) = self.waiting_paste.take() else {
            return Vec::new();
        };
        let changed = self.held_keys.iter().any(|k| is_modifier(*k) && !paste.modifiers.contains(k));
        if changed || !self.is_forwarding_active() {
            return Vec::new();
        }
        let added: Vec<_> =
            paste.modifiers.into_iter().filter(|k| !self.held_keys.contains(k)).collect();
        let mut out: Vec<_> = added.iter().map(|k| self.emit_key(*k, true, false)).collect();
        out.push(self.emit_key(paste.key, true, false));
        out.push(self.emit_key(paste.key, false, false));
        out.extend(added.iter().rev().map(|k| self.emit_key(*k, false, false)));
        out
    }

    pub fn handle_mouse_move_abs(&mut self, nx: f64, ny: f64) -> Option<WireMessage> {
        if !self.is_forwarding_active() {
            return None;
        }
        Some(self.emit_input(InputEvent::MouseMoveAbs {
            x: nx.clamp(0.0, 1.0),
            y: ny.clamp(0.0, 1.0),
        }))
    }

    pub fn pointer_down(&self) -> bool {
        !self.held_buttons.is_empty()
    }

    pub fn handle_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        pos: Option<(f64, f64)>,
    ) -> Vec<WireMessage> {
        // A button pressed in local chrome can be released on the canvas.
        // Never forward an unmatched release or its implicit pointer move.
        if !self.is_forwarding_active() || (!pressed && !self.held_buttons.contains(&button)) {
            return Vec::new();
        }
        if pressed {
            self.overtake_paste();
        }
        let mut out = Vec::new();
        if let Some((nx, ny)) = pos {
            out.push(self.emit_input(InputEvent::MouseMoveAbs {
                x: nx.clamp(0.0, 1.0),
                y: ny.clamp(0.0, 1.0),
            }));
        }
        if pressed {
            self.held_buttons.insert(button);
        } else {
            self.held_buttons.remove(&button);
        }
        out.push(self.emit_input(InputEvent::MouseButton { button, pressed }));
        out
    }

    pub fn handle_mouse_wheel(&mut self, delta_x: i32, delta_y: i32) -> Option<WireMessage> {
        if !self.is_forwarding_active() || (delta_x == 0 && delta_y == 0) {
            return None;
        }
        Some(self.emit_input(InputEvent::MouseWheel { delta_x, delta_y }))
    }

    /// Generates a safe `Ctrl+Alt+Delete` key sequence (HUD quick button).
    pub fn build_ctrl_alt_del(&mut self) -> Vec<WireMessage> {
        if !self.is_forwarding_active() {
            return Vec::new();
        }
        vec![
            self.emit_input(InputEvent::Key {
                key: KeyCode::ControlLeft,
                pressed: true,
                repeat: false,
            }),
            self.emit_input(InputEvent::Key {
                key: KeyCode::AltLeft,
                pressed: true,
                repeat: false,
            }),
            self.emit_input(InputEvent::Key {
                key: KeyCode::Delete,
                pressed: true,
                repeat: false,
            }),
            self.emit_input(InputEvent::Key {
                key: KeyCode::Delete,
                pressed: false,
                repeat: false,
            }),
            self.emit_input(InputEvent::Key {
                key: KeyCode::AltLeft,
                pressed: false,
                repeat: false,
            }),
            self.emit_input(InputEvent::Key {
                key: KeyCode::ControlLeft,
                pressed: false,
                repeat: false,
            }),
        ]
    }

    pub fn release_all(&mut self, reason: &str) -> Vec<WireMessage> {
        self.clear_local_held_state();
        if self.host_connected {
            vec![WireMessage::v1(MessageBody::ReleaseAllInput(
                ReleaseAllInput {
                    reason: reason.to_string(),
                },
            ))]
        } else {
            Vec::new()
        }
    }

    fn emit_key(&mut self, key: KeyCode, pressed: bool, repeat: bool) -> WireMessage {
        if pressed {
            self.held_keys.insert(key);
        } else {
            self.held_keys.remove(&key);
        }
        self.emit_input(InputEvent::Key {
            key,
            pressed,
            repeat,
        })
    }

    fn emit_input(&mut self, event: InputEvent) -> WireMessage {
        self.seq = self.seq.wrapping_add(1);
        let mut ev = InputEventMessage::display(self.seq, event);
        ev.video_epoch = self.video_epoch;
        WireMessage::v1(MessageBody::InputEvent(ev))
    }

    fn clear_local_held_state(&mut self) {
        self.clear_keyboard_state();
        self.held_buttons.clear();
    }

    fn clear_keyboard_state(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.linux_chord = ReleaseChord::default();
            self.linux_keys.clear();
        }
        self.held_keys.clear();
        self.withheld_key = None;
        self.waiting_paste = None;
        self.command_held_locally = false;
        self.control_held_locally = false;
        self.synthetic_control_for_command = false;
    }
}

#[cfg(test)]
mod control_reason_tests {
    use super::*;

    #[test]
    fn control_taken_before_the_picture_says_so_and_watching_never_does() {
        let mut input = InputSessionController { host_connected: true, ..Default::default() };
        let mut sent = |enabled, picture| {
            input.video_signal_active = picture;
            match &input.set_user_control_enabled(enabled)[0].body {
                MessageBody::ControlState(state) => (state.active, state.reason.clone()),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(sent(true, false), (false, "awaiting_picture".into()));
        assert_eq!(sent(true, true), (true, "user_toggle".into()));
        assert_eq!(sent(false, false), (false, "user_toggle".into()));
        assert_eq!(sent(false, true), (false, "user_toggle".into()));
    }
}

#[cfg(test)]
mod display_pause_tests {
    use super::*;

    fn active() -> InputSessionController {
        InputSessionController {
            window_focused: true,
            user_control_enabled: true,
            host_connected: true,
            host_control_enabled: true,
            video_signal_active: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_drag_out_release_lands_once_and_unmatched_releases_are_dropped() {
        let mut input = active();
        // Press inside the video, release outside it (clamped position,
        // as on_mouse_up_out reports). The release must reach the Host.
        assert!(!input.handle_mouse_button(MouseButton::Left, true, Some((0.5, 0.5))).is_empty());
        assert!(input.pointer_down());
        assert!(!input.handle_mouse_button(MouseButton::Left, false, Some((0.0, 0.0))).is_empty());
        assert!(!input.pointer_down());
        // Both handlers (on_mouse_up and on_mouse_up_out) and a stray
        // release without a press must not send a second release.
        assert!(input.handle_mouse_button(MouseButton::Left, false, Some((0.0, 0.0))).is_empty());
        assert!(input.handle_mouse_button(MouseButton::Right, false, None).is_empty());
    }

    #[test]
    fn a_display_change_pauses_input_until_control_is_confirmed_again() {
        // The Host changes its displays: held keys are released, and nothing
        // is sent for the old layout. The Host still grants control.
        let mut input = active();
        input.handle_key(KeyCode::KeyA, true, false);
        assert!(!input.pause_for_displays().is_empty(), "releases what is held");
        assert!(!input.is_forwarding_active() && input.host_control_enabled);
        assert!(input.handle_key(KeyCode::KeyA, true, false).0.is_empty());

        // The picture of the new layout arrives, which confirms control.
        input.set_video_signal_active(false);
        assert!(input.display_paused, "a lost picture confirms nothing");
        input.set_video_signal_active(true);
        assert!(input.is_forwarding_active());

        // Or the user takes control again.
        input.pause_for_displays();
        input.set_user_control_enabled(false);
        assert!(input.display_paused);
        input.set_user_control_enabled(true);
        assert!(input.is_forwarding_active());
    }

    fn keys(msgs: &[WireMessage]) -> Vec<(KeyCode, bool)> {
        msgs.iter()
            .filter_map(|m| match &m.body {
                MessageBody::InputEvent(InputEventMessage {
                    event: InputEvent::Key { key, pressed, .. }, ..
                }) => Some((*key, *pressed)),
                _ => None,
            })
            .collect()
    }

    /// Presses Cmd+V, which waits.
    fn waiting() -> InputSessionController {
        let mut input = active();
        input.handle_key(KeyCode::MetaLeft, true, false);
        let (mut msgs, _) = input.handle_key(KeyCode::KeyV, true, false);
        input.withhold_paste(&mut msgs, true);
        input
    }

    #[test]
    fn a_waiting_paste_is_sent_once_and_whole() {
        use KeyCode::*;
        // Still holding the keys.
        let mut input = waiting();
        assert!(input.handle_key(KeyV, true, true).0.is_empty());
        assert_eq!(keys(&input.release_paste()), [(KeyV, true), (KeyV, false)]);
        assert!(input.release_paste().is_empty());
        assert!(input.handle_key(KeyV, true, true).0.is_empty(), "repeats do not paste again");
        assert!(input.handle_key(KeyV, false, false).0.is_empty());
        assert_eq!(keys(&input.handle_key(MetaLeft, false, false).0), [(ControlLeft, false)]);

        // Let go in the meantime.
        let mut input = waiting();
        input.handle_key(KeyV, false, false);
        input.handle_key(MetaLeft, false, false);
        input.handle_mouse_move_abs(0.5, 0.5);
        assert_eq!(
            keys(&input.release_paste()),
            [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]
        );
        assert!(input.held_keys.is_empty());
    }

    #[test]
    fn a_waiting_paste_never_lands_after_the_user_moved_on() {
        use KeyCode::*;
        for (cancel, told) in [
            ((|i| drop(i.handle_key(Enter, true, false))) as fn(&mut InputSessionController), true),
            (|i| drop(i.handle_mouse_button(MouseButton::Left, true, None)), true),
            (|i| drop(i.set_window_focused(false)), false),
            (|i| drop(i.set_user_control_enabled(false)), false),
            (|i| drop(i.pause_for_displays()), false),
            (|i| drop(i.handle_key(ShiftLeft, true, false)), false),
        ] {
            let mut input = waiting();
            cancel(&mut input);
            input.set_window_focused(true);
            input.set_user_control_enabled(true);
            assert!(input.release_paste().is_empty());
            assert_eq!(input.take_overtaken_paste(), told);
            assert!(!input.take_overtaken_paste());
        }
        // Pasting again keeps one paste waiting.
        let mut input = waiting();
        input.handle_key(KeyV, false, false);
        let (mut msgs, is_paste) = input.handle_key(KeyV, true, false);
        assert!(is_paste);
        input.withhold_paste(&mut msgs, true);
        assert!(!input.take_overtaken_paste());
        assert_eq!(input.release_paste().len(), 2);
        assert!(input.release_paste().is_empty());
    }

    #[test]
    fn mac_host_receives_command_and_control_as_distinct_keys() {
        let mut input = InputSessionController { forward_meta: true, ..active() };
        for modifier in [KeyCode::MetaLeft, KeyCode::ControlLeft] {
            assert_eq!(keys(&input.handle_key(modifier, true, false).0), [(modifier, true)]);
            assert_eq!(keys(&input.handle_key(KeyCode::KeyC, true, false).0), [(KeyCode::KeyC, true)]);
            assert_eq!(keys(&input.handle_key(KeyCode::KeyC, false, false).0), [(KeyCode::KeyC, false)]);
            assert_eq!(keys(&input.handle_key(modifier, false, false).0), [(modifier, false)]);
        }
    }

    #[test]
    fn a_withheld_paste_sends_neither_press_nor_release() {
        for (forward_meta, modifier, sent, paste) in [
            (false, KeyCode::MetaLeft, KeyCode::ControlLeft, KeyCode::KeyV),
            (true, KeyCode::ControlLeft, KeyCode::ControlLeft, KeyCode::KeyV),
            (true, KeyCode::ShiftRight, KeyCode::ShiftRight, KeyCode::Insert),
        ] {
            let mut input = InputSessionController { forward_meta, ..active() };
            let mut before = keys(&input.handle_key(modifier, true, false).0);
            for _ in 0..2 {
                let (mut msgs, is_paste) = input.handle_key(paste, true, false);
                assert!(is_paste);
                input.withhold_paste(&mut msgs, false);
                before.extend(keys(&msgs));
                assert!(input.handle_key(paste, true, true).0.is_empty());
                assert!(input.handle_key(paste, false, false).0.is_empty());
            }
            assert_eq!(before, [(sent, true)]);
            // Other keys and a later paste work as always.
            assert_eq!(keys(&input.handle_key(KeyCode::KeyA, true, false).0), [(KeyCode::KeyA, true)]);
            assert_eq!(keys(&input.handle_key(paste, true, false).0), [(paste, true)]);
            assert_eq!(keys(&input.handle_key(paste, false, false).0), [(paste, false)]);
            assert_eq!(keys(&input.handle_key(modifier, false, false).0), [(sent, false)]);
        }
    }

    #[test]
    fn control_the_host_took_away_does_not_come_back_with_the_picture() {
        let mut input = active();
        input.set_host_state(true, false);
        input.pause_for_displays();
        input.set_video_signal_active(false);
        assert!(input.set_video_signal_active(true).is_empty());
        assert!(input.sync_user_control(true).is_empty());
        let messages = input.set_user_control_enabled(true);
        assert!(matches!(&messages[0].body, MessageBody::ControlState(s) if s.active && s.reason == "user_toggle"));
        assert!(!input.is_forwarding_active());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    fn active() -> InputSessionController {
        InputSessionController {
            window_focused: true,
            user_control_enabled: true,
            host_connected: true,
            host_control_enabled: true,
            video_signal_active: true,
            ..Default::default()
        }
    }

    #[test]
    fn no_keymap_releases_keys_without_blur_and_restored_presses_are_fresh() {
        let mut input = active();
        input.handle_mouse_button(MouseButton::Left, true, Some((0.5, 0.5)));
        let code = input.linux_keycode(38, Some(KeyCode::KeyA), true, false).unwrap();
        input.linux_transition(code, true, false);
        input.handle_key(code, true, false);

        let released = input.linux_keymap_lost();
        assert_eq!(released.len(), 1);
        let MessageBody::InputEvent(event) = &released[0].body else {
            panic!("expected a key release");
        };
        assert!(matches!(event.event, InputEvent::Key {
            key: KeyCode::KeyA, pressed: false, repeat: false,
        }));
        assert!(input.window_focused && input.pointer_down());
        assert!(input.linux_keymap_lost().is_empty());
        assert_eq!(input.linux_keycode(38, None, false, false), None);

        for down in [true, false] {
            let key = input.linux_keycode(38, Some(KeyCode::KeyA), down, false).unwrap();
            let (repeat, _) = input.linux_transition(key, down, false);
            assert!(!repeat);
            let (messages, _) = input.handle_key(key, down, repeat);
            assert_eq!(messages.len(), 1);
            assert_eq!(input.key_held(key), down);
        }
    }

    #[test]
    fn unflagged_repeats_leave_the_release_chord_usable() {
        use KeyCode::*;
        let mut input = active();
        for (key, down) in [(KeyA, true), (KeyA, true), (KeyA, true), (KeyA, false),
                           (ControlLeft, true), (AltLeft, true)] {
            let (repeat, _) = input.linux_transition(key, down, false);
            input.handle_key(key, down, repeat);
        }
        assert_eq!(input.linux_transition(AltLeft, false, false).1, ChordOutcome::Release);
    }

    #[test]
    fn changed_repeat_releases_both_symbols_and_preserves_drag() {
        use KeyCode::*;
        let mut input = active();
        input.handle_mouse_button(MouseButton::Left, true, Some((0.5, 0.5)));
        for (id, code, down) in [(38, Some(KeyA), true), (38, Some(KeyB), true),
                                 (38, Some(KeyB), false), (99, None, true), (99, None, false)] {
            if let Some(key) = input.linux_keycode(id, code, down, false) {
                assert_eq!(key, KeyA);
                let (repeat, _) = input.linux_transition(key, down, false);
                input.handle_key(key, down, repeat);
            }
        }
        assert!(input.held_keys.is_empty());
        assert!(input.pointer_down());
        input.linux_transition(ControlLeft, true, false);
        input.linux_transition(AltLeft, true, false);
        assert_eq!(input.linux_transition(AltLeft, false, false).1, ChordOutcome::Release);
    }

    #[test]
    fn overlapping_letters_emit_exactly_one_event_per_transition() {
        use KeyCode::*;
        for (first, last) in [((38, KeyA), (56, KeyB)), ((56, KeyB), (38, KeyA))] {
            let mut input = active();
            for ((id, expected), down) in [
                ((38, KeyA), true), ((56, KeyB), true), (first, false), (last, false),
            ] {
                let code = input.linux_keycode(id, Some(expected), down, false).unwrap();
                let (repeat, _) = input.linux_transition(code, down, false);
                let (messages, _) = input.handle_key(code, down, repeat);
                assert_eq!(messages.len(), 1);
                let MessageBody::InputEvent(event) = &messages[0].body else {
                    panic!("expected a key event");
                };
                assert!(matches!(&event.event,
                    InputEvent::Key { key, pressed, repeat: false }
                    if *key == expected && *pressed == down));
                if !down && id == first.0 {
                    assert!(input.key_held(last.1));
                }
            }
            assert!(input.held_keys.is_empty());
        }
    }

    #[test]
    fn overlapping_printable_keys_pair_independently_across_modifier_changes() {
        use KeyCode::*;
        for (first, other) in [(38, 11), (11, 38)] {
            let mut input = active();
            for (id, code) in [(38, KeyA), (11, Digit2)] {
                let key = input.linux_keycode(id, Some(code), true, false).unwrap();
                input.handle_key(key, true, false);
            }
            assert!(input.key_held(KeyA) && input.key_held(Digit2));
            assert_eq!(input.linux_keycode(55, None, false, false), None);
            let released = input.linux_keycode(first, Some(Quote), false, false).unwrap();
            assert_eq!(released, if first == 38 { KeyA } else { Digit2 });
            input.handle_key(released, false, false);
            assert_eq!(input.held_keys.len(), 1);
            let last = input.linux_keycode(other, None, false, false).unwrap();
            input.handle_key(last, false, false);
            assert!(input.held_keys.is_empty());
            input.linux_keycode(first, Some(KeyA), true, false);
            input.handle_key(KeyA, true, false);
            input.release_all("session_root_blur");
            assert_eq!(input.linux_keycode(first, Some(KeyA), false, false), None);
            assert_eq!(input.linux_keycode(first, Some(KeyA), true, true), None);
        }
    }

    #[test]
    fn blur_clears_keys_and_navigation_buttons() {
        let reason = "session_root_blur";
        for button in [MouseButton::X1, MouseButton::X2] {
            let mut input = active();
            input.handle_key(KeyCode::ShiftLeft, true, false);
            input.handle_key(KeyCode::Digit2, true, false);
            input.handle_key(KeyCode::ShiftLeft, false, false);
            input.handle_mouse_button(button, true, Some((0.5, 0.5)));
            assert!(!input.handle_mouse_button(button, false, None).is_empty());
            assert!(!input.pointer_down());
            assert_eq!(input.release_all(reason).len(), 1);
            assert!(input.held_keys.is_empty());
        }
    }
}
