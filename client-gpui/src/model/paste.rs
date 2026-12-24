//! Keeps a paste from inserting something older than the user copied.
//!
//! The Host pastes whatever its clipboard holds. Until it confirms the newest
//! local copy, that is an older one, so the keys of a paste wait here.

use std::time::{Duration, Instant};

use deskpane_protocol::WireMessage;

use super::input::InputSessionController;

/// A paste that appears long after the shortcut surprises.
const LIMIT: Duration = Duration::from_secs(20);

/// Why the newest local copy never reached the Host's clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undelivered {
    TooLarge,
    /// The Host could not take it, or it could not be read here.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paste {
    Now,
    Wait,
    Refuse(Undelivered),
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Newest {
    /// The Host has it, or nothing was copied that it could have.
    #[default]
    Settled,
    /// Something was copied that cannot be read yet.
    Unread(i64),
    Sending(String),
    Undelivered(Undelivered),
}

#[derive(Debug, Default)]
pub struct PasteGate {
    newest: Newest,
    /// A paste waits for exactly this copy, never for a later one.
    waiting: bool,
}

impl PasteGate {
    fn replace(&mut self, newest: Newest) {
        self.newest = newest;
        self.waiting = false;
    }

    pub fn is_unread(&self) -> bool {
        matches!(self.newest, Newest::Unread(_))
    }

    /// The copy at `count` cannot be read yet.
    pub fn unread(&mut self, count: i64) {
        if self.newest != Newest::Unread(count) {
            self.replace(Newest::Unread(count));
        }
    }

    /// The copy at `count` is on its way as `update_id`.
    pub fn sending(&mut self, count: i64, update_id: String) {
        let waiting = self.waiting && self.newest == Newest::Unread(count);
        self.replace(Newest::Sending(update_id));
        self.waiting = waiting;
    }

    /// The copy at `count` will not be sent. A waiting paste learns why.
    pub fn refused(&mut self, reason: Undelivered) {
        self.newest = Newest::Undelivered(reason);
    }

    /// What was unreadable turned out to have nothing for the Host.
    pub fn nothing_to_send(&mut self) {
        if self.is_unread() {
            self.newest = Newest::Settled;
        }
    }

    /// The Host answered. Only the answer about the newest copy matters.
    pub fn answered(&mut self, update_id: &str, applied: bool) {
        if matches!(&self.newest, Newest::Sending(id) if id == update_id) {
            self.newest = if applied {
                Newest::Settled
            } else {
                Newest::Undelivered(Undelivered::Failed)
            };
        }
    }

    /// The Host has something newer, or its clipboard is none of our business.
    pub fn settle(&mut self) {
        self.replace(Newest::Settled);
    }

    /// The user pasted.
    pub fn paste(&mut self) -> Paste {
        self.waiting = true;
        self.outcome().unwrap_or(Paste::Wait)
    }

    /// What became of the waiting paste. `None` if it was for an older copy.
    pub fn outcome(&self) -> Option<Paste> {
        self.waiting.then_some(match self.newest {
            Newest::Settled => Paste::Now,
            Newest::Unread(_) | Newest::Sending(_) => Paste::Wait,
            Newest::Undelivered(reason) => Paste::Refuse(reason),
        })
    }
}

/// What to do about a paste that waits.
#[derive(Debug, PartialEq)]
pub enum Settled {
    /// These keys, exactly once.
    Send(Vec<WireMessage>),
    Wait(Duration),
    Refuse(Undelivered),
}

/// Call after everything that can change the answer, and now and then.
pub fn settle(
    input: &mut InputSessionController,
    gate: &PasteGate,
    permitted: bool,
    now: Instant,
) -> Option<Settled> {
    let waited = now.saturating_duration_since(input.paste_waiting_since()?);
    let outcome = gate.outcome().filter(|_| permitted && waited < LIMIT);
    match outcome {
        Some(Paste::Now) => return Some(Settled::Send(input.release_paste())),
        Some(Paste::Wait) => return Some(Settled::Wait(waited)),
        _ => input.forget_paste(),
    }
    Some(Settled::Refuse(match outcome {
        Some(Paste::Refuse(reason)) => reason,
        _ => Undelivered::Failed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_protocol::{InputEvent, KeyCode, MessageBody};

    /// The user copied something and pressed and let go of Cmd+V. `end` is
    /// what happens then.
    fn after(end: impl FnOnce(&mut PasteGate, &mut InputSessionController)) -> Vec<Option<Settled>> {
        let mut input = InputSessionController::default();
        input.set_host_state(true, true);
        input.set_video_signal_active(true);
        input.set_user_control_enabled(true);
        input.set_window_focused(true);
        let mut gate = PasteGate::default();
        gate.unread(2);
        input.handle_key(KeyCode::MetaLeft, true, false);
        let (mut msgs, is_paste) = input.handle_key(KeyCode::KeyV, true, false);
        assert!(is_paste && gate.paste() == Paste::Wait);
        input.withhold_paste(&mut msgs, true);
        input.handle_key(KeyCode::KeyV, false, false);
        input.handle_key(KeyCode::MetaLeft, false, false);
        let now = Instant::now();
        assert!(matches!(settle(&mut input, &gate, true, now), Some(Settled::Wait(_))));
        end(&mut gate, &mut input);
        (0..3).map(|_| settle(&mut input, &gate, true, now)).collect()
    }

    #[test]
    fn a_paste_is_sent_once_when_its_copy_is_confirmed_and_never_otherwise() {
        let sent = after(|gate, _| {
            gate.sending(2, "new".into());
            gate.answered("old", true);
            gate.answered("new", true);
        });
        let [Some(Settled::Send(msgs)), None, None] = &sent[..] else { panic!("{sent:?}") };
        let presses = msgs.iter().filter(|m| {
            matches!(&m.body, MessageBody::InputEvent(e)
                if matches!(e.event, InputEvent::Key { key: KeyCode::KeyV, pressed: true, .. }))
        });
        assert_eq!((msgs.len(), presses.count()), (4, 1));

        let refused = |reason| vec![Some(Settled::Refuse(reason)), None, None];
        assert_eq!(after(|gate, _| gate.refused(Undelivered::TooLarge)), refused(Undelivered::TooLarge));
        let rejected = after(|gate, _| {
            gate.sending(2, "new".into());
            gate.answered("new", false);
        });
        assert_eq!(rejected, refused(Undelivered::Failed));
        let replaced = after(|gate, _| {
            gate.sending(3, "newer".into());
            gate.answered("newer", true);
        });
        assert_eq!(replaced, refused(Undelivered::Failed));
        // Control was withdrawn and given again.
        let revoked = after(|gate, input| {
            input.set_host_state(true, false);
            input.set_host_state(true, true);
            gate.sending(2, "new".into());
            gate.answered("new", true);
        });
        assert_eq!(revoked, [None, None, None]);
    }

    #[test]
    fn a_confirmation_after_the_time_limit_sends_nothing() {
        let sent = after(|gate, input| {
            let late = Instant::now() + LIMIT;
            assert_eq!(settle(input, gate, true, late), Some(Settled::Refuse(Undelivered::Failed)));
            gate.sending(2, "new".into());
            gate.answered("new", true);
        });
        assert_eq!(sent, [None, None, None]);
        let sent = after(|gate, input| {
            gate.sending(2, "new".into());
            gate.answered("new", true);
            assert!(matches!(settle(input, gate, false, Instant::now()), Some(Settled::Refuse(_))));
        });
        assert_eq!(sent, [None, None, None]);
    }
}
