//! Local desktop: display list, permission watch, and posted input.
//!
//! Presses are refused when Screen Recording or Accessibility is missing.
//! A release is still posted after a grant disappears. The ledger drops a held
//! key or button only when that post is accepted, so a failed release can be
//! retried. Tests record posts and never call `CGEventPost`.

use std::sync::atomic::{AtomicU32, Ordering};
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
    pending_keys: Vec<KeyCode>,
    pending_buttons: Vec<MouseButton>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
enum Posted {
    Key { code: u16, pressed: bool, flags: u64 },
    Mouse { kind: i32, button: i32, x: i32, y: i32 },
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

enum PointerProbe {
    Live,
    #[cfg(test)]
    Fixed(Mutex<Option<(i32, i32)>>),
}

struct Inner {
    probe: Mutex<Probe>,
    pointer: PointerProbe,
    poster: Poster,
    held: Mutex<Held>,
    cursor: Mutex<Option<(i32, i32)>>,
    clipboard_tx: broadcast::Sender<String>,
    failed_posts: AtomicU32,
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
        let (clipboard_tx, _) = broadcast::channel(1);
        Self {
            inner: Arc::new(Inner {
                pointer: match &probe {
                    Probe::Live => PointerProbe::Live,
                    #[cfg(test)]
                    Probe::Fixed(_) => PointerProbe::Fixed(Mutex::new(None)),
                },
                probe: Mutex::new(probe),
                poster,
                held: Mutex::new(Held {
                    keys: Vec::new(), buttons: Vec::new(),
                    pending_keys: Vec::new(), pending_buttons: Vec::new(),
                }),
                cursor: Mutex::new(None),
                clipboard_tx,
                failed_posts: AtomicU32::new(0),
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
        // The desktop outlives a disconnected session. Keep selection,
        // posting and bookkeeping under the same lock during handoff.
        let mut held = self.inner.held.lock().unwrap();
        let all = !self.decide().input;
        for i in (0..held.buttons.len()).rev() {
            let button = held.buttons[i];
            if all || held.pending_buttons.contains(&button) {
                let _ = self.release_button(&mut held, button);
            }
        }
        for i in (0..held.keys.len()).rev() {
            let key = held.keys[i];
            if all || held.pending_keys.contains(&key) {
                let _ = self.release_key(&mut held, key);
            }
        }
    }

    fn current_pointer(&self) -> Option<(i32, i32)> {
        match &self.inner.pointer {
            PointerProbe::Live => {
                let mut x = 0.0;
                let mut y = 0.0;
                if unsafe { super::ffi::dp_current_pointer(&mut x, &mut y) } == 0 {
                    Some((x as i32, y as i32))
                } else {
                    None
                }
            }
            #[cfg(test)]
            PointerProbe::Fixed(value) => *value.lock().unwrap(),
        }
    }

    #[cfg(test)]
    fn set_pointer(&self, point: Option<(i32, i32)>) {
        if let PointerProbe::Fixed(value) = &self.inner.pointer {
            *value.lock().unwrap() = point;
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

    fn release_key(&self, held: &mut Held, key: KeyCode) -> Result<(), String> {
        if !held.keys.contains(&key) {
            return Ok(());
        }
        if !self.post_key(keys::virtual_key(key), false, Self::flags_for(&held.keys, key, false)) {
            if !held.pending_keys.contains(&key) {
                held.pending_keys.push(key);
            }
            return Err("keyboard input was not posted".into());
        }
        held.pending_keys.retain(|k| *k != key);
        held.keys.retain(|k| *k != key);
        Ok(())
    }

    /// Retry every outstanding release. A new press must not overtake a
    /// release that never landed, or the next client would inherit a key
    /// still held by the previous one.
    fn retry_pending(&self, held: &mut Held) -> Result<(), String> {
        for button in held.pending_buttons.clone().into_iter().rev() {
            self.release_button(held, button)?;
        }
        for key in held.pending_keys.clone().into_iter().rev() {
            self.release_key(held, key)?;
        }
        Ok(())
    }

    fn release_button(&self, held: &mut Held, button: MouseButton) -> Result<(), String> {
        if !held.buttons.contains(&button) {
            return Ok(());
        }
        let point = *self.inner.cursor.lock().unwrap();
        if !point.is_some_and(|(x, y)| self.post_mouse(2, button_number(button), x.into(), y.into())) {
            if !held.pending_buttons.contains(&button) {
                held.pending_buttons.push(button);
            }
            return Err("mouse input was not posted".into());
        }
        held.pending_buttons.retain(|b| *b != button);
        held.buttons.retain(|b| *b != button);
        Ok(())
    }

    #[cfg(test)]
    fn fail_next_posts(&self, count: u32) {
        self.inner.failed_posts.store(count, Ordering::Release);
    }

    fn post_rejected(&self) -> bool {
        let left = self.inner.failed_posts.load(Ordering::Acquire);
        left > 0 && self.inner.failed_posts.compare_exchange(
            left, left - 1, Ordering::AcqRel, Ordering::Acquire,
        ).is_ok()
    }

    fn post_key(&self, code: u16, pressed: bool, flags: u64) -> bool {
        if self.post_rejected() {
            return false;
        }
        match &self.inner.poster {
            Poster::System => unsafe { super::ffi::dp_post_key(code, u8::from(pressed), flags) == 0 },
            #[cfg(test)]
            Poster::Record(posts) => {
                posts.lock().unwrap().push(Posted::Key { code, pressed, flags });
                true
            }
        }
    }

    fn post_mouse(&self, kind: i32, button: i32, x: f64, y: f64) -> bool {
        if self.post_rejected() {
            return false;
        }
        match &self.inner.poster {
            Poster::System => unsafe { super::ffi::dp_post_mouse(kind, button, x, y) == 0 },
            #[cfg(test)]
            Poster::Record(posts) => {
                posts.lock().unwrap().push(Posted::Mouse { kind, button, x: x as i32, y: y as i32 });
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

    fn flags_for(held: &[KeyCode], key: KeyCode, pressed: bool) -> u64 {
        let mut relevant = Vec::with_capacity(held.len() + usize::from(pressed));
        relevant.extend(held.iter().copied().filter(|held_key| pressed || *held_key != key));
        if pressed {
            relevant.push(key);
        }
        keys::modifier_flags(&relevant)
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
        let mut held = self.inner.held.lock().unwrap();
        if !pressed {
            return self.release_key(&mut held, key);
        }
        if !self.decide().input {
            return Err(self.notice_id().into());
        }
        if !held.pending_keys.is_empty() || !held.pending_buttons.is_empty() {
            self.retry_pending(&mut held)?;
        }
        let flags = Self::flags_for(&held.keys, key, true);
        let posted = self.post_key(keys::virtual_key(key), pressed, flags);
        if !posted {
            return Err("keyboard input was not posted".into());
        }
        if !held.keys.contains(&key) {
            held.keys.push(key);
        }
        Ok(())
    }

    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String> {
        if !self.decide().input {
            return Err(self.notice_id().into());
        }
        let mut held = self.inner.held.lock().unwrap();
        if !held.pending_keys.is_empty() || !held.pending_buttons.is_empty() {
            self.retry_pending(&mut held)?;
        }
        let button = drag_button(&held.buttons);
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
        let mut held = self.inner.held.lock().unwrap();
        if !pressed {
            return self.release_button(&mut held, button);
        }
        if !self.decide().input {
            return Err(self.notice_id().into());
        }
        if !held.pending_keys.is_empty() || !held.pending_buttons.is_empty() {
            self.retry_pending(&mut held)?;
        }
        if held.pending_buttons.contains(&button) {
            self.release_button(&mut held, button)?;
        }
        // A button event carries no coordinates. Local movement may have
        // superseded our last absolute move, even on another display.
        let Some((x, y)) = self.current_pointer().or(*self.inner.cursor.lock().unwrap()) else {
            return Err("mouse input has no position yet".into());
        };
        let posted = self.post_mouse(1, button_number(button), f64::from(x), f64::from(y));
        if !posted {
            return Err("mouse input was not posted".into());
        }
        *self.inner.cursor.lock().unwrap() = Some((x, y));
        if !held.buttons.contains(&button) {
            held.buttons.push(button);
        }
        Ok(())
    }

    fn inject_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), String> {
        if !self.decide().input {
            return Err(self.notice_id().into());
        }
        let mut held = self.inner.held.lock().unwrap();
        if !held.pending_keys.is_empty() || !held.pending_buttons.is_empty() {
            self.retry_pending(&mut held)?;
        }
        drop(held);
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
        let shift = keys::modifier_bit(KeyCode::ShiftLeft);
        tracker.apply_event(&InputEvent::Key { key: KeyCode::ShiftLeft, pressed: true, repeat: false }, None, &displays, &desktop).unwrap();
        tracker.apply_event(&InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false }, None, &displays, &desktop).unwrap();
        tracker.apply_event(&InputEvent::MouseMoveAbs { x: 0.0, y: 0.0 }, Some(&displays[0]), &displays, &desktop).unwrap();
        tracker.apply_event(&InputEvent::MouseButton { button: MouseButton::Left, pressed: true }, None, &displays, &desktop).unwrap();
        tracker.release_all(&desktop);
        assert_eq!(
            desktop.posts(),
            vec![
                Posted::Key { code: keys::virtual_key(KeyCode::ShiftLeft), pressed: true, flags: shift },
                Posted::Key { code: keys::virtual_key(KeyCode::KeyA), pressed: true, flags: shift },
                Posted::Mouse { kind: 0, button: 0, x: 0, y: 0 },
                Posted::Mouse { kind: 1, button: 0, x: 0, y: 0 },
                Posted::Mouse { kind: 2, button: 0, x: 0, y: 0 },
                Posted::Key { code: keys::virtual_key(KeyCode::KeyA), pressed: false, flags: shift },
                Posted::Key { code: keys::virtual_key(KeyCode::ShiftLeft), pressed: false, flags: 0 },
            ]
        );
        assert!(!tracker.release_pending());
    }

    #[test]
    fn a_revoked_grant_refuses_presses_and_still_posts_releases() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.inject_mouse_move(VirtualPoint { desktop_x: 3, desktop_y: 4, win32_abs_x: 0, win32_abs_y: 0 }).unwrap();
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        desktop.inject_mouse_button(MouseButton::Left, true).unwrap();
        desktop.set_grants(Grants { screen_recording: false, accessibility: true, audio_exclusion: true });
        assert!(desktop.inject_key(KeyCode::KeyB, true, false).is_err());
        desktop.sync_permissions();
        let posts = desktop.posts();
        assert!(posts.contains(&Posted::Mouse { kind: 2, button: 0, x: 3, y: 4 }));
        assert!(posts.contains(&Posted::Key { code: keys::virtual_key(KeyCode::KeyA), pressed: false, flags: 0 }));
        assert!(posts.iter().all(|post| !matches!(
            post,
            Posted::Key { code, pressed: true, .. } if *code == keys::virtual_key(KeyCode::KeyB)
        )));
        assert!(desktop.inject_mouse_button(MouseButton::Left, false).is_ok());
    }

    #[test]
    fn a_click_without_a_remote_point_is_not_posted() {
        let desktop = MacosDesktop::with_probe(allowed());
        let error = desktop.inject_mouse_button(MouseButton::Left, true).unwrap_err();
        assert!(error.contains("position"));
        assert!(desktop.inject_mouse_button(MouseButton::Left, false).is_ok());
        assert!(desktop.posts().is_empty());
    }

    #[test]
    fn releasing_one_shift_keeps_the_other_shifts_flag() {
        let desktop = MacosDesktop::with_probe(allowed());
        let shift = keys::modifier_bit(KeyCode::ShiftLeft);
        desktop.inject_key(KeyCode::ShiftLeft, true, false).unwrap();
        desktop.inject_key(KeyCode::ShiftRight, true, false).unwrap();
        desktop.inject_key(KeyCode::ShiftLeft, false, false).unwrap();
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        let posts = desktop.posts();
        assert_eq!(
            posts[2],
            Posted::Key { code: keys::virtual_key(KeyCode::ShiftLeft), pressed: false, flags: shift }
        );
        assert_eq!(
            posts[3],
            Posted::Key { code: keys::virtual_key(KeyCode::KeyA), pressed: true, flags: shift }
        );
    }

    #[test]
    fn a_rejected_release_stays_pending_until_a_later_post() {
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
        tracker.apply_event(
            &InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false },
            None,
            &displays,
            &desktop,
        ).unwrap();
        desktop.fail_next_posts(1);
        assert_eq!(tracker.release_all(&desktop), 0);
        assert!(tracker.release_pending());
        assert_eq!(tracker.release_all(&desktop), 1);
        assert!(!tracker.release_pending());
        let ups = desktop.posts().into_iter().filter(|post| matches!(
            post,
            Posted::Key { code, pressed: false, .. } if *code == keys::virtual_key(KeyCode::KeyA)
        )).count();
        assert_eq!(ups, 1);
    }

    #[test]
    fn held_button_turns_a_move_into_a_left_drag() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.inject_mouse_move(VirtualPoint { desktop_x: 4, desktop_y: 8, win32_abs_x: 0, win32_abs_y: 0 }).unwrap();
        desktop.inject_mouse_button(MouseButton::Right, true).unwrap();
        desktop.inject_mouse_button(MouseButton::Left, true).unwrap();
        desktop.inject_mouse_move(VirtualPoint { desktop_x: -20, desktop_y: 40, win32_abs_x: 0, win32_abs_y: 0 }).unwrap();
        assert_eq!(desktop.cursor_position().unwrap(), Some((-20, 40)));
        assert_eq!(desktop.posts().last(), Some(&Posted::Mouse { kind: 3, button: 0, x: -20, y: 40 }));
    }

    #[test]
    fn a_new_press_waits_for_a_failed_release_of_another_input() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        desktop.fail_next_posts(2);
        assert!(desktop.inject_key(KeyCode::KeyA, false, false).is_err());
        // A different key must not press while KeyA's release is pending,
        // even when its retry is attempted first.
        assert!(desktop.inject_key(KeyCode::KeyB, true, false).is_err());
        assert_eq!(desktop.posts().len(), 1);
        desktop.sync_permissions();
        assert_eq!(desktop.posts().len(), 2);
        desktop.inject_key(KeyCode::KeyB, true, false).unwrap();
        assert_eq!(desktop.posts().len(), 3);
    }

    #[test]
    fn moves_and_wheel_wait_for_pending_releases_and_leave_a_neutral_state() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        desktop.fail_next_posts(3);
        assert!(desktop.inject_key(KeyCode::KeyA, false, false).is_err());
        let point = VirtualPoint { desktop_x: 9, desktop_y: 10, win32_abs_x: 0, win32_abs_y: 0 };
        assert!(desktop.inject_mouse_move(point).is_err());
        assert!(desktop.inject_mouse_wheel(0, 1).is_err());
        assert_eq!(desktop.posts().len(), 1, "only the original press was posted");
        desktop.sync_permissions();
        let held = desktop.inner.held.lock().unwrap();
        assert!(held.keys.is_empty() && held.buttons.is_empty() && held.pending_keys.is_empty() && held.pending_buttons.is_empty());
        drop(held);
        desktop.inject_mouse_move(point).unwrap();
        desktop.inject_mouse_wheel(0, 1).unwrap();
        assert_eq!(desktop.posts().len(), 4);
    }

