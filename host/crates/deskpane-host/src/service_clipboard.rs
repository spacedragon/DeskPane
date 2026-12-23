//! Clipboard relay between an authenticated control session and the user's
//! desktop. No clipboard APIs or windows are needed in the SYSTEM process.
use deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, oneshot, Notify};

/// Maximum silence before a service-mode interactive clipboard helper is treated
/// as unavailable (e.g. tray exited or user signed out).
pub const HELPER_LIVENESS_TIMEOUT: Duration = Duration::from_secs(2);

const RELAY_BITS: u64 = u32::MAX as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceClipboardStatus {
    Active,
    BlockedByHost,
    NotRequested,
    SecureDesktop,
    HelperUnavailable,
}

pub struct Write {
    pub text: String,
    pub result: oneshot::Sender<bool>,
}

#[derive(Default)]
struct State {
    allowed: bool,
    requested: bool,
    generation: u64,
    pending: Option<Write>,
    last_helper_seen: Option<Instant>,
}

pub struct ServiceClipboard {
    state: Mutex<State>,
    ordinary: fn() -> bool,
    requires_helper: bool,
    filters_self_writes: bool,
    changes: broadcast::Sender<(u64, String)>,
    write_notify: Notify,
}

impl ServiceClipboard {
    pub fn new(allowed: bool, ordinary: fn() -> bool) -> Self {
        Self::with_helper_tracking(allowed, ordinary, false, false)
    }

    /// Creates a service-mode clipboard relay that tracks liveness of the
    /// interactive user helper process polling `Channel::Clipboard`.
    /// The helper filters its own writes via `GetClipboardOwner()` and sequence numbers.
    pub fn new_service(allowed: bool, ordinary: fn() -> bool) -> Self {
        Self::with_helper_tracking(allowed, ordinary, true, true)
    }

    pub fn with_self_write_filter(mut self, filters: bool) -> Self {
        self.filters_self_writes = filters;
        self
    }

    pub fn filters_self_writes(&self) -> bool {
        self.filters_self_writes
    }

    fn with_helper_tracking(
        allowed: bool,
        ordinary: fn() -> bool,
        requires_helper: bool,
        filters_self_writes: bool,
    ) -> Self {
        Self {
            state: Mutex::new(State {
                allowed,
                ..Default::default()
            }),
            ordinary,
            requires_helper,
            filters_self_writes,
            changes: broadcast::channel(32).0,
            write_notify: Notify::new(),
        }
    }

    fn helper_alive(&self, state: &State) -> bool {
        !self.requires_helper
            || state
                .last_helper_seen
                .is_some_and(|at| at.elapsed() < HELPER_LIVENESS_TIMEOUT)
    }

    fn change(&self, update: impl FnOnce(&mut State)) {
        let mut state = self.state.lock().unwrap();
        update(&mut state);
        state.generation = state.generation.wrapping_add(1).max(1);
        state.pending = None;
    }

    pub fn allow(&self, allowed: bool) {
        self.change(|s| s.allowed = allowed);
    }

    /// Voids captured text and a write that the helper has not taken yet.
    pub(crate) fn retire(&self) {
        self.change(|_| {});
    }

    pub fn requested(&self, requested: bool) {
        let mut state = self.state.lock().unwrap();
        if state.requested == requested {
            return;
        }
        state.requested = requested;
        state.generation = state.generation.wrapping_add(1).max(1);
        state.pending = None;
    }

    pub fn allowed(&self) -> bool {
        self.state.lock().unwrap().allowed
    }

    /// Records a poll/heartbeat from the interactive user clipboard helper.
    pub fn note_helper_seen(&self) {
        self.state.lock().unwrap().last_helper_seen = Some(Instant::now());
    }

    /// Clears helper liveness (used by tests or when the user session ends).
    pub fn clear_helper_seen(&self) {
        self.state.lock().unwrap().last_helper_seen = None;
    }

    pub fn helper_connected(&self) -> bool {
        let state = self.state.lock().unwrap();
        self.helper_alive(&state)
    }

    /// Whether the Host desktop and helper can currently sync clipboard text
    /// once a controlling session requests it (used for `Welcome.clipboard_enabled`).
    pub fn available_for_welcome(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.allowed && (self.ordinary)() && self.helper_alive(&state)
    }

    pub fn status(&self) -> ServiceClipboardStatus {
        let s = self.state.lock().unwrap();
        if !s.allowed {
            ServiceClipboardStatus::BlockedByHost
        } else if !s.requested {
            ServiceClipboardStatus::NotRequested
        } else if !(self.ordinary)() {
            ServiceClipboardStatus::SecureDesktop
        } else if !self.helper_alive(&s) {
            ServiceClipboardStatus::HelperUnavailable
        } else {
            ServiceClipboardStatus::Active
        }
    }

