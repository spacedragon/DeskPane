//! Local desktop: display list, permission watch, and posted input.
//!
//! Presses are refused when Screen Recording or Accessibility is missing.
//! Releases still return success, including after a grant disappears, so the
//! session ledger can drop keys it is holding. Tests record posts and never
//! call `CGEventPost`.

use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use deskpane_protocol::{KeyCode, MouseButton, VirtualPoint};
use tokio::sync::broadcast;

use crate::desktop::{DesktopBackend, MacosAccessFlags, MacosCapability};

use super::geometry;
use super::keys;
use super::permissions::{self, Grants};

struct Held {
    keys: Vec<KeyCode>,
    buttons: Vec<MouseButton>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
enum Posted {
    Key { code: u16, pressed: bool },
    Mouse { kind: i32, button: i32 },
    Scroll { x: i32, y: i32 },
}

enum Probe {
    Live,
    #[cfg(test)]
    Fixed(Grants),
}

enum Poster {
    System,
    #[cfg(test)]
    Record(Mutex<Vec<Posted>>),
}

struct Inner {
    probe: Mutex<Probe>,
    poster: Poster,
    held: Mutex<Held>,
    cursor: Mutex<Option<(i32, i32)>>,
    clipboard_tx: broadcast::Sender<String>,
    input_was: Mutex<bool>,
}

struct Stop {
    flag: Mutex<bool>,
    cv: Condvar,
}

struct Watch {
    stop: Arc<Stop>,
    thread: Option<JoinHandle<()>>,
}

pub struct MacosDesktop {
    inner: Arc<Inner>,
    watch: Mutex<Option<Watch>>,
}

impl MacosDesktop {
    pub fn system() -> Arc<Self> {
        let desktop = Arc::new(Self::build(Probe::Live, Poster::System));
        desktop.start_watch();
        desktop
    }

    #[cfg(test)]
    pub fn with_probe(grants: Grants) -> Self {
        Self::build(Probe::Fixed(grants), Poster::Record(Mutex::new(Vec::new())))
    }

    fn build(probe: Probe, poster: Poster) -> Self {
        let input = match &probe {
            Probe::Live => {
                let grants = permissions::live();
                grants.screen_recording && grants.accessibility
            }
            #[cfg(test)]
            Probe::Fixed(grants) => grants.screen_recording && grants.accessibility,
        };
        let (clipboard_tx, _) = broadcast::channel(1);
        Self {
            inner: Arc::new(Inner {
                probe: Mutex::new(probe),
                poster,
                held: Mutex::new(Held { keys: Vec::new(), buttons: Vec::new() }),
                cursor: Mutex::new(None),
                clipboard_tx,
                input_was: Mutex::new(input),
            }),
            watch: Mutex::new(None),
        }
    }

    fn start_watch(self: &Arc<Self>) {
        let stop = Arc::new(Stop { flag: Mutex::new(false), cv: Condvar::new() });
        let weak = Arc::downgrade(self);
        let parked = stop.clone();
        let thread = std::thread::Builder::new()
            .name("deskpane-permissions".into())
            .spawn(move || watch_loop(parked, weak))
            .ok();
        *self.watch.lock().unwrap() = Some(Watch { stop, thread });
    }

    fn grants(&self) -> Grants {
        match *self.inner.probe.lock().unwrap() {
            Probe::Live => permissions::live(),
            #[cfg(test)]
            Probe::Fixed(grants) => grants,
        }
    }

    fn decide(&self) -> permissions::Decision {
        permissions::decide(self.grants())
    }

    fn notice_id(&self) -> &'static str {
        if self.grants().screen_recording {
            permissions::ACCESSIBILITY_ID
        } else {
            permissions::SCREEN_RECORDING_ID
        }
    }

    pub fn sync_permissions(&self) {
        let input = self.decide().input;
        let mut previous = self.inner.input_was.lock().unwrap();
        let was = *previous;
        *previous = input;
        drop(previous);
        if was && !input {
            self.release_held();
        }
    }

    #[cfg(test)]
    pub fn set_grants(&self, grants: Grants) {
        *self.inner.probe.lock().unwrap() = Probe::Fixed(grants);
    }

    #[cfg(test)]
    fn posts(&self) -> Vec<Posted> {
        match &self.inner.poster {
            Poster::Record(posts) => posts.lock().unwrap().clone(),
            Poster::System => Vec::new(),
        }
    }

    fn release_held(&self) {
        let buttons: Vec<MouseButton>;
        let keys: Vec<KeyCode>;
        {
            let held = self.inner.held.lock().unwrap();
            buttons = held.buttons.clone();
            keys = held.keys.clone();
        }
        for button in buttons.into_iter().rev() {
            let _ = self.inject_mouse_button(button, false);
        }
        for key in keys.into_iter().rev() {
            let _ = self.inject_key(key, false, false);
        }
    }

