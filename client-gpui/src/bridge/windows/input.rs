//! Keyboard capture and local cursor visibility for a focused session.
//!
//! A low-level hook is the only way to see the Windows key and Alt+Tab before
//! the shell does. It is installed only while a session window forwards input,
//! acts only when this process owns the foreground window, and is removed as
//! soon as capture ends.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread::JoinHandle,
    time::Instant,
};

use deskpane_protocol::KeyCode;
use parking_lot::Mutex;
use windows::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::Threading::{GetCurrentProcessId, GetCurrentThreadId},
    UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
        KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP, MSG, PostThreadMessageW, SetWindowsHookExW,
        ShowCursor, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_QUIT,
    },
};

use crate::bridge::{BridgeEvent, RawKeyEvent, SharedBridgeState};
use crate::model::input::{ChordOutcome, ReleaseChord, map_windows_scancode};

struct Capture {
    shared: Arc<SharedBridgeState>,
    system_keys: bool,
    down: Vec<KeyCode>,
    chord: ReleaseChord,
}

static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);

fn foreground_is_ours() -> bool {
    let mut owner = 0;
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut owner));
        owner == GetCurrentProcessId()
    }
}

/// Keys the shell would act on. Without permission to forward them they stay local.
fn is_system_key(key: KeyCode, down: &[KeyCode]) -> bool {
    let held = |k| down.contains(&k);
    let alt = held(KeyCode::AltLeft) || held(KeyCode::AltRight);
    let ctrl = held(KeyCode::ControlLeft) || held(KeyCode::ControlRight);
    matches!(key, KeyCode::MetaLeft | KeyCode::MetaRight)
        || (alt && matches!(key, KeyCode::Tab | KeyCode::Escape))
        || (ctrl && key == KeyCode::Escape)
}

unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        if handle(info) {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// Returns whether the event was taken for the remote computer.
fn handle(info: &KBDLLHOOKSTRUCT) -> bool {
    let pressed = !info.flags.contains(LLKHF_UP);
    let extended = info.flags.contains(LLKHF_EXTENDED);
    let Some(key) = map_windows_scancode(info.scanCode as u16, extended) else {
        return false;
    };
    let mut guard = CAPTURE.lock();
    let Some(capture) = guard.as_mut() else {
        return false;
    };
    let held = capture.down.contains(&key);
    // Always deliver the release of a key we took, even after a focus change.
    if !foreground_is_ours() && (pressed || !held) {
        return false;
    }
    // A key already down before capture began belongs to the local desktop.
    if !pressed && !held {
        return false;
    }
    if pressed && !held && !capture.system_keys && is_system_key(key, &capture.down) {
        return false;
    }
    if !pressed {
        capture.down.retain(|k| *k != key);
    } else if !held {
        capture.down.push(key);
    }
    let events = &capture.shared.event_tx;
    let _ = events.try_send(BridgeEvent::RawKey(RawKeyEvent {
        captured: Instant::now(),
        key,
        pressed,
        is_repeat: pressed && held,
        modifier_bits: 0,
    }));
    if capture.chord.on_key(key, pressed) == ChordOutcome::Release {
        let _ = events.try_send(BridgeEvent::LocalShortcut("release_control".into()));
    }
    true
}

/// The hook needs a message loop, and a busy UI thread must never delay typing.
#[derive(Default)]
pub struct Keyboard {
    thread: Option<(u32, JoinHandle<()>)>,
}

impl Keyboard {
    pub fn set(&mut self, shared: &Arc<SharedBridgeState>, active: bool, system_keys: bool) {
        if !active {
            self.stop();
            return;
        }
        {
            let mut capture = CAPTURE.lock();
            if let Some(capture) = capture.as_mut() {
                capture.system_keys = system_keys;
            } else {
                *capture = Some(Capture {
                    shared: shared.clone(),
                    system_keys,
                    down: Vec::new(),
                    chord: ReleaseChord::default(),
                });
            }
        }
        if self.thread.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("deskpane-keyboard".into())
            .spawn(move || unsafe {
                let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), None, 0) {
                    Ok(hook) => hook,
                    Err(error) => {
                        tracing::error!(%error, "keyboard capture is unavailable");
                        return;
                    }
                };
                let _ = tx.send(GetCurrentThreadId());
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {}
                let _ = UnhookWindowsHookEx(hook);
            });
        if let (Ok(thread), Ok(id)) = (thread, rx.recv()) {
            self.thread = Some((id, thread));
        }
    }

    pub fn stop(&mut self) {
        *CAPTURE.lock() = None;
        if let Some((id, thread)) = self.thread.take() {
            // The queue may not exist until the thread first waits for a message.
            while !thread.is_finished()
                && unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_err()
            {
                std::thread::yield_now();
            }
            let _ = thread.join();
        }
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `ShowCursor` keeps a counter per thread, so only real transitions may reach it.
pub fn set_cursor_hidden(hidden: bool) {
    static HIDDEN: AtomicBool = AtomicBool::new(false);
    if HIDDEN.swap(hidden, SeqCst) != hidden {
        unsafe { ShowCursor(!hidden) };
    }
}
