//! Pairing with a one-time code, temporary visits, and the question who has
//! the desktop. The key and token of a visit are only in memory: here and in
//! its transport. They are dropped as soon as the visit is over.
#[cfg(test)]
mod tests;

use deskpane_code::{Attempt, Purpose};
use deskpane_i18n as tr;
use gpui_kit::{Context, EventEmitter};
use zeroize::Zeroizing;

use super::*;
use crate::{
    model::store::{DevicePreferences, is_visit},
    transport::{
        HostTransport,
        client::Refusal,
        code::{Failure, Granted, Plan, Request, Unconfirmed},
    },
    model::pending::{Pending, PendingStore, Place, supersede},
};

/// How long the Host lets a visitor return.
const LIFE: Duration = Duration::from_secs(5 * 60);
/// After a lost network the Host may take a visitor's own last connection for
/// somebody else, but only until its heartbeat ends (6 seconds). An automatic
/// reconnect tries again every second for this long.
const OWN_CONNECTION: Duration = Duration::from_secs(12);
/// How long the Host can repeat the result of an attempt.
const RESULT: Duration = Duration::from_secs(15 * 60);

/// By both clocks, because on some systems the first one stands still while the
/// computer sleeps.
type Moment = (Instant, SystemTime);

/// The time that automatic reconnects go by. Tests can stop it.
#[derive(Default)]
pub(super) struct RetryClock {
    #[cfg(test)]
    stopped: Option<Moment>,
}

impl RetryClock {
    fn moment(&self) -> Moment {
        #[cfg(test)]
        if let Some(at) = self.stopped {
            return at;
        }
        (Instant::now(), SystemTime::now())
    }

    pub(super) fn now(&self) -> Instant {
        self.moment().0
    }

    pub(super) fn since(&self, at: Instant) -> Duration {
        self.now().saturating_duration_since(at)
    }

    fn waited(&self, (at, wall): Moment) -> Duration {
        let now = self.moment();
        let asleep = now.1.duration_since(wall).unwrap_or_default();
        now.0.saturating_duration_since(at).max(asleep)
    }
}

/// An exchange with a code has ended.
pub struct CodeAnswered {
    /// The desktop opens now, so the dialog is no longer needed.
    pub opening: bool,
}
impl EventEmitter<CodeAnswered> for AppController {}

/// Something else ended what the pairing dialog shows.
#[derive(Clone, Copy)]
pub enum DialogOver {
    /// The main window was closed and only hidden. It opens without a dialog.
    WindowHidden,
    /// The Host no longer keeps the result of some attempt.
    AttemptExpired,
}
impl EventEmitter<DialogOver> for AppController {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stopped {
    /// Not opened yet, closed here, or the network failed.
    Left,
    InUse,
    TakenOver,
}

pub(super) struct Visit {
    record: PairedHostRecord,
    /// Holds the key. `None` once the visit is over.
    transport: Option<Arc<dyn HostTransport>>,
    /// Since when it has no connection, by both clocks. Sleep counts, and
    /// turning the clock back gains nothing.
    left: Option<(Instant, SystemTime)>,
    stopped: Stopped,
    /// When the Host first told an automatic reconnect that it is in use. All
    /// automatic reconnects end `OWN_CONNECTION` later, whatever happens then.
    busy_since: Option<Moment>,
    opened: bool,
    problem: Option<String>,
    /// Everything that its end needs has been done.
    released: bool,
}

impl Visit {
    fn remaining(&self) -> Duration {
        match self.left {
            _ if self.transport.is_none() => Duration::ZERO,
            None => LIFE,
            Some((at, wall)) => {
                LIFE.saturating_sub(at.elapsed().max(wall.elapsed().unwrap_or_default()))
            }
        }
    }

