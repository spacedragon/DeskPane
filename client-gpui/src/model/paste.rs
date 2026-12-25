//! Keeps a paste from inserting something older than the user copied.
//!
//! The Host pastes whatever its clipboard holds. Until it confirms the newest
//! local copy, that is an older one, so the keys of a paste wait here.

use std::time::{Duration, Instant};

use deskpane_protocol::WireMessage;

use super::{
    clipboard::{ClipboardLease, ClipboardSyncController, LocalClipboard, News},
    input::InputSessionController,
};

/// A paste that appears long after the shortcut surprises.
const LIMIT: Duration = Duration::from_secs(20);

/// Why the newest local copy never reached the Host's clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undelivered {
    TooLarge,
    ImageTooLarge,
    /// The Host could not take it, or it could not be read here.
    Failed,
    /// Text stays off for this connection, and nothing else took the copy to
    /// the Host. The user hears of it once per copy. Pasting again then takes
    /// what the Host has.
    TextStopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paste {
    Now,
    Wait,
    Refuse(Undelivered),
}

/// Which copy is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    At(i64),
    /// Made, if at all, while nobody counted.
    Unknown,
}

/// How far the newest copy got.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// The Host has it, or nothing was copied that it could have.
    #[default]
    Settled,
    /// It cannot be read yet.
    Unread,
    /// `in_flight` is the copy itself, or an earlier one if this one has
    /// nothing to share.
    Sending,
    /// Files, of which the Host heard. See `offer` about its answer.
    Offered,
    Undelivered {
        reason: Undelivered,
        /// This was no text, so that text stopped does not explain it.
        firm: bool,
    },
}

/// An update that the Host has not answered yet.
#[derive(Debug)]
struct InFlight {
    id: String,
    image: bool,
}

/// Files that the Host was told about.
#[derive(Debug)]
struct Offer {
    id: String,
    taken: bool,
}

/// All that is known about the newest copy and whether the Host has it. What
/// a paste does follows from this alone, see `outcome`.
///
/// A copy that is not delivered stays so while permissions, connections and
/// Hosts come and go. Only a newer copy of the user ends it, or the Host: it
/// confirms this one, or copies something newer itself.
#[derive(Debug)]
pub struct PasteGate {
    which: Which,
    delivery: Delivery,
    /// The user heard on this connection that text stopped, and that this
    /// very copy stays here.
    told: bool,
    offer: Option<Offer>,
    in_flight: Option<InFlight>,
    /// Text stays off for this connection.
    text_stopped: bool,
    /// Sync is off, so that the clipboards stand alone.
    apart: bool,
    /// A paste waits for exactly this copy, never for a later one, and only
    /// under the lease generation in which it was pressed.
    waiting: Option<u64>,
}

impl Default for PasteGate {
    fn default() -> Self {
        Self {
            which: Which::Unknown,
            delivery: Delivery::Settled,
            told: false,
            offer: None,
            in_flight: None,
            text_stopped: false,
            apart: false,
            waiting: None,
        }
    }
}

impl PasteGate {
    /// Another copy, or another turn for this one. No paste waited for it,
    /// unless it could not be read until now.
    fn begin(&mut self, count: i64, delivery: Delivery) {
        let which = Which::At(count);
        let same = self.which == which;
        self.waiting.take_if(|_| !(same && self.delivery == Delivery::Unread));
        self.told &= same;
        self.offer = None;
        (self.which, self.delivery) = (which, delivery);
    }

    /// This copy will not arrive. The first reason is the one that counts.
    fn undeliver(&mut self, reason: Undelivered, firm: bool) {
        if !matches!(self.delivery, Delivery::Undelivered { .. }) {
            self.delivery = Delivery::Undelivered { reason, firm };
        }
    }

    pub fn is_unread(&self) -> bool {
        self.delivery == Delivery::Unread
    }

    /// The Host heard of the files that were copied at `count`.
    pub(super) fn is_offered(&self, count: i64) -> bool {
        self.delivery == Delivery::Offered && self.which == Which::At(count)
    }

    pub(super) fn in_flight(&self) -> Option<&str> {
        self.in_flight.as_ref().map(|update| update.id.as_str())
    }

    /// The copy at `count` cannot be read yet.
    pub fn unread(&mut self, count: i64) {
        self.begin(count, Delivery::Unread);
    }

    /// The copy at `count` is on its way as `update_id`.
    pub fn sending(&mut self, count: i64, update_id: String, image: bool) {
        self.begin(count, Delivery::Sending);
        self.in_flight = Some(InFlight { id: update_id, image });
    }

