//! The pairings of this app. The newest state is in memory, and one writer in
//! the background brings the file up to date. Each write holds everything that
//! has changed by then. The state is locked only while memory changes, never
//! while the disk works, so nothing here makes the window wait.
//!
//! Other programs write the same file. What is kept beside its last known
//! content is therefore what this app has changed since, and a write applies
//! that to whatever the file says at that moment.
use std::{io, sync::Arc, time::Duration};

use deskpane_code::Attempt;
use parking_lot::{Condvar, Mutex};
use serde_json::Value;

use super::{
    pending::{PendingStore, Place},
    store::{ClientPrefsStore, ClientStoreData, Grant, PairedHostRecord, PairingStore, is_visit},
};
use crate::transport::RouteRefresh;

/// Another program may be writing, or the disk may be full.
const RETRY: Duration = Duration::from_secs(1);
/// How often a change is tried by itself that nobody waits for.
const TRIES: u8 = 5;

#[derive(Clone)]
pub enum Change {
    /// Only counts once it is saved. `attempt` is the exchange with a code
    /// that it came from, `request` whatever its sender knows it by. It takes
    /// the place of what this app knows, a pairing or none (see `expected`), so
    /// it undoes neither a newer pairing nor a removal by another client. The
    /// settings of the record are only for a new device, except with
    /// `settings`. `known` are the attempts at this Host at that time. Only
    /// those are over with it.
    Pair {
        record: PairedHostRecord,
        expected: Vec<Option<Grant>>,
        attempt: Option<Attempt>,
        known: Vec<Attempt>,
        request: u64,
        settings: bool,
    },
    /// Only counts once it is saved.
    Unpair(PairedHostRecord),
    /// The grants are the pairings of the Host that the user can have meant.
    Clipboard { host_id: String, grants: Vec<Grant>, enabled: bool },
    Display { host_id: String, grants: Vec<Grant>, display_id: String },
    /// The computer name of a Host that was saved without one.
    Name { host: PairedHostRecord, name: String },
    /// The physical network interfaces a Host reported on a connection,
    /// replacing whatever was recorded at pairing (or nothing, for older
    /// pairings).
    WakeInterfaces {
        host_id: String,
        grants: Vec<Grant>,
        interfaces: Vec<deskpane_protocol::PhysicalInterface>,
    },
    /// Whether a Host reported remote power support on a connection.
    PowerCapability {
        host_id: String,
        grants: Vec<Grant>,
        capable: bool,
    },
    Routes(Box<RouteRefresh>),
}

fn missing() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "The pairing no longer exists")
}

fn position(hosts: &[PairedHostRecord], host_id: &str) -> io::Result<Option<usize>> {
    let mut matches = hosts.iter().enumerate().filter(|(_, h)| h.host_id == host_id);
    let index = matches.next().map(|(index, _)| index);
    if matches.next().is_some() {
        return Err(io::Error::other("Ambiguous pairing ID"));
    }
    Ok(index)
}

/// A late change must neither create a pairing nor touch a replacement.
fn granted(hosts: &[PairedHostRecord], host_id: &str, grants: &[Grant]) -> io::Result<usize> {
    position(hosts, host_id)?
        .filter(|&index| grants.contains(&Grant::of(&hosts[index])))
        .ok_or_else(missing)
}