    fn close(&mut self) {
        self.transport = None;
        self.record.auth_token = String::new();
        self.problem = None;
    }
}

/// A visitor who has the desktop that the user wanted to open.
pub(super) struct Guest {
    /// The connection that the Host refused. A click answers only this one.
    request: u64,
    host_id: String,
    name: String,
    control: ControlState,
}

/// What the user hears after the Host refused.
pub(super) enum Refused {
    /// A panel explains it.
    Shown,
    Text(&'static str),
    AsSent,
}

/// Stands in place of a desktop that somebody else has, or that was left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) enum Panel {
    /// Names the Host too, because the window may show another one by now.
    TakeOver { host: String, name: String, request: u64 },
    Visit {
        title: String,
        text: String,
        problem: Option<String>,
        over: bool,
        /// It still reconnects by itself, and the user can stop that.
        waiting: bool,
    },
}

fn clock(left: Duration) -> String {
    format!("{}:{:02}", left.as_secs() / 60, left.as_secs() % 60)
}

/// The most recent attempt of each Host whose result never arrived.
#[derive(Default)]
pub(super) struct Unfinished {
    /// Temporary attempts exist only here.
    memory: Vec<(SystemTime, Unconfirmed)>,
    /// What was last read from the disk, newest first.
    saved: Vec<Pending>,
    /// Long-term attempts that ended here. What is read from the disk may be
    /// from before that.
    over: HashSet<Attempt>,
    /// Counts what was read. An older one can arrive last.
    revision: u64,
    list: Vec<Unconfirmed>,
    /// Time that has passed for these attempts only.
    #[cfg(test)]
    ahead: Duration,
}

impl Unfinished {
    fn now(&self) -> SystemTime {
        let now = SystemTime::now();
        #[cfg(test)]
        let now = now + self.ahead;
        now
    }

    fn drop_attempt(&mut self, attempt: &Attempt) {
        self.memory.retain(|(_, lost)| lost.attempt != *attempt);
        self.over.insert(*attempt);
    }

    fn next_revision(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    /// Takes what was read from the disk, unless something newer is known.
    fn read(&mut self, revision: u64, saved: Vec<Pending>) {
        if revision == self.revision {
            self.saved = saved;
            self.refresh();
        }
    }

    /// Hides what is over at once. The disk follows.
    fn paired(&mut self, host: &str, attempt: Option<&Attempt>) {
        supersede(&mut self.saved, host, attempt);
        self.over.extend(attempt);
        self.over.extend(self.saved.iter().filter(|e| e.superseded).map(|e| e.attempt));
        self.refresh();
    }

    fn refresh(&mut self) {
        let now = self.now();
        self.memory.retain(|(at, _)| now.duration_since(*at).is_ok_and(|age| age < RESULT));
        let mut all = self.memory.clone();
        let offered =
            |e: &&Pending| e.alive(now) && !e.superseded && !self.over.contains(&e.attempt);
        all.extend(self.saved.iter().filter(offered).map(|entry| {
            (UNIX_EPOCH + Duration::from_secs(entry.at_unix), Unconfirmed::from(entry.clone()))
        }));
        all.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let mut hosts = HashSet::new();
        self.list = all
            .into_iter()
            .map(|(_, lost)| lost)
            .filter(|lost| lost.place.identity().is_some_and(|host| hosts.insert(host)))
            .collect();
    }

    /// True if time has changed what can be repeated.
    fn expire(&mut self) -> bool {
        let attempts = |list: &[Unconfirmed]| list.iter().map(|l| l.attempt).collect::<Vec<_>>();
        if self.list.is_empty() {
            return false;
        }
        let before = attempts(&self.list);
        self.refresh();
        attempts(&self.list) != before
    }
}

impl AppController {
    // MARK: - Codes

