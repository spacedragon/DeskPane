//! Clipboard relay between an authenticated control session and the user's
//! desktop. No clipboard APIs or windows are needed in the SYSTEM process.
use deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES;
use std::{sync::Mutex, time::Duration};
use tokio::sync::{broadcast, oneshot};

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
}

pub struct ServiceClipboard {
    state: Mutex<State>,
    ordinary: fn() -> bool,
    changes: broadcast::Sender<(u64, String)>,
}

impl ServiceClipboard {
    pub fn new(allowed: bool, ordinary: fn() -> bool) -> Self {
        Self {
            state: Mutex::new(State {
                allowed,
                ..Default::default()
            }),
            ordinary,
            changes: broadcast::channel(8).0,
        }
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
    pub fn requested(&self, requested: bool) {
        self.change(|s| s.requested = requested);
    }
    pub fn allowed(&self) -> bool {
        self.state.lock().unwrap().allowed
    }

    /// Zero means the user process must not access the clipboard. Every
    /// subscription starts with a fresh baseline, never a clipboard dump.
    pub fn generation(&self) -> u64 {
        let s = self.state.lock().unwrap();
        if s.allowed && s.requested && (self.ordinary)() {
            s.generation
        } else {
            0
        }
    }

    pub async fn write(&self, text: &str) -> Result<(), String> {
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES || text.contains('\0') {
            return Err("invalid clipboard text".into());
        }
        let (result, ack) = oneshot::channel();
        {
            let mut state = self.state.lock().unwrap();
            if !state.allowed || !state.requested || !(self.ordinary)() {
                return Err("clipboard unavailable on this desktop".into());
            }
            state.pending = Some(Write {
                text: text.into(),
                result,
            });
        }
        if matches!(
            tokio::time::timeout(Duration::from_millis(650), ack).await,
            Ok(Ok(true))
        ) {
            Ok(())
        } else {
            Err("clipboard helper unavailable".into())
        }
    }

    pub fn take_write(&self) -> Option<Write> {
        let mut state = self.state.lock().unwrap();
        let next = state.pending.take()?;
        (state.allowed && state.requested && !next.result.is_closed() && (self.ordinary)())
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
        relay.publish(relay.generation(), "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1));
        relay.allow(false);
        assert!(relay.write("disabled").await.is_err());
        assert!(rx.try_recv().is_err());
    }
}