    fn post_key(&self, code: u16, pressed: bool, flags: u64) -> bool {
        match &self.inner.poster {
            Poster::System => unsafe { super::ffi::dp_post_key(code, u8::from(pressed), flags) == 0 },
            #[cfg(test)]
            Poster::Record(posts) => {
                posts.lock().unwrap().push(Posted::Key { code, pressed });
                true
            }
        }
    }

    fn post_mouse(&self, kind: i32, button: i32, x: f64, y: f64) -> bool {
        match &self.inner.poster {
            Poster::System => unsafe { super::ffi::dp_post_mouse(kind, button, x, y) == 0 },
            #[cfg(test)]
            Poster::Record(posts) => {
                posts.lock().unwrap().push(Posted::Mouse { kind, button });
                true
            }
        }
    }

    fn post_scroll(&self, x: i32, y: i32) -> bool {
        match &self.inner.poster {
            Poster::System => unsafe { super::ffi::dp_post_scroll(x, y) == 0 },
            #[cfg(test)]
            Poster::Record(posts) => {
                posts.lock().unwrap().push(Posted::Scroll { x, y });
                true
            }
        }
    }

    fn remember_key(&self, key: KeyCode, pressed: bool) {
        let mut held = self.inner.held.lock().unwrap();
        if pressed {
            if !held.keys.contains(&key) {
                held.keys.push(key);
            }
        } else {
            held.keys.retain(|held_key| *held_key != key);
        }
    }

    fn remember_button(&self, button: MouseButton, pressed: bool) {
        let mut held = self.inner.held.lock().unwrap();
        if pressed {
            if !held.buttons.contains(&button) {
                held.buttons.push(button);
            }
        } else {
            held.buttons.retain(|held_button| *held_button != button);
        }
    }

    fn flags_for(&self, key: KeyCode, pressed: bool) -> u64 {
        let held = self.inner.held.lock().unwrap();
        let mut flags = keys::modifier_flags(&held.keys);
        if pressed {
            flags |= keys::modifier_bit(key);
        } else {
            flags &= !keys::modifier_bit(key);
        }
        flags
    }
}

impl Drop for MacosDesktop {
    fn drop(&mut self) {
        let watch = self.watch.lock().unwrap().take();
        if let Some(mut watch) = watch {
            {
                let mut flag = watch.stop.flag.lock().unwrap();
                *flag = true;
                watch.stop.cv.notify_all();
            }
            if let Some(thread) = watch.thread.take() {
                if thread.thread().id() != std::thread::current().id() {
                    let _ = thread.join();
                }
            }
        }
    }
}

fn watch_loop(stop: Arc<Stop>, desktop: Weak<MacosDesktop>) {
    loop {
        let guard = stop.flag.lock().unwrap();
        if *guard {
            break;
        }
        let (guard, _) = stop.cv.wait_timeout(guard, Duration::from_millis(500)).unwrap();
        if *guard {
            break;
        }
        drop(guard);
        let Some(desktop) = desktop.upgrade() else { break };
        desktop.sync_permissions();
    }
}

fn button_number(button: MouseButton) -> i32 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

fn drag_button(held: &[MouseButton]) -> Option<i32> {
    if held.contains(&MouseButton::Left) {
        Some(0)
    } else if held.contains(&MouseButton::Right) {
        Some(1)
    } else {
        held.first().copied().map(button_number)
    }
}

impl DesktopBackend for MacosDesktop {
    fn desktop_control_supported(&self) -> bool {
        self.decide().input
    }

    fn clipboard_supported(&self) -> bool {
        false
    }

    fn list_displays(&self) -> Result<Vec<deskpane_protocol::DisplayInfo>, String> {
        geometry::list_displays()
    }

    fn wake_displays(&self) {}

    fn inject_key(&self, key: KeyCode, pressed: bool, _repeat: bool) -> Result<(), String> {
        if pressed && !self.decide().input {
            return Err(self.notice_id().into());
        }
        let flags = self.flags_for(key, pressed);
        let posted = self.post_key(keys::virtual_key(key), pressed, flags);
        if pressed && !posted {
            return Err("keyboard input was not posted".into());
        }
        self.remember_key(key, pressed);
        Ok(())
    }

    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String> {
        if !self.decide().input {
            return Err(self.notice_id().into());
        }
        let button = {
            let held = self.inner.held.lock().unwrap();
            drag_button(&held.buttons)
        };
        let kind = if button.is_some() { 3 } else { 0 };
        let posted = self.post_mouse(kind, button.unwrap_or(0), f64::from(point.desktop_x), f64::from(point.desktop_y));
        if !posted {
            return Err("mouse input was not posted".into());
        }
        *self.inner.cursor.lock().unwrap() = Some((point.desktop_x, point.desktop_y));
        Ok(())
    }