    pub(in crate::ui) fn connect_with_code(&mut self, plan: Plan, code: Zeroizing<String>) {
        if self.pairing_in_progress {
            return;
        }
        self.pair_generation = self.pair_generation.wrapping_add(1);
        self.pairing_in_progress = true;
        self.pairing_status = None;
        self.code_failure = None;
        self.pending_pair_target = Some(PendingPair::new(String::new(), 0));
        self.retried = match &plan {
            Plan::Retry(lost) => Some(lost.attempt),
            Plan::New(_) => None,
        };
        let name = self.store_data.client_name.clone();
        self.host_client.exchange(
            self.codes.clone(),
            Request { plan, code, name },
            self.pair_generation,
        );
    }

    pub(in crate::ui) fn unfinished(&self) -> &[Unconfirmed] {
        &self.unfinished.list
    }

    /// As if this much time had passed since now.
    #[cfg(test)]
    pub(in crate::ui) fn age_unfinished(&mut self, time: Duration) {
        self.unfinished.ahead = time;
    }

    pub(in crate::ui) fn refresh_unfinished(&mut self, cx: &mut Context<Self>) {
        self.update_pending(|_| {}, cx);
    }

    /// Nobody can repeat an attempt after the Host has dropped its result.
    pub(super) fn expire_unfinished(&mut self, cx: &mut Context<Self>) {
        // An answer that is on its way says more.
        if !self.pairing_in_progress && self.unfinished.expire() {
            cx.emit(DialogOver::AttemptExpired);
            cx.notify();
        }
    }

    /// The user closed the main window, but it is only hidden. A late answer
    /// must not open a desktop or save an approval. A code that the Host has
    /// accepted by then stays on the disk as an unfinished connection.
    pub fn main_window_hidden(&mut self, cx: &mut Context<Self>) {
        self.leave_dialog();
        cx.emit(DialogOver::WindowHidden);
        cx.notify();
    }

    pub(super) fn leave_dialog(&mut self) {
        self.cancel_pairing();
        self.pairing_status = None;
        if !self.is_session_open() {
            self.guest = None;
        }
    }

    /// Reads the file, and changes it first, without holding up the window.
    fn update_pending(
        &mut self,
        change: impl FnOnce(&PendingStore) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let store = self.codes.pending.clone();
        let revision = self.unfinished.next_revision();
        let read = cx.background_spawn(async move {
            change(&store);
            store.list()
        });
        cx.spawn(async move |this, cx| {
            let saved = read.await;
            let _ = this.update(cx, |ctrl, cx| {
                ctrl.unfinished.read(revision, saved);
                cx.notify();
            });
        })
        .detach();
    }

    /// A long-term pairing is saved. Earlier attempts at this Host are over.
    pub(super) fn long_term_paired(
        &mut self,
        record: &PairedHostRecord,
        attempt: Option<Attempt>,
        cx: &mut Context<Self>,
    ) {
        let host = Place::of(record);
        self.unfinished.paired(&host, attempt.as_ref());
        self.update_pending(
            move |store| {
                if let Err(err) = store.paired(&host, attempt.as_ref()) {
                    tracing::warn!(kind = ?err.kind(), "could not finish a pairing attempt");
                }
            },
            cx,
        );
    }

    pub(in crate::ui) fn code_finished(
        &mut self,
        generation: u64,
        result: Result<Granted, Failure>,
        saved: Option<Vec<Pending>>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.pair_generation || !self.pairing_in_progress {
            return;
        }
        self.pairing_in_progress = false;
        if let Some(saved) = saved {
            let revision = self.unfinished.next_revision();
            self.unfinished.read(revision, saved);
        }
        // A long-term one is over only when its pairing is saved here too.
        if let Some(attempt) = self.retried.take()
            && matches!(
                result,
                Ok(Granted { visit: Some(_), .. }) | Err(Failure::RetryUnknown)
            )
        {
            self.unfinished.drop_attempt(&attempt);
        }
        match result {
            Ok(granted) => self.granted(granted, cx),
            Err(failure) => {
                if let Failure::Unfinished(lost) = &failure
                    && lost.purpose == Purpose::Temporary
                {
                    self.unfinished.drop_attempt(&lost.attempt);
                    self.unfinished.memory.push((SystemTime::now(), (**lost).clone()));
                }
                self.pending_pair_target = None;
                self.code_failure = Some(failure);
                self.code_answered(false, cx);
            }
        }
    }