    /// Only sending() for the exact unread change count preserves the
    /// original wait. A later copy clears it, even under the same lease.
    pub(crate) fn waiting_update(&self, generation: u64) -> Option<&str> {
        self.in_flight().filter(|_| self.delivery == Delivery::Sending && self.waiting == Some(generation))
    }

    /// The copy at `count` stays here, because text stopped. Only a paste
    /// that waited for this very copy hears of it. The next one asks again.
    pub fn stopped(&mut self, count: i64) {
        self.begin(count, Delivery::Undelivered { reason: Undelivered::TextStopped, firm: false });
    }

    /// The Host hears of the files that were copied at `count` as `id`. This
    /// matters only while text is locked, since the next look at the clipboard
    /// settles such a copy otherwise.
    pub fn offered(&mut self, count: i64, id: String) {
        if !self.text_stopped {
            return;
        }
        self.begin(count, Delivery::Offered);
        self.offer = Some(Offer { id, taken: false });
    }

    /// The Host answered about files. Older Hosts withdraw all of them with an
    /// answer that names none.
    pub fn files_answered(&mut self, id: &str, taken: bool) {
        let Some(offer) = self.offer.as_mut().filter(|offer| offer.id == id || (id.is_empty() && !taken)) else {
            return;
        };
        if taken {
            offer.taken = true;
            self.delivery = Delivery::Offered;
        } else {
            self.offer = None;
            self.undeliver(Undelivered::TextStopped, false);
        }
    }

    /// The copy at `count` will not be sent. A waiting paste learns why, even
    /// if it was for an earlier one.
    pub fn refused(&mut self, count: i64, reason: Undelivered, firm: bool) {
        let waiting = self.waiting;
        self.begin(count, Delivery::Undelivered { reason, firm });
        self.waiting = waiting;
    }

    /// The unread copy never became readable. Nobody knows what it was, or
    /// whether there was one, so the next copy may get the same count.
    pub fn given_up(&mut self) {
        if self.is_unread() {
            self.undeliver(Undelivered::Failed, false);
            self.which = Which::Unknown;
        }
    }

    /// The newest copy has nothing to share. A waiting paste was not for it. A
    /// new one takes what the Host has, once an earlier copy has arrived there.
    pub fn nothing_to_send(&mut self, count: i64) {
        let earlier = self.in_flight.is_some();
        self.begin(count, if earlier { Delivery::Sending } else { Delivery::Settled });
        self.waiting = None;
    }

    /// Takes the update that the Host answered, or that never gets there.
    fn landed(&mut self, update_id: &str) -> Option<InFlight> {
        self.in_flight.take_if(|update| update.id == update_id)
    }

    /// `update_id` will not arrive. Only the newest copy matters.
    pub fn failed(&mut self, update_id: &str, reason: Undelivered) {
        if let Some(update) = self.landed(update_id) && self.delivery == Delivery::Sending {
            self.undeliver(reason, update.image);
        }
    }

    /// Nobody knows any more what the Host has.
    pub fn withdrawn(&mut self) {
        let image = self.in_flight.take().is_some_and(|update| update.image);
        self.offer = None;
        self.undeliver(Undelivered::Failed, image && self.delivery == Delivery::Sending);
    }

    /// The Host refused `update_id` because sync is off there. Its clipboard
    /// then stands alone, unless the user has copied something since.
    pub fn sync_disabled(&mut self, update_id: &str) {
        if self.landed(update_id).is_some() && self.delivery == Delivery::Sending {
            self.settle();
        }
    }

    /// The Host copied something newer before it heard of `update_id`. A new
    /// paste is for that. One that waits was not, and the next look refuses it.
    pub fn superseded(&mut self, update_id: &str) {
        if self.landed(update_id).is_some() && self.delivery == Delivery::Sending {
            self.settle();
        }
    }

    /// The Host answered. Only the answer about the newest copy matters.
    /// Returns whether it was about the last update.
    pub fn answered(&mut self, update_id: &str, applied: bool) -> bool {
        if !applied {
            let known = self.in_flight() == Some(update_id);
            self.failed(update_id, Undelivered::Failed);
            return known;
        }
        let known = self.landed(update_id).is_some();
        if known && self.delivery == Delivery::Sending {
            self.delivery = Delivery::Settled;
        }
        known
    }

    /// The Host has something newer, or its clipboard is none of our business.
    pub fn settle(&mut self) {
        self.delivery = Delivery::Settled;
        (self.told, self.offer, self.waiting) = (false, None, None);
    }