    fn cursor_position(&self) -> Result<Option<(i32, i32)>, String> {
        Ok(*self.inner.cursor.lock().unwrap())
    }

    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
        if pressed && !self.decide().input {
            return Err(self.notice_id().into());
        }
        let (x, y) = self.inner.cursor.lock().unwrap().unwrap_or((0, 0));
        let kind = if pressed { 1 } else { 2 };
        let posted = self.post_mouse(kind, button_number(button), f64::from(x), f64::from(y));
        if pressed && !posted {
            return Err("mouse input was not posted".into());
        }
        self.remember_button(button, pressed);
        Ok(())
    }

    fn inject_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), String> {
        if !self.decide().input {
            return Err(self.notice_id().into());
        }
        let posted = self.post_scroll(geometry::wheel_lines(delta_x), geometry::wheel_lines(delta_y));
        if posted {
            Ok(())
        } else {
            Err("mouse input was not posted".into())
        }
    }

    fn set_clipboard_text(&self, _text: &str) -> Result<(), String> {
        Err("clipboard synchronization is unavailable on this Mac".into())
    }

    fn get_clipboard_text(&self) -> Result<Option<String>, String> {
        Err("clipboard synchronization is unavailable on this Mac".into())
    }

    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String> {
        self.inner.clipboard_tx.subscribe()
    }

    fn permission_notice(&self) -> Option<&'static str> {
        (!self.decide().input).then(|| self.notice_id())
    }

    fn macos_capability(&self) -> Option<MacosCapability> {
        let grants = self.grants();
        let decision = permissions::decide(grants);
        Some(MacosCapability {
            capture: decision.capture,
            input: decision.input,
            audio: decision.audio,
            guidance: decision.guidance,
            screen_recording: grants.screen_recording,
            accessibility: grants.accessibility,
        })
    }

    fn macos_access_flags(&self) -> Option<MacosAccessFlags> {
        let grants = self.grants();
        Some(MacosAccessFlags {
            screen_recording: grants.screen_recording,
            accessibility: grants.accessibility,
            system_audio: grants.screen_recording && grants.audio_exclusion,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_state::InputStateTracker;
    use deskpane_protocol::{DisplayInfo, InputEvent};
    use std::time::Instant;

    fn allowed() -> Grants {
        Grants { screen_recording: true, accessibility: true, audio_exclusion: true }
    }

    #[test]
    fn release_order_is_buttons_then_keys_reversed() {
        let desktop = MacosDesktop::with_probe(allowed());
        let displays = [DisplayInfo {
            id: "1".into(),
            name: "Display".into(),
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            dpi_scale: 1.0,
            is_primary: true,
        }];
        let mut tracker = InputStateTracker::default();
        tracker.apply_event(&InputEvent::Key { key: KeyCode::ShiftLeft, pressed: true, repeat: false }, None, &displays, &desktop).unwrap();
        tracker.apply_event(&InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false }, None, &displays, &desktop).unwrap();
        tracker.apply_event(&InputEvent::MouseButton { button: MouseButton::Left, pressed: true }, None, &displays, &desktop).unwrap();
        tracker.release_all(&desktop);
        assert_eq!(
            desktop.posts(),
            vec![
                Posted::Key { code: keys::virtual_key(KeyCode::ShiftLeft), pressed: true },
                Posted::Key { code: keys::virtual_key(KeyCode::KeyA), pressed: true },
                Posted::Mouse { kind: 1, button: 0 },
                Posted::Mouse { kind: 2, button: 0 },
                Posted::Key { code: keys::virtual_key(KeyCode::KeyA), pressed: false },
                Posted::Key { code: keys::virtual_key(KeyCode::ShiftLeft), pressed: false },
            ]
        );
        assert!(!tracker.release_pending());
    }

    #[test]
    fn a_revoked_grant_refuses_presses_and_still_posts_releases() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        desktop.inject_mouse_button(MouseButton::Left, true).unwrap();
        desktop.set_grants(Grants { screen_recording: false, accessibility: true, audio_exclusion: true });
        assert!(desktop.inject_key(KeyCode::KeyB, true, false).is_err());
        desktop.sync_permissions();
        let posts = desktop.posts();
        assert!(posts.contains(&Posted::Mouse { kind: 2, button: 0 }));
        assert!(posts.contains(&Posted::Key { code: keys::virtual_key(KeyCode::KeyA), pressed: false }));
        assert!(desktop.inject_mouse_button(MouseButton::Left, false).is_ok());
    }

    #[test]
    fn held_button_turns_a_move_into_a_left_drag() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.inject_mouse_button(MouseButton::Right, true).unwrap();
        desktop.inject_mouse_button(MouseButton::Left, true).unwrap();
        desktop.inject_mouse_move(VirtualPoint { desktop_x: -20, desktop_y: 40, win32_abs_x: 0, win32_abs_y: 0 }).unwrap();
        assert_eq!(desktop.cursor_position().unwrap(), Some((-20, 40)));
        assert_eq!(desktop.posts().last(), Some(&Posted::Mouse { kind: 3, button: 0 }));
    }

    #[test]
    fn dropping_the_system_desktop_does_not_wait_out_the_watch() {
        let started = Instant::now();
        drop(MacosDesktop::system());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