    fn code_answered(&mut self, opening: bool, cx: &mut Context<Self>) {
        self.unfinished.refresh();
        cx.emit(CodeAnswered { opening });
        cx.notify();
    }

    fn granted(&mut self, granted: Granted, cx: &mut Context<Self>) {
        let Granted { attempt, mut record, visit } = granted;
        let request = self.pending_pair_target.take();
        let over_tls = record.client_id.is_some();
        if over_tls {
            // An earlier pairing with the Host that has just proven this
            // certificate is replaced, whatever ID it was saved under.
            let place = Place::of(&record);
            let earlier = self.store_data.hosts.iter().find(|h| Place::of(h) == place);
            if let Some(earlier) = earlier {
                record.host_id = earlier.host_id.clone();
            }
        }
        let host_id = record.host_id.clone();
        if let Some(transport) = visit {
            self.add_visit(record, Arc::new(transport));
            let window = self.replace_visits(&host_id, cx);
            return self.arrive(host_id, tr::visit_not_saved().into(), window, cx);
        }
        if request.is_none_or(|request| request.target_for(&host_id).is_none()) {
            self.pairing_status = Some(Err(tr::pairing_request_stale().into()));
            self.refresh_unfinished(cx);
            return self.code_answered(false, cx);
        }
        let existing = self.store_data.hosts.iter().find(|h| h.host_id == host_id);
        record.clipboard_enabled = existing.is_none_or(|h| h.clipboard_enabled);
        record.selected_display_id = existing.and_then(|h| h.selected_display_id.clone());
        let paired = tr::paired_open_desktop(&record.host_name);
        self.save_pairing(record.clone(), cx, move |ctrl, saved, cx| {
            if saved == Saved::No {
                // The attempt stays on disk and can be repeated.
                ctrl.refresh_unfinished(cx);
                return ctrl.code_answered(false, cx);
            }
            ctrl.long_term_paired(&record, Some(attempt), cx);
            if saved == Saved::Unattended {
                // Too late for a desktop.
                return ctrl.push_notice(NoticeLevel::Success, paired);
            }
            if over_tls {
                // There is no picture to open.
                let text = tr::paired_without_picture();
                ctrl.push_notice(NoticeLevel::Success, text.into());
                ctrl.pairing_status = Some(Ok(text.into()));
                return ctrl.code_answered(false, cx);
            }
            // Nothing connects while another desktop is open.
            let open = ctrl.is_session_open();
            let text = if open { paired } else { tr::connected_and_saved().into() };
            ctrl.arrive(host_id, text, None, cx);
        });
    }

    /// The desktop opens right away, unless another one is open.
    fn arrive(
        &mut self,
        host_id: String,
        text: String,
        window: Option<AnyWindowHandle>,
        cx: &mut Context<Self>,
    ) {
        self.push_notice(NoticeLevel::Success, text.clone());
        let opening = !self.is_session_open();
        if opening {
            self.select_host(host_id);
            self.arrival = Some(text);
            self.session_window = window;
            self.open_or_focus_session_window(ControlState::Controlling, cx);
        } else {
            self.pairing_status = Some(Ok(text));
        }
        self.code_answered(opening, cx);
    }

    // MARK: - Visits

    pub(super) fn add_visit(&mut self, record: PairedHostRecord, transport: Arc<dyn HostTransport>) {
        self.visits.push(Visit {
            record,
            transport: Some(transport),
            left: Some((Instant::now(), SystemTime::now())),
            stopped: Stopped::Left,
            busy_since: None,
            opened: false,
            problem: None,
            released: false,
        });
        self.keep_visit_preferences();
    }

