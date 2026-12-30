use std::collections::HashSet;

use deskpane_protocol::{
    map_normalized_to_virtual_desktop, DisplayInfo, InputEvent, KeyCode, MouseButton, VirtualPoint,
};

use crate::desktop::DesktopBackend;

/// Tracks every injected key and mouse button that is currently pressed in the active session so
/// that blur, pause, display change, disconnect, or heartbeat timeout cleanly releases all state.
#[derive(Debug, Default)]
pub struct InputStateTracker {
    release_pending: bool,
    pressed_keys: Vec<KeyCode>,
    pressed_key_set: HashSet<KeyCode>,
    pressed_buttons: Vec<MouseButton>,
    pressed_button_set: HashSet<MouseButton>,
}

impl InputStateTracker {
    pub fn pressed_keys(&self) -> &[KeyCode] {
        &self.pressed_keys
    }

    pub fn pressed_buttons(&self) -> &[MouseButton] {
        &self.pressed_buttons
    }

    pub fn release_pending(&self) -> bool {
        self.release_pending
    }

    pub fn has_held_inputs(&self) -> bool {
        !self.pressed_keys.is_empty() || !self.pressed_buttons.is_empty()
    }

    /// A synchronous injection callback can request a handoff while this
    /// tracker is locked. Defer the grant until that event is fully tracked.
    pub(crate) fn release_for_handoff(
        held: &std::sync::Mutex<Self>,
        desktop: &dyn DesktopBackend,
    ) -> bool {
        let Ok(mut tracker) = held.try_lock() else {
            return false;
        };
        tracker.release_all(desktop);
        !tracker.release_pending()
    }

    pub fn apply_event(
        &mut self,
        event: &InputEvent,
        target_display: Option<&DisplayInfo>,
        all_displays: &[DisplayInfo],
        desktop: &dyn DesktopBackend,
    ) -> Result<(), String> {
        if self.release_pending {
            self.release_all(desktop);
            if self.release_pending {
                return Err("previous input release still pending".into());
            }
        }
        match *event {
            InputEvent::Key {
                key,
                pressed,
                repeat,
            } => {
                if pressed {
                    desktop.inject_key(key, true, repeat)?;
                    if self.pressed_key_set.insert(key) {
                        self.pressed_keys.push(key);
                    }
                } else {
                    desktop.inject_key(key, false, false)?;
                    if self.pressed_key_set.remove(&key) {
                        self.pressed_keys.retain(|k| *k != key);
                    }
                }
            }
            InputEvent::MouseMoveAbs { x, y } => {
                let target =
                    target_display.ok_or_else(|| "no target display selected".to_string())?;
                let point: VirtualPoint =
                    map_normalized_to_virtual_desktop(x, y, target, all_displays)
                        .ok_or_else(|| "invalid target display geometry".to_string())?;
                desktop.inject_mouse_move(point)?;
            }
            InputEvent::MouseButton { button, pressed } => {
                if pressed {
                    desktop.inject_mouse_button(button, true)?;
                    if self.pressed_button_set.insert(button) {
                        self.pressed_buttons.push(button);
                    }
                } else {
                    desktop.inject_mouse_button(button, false)?;
                    if self.pressed_button_set.remove(&button) {
                        self.pressed_buttons.retain(|b| *b != button);
                    }
                }
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                desktop.inject_mouse_wheel(delta_x, delta_y)?;
            }
        }
        Ok(())
    }

    /// Releases every currently held key and mouse button in reverse press order.
    pub fn release_all(&mut self, desktop: &dyn DesktopBackend) -> usize {
        let mut released = 0;

        // An inaccessible desktop may temporarily reject even key-up.
        // Retain only failed releases and retry before accepting more input.
        for i in (0..self.pressed_buttons.len()).rev() {
            let button = self.pressed_buttons[i];
            if desktop.inject_mouse_button(button, false).is_ok() {
                self.pressed_button_set.remove(&button);
                self.pressed_buttons.remove(i);
                released += 1;
            }
        }
        for i in (0..self.pressed_keys.len()).rev() {
            let key = self.pressed_keys[i];
            if desktop.inject_key(key, false, false).is_ok() {
                self.pressed_key_set.remove(&key);
                self.pressed_keys.remove(i);
                released += 1;
            }
        }
        self.release_pending = self.has_held_inputs();
        released
    }
}