impl Change {
    /// Changes the list of a pairing file and tells whether that made a
    /// difference. An error leaves the list as it was. `listed` is false if
    /// another program has changed the list since the user saw it.
    pub(super) fn apply(&self, hosts: &mut Vec<Value>, listed: bool) -> io::Result<bool> {
        let saved = hosts.iter().map(PairedHostRecord::read).collect::<io::Result<Vec<_>>>()?;
        if !listed && matches!(self, Self::Pair { .. } | Self::Unpair(_) | Self::Name { .. }) {
            return Err(io::Error::other("Saved pairings changed"));
        }
        match self {
            Self::Pair { record, expected, settings, .. } => {
                if is_visit(&record.host_id) {
                    return Err(io::Error::other("a visit is never saved"));
                }
                let mut new = serde_json::to_value(record)?;
                let index = position(&saved, &record.host_id)?;
                let found = index.map(|index| Grant::of(&saved[index]));
                // An earlier try may have written the new one without telling.
                if !expected.contains(&found) && found != Some(Grant::of(record)) {
                    return Err(io::Error::other("Another client has changed the pairing"));
                }
                let Some(index) = index else {
                    hosts.push(new);
                    return Ok(true);
                };
                let (Some(host), Some(new)) = (hosts[index].as_object_mut(), new.as_object_mut())
                else {
                    return Err(io::Error::other("Invalid pairing"));
                };
                // The new token may belong to another name, or to the general one
                // of this app. Then the record has no such key.
                host.remove("clientId");
                // An empty wake list is authoritative (the Host reported no
                // physical interfaces), unlike a missing key, so drop any
                // stale entry instead of keeping it through the merge.
                if record.wake_interfaces.is_empty() {
                    host.remove("wakeInterfaces");
                }
                if *settings {
                    // Without a choice of a screen the record has no such key.
                    host.remove("selectedDisplayId");
                } else {
                    // Whoever changed them last has decided.
                    new.retain(|key, _| key != "clipboardEnabled" && key != "selectedDisplayId");
                }
                host.append(new);
            }
            Self::Unpair(host) => {
                hosts.remove(granted(&saved, &host.host_id, &[Grant::of(host)])?);
            }
            Self::Clipboard { host_id, grants, enabled } => {
                hosts[granted(&saved, host_id, grants)?]["clipboardEnabled"] = (*enabled).into();
            }
            Self::Display { host_id, grants, display_id } => {
                let host = &mut hosts[granted(&saved, host_id, grants)?];
                host["selectedDisplayId"] = display_id.as_str().into();
            }
            Self::Name { host, name } => {
                let index = granted(&saved, &host.host_id, &[Grant::of(host)])?;
                hosts[index]["hostName"] = name.trim().into();
            }
            Self::WakeInterfaces { host_id, grants, interfaces } => {
                let index = granted(&saved, host_id, grants)?;
                if interfaces.is_empty() {
                    hosts[index].as_object_mut().expect("pairing object").remove("wakeInterfaces");
                } else {
                    hosts[index]["wakeInterfaces"] = serde_json::to_value(interfaces)?;
                }
            }
            Self::Name { host, name } => {
                let index = granted(&saved, &host.host_id, &[Grant::of(host)])?;
                hosts[index]["hostName"] = name.trim().into();
            }
            Self::PowerCapability { host_id, grants, capable } => {
                let index = granted(&saved, host_id, grants)?;
                hosts[index]["powerCapable"] = (*capable).into();
            }
            Self::Routes(routes) => {
                let index = position(&saved, routes.host_id())?.ok_or_else(missing)?;
                return routes.merge_into(&saved[index], &mut hosts[index]);
            }
        }
        Ok(true)
    }

    /// The device whose clipboard switch this settles.
    pub(super) fn decides(&self) -> Option<&str> {
        match self {
            Self::Pair { record, .. } => Some(&record.host_id),
            Self::Unpair(host) => Some(&host.host_id),
            Self::Clipboard { host_id, .. } => Some(host_id),
            _ => None,
        }
    }

    fn switches(&self) -> Option<&str> {
        self.decides().filter(|_| matches!(self, Self::Clipboard { .. }))
    }

    /// Whether the list may show it before it is saved.
    fn counts_at_once(&self) -> bool {
        !matches!(self, Self::Pair { .. } | Self::Unpair(_))
    }
}

/// What has become of a change.
pub struct Written {
    pub change: Change,
    pub result: Result<(), Arc<io::Error>>,
}

struct Entry {
    change: Change,
    tries: u8,
}

