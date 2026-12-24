//! Keeps a paste from inserting something older than the user copied.
//!
//! The Host pastes whatever its clipboard holds. Until it confirms the newest
//! local copy, that is an older one, so the keys of a paste wait here.

use std::time::{Duration, Instant};

use deskpane_protocol::WireMessage;

use super::{
    clipboard::{ClipboardLease, ClipboardSyncController, LocalClipboard, TextTooLarge},
    input::InputSessionController,
};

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
    /// A paste waits for exactly this copy, never for a later one, and only
    /// under the lease generation in which it was pressed.
    waiting: Option<u64>,
}

impl PasteGate {
    fn replace(&mut self, newest: Newest) {
        self.newest = newest;
        self.waiting = None;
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
        let waiting = self.waiting.filter(|_| self.newest == Newest::Unread(count));
        self.replace(Newest::Sending(update_id));
        self.waiting = waiting;
    }

    /// The copy at `count` will not be sent. A waiting paste learns why.
    pub fn refused(&mut self, reason: Undelivered) {
        self.newest = Newest::Undelivered(reason);
    }

    /// The newest copy has no text. A waiting paste was not for it. A new one
    /// takes what the Host has, once `in_flight` has arrived there.
    pub fn nothing_to_send(&mut self, in_flight: Option<String>) {
        self.replace(in_flight.map_or(Newest::Settled, Newest::Sending));
    }

    fn is_sending(&self, update_id: &str) -> bool {
        matches!(&self.newest, Newest::Sending(id) if id == update_id)
    }

    /// The Host refused `update_id` because sync is off there. Its clipboard
    /// then stands alone, unless the user has copied something since.
    pub fn sync_disabled(&mut self, update_id: &str) {
        if self.is_sending(update_id) {
            self.settle();
        }
    }