    /// Zero means the user process must not access the clipboard. Every
    /// subscription starts with a fresh baseline, never a clipboard dump.
    pub fn generation(&self) -> u64 {
        let s = self.state.lock().unwrap();
        if s.allowed && s.requested && (self.ordinary)() && self.helper_alive(&s) {
            s.generation
        } else {
            0
        }
    }

    /// Combines the policy epoch with the generation of this relay, zero if it is off.
    pub(crate) fn stamp(&self, epoch: u64) -> u64 {
        match self.generation() {
            0 => 0,
            generation => (epoch << 32) | (generation & RELAY_BITS),
        }
    }

    /// Whether the relay is still in the generation that `stamp` recorded.
    pub(crate) fn covers(&self, stamp: u64) -> bool {
        let generation = self.generation();
        generation != 0 && generation & RELAY_BITS == stamp & RELAY_BITS
    }

    /// Wakes a local or pipe clipboard helper as soon as a remote write is queued.
    pub async fn wait_for_write_signal(&self) {
        self.write_notify.notified().await;
    }

    pub async fn write(&self, text: &str) -> Result<(), String> {
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Err("payload_too_large".into());
        }
        if text.contains('\0') {
            return Err("invalid_clipboard_text".into());
        }
        let (result, ack) = oneshot::channel();
        {
            let mut state = self.state.lock().unwrap();
            if !state.allowed {
                return Err("clipboard_blocked_by_host".into());
            }
            if !state.requested {
                return Err("clipboard_sync_disabled".into());
            }
            if !(self.ordinary)() {
                return Err("clipboard_secure_desktop".into());
            }
            if !self.helper_alive(&state) {
                return Err("clipboard_helper_unavailable".into());
            }
            state.pending = Some(Write {
                text: text.into(),
                result,
            });
        }
        self.write_notify.notify_one();
        match tokio::time::timeout(Duration::from_millis(650), ack).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err("clipboard_write_failed".into()),
            _ => Err("clipboard_helper_unavailable".into()),
        }
    }

    pub fn take_write(&self) -> Option<Write> {
        let mut state = self.state.lock().unwrap();
        let next = state.pending.take()?;
        (state.allowed
            && state.requested
            && !next.result.is_closed()
            && (self.ordinary)()
            && self.helper_alive(&state))
        .then_some(next)
    }

    pub fn publish(&self, generation: u64, text: String) {
        if generation != 0
            && text.len() <= MAX_CLIPBOARD_TEXT_BYTES
            && !text.contains('\0')
            && generation == self.generation()
        {
            let _ = self.changes.send((generation, text));
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(u64, String)> {
        self.changes.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    #[tokio::test]
    async fn rejects_secure_desktop_stale_sessions_and_local_opt_out() {
        static DEFAULT: AtomicBool = AtomicBool::new(true);
        let relay = Arc::new(ServiceClipboard::new(true, || {
            DEFAULT.load(Ordering::SeqCst)
        }));
        let mut rx = relay.subscribe();
        assert_eq!(relay.generation(), 0);
        relay.requested(true);
        let id = relay.generation();
        assert_ne!(id, 0);
        relay.publish(id, "本地".into());
        assert_eq!(rx.recv().await.unwrap(), (id, "本地".into()));
        let copy = relay.clone();
        let task = tokio::spawn(async move { copy.write("remote").await });
        tokio::task::yield_now().await;
        let write = relay.take_write().unwrap();
        assert_eq!(write.text, "remote");
        write.result.send(true).unwrap();
        assert!(task.await.unwrap().is_ok());
        DEFAULT.store(false, Ordering::SeqCst);
        assert_eq!(relay.generation(), 0);
        relay.publish(id, "private".into());
        assert!(relay.write("private").await.is_err());
        DEFAULT.store(true, Ordering::SeqCst);
        relay.requested(false);
        relay.requested(true);
        relay.publish(id, "stale".into());
        // Quotes double in JSON, but the relay has no frames of its own to fit.
        let dense = "\"".repeat(MAX_CLIPBOARD_TEXT_BYTES);
        relay.publish(relay.generation(), dense.clone());
        assert_eq!(rx.try_recv().unwrap().1, dense);
        relay.publish(relay.generation(), "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1));
        relay.allow(false);
        assert!(relay.write("disabled").await.is_err());
        assert!(rx.try_recv().is_err());
    }
}