#[derive(Default)]
struct State {
    /// What the file held when it was last read or written.
    base: ClientStoreData,
    /// What it does not hold yet, in order.
    changes: Vec<Entry>,
    writing: bool,
    /// The file may still say on for a device whose clipboard was turned off.
    off_unsaved: bool,
    /// Try that once more now.
    again: bool,
    /// The app ends, so nobody could repeat a change that fails.
    ending: bool,
    problem: Option<Arc<io::Error>>,
}

impl State {
    fn is_saved(&self) -> bool {
        self.changes.is_empty() && !self.off_unsaved && !self.writing
    }

    fn has_work(&self) -> bool {
        // What has failed often enough waits for the next write, or the end.
        self.changes.iter().any(|entry| self.ending || entry.tries < TRIES)
            || (self.off_unsaved && (self.ending || self.again))
    }
}

pub struct Pairings {
    store: PairingStore,
    pending: Arc<PendingStore>,
    prefs: Arc<ClientPrefsStore>,
    state: Mutex<State>,
    /// Ends a pause between two tries.
    woken: Condvar,
    /// Changes whenever the writer has got further.
    progress: tokio::sync::watch::Sender<()>,
    written: async_channel::Sender<Written>,
    #[cfg(test)]
    pub(crate) disk: tests::Disk,
}

impl Pairings {
    /// The receiver tells the window what has become of its changes. Whatever
    /// a change needs on the disk is done by then, also if nobody listens.
    pub fn open(
        store: PairingStore,
        pending: Arc<PendingStore>,
        prefs: Arc<ClientPrefsStore>,
    ) -> (Arc<Self>, async_channel::Receiver<Written>) {
        let (written, receiver) = async_channel::unbounded();
        let state = State { base: store.load(), ..Default::default() };
        let pairings = Self {
            store,
            pending,
            prefs,
            state: Mutex::new(state),
            woken: Condvar::new(),
            progress: Default::default(),
            written,
            #[cfg(test)]
            disk: Default::default(),
        };
        (Arc::new(pairings), receiver)
    }

    pub fn store(&self) -> &PairingStore {
        &self.store
    }

    /// The list to show. A pairing that is being saved or removed counts only
    /// once that is done, everything else at once.
    pub fn shown(&self) -> ClientStoreData {
        self.view(Change::counts_at_once)
    }

    /// As if everything were saved.
    pub fn newest(&self) -> ClientStoreData {
        self.view(|_| true)
    }

    fn view(&self, counts: impl Fn(&Change) -> bool) -> ClientStoreData {
        let state = self.state.lock();
        let mut data = state.base.clone();
        let changes: Vec<_> = state
            .changes
            .iter()
            .map(|entry| &entry.change)
            // New routes depend on more than the list knows.
            .filter(|change| counts(change) && !matches!(change, Change::Routes(_)))
            .collect();
        if changes.is_empty() {
            return data;
        }
        let list = data.hosts.iter().map(serde_json::to_value).collect::<Result<Vec<_>, _>>();
        let Ok(mut hosts) = list else { return data };
        for change in changes {
            // The writer reports what cannot be done.
            let _ = change.apply(&mut hosts, true);
        }
        if let Ok(hosts) = hosts.iter().map(PairedHostRecord::read).collect() {
            data.hosts = hosts;
        }
        data
    }

    /// The pairing in the list, and the one that takes its place soon.
    fn grants(&self, host_id: &str) -> Vec<Grant> {
        let mut grants = Vec::new();
        for list in [self.shown(), self.newest()] {
            for host in list.hosts.iter().filter(|host| host.host_id == host_id) {
                let grant = Grant::of(host);
                if !grants.contains(&grant) {
                    grants.push(grant);
                }
            }
        }
        grants
    }

    /// Saves a pairing in place of the one that this app knows by now.
    pub fn pair(self: &Arc<Self>, record: PairedHostRecord, attempt: Option<Attempt>, request: u64) {
        // Before and after the changes that are not saved yet. Each of them
        // can still fail.
        let expected = [self.shown(), self.newest()]
            .map(|list| list.hosts.iter().find(|h| h.host_id == record.host_id).map(Grant::of));
        let known = self.pending.known(&Place::of(&record));
        let expected = expected.into();
        self.change(Change::Pair { record, expected, attempt, known, request, settings: false });
    }