    /// Access ended. What was not done by then never will be. Only an update
    /// can still be `on_its_way`, since it leaves under a grant of its own.
    pub(super) fn interrupted(&mut self, on_its_way: bool) {
        match self.delivery {
            Delivery::Unread => self.undeliver(Undelivered::Failed, false),
            Delivery::Sending if !on_its_way => {
                self.undeliver(Undelivered::Failed, self.in_flight.as_ref().is_some_and(|update| update.image));
            }
            // An answer can still make up for this.
            Delivery::Offered if self.offer.as_ref().is_some_and(|offer| !offer.taken) => {
                self.undeliver(Undelivered::Failed, false);
            }
            _ => {}
        }
    }

    /// The user may have copied something without us, at `count` if anyone
    /// counted. Unless that is `certain`, a reason from before still stands.
    pub(super) fn missed(&mut self, count: Option<i64>, certain: bool) {
        self.interrupted(false);
        if certain || !matches!(self.delivery, Delivery::Undelivered { .. }) {
            self.delivery = Delivery::Undelivered { reason: Undelivered::Failed, firm: false };
        }
        self.which = count.map_or(Which::Unknown, Which::At);
        (self.told, self.offer) = (false, None);
    }

    /// Like `missed`, before a paste while nobody counts. Asks again only
    /// after `may_have_copied`. A Host that takes nothing but text gets no
    /// image either, so one that failed earlier must not hold up every paste.
    pub(super) fn missed_uncounted(&mut self, only_text: bool) {
        if self.which != Which::Unknown || !matches!(self.delivery, Delivery::Undelivered { .. }) {
            self.missed(None, false);
        }
        if let Delivery::Undelivered { firm, .. } = &mut self.delivery {
            *firm &= !only_text;
        }
    }

    /// The user was elsewhere. If nobody counts, that could be another copy.
    pub(super) fn may_have_copied(&mut self) {
        self.told &= self.which != Which::Unknown;
    }

    /// Text stays off until the next connection.
    pub(super) fn text_stopped(&mut self) {
        self.text_stopped = true;
    }

    /// Whether the clipboards stand alone. Ends every wait.
    pub(super) fn set_apart(&mut self, apart: bool) {
        self.apart = apart;
        self.waiting = None;
        if apart {
            self.in_flight = None;
        }
    }

    /// A connection starts or ends. Only the newest copy itself stays known.
    pub(super) fn reconnected(&mut self) {
        self.interrupted(false);
        (self.told, self.text_stopped, self.in_flight, self.waiting) = (false, false, None, None);
        self.offer.take_if(|offer| !offer.taken);
    }

    /// The user pasted.
    pub fn paste(&mut self, generation: u64) -> Paste {
        self.waiting = Some(generation);
        let paste = self.outcome().unwrap_or(Paste::Wait);
        self.tell(paste);
        paste
    }

    /// The user hears now why nothing was pasted. That text stopped is said
    /// once for each copy.
    fn tell(&mut self, paste: Paste) {
        if paste == Paste::Refuse(Undelivered::TextStopped) {
            (self.told, self.waiting) = (true, None);
        }
    }

    /// What became of the waiting paste. `None` if it was for an older copy.
    pub fn outcome(&self) -> Option<Paste> {
        self.waiting?;
        let refused = match self.delivery {
            _ if self.apart => return Some(Paste::Now),
            Delivery::Settled => return Some(Paste::Now),
            Delivery::Unread | Delivery::Sending => return Some(Paste::Wait),
            Delivery::Offered => None,
            Delivery::Undelivered { firm: false, .. } if self.text_stopped => {
                (!self.told).then_some(Undelivered::TextStopped)
            }
            // The connection that this was about is gone.
            Delivery::Undelivered { reason: Undelivered::TextStopped, .. } => Some(Undelivered::Failed),
            Delivery::Undelivered { reason, .. } => Some(reason),
        };
        Some(match refused {
            Some(reason) => Paste::Refuse(reason),
            // What the Host has, once an earlier copy has arrived there.
            None if self.in_flight.is_some() => Paste::Wait,
            None => Paste::Now,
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
) -> (Option<News>, Option<Settled>) {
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
            if let Some(refused) = refused {
                clip.paste.tell(refused);
            }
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
            #[cfg(target_os = "macos")]
            crate::bridge::NativeBridge::isolate_test_process();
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

        fn note(&mut self, news: Option<News>) {
            match news {
                Some(News::Text(Ok(WireMessage { body: MessageBody::ClipboardUpdate(update), .. }))) => {
                    self.sent.push(update.update_id);
                }
                Some(News::Image { update_id, .. }) => self.sent.push(update_id),
                _ => {}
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