    /// The visit `new` takes the place of the older ones at the same Host,
    /// except one that is connected. Returns the session window of an older one.
    fn replace_visits(&mut self, new: &str, cx: &mut Context<Self>) -> Option<AnyWindowHandle> {
        let key = self.host(new)?.cert_fingerprint.clone();
        let old: Vec<_> = self
            .visits()
            .filter(|visit| visit.cert_fingerprint == key && visit.host_id != new)
            .map(|visit| visit.host_id.clone())
            .filter(|id| !self.is_host_connected_for(id))
            .collect();
        let mut window = None;
        for id in old {
            if self.is_session_open() && self.session_host_id() == Some(&id) {
                // Closing it would end the session that opens next.
                window = self.session_window;
                self.exit_desktop_session("new_visit", cx);
            }
            if self.selected_host_id.as_ref() == Some(&id) {
                self.select_host(new.to_owned());
            }
            self.end_visit(&id, cx);
        }
        window
    }

    /// A visit has preferences like every device, but only in memory.
    pub(super) fn keep_visit_preferences(&mut self) {
        for visit in &self.visits {
            self.prefs.host_profiles.entry(visit.record.host_id.clone()).or_insert_with(|| {
                DevicePreferences {
                    source: VideoSourcePreference::NetworkIroh,
                    gamepad: false,
                    auto_reconnect: true,
                    ..Default::default()
                }
            });
        }
    }

    pub(in crate::ui) fn visits(&self) -> impl Iterator<Item = &PairedHostRecord> {
        self.visits.iter().map(|visit| &visit.record)
    }

    fn visit_mut(&mut self, host_id: &str) -> Option<&mut Visit> {
        self.visits.iter_mut().find(|visit| visit.record.host_id == host_id)
    }

    /// A paired Host or the Host of a temporary visit.
    pub(super) fn host(&self, host_id: &str) -> Option<&PairedHostRecord> {
        self.visits().chain(&self.store_data.hosts).find(|host| host.host_id == host_id)
    }

    /// Files, terminals and the clipboard need a pairing.
    pub(in crate::ui) fn paired_session_host(&self) -> Option<&PairedHostRecord> {
        self.session_host().filter(|host| !is_visit(&host.host_id))
    }

    /// The way to a Host. `Err` if its visit is over and the key is gone.
    pub(super) fn own_transport(
        &self,
        host_id: &str,
    ) -> Result<Option<Arc<dyn HostTransport>>, ()> {
        match self.visits.iter().find(|visit| visit.record.host_id == host_id) {
            Some(visit) => visit.transport.clone().map(Some).ok_or(()),
            None => Ok(None),
        }
    }

    /// False if this is no visit.
    pub(super) fn set_visit_display(&mut self, host_id: &str, display_id: &str) -> bool {
        let visit = self.visit_mut(host_id);
        let found = visit.is_some();
        if let Some(visit) = visit {
            visit.record.selected_display_id = Some(display_id.to_owned());
        }
        found
    }

    pub(super) fn visit_connected(&mut self, host_id: &str) {
        if let Some(visit) = self.visit_mut(host_id) {
            visit.left = None;
            visit.busy_since = None;
            visit.opened = true;
            visit.stopped = Stopped::Left;
            visit.problem = None;
        }
    }

    /// A click starts anew.
    pub(super) fn forget_wait(&mut self, host_id: &str) {
        if let Some(visit) = self.visit_mut(host_id) {
            visit.busy_since = None;
        }
    }

    /// The visit that reconnects by itself for a few seconds, because the Host
    /// may still hold its last connection. Also during such a dial.
    fn waiting_visit(&self) -> Option<&Visit> {
        let id = self.session_host_id()?;
        let visit = self
            .visits
            .iter()
            .find(|visit| visit.record.host_id == id && visit.busy_since.is_some())?;
        let dials = self.lifecycle.host_link.is_connecting()
            || self.lifecycle.reconnect_delay(self.auto_reconnect, false).is_some();
        dials.then_some(visit)
    }