    /// The Host answered. Only the answer about the newest copy matters.
    pub fn answered(&mut self, update_id: &str, applied: bool) {
        if self.is_sending(update_id) {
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
    pub fn paste(&mut self, generation: u64) -> Paste {
        self.waiting = Some(generation);
        self.outcome().unwrap_or(Paste::Wait)
    }

    /// What became of the waiting paste. `None` if it was for an older copy.
    pub fn outcome(&self) -> Option<Paste> {
        self.waiting.map(|_| match self.newest {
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

/// Decides about the waiting paste. Looks at the clipboard first, because the
/// confirmation of one copy can arrive when the user already made another.
/// Returns that copy as well, to be sent.
pub fn settle(
    input: &mut InputSessionController,
    clip: &mut ClipboardSyncController,
    local: &mut dyn LocalClipboard,
    lease: &ClipboardLease,
    now: Instant,
) -> (Option<Result<WireMessage, TextTooLarge>>, Option<Settled>) {
    let Some(since) = input.paste_waiting_since() else {
        return (None, None);
    };
    let news = lease.permitted().then(|| clip.poll(local)).flatten();
    let waited = now.saturating_duration_since(since);
    let current = clip.paste.waiting.is_some_and(|generation| lease.holds(generation));
    let outcome = clip.paste.outcome().filter(|_| current && waited < LIMIT);
    let settled = match outcome {
        Some(Paste::Now) => Settled::Send(input.release_paste()),
        Some(Paste::Wait) => Settled::Wait(waited),
        refused => {
            input.forget_paste();
            Settled::Refuse(match refused {
                Some(Paste::Refuse(reason)) => reason,
                _ => Undelivered::Failed,
            })
        }
    };
    (news, Some(settled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::ClipboardText;
    use deskpane_protocol::{ClipboardAck, InputEvent, KeyCode, MessageBody};

    /// Stands in for the user's clipboard.
    struct Fake {
        pending: Option<i64>,
        count: i64,
        text: ClipboardText,
    }

    impl LocalClipboard for Fake {
        fn pending(&mut self) -> Option<i64> {
            self.pending
        }
        fn change_count(&mut self) -> i64 {
            self.count
        }
        fn read_text(&mut self) -> ClipboardText {
            self.text.clone()
        }
    }

    struct Session {
        input: InputSessionController,
        clip: ClipboardSyncController,
        local: Fake,
        lease: ClipboardLease,
        now: Instant,
        sent: Vec<String>,
    }

    impl Session {
        fn new() -> Self {
            let mut session = Self {
                input: InputSessionController::default(),
                clip: ClipboardSyncController::new("client".into(), 0),
                local: Fake { pending: None, count: 0, text: ClipboardText::None },
                lease: ClipboardLease::default(),
                now: Instant::now(),
                sent: Vec::new(),
            };
            session.input.set_video_signal_active(true);
            session.input.set_user_control_enabled(true);
            session.input.set_window_focused(true);
            session.connect();
            session
        }

        fn connect(&mut self) {
            self.input.set_host_state(true, true);
            self.clip.set_session_connected(true, true, self.local.count);
            self.lease.update(true, true);
        }

        fn copy(&mut self, text: &str) {
            self.local.pending = None;
            self.local.count += 1;
            self.local.text = ClipboardText::Text(text.into());
        }

        fn note(&mut self, news: Option<Result<WireMessage, TextTooLarge>>) {
            if let Some(Ok(WireMessage { body: MessageBody::ClipboardUpdate(update), .. })) = news {
                self.sent.push(update.update_id);
            }
        }

        fn poll(&mut self) {
            let news = self.clip.poll(&mut self.local);
            self.note(news);
        }

        /// Presses and lets go of Cmd+V.
        fn paste(&mut self) -> Paste {
            self.input.handle_key(KeyCode::MetaLeft, true, false);
            let (mut msgs, is_paste) = self.input.handle_key(KeyCode::KeyV, true, false);
            assert!(is_paste);
            self.poll();
            let paste = self.clip.paste.paste(self.lease.generation());
            if paste != Paste::Now {
                self.input.withhold_paste(&mut msgs, paste == Paste::Wait);
            }
            self.input.handle_key(KeyCode::KeyV, false, false);
            self.input.handle_key(KeyCode::MetaLeft, false, false);
            paste
        }

        fn settle(&mut self) -> Option<Settled> {
            let (news, settled) =
                settle(&mut self.input, &mut self.clip, &mut self.local, &self.lease, self.now);
            self.note(news);
            settled
        }

        /// The Host answers the update that was sent as number `index`.
        fn answer(&mut self, index: usize, applied: bool) -> Option<Settled> {
            let update_id = self.sent[index].clone();
            self.clip.handle_host_ack(&ClipboardAck { update_id, host_seq: 1, applied, reason: None });
            self.settle()
        }

        /// The user copied A and pasted. The Host has not confirmed it.
        fn waiting() -> Self {
            let mut session = Self::new();
            session.copy("A");
            assert_eq!(session.paste(), Paste::Wait);
            assert!(matches!(session.settle(), Some(Settled::Wait(_))));
            session
        }

        /// The old paste is over, and nothing brings it back.
        #[track_caller]
        fn over(&mut self, settled: Option<Settled>) {
            assert!(matches!(settled, Some(Settled::Refuse(_)) | None), "{settled:?}");
            for index in 0..self.sent.len() {
                assert_eq!(self.answer(index, true), None);
            }
        }
    }

    #[test]
    fn an_unchanged_copy_is_pasted_once_when_confirmed() {
        let mut session = Session::waiting();
        let Some(Settled::Send(msgs)) = session.answer(0, true) else { panic!() };
        let presses = msgs.iter().filter(|m| {
            matches!(&m.body, MessageBody::InputEvent(e)
                if matches!(e.event, InputEvent::Key { key: KeyCode::KeyV, pressed: true, .. }))
        });
        assert_eq!((msgs.len(), presses.count()), (4, 1));
        assert_eq!(session.settle(), None);
        assert_eq!(session.answer(0, true), None);
        assert_eq!(session.paste(), Paste::Now, "nothing new since");
    }

    #[test]
    fn a_confirmation_does_not_paste_when_the_user_already_copied_something_else() {
        // B is known, but the change count has not moved.
        let mut session = Session::waiting();
        session.local.pending = Some(2);
        let settled = session.answer(0, true);
        assert_eq!(settled, Some(Settled::Refuse(Undelivered::Failed)));
        // The old shortcut is not for B either.
        session.copy("B");
        session.poll();
        assert_eq!(session.sent.len(), 2);
        session.over(None);

        // B is complete.
        let mut session = Session::waiting();
        session.copy("B");
        let settled = session.answer(0, true);
        assert_eq!(session.sent.len(), 2, "B is sent at once");
        session.over(settled);

        // B cannot be read yet, or is too large.
        for text in [ClipboardText::Busy, ClipboardText::TooLarge] {
            let mut session = Session::waiting();
            session.copy("");
            session.local.text = text;
            let settled = session.answer(0, true);
            session.over(settled);
        }
    }

    #[test]
    fn a_confirmation_does_not_paste_after_access_ended() {
        // Withdrawn, and given again.
        let mut session = Session::waiting();
        session.lease.update(false, true);
        let settled = session.answer(0, true);
        session.over(settled);
        let mut session = Session::waiting();
        session.lease.update(false, true);
        session.lease.update(true, true);
        let settled = session.answer(0, true);
        session.over(settled);
        // The window lost focus, or the user control, for a moment.
        for step in [InputSessionController::set_window_focused, InputSessionController::set_user_control_enabled] {
            let mut session = Session::waiting();
            step(&mut session.input, false);
            step(&mut session.input, true);
            let settled = session.answer(0, true);
            session.over(settled);
        }
        // Another session, to which the answer does not belong.
        let mut session = Session::waiting();
        session.input.set_host_state(false, false);
        session.clip.set_session_connected(false, false, 0);
        session.lease.update(false, true);
        session.connect();
        let settled = session.answer(0, true);
        session.over(settled);
    }

    #[test]
    fn a_paste_that_is_refused_or_late_is_over() {
        let mut session = Session::waiting();
        let settled = session.answer(0, false);
        assert_eq!(settled, Some(Settled::Refuse(Undelivered::Failed)));
        session.over(settled);
        let mut session = Session::waiting();
        session.now = Instant::now() + LIMIT;
        let settled = session.settle();
        session.over(settled);
    }

    #[test]
    fn a_paste_waits_for_a_copy_that_is_still_being_read() {
        let mut session = Session::new();
        session.local.pending = Some(1);
        assert_eq!(session.paste(), Paste::Wait);
        assert!(matches!(session.settle(), Some(Settled::Wait(_))));
        session.copy("A");
        assert!(matches!(session.settle(), Some(Settled::Wait(_))));
        assert!(matches!(session.answer(0, true), Some(Settled::Send(_))));
        session.over(None);
    }
}