    pub fn set_clipboard(self: &Arc<Self>, host_id: &str, enabled: bool) {
        let grants = self.grants(host_id);
        self.change(Change::Clipboard { host_id: host_id.to_owned(), grants, enabled });
    }

    pub fn set_display(self: &Arc<Self>, host_id: &str, display_id: String) {
        let grants = self.grants(host_id);
        self.change(Change::Display { host_id: host_id.to_owned(), grants, display_id });
    }

    /// Records the physical interfaces a Host just reported, if they differ
    /// from what is saved. Returns whether a change was queued. A Host the
    /// Pairings store does not know (for example a test's in-memory list)
    /// is left alone, since the write would fail anyway.
    pub fn set_wake_interfaces(self: &Arc<Self>, host_id: &str, interfaces: &[deskpane_protocol::PhysicalInterface]) -> bool {
        if !self.shown().hosts.iter().chain(self.newest().hosts.iter()).any(|h| h.host_id == host_id) {
            return false;
        }
        let current = self.shown().hosts.iter().find(|h| h.host_id == host_id).map(|h| h.wake_interfaces.clone());
        if current.as_deref() == Some(interfaces) || (interfaces.is_empty() && current.is_none()) {
            return false;
        }
        let grants = self.grants(host_id);
        self.change(Change::WakeInterfaces {
            host_id: host_id.to_owned(),
            grants,
            interfaces: interfaces.to_vec(),
        });
        true
    }

    /// Records whether a Host reported remote power support, if it
    /// differs from what is saved. Returns whether a change was queued.
    pub fn set_power_capable(self: &Arc<Self>, host_id: &str, capable: bool) -> bool {
        if !self.shown().hosts.iter().chain(self.newest().hosts.iter()).any(|h| h.host_id == host_id) {
            return false;
        }
        let current = self.shown().hosts.iter().find(|h| h.host_id == host_id).and_then(|h| h.power_capable);
        if current == Some(capable) {
            return false;
        }
        let grants = self.grants(host_id);
        self.change(Change::PowerCapability { host_id: host_id.to_owned(), grants, capable });
        true
    }

    pub fn change(self: &Arc<Self>, change: Change) {
        let mut state = self.state.lock();
        state.changes.push(Entry { change, tries: 0 });
        self.wake(&mut state);
    }

    /// Tries once more to save that a clipboard was turned off.
    pub fn retry_off(self: &Arc<Self>) {
        let mut state = self.state.lock();
        if state.off_unsaved {
            state.again = true;
            self.wake(&mut state);
        }
    }

    /// Whether the file has everything, so that the app may end.
    pub fn is_saved(&self) -> bool {
        self.state.lock().is_saved()
    }

    /// Why the last write failed, until one succeeds.
    pub fn problem(&self) -> Option<Arc<io::Error>> {
        self.state.lock().problem.clone()
    }

    /// Follows every step of the writer.
    pub fn progress(&self) -> tokio::sync::watch::Receiver<()> {
        self.progress.subscribe()
    }

    /// The app ends. From now on the writer repeats whatever fails, and this
    /// waits until everything is saved, however long that takes.
    pub fn finish(self: &Arc<Self>) -> impl Future<Output = ()> + use<> {
        {
            let mut state = self.state.lock();
            state.ending = true;
            if state.has_work() {
                self.wake(&mut state);
            }
        }
        let (this, mut progress) = (self.clone(), self.progress());
        async move {
            while !this.is_saved() {
                let _ = progress.changed().await;
            }
        }
    }

    fn wake(self: &Arc<Self>, state: &mut State) {
        if state.writing {
            self.woken.notify_all();
            return;
        }
        state.writing = true;
        let this = self.clone();
        std::thread::spawn(move || this.write());
    }