    pub(in crate::ui) fn visit_waits(&self) -> bool {
        self.waiting_visit().is_some()
    }

    /// The time is over even if the computer slept, the network failed in
    /// between, or a dial is still on its way.
    pub(super) fn end_overdue_wait(&mut self) {
        let since = self.waiting_visit().and_then(|visit| visit.busy_since);
        if since.is_some_and(|since| self.retry_clock.waited(since) >= OWN_CONNECTION) {
            self.stop_waiting();
        }
    }

    /// From now on only a click connects this visit.
    pub(in crate::ui) fn stop_waiting(&mut self) {
        let Some(id) = self.waiting_visit().map(|visit| visit.record.host_id.clone()) else {
            return;
        };
        if self.lifecycle.host_link.is_connecting() {
            // Whatever it still answers belongs to no session.
            self.host_client.disconnect();
            self.refusal = None;
        }
        let mut reason = tr::desktop_in_use_later().to_owned();
        if let Some(visit) = self.visit_mut(&id) {
            visit.busy_since = None;
            visit.stopped = if visit.problem.is_none() { Stopped::InUse } else { Stopped::Left };
            if let Some(problem) = &visit.problem {
                reason.clone_from(problem);
            }
        }
        self.lifecycle.host_link = HostLink::Error(reason);
        self.lifecycle.on_host_error(true);
    }

    /// The time starts when the connection ends. A refusal does not restart it.
    pub(super) fn visit_left(&mut self) {
        let Some(id) = self.session_host_id().map(str::to_owned) else { return };
        if let Some(visit) = self.visit_mut(&id) {
            visit.left.get_or_insert_with(|| (Instant::now(), SystemTime::now()));
        }
    }

    pub(super) fn expire_visits(&mut self) {
        let over: Vec<_> = self
            .visits
            .iter()
            .filter(|visit| !visit.released && visit.remaining().is_zero())
            .map(|visit| visit.record.host_id.clone())
            // The Host may still accept a connection that is being opened. If it
            // has just refused one, the end of that is still to be handled.
            .filter(|id| !self.is_host_connecting_for(id))
            .collect();
        for id in over {
            if let Some(visit) = self.visit_mut(&id) {
                visit.close();
                visit.released = true;
            }
            // The session window may stay open and show that the visit is over.
            self.host_client.release(&id);
            if self.session_host_id() == Some(&id) {
                self.lifecycle.on_host_error(true);
            }
        }
    }