    #[test]
    fn a_failed_release_is_retried_for_every_held_input_while_denied() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.inject_mouse_move(VirtualPoint { desktop_x: 3, desktop_y: 4, win32_abs_x: 0, win32_abs_y: 0 }).unwrap();
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        desktop.inject_mouse_button(MouseButton::Left, true).unwrap();
        desktop.set_grants(Grants { screen_recording: true, accessibility: false, audio_exclusion: true });
        // First poll: both releases fail. Second poll: both go through.
        desktop.fail_next_posts(2);
        desktop.sync_permissions();
        let held = desktop.inner.held.lock().unwrap();
        assert!(held.keys.contains(&KeyCode::KeyA) && held.buttons.contains(&MouseButton::Left));
        drop(held);
        desktop.sync_permissions();
        let held = desktop.inner.held.lock().unwrap();
        assert!(held.keys.is_empty() && held.buttons.is_empty());
        drop(held);
        assert!(desktop.posts().contains(&Posted::Mouse { kind: 2, button: 0, x: 3, y: 4 }));
        assert!(desktop.posts().contains(&Posted::Key { code: keys::virtual_key(KeyCode::KeyA), pressed: false, flags: 0 }));
    }

    #[test]
    fn a_first_click_uses_the_current_pointer_and_a_press_follows_local_motion() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.set_pointer(Some((10, 20)));
        desktop.inject_mouse_button(MouseButton::Left, true).unwrap();
        assert_eq!(desktop.cursor_position().unwrap(), Some((10, 20)));
        // The local pointer moves on its own; the next press lands there,
        // and its release pairs with that press position.
        desktop.set_pointer(Some((30, 40)));
        desktop.inject_mouse_button(MouseButton::Left, false).unwrap();
        assert_eq!(desktop.posts().last(), Some(&Posted::Mouse { kind: 2, button: 0, x: 10, y: 20 }));
        desktop.inject_mouse_button(MouseButton::Left, true).unwrap();
        assert_eq!(desktop.posts().last(), Some(&Posted::Mouse { kind: 1, button: 0, x: 30, y: 40 }));
        desktop.inject_mouse_button(MouseButton::Left, false).unwrap();
        assert_eq!(desktop.posts().last(), Some(&Posted::Mouse { kind: 2, button: 0, x: 30, y: 40 }));
    }

    #[test]
    fn disconnect_retries_failed_releases_without_new_input_or_permission_changes() {
        let desktop = Arc::new(MacosDesktop::with_probe(allowed()));
        desktop.set_pointer(Some((-1900, -8)));
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        desktop.inject_mouse_button(MouseButton::Left, true).unwrap();
        desktop.fail_next_posts(2);
        assert!(desktop.inject_key(KeyCode::KeyA, false, false).is_err());
        assert!(desktop.inject_mouse_button(MouseButton::Left, false).is_err());
        desktop.start_watch();
        let until = Instant::now() + Duration::from_secs(3);
        while desktop.posts().len() < 4 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(desktop.posts().len(), 4);
        assert!(desktop.posts().contains(&Posted::Mouse { kind: 2, button: 0, x: -1900, y: -8 }));
        let held = desktop.inner.held.lock().unwrap();
        assert!(held.keys.is_empty() && held.buttons.is_empty());
    }

    #[test]
    fn handoff_finishes_a_failed_release_before_the_next_press() {
        let desktop = MacosDesktop::with_probe(allowed());
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        desktop.fail_next_posts(1);
        assert!(desktop.inject_key(KeyCode::KeyA, false, false).is_err());
        desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        desktop.sync_permissions();
        assert_eq!(desktop.posts().len(), 3);
        assert_eq!(desktop.inner.held.lock().unwrap().keys, [KeyCode::KeyA]);
    }

    #[test]
    fn dropping_the_system_desktop_does_not_wait_out_the_watch() {
        let started = Instant::now();
        drop(MacosDesktop::system());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