    /// Runs until nothing is left to write.
    fn write(&self) {
        let mut pause = false;
        loop {
            let mut state = self.state.lock();
            if !state.has_work() {
                state.writing = false;
                drop(state);
                self.progress.send_replace(());
                return;
            }
            if std::mem::take(&mut pause) {
                self.woken.wait_for(&mut state, RETRY);
                continue;
            }
            state.again = false;
            // Whoever is asked again could look at the new list first. Without
            // that, a change is only held against the pairing it concerns.
            let shown = (!state.ending).then(|| state.base.clone());
            let batch: Vec<_> = state.changes.iter().map(|entry| entry.change.clone()).collect();
            drop(state);

            #[cfg(test)]
            self.disk.turn();
            let result = self.store.save(shown.as_ref(), &batch);
            // The next try must not start from the same old list.
            let reread = if result.is_err() { self.store.reload().ok() } else { None };
            if let Ok(saved) = &result {
                let done = batch.iter().zip(&saved.results).filter(|(_, result)| result.is_ok());
                done.for_each(|(change, _)| self.clean_up(change));
            }
            pause = self.settle(result, reread, batch.len(), shown.is_none());
            self.progress.send_replace(());
        }
    }

    /// Takes the result of a write. True if the next one has to wait a little.
    fn settle(
        &self,
        result: io::Result<super::store::Saved>,
        reread: Option<ClientStoreData>,
        count: usize,
        last: bool,
    ) -> bool {
        let mut state = self.state.lock();
        let newer = state.changes.split_off(count);
        let entries = std::mem::replace(&mut state.changes, newer);
        let (mut kept, mut written) = (Vec::new(), Vec::new());
        let failed = result.is_err();
        match result {
            Ok(saved) => {
                state.base = saved.data;
                state.off_unsaved = false;
                state.problem = None;
                for (entry, result) in entries.into_iter().zip(saved.results) {
                    match result {
                        Ok(_) => written.push((entry.change, Ok(()))),
                        // Nobody is there to confirm it again.
                        Err(_) if state.ending && !last => kept.push(entry),
                        Err(err) => written.push((entry.change, Err(Arc::new(err)))),
                    }
                }
            }
            Err(err) => {
                let err = Arc::new(err);
                match reread {
                    Some(data) => state.base = data,
                    None => self.store.keep_off(&mut state.base),
                }
                state.off_unsaved = self.store.has_any_unsaved_off();
                state.problem = Some(err.clone());
                for mut entry in entries {
                    entry.tries = entry.tries.saturating_add(1);
                    let kept_anyway = match entry.change {
                        Change::Routes(_) | Change::Name { .. } => entry.tries < TRIES,
                        // It is shown already, and nothing else would tell the
                        // user at the end that it was not saved.
                        Change::Display { .. } => true,
                        _ => false,
                    };
                    if state.ending || kept_anyway {
                        kept.push(entry);
                    } else {
                        written.push((entry.change, Err(err.clone())));
                    }
                }
            }
        }
        // A change that the user has made meanwhile does not wait.
        let pause = failed && state.changes.is_empty();
        kept.append(&mut state.changes);
        state.changes = kept;
        while !written.is_empty() {
            let (change, result) = written.remove(0);
            // Only the last position of a switch is worth a word.
            let later = change.switches().is_some_and(|id| {
                let left = written.iter().map(|(change, _)| change);
                left.chain(state.changes.iter().map(|entry| &entry.change))
                    .any(|change| change.switches() == Some(id))
            });
            if result.is_ok() || !later {
                let _ = self.written.try_send(Written { change, result });
            }
        }
        pause
    }

    /// What belongs to a change beside the pairing file. It is done here,
    /// because the window may be gone by now.
    fn clean_up(&self, change: &Change) {
        let result = match change {
            Change::Pair { record, attempt, known, .. } => {
                self.pending.paired(&Place::of(record), attempt.as_ref(), known)
            }
            Change::Unpair(host) => self.prefs.forget(&host.host_id),
            _ => Ok(()),
        };
        if let Err(err) = result {
            tracing::warn!(kind = ?err.kind(), "could not finish a pairing change");
        }
    }
}

#[cfg(test)]
#[path = "pairings/tests.rs"]
pub(crate) mod tests;