    /// Gives up the right to return, at the Host too.
    pub(in crate::ui) fn end_visit(&mut self, host_id: &str, cx: &mut Context<Self>) {
        let Some(index) = self.visits.iter().position(|v| v.record.host_id == host_id) else {
            return;
        };
        if self.is_session_open() && self.session_host_id() == Some(host_id) {
            if self.is_host_connected_for(host_id) {
                self.host_client.end_visit_on_disconnect();
                self.visits[index].close();
            }
            let window = self.session_window;
            self.exit_desktop_session("end_visit", cx);
            if let Some(window) = window {
                // The click may come from this window, which is busy then.
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, _| window.remove_window());
                });
            }
        }
        let visit = self.visits.remove(index);
        if !visit.remaining().is_zero()
            && let Some(transport) = visit.transport
        {
            HostSessionClient::end_absent_visit(visit.record, transport);
        }
        if self.selected_host_id.as_deref() == Some(host_id) {
            self.selected_host_id = self.store_data.hosts.first().map(|h| h.host_id.clone());
            self.sync_selected_host_standby_prefs();
            self.reconcile_standby_preview_for_selected_host();
        }
        self.prefs.forget_host(host_id);
        self.cached_displays_by_host.remove(host_id);
        self.last_connect_error.take_if(|(id, _)| id == host_id);
        cx.notify();
    }

    pub(in crate::ui) fn reconnect_visit(&mut self, host_id: &str, cx: &mut Context<Self>) {
        if self.session_window.is_some() && self.session_host_id() == Some(host_id) {
            self.retry_desktop(true);
        } else {
            self.select_host(host_id.to_owned());
            self.open_or_focus_session_window(ControlState::Controlling, cx);
        }
        cx.notify();
    }

    // MARK: - Who has the desktop

    pub(super) fn refused(&mut self, session: u64, why: Refusal) {
        if !self.host_client.is_current_session(session) {
            return;
        }
        let Some(host_id) = self.session_host_id().map(str::to_owned) else { return };
        self.preview.clear();
        let asked = self.lifecycle.asked_by_user();
        let control = self.lifecycle.desired_control_state;
        let took_over = self.took_over;
        // The user may be looking at another Host by now.
        let here = self.session_window.is_some()
            || self.selected_host_id.as_deref() == Some(host_id.as_str());
        // A paired device tries again while somebody else is connected, but it
        // never answers a question that is for the user. A visit does so only
        // while the Host may still hold its last connection. Then the user has
        // a button for it as long as there is time.
        let now = self.retry_clock.moment();
        let waited = |since| self.retry_clock.waited(since);
        let since = self.visits.iter().find(|visit| visit.record.host_id == host_id);
        let since = since.and_then(|visit| visit.busy_since).unwrap_or(now);
        let may_wait = !asked && waited(since) < OWN_CONNECTION;
        let mut wait = false;
        let mut stop = true;
        let refused = match (why, self.visit_mut(&host_id)) {
            (Refusal::Guest(_), None) if !here => Refused::Text(tr::desktop_in_use_later()),
            (Refusal::Guest(name), None) => {
                self.guest = Some(Guest { request: session, host_id, name, control });
                Refused::Shown
            }
            (Refusal::Guest(_) | Refusal::InUse, Some(visit)) => {
                visit.problem = None;
                wait = may_wait;
                stop = !wait;
                visit.busy_since = wait.then_some(since);
                visit.stopped = if wait { Stopped::Left } else { Stopped::InUse };
                Refused::Shown
            }
            (Refusal::TakenOver, Some(visit)) => {
                visit.stopped = Stopped::TakenOver;
                visit.problem = None;
                Refused::Shown
            }
            (Refusal::NotShared(reason), Some(visit)) => {
                visit.stopped = Stopped::Left;
                visit.problem = Some(reason);
                Refused::Shown
            }
            (Refusal::VisitOver, Some(visit)) => {
                visit.close();
                Refused::Shown
            }
            (Refusal::InUse, None) => {
                stop = asked;
                if took_over { Refused::Text(tr::desktop_in_use_later()) } else { Refused::AsSent }
            }
            (Refusal::TakenOver | Refusal::VisitOver | Refusal::NotShared(_), None) => Refused::AsSent,
        };
        if stop {
            self.lifecycle.on_host_error(true);
        } else if wait {
            self.lifecycle.wait_for_host();
        }
        self.refusal = Some(refused);
    }

    /// Call it when a connection has ended. Returns false if a panel says
    /// everything about it.
    pub(super) fn explain_end(&mut self, reason: &mut String) -> bool {
        let connected = self.host_link().is_connected();
        self.visit_left();
        match self.refusal.take() {
            Some(Refused::Shown) => return false,
            Some(Refused::Text(text)) => *reason = text.into(),
            Some(Refused::AsSent) | None => {}
        }
        let Some(id) = self.session_host_id().map(str::to_owned) else { return true };
        let Some(visit) = self.visit_mut(&id) else { return true };
        visit.stopped = Stopped::Left;
        visit.problem = (!connected).then(|| reason.clone());
        false
    }

    /// The question belongs to the Host that the window is about.
    fn asks_about(&self, guest: &Guest) -> bool {
        let id = Some(guest.host_id.as_str());
        if self.is_session_open() {
            self.session_window.is_some() && self.session_host_id() == id
        } else {
            self.selected_host_id.as_deref() == id
        }
    }

    /// One click is one connection that may disconnect the visitor. It counts
    /// only for the question that the user saw.
    pub(in crate::ui) fn take_over(&mut self, request: u64, cx: &mut Context<Self>) {
        cx.notify();
        let Some(guest) = self.guest.take_if(|guest| guest.request == request) else { return };
        if !self.asks_about(&guest) {
            return;
        }
        self.take_over = true;
        if self.session_window.is_some() {
            self.retry_desktop(true);
        } else {
            self.open_or_focus_session_window(guest.control, cx);
        }
        self.take_over = false;
    }

    pub(in crate::ui) fn leave_guest(&mut self, cx: &mut Context<Self>) {
        self.guest = None;
        cx.notify();
    }

    /// The question about a visitor, as long as no session window can ask it.
    pub(in crate::ui) fn guest_question(&self) -> Option<Panel> {
        let guest = self.guest.as_ref().filter(|_| !self.is_session_open())?;
        self.asks_about(guest).then(|| self.question(guest))
    }

    fn question(&self, guest: &Guest) -> Panel {
        Panel::TakeOver {
            host: self.host(&guest.host_id).map(|host| host.host_name.clone()).unwrap_or_default(),
            name: guest.name.clone(),
            request: guest.request,
        }
    }

    pub(in crate::ui) fn session_panel(&self) -> Option<Panel> {
        let id = self.session_host_id()?;
        if !matches!(self.host_link(), HostLink::Error(_)) && !self.visit_waits() {
            return None;
        }
        match self.guest.as_ref().filter(|guest| guest.host_id == id) {
            Some(guest) => Some(self.question(guest)),
            None => self.visit_panel(id),
        }
    }

    pub(in crate::ui) fn visit_panel(&self, host_id: &str) -> Option<Panel> {
        let visit = self.visits.iter().find(|visit| visit.record.host_id == host_id)?;
        let name = &visit.record.host_name;
        let left = visit.remaining();
        let over = left.is_zero();
        let time = clock(left);
        let waiting = !over && self.waiting_visit().is_some_and(|v| v.record.host_id == host_id);
        let (title, text) = match visit.stopped {
            _ if over => (tr::disconnected_from(name), tr::visit_time_over().into()),
            _ if waiting && visit.problem.is_none() => {
                (tr::connecting_name(name), tr::desktop_in_use_retrying().into())
            }
            _ if waiting => (tr::connecting_name(name), tr::visit_retrying().into()),
            Stopped::TakenOver => {
                (tr::desktop_taken_over().into(), tr::visit_time_left_after(time))
            }
            Stopped::InUse => (name.clone(), tr::desktop_in_use_time(time)),
            Stopped::Left if visit.opened => {
                (tr::disconnected_from(name), tr::visit_time_left(time))
            }
            Stopped::Left => (name.clone(), tr::visit_time_left(time)),
        };
        Some(Panel::Visit { title, text, problem: visit.problem.clone(), over, waiting })
    }

    /// From the first call on, the time of reconnects moves only by this.
    #[cfg(test)]
    pub(super) fn advance_retry(&mut self, by: Duration) {
        let (at, wall) = self.retry_clock.moment();
        self.retry_clock.stopped = Some((at + by, wall + by));
    }

    /// Only one of the clocks goes on.
    #[cfg(test)]
    pub(super) fn sleep_retry(&mut self, by: Duration) {
        let (at, wall) = self.retry_clock.moment();
        self.retry_clock.stopped = Some((at, wall + by));
        self.on_periodic_tick(0);
    }

    #[cfg(test)]
    pub(super) fn age_visit(&mut self, host_id: &str, by: Duration) {
        self.visit_mut(host_id).unwrap().left.as_mut().unwrap().1 -= by;
    }
}
