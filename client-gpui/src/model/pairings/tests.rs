use std::{
    fs,
    prelude::v1::test,
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
    time::Instant,
};

use super::*;
use crate::model::{pending::Pending, store::ClientPrefsData};

/// Tests decide when a write may reach the file, and count the writes.
#[derive(Default)]
pub(crate) struct Disk {
    /// How many writes may go on, or `None` if all of them.
    permits: Mutex<Option<usize>>,
    freed: Condvar,
    /// How many writes have asked, and how many of them went on.
    asked: AtomicUsize,
    writes: AtomicUsize,
}

impl Disk {
    pub(crate) fn hold(&self) {
        *self.permits.lock() = Some(0);
    }

    pub(crate) fn allow(&self, writes: usize) {
        *self.permits.lock().get_or_insert(0) += writes;
        self.freed.notify_all();
    }

    pub(crate) fn release(&self) {
        *self.permits.lock() = None;
        self.freed.notify_all();
    }

    pub(crate) fn writes(&self) -> usize {
        self.writes.load(SeqCst)
    }

    pub(super) fn turn(&self) {
        let mut permits = self.permits.lock();
        self.asked.fetch_add(1, SeqCst);
        while *permits == Some(0) {
            self.freed.wait(&mut permits);
        }
        if let Some(left) = &mut *permits {
            *left -= 1;
        }
        self.writes.fetch_add(1, SeqCst);
    }
}

impl Pairings {
    /// Until the writer has nothing to do, or waits for `Disk`.
    pub(crate) fn wait_idle(&self) {
        self.wait("the writer", |state| !state.writing);
    }

    /// Until this many writes have reached `Disk`.
    fn wait_asked(&self, writes: usize) {
        self.wait("a write", |_| self.disk.asked.load(SeqCst) == writes);
    }

    fn wait(&self, what: &str, done: impl Fn(&State) -> bool) {
        let start = Instant::now();
        while !done(&self.state.lock()) {
            assert!(start.elapsed() < Duration::from_secs(20), "timed out: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

pub(crate) fn host(id: &str, token: &str) -> PairedHostRecord {
    PairedHostRecord {
        host_id: id.into(),
        host_name: id.into(),
        address: "192.0.2.1".into(),
        port: 1,
        cert_fingerprint: "abcd".into(),
        auth_token: token.into(),
        clipboard_enabled: true,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    }
}

struct Files {
    dir: tempfile::TempDir,
    pairings: Arc<Pairings>,
    written: async_channel::Receiver<Written>,
}

impl Files {
    fn new(hosts: &[PairedHostRecord]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = ClientStoreData { hosts: hosts.to_vec(), ..Default::default() };
        let mut json = serde_json::to_value(data).unwrap();
        json["future"] = 1.into();
        for host in json["hosts"].as_array_mut().unwrap() {
            host["future"] = true.into();
        }
        fs::write(dir.path().join("hosts"), json.to_string()).unwrap();
        let (pairings, written) = Self::open(&dir);
        Self { dir, pairings, written }
    }

    fn open(dir: &tempfile::TempDir) -> (Arc<Pairings>, async_channel::Receiver<Written>) {
        let path = |name: &str| dir.path().join(name);
        Pairings::open(
            PairingStore::new(path("hosts")),
            Arc::new(PendingStore::new(path("pending"))),
            Arc::new(ClientPrefsStore::new(path("prefs"))),
        )
    }

    fn other(&self) -> PairingStore {
        PairingStore::new(self.dir.path().join("hosts"))
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir.path().join("hosts")).unwrap()).unwrap()
    }

    /// Whether each change that was reported by now is saved.
    fn results(&self) -> Vec<bool> {
        std::iter::from_fn(|| self.written.try_recv().ok()).map(|w| w.result.is_ok()).collect()
    }

    fn end(&self) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let end = self.pairings.finish();
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(20), end).await.unwrap() });
    }
}


#[test]
fn changes_during_a_slow_write_are_merged_into_the_next_one() {
    let files = Files::new(&[host("a", "1"), host("b", "1")]);
    let pairings = &files.pairings;
    pairings.disk.hold();
    pairings.set_display("a", "first".into());
    // The first write is on its way with nothing but that.
    pairings.wait_asked(1);
    for enabled in [false, true, false] {
        pairings.set_clipboard("a", enabled);
        assert_eq!(pairings.shown().hosts[0].clipboard_enabled, enabled, "counts at once");
    }
    pairings.set_display("a", "second".into());
    pairings.pair(host("c", "1"), None, 0);
    pairings.change(Change::Unpair(host("b", "1")));
    // These count only once they are saved.
    let ids = |data: ClientStoreData| -> Vec<_> { data.hosts.into_iter().map(|h| h.host_id).collect() };
    assert_eq!(ids(pairings.shown()), ["a", "b"]);
    assert_eq!(ids(pairings.newest()), ["a", "c"]);
    assert!(!pairings.is_saved() && files.results().is_empty());

    // Another program adds something to the file at the same time.
    let mut json = files.json();
    json["hosts"][0]["added"] = "later".into();
    fs::write(files.dir.path().join("hosts"), json.to_string()).unwrap();
    pairings.disk.release();
    pairings.wait_idle();
    assert_eq!(pairings.disk.writes(), 2);
    assert!(pairings.is_saved());
    assert_eq!(files.results(), [true; 7]);
    json["hosts"][0]["clipboardEnabled"] = false.into();
    json["hosts"][0]["selectedDisplayId"] = "second".into();
    json["hosts"][1] = serde_json::to_value(host("c", "1")).unwrap();
    assert_eq!(files.json(), json);
    assert!(pairings.shown() == files.other().load() && pairings.newest() == pairings.shown());
}

#[test]
fn settings_belong_to_the_pairing_that_takes_the_place_of_another() {
    let files = Files::new(&[host("a", "1")]);
    let pairings = &files.pairings;
    pairings.disk.hold();
    pairings.pair(host("a", "2"), None, 0);
    // The user still sees the old one, and means the device.
    pairings.set_clipboard("a", false);
    pairings.set_display("a", "screen".into());
    pairings.disk.release();
    pairings.wait_idle();
    assert_eq!(files.results(), [true; 3]);
    let saved = PairedHostRecord {
        clipboard_enabled: false,
        selected_display_id: Some("screen".into()),
        ..host("a", "2")
    };
    assert_eq!(files.other().load().hosts, [saved.clone()]);

    // If the new pairing cannot be saved they count for the old one.
    let mut extra = files.other().load();
    extra.hosts.push(host("b", "1"));
    fs::write(files.dir.path().join("hosts"), serde_json::to_vec(&extra).unwrap()).unwrap();
    pairings.disk.hold();
    pairings.pair(host("a", "3"), None, 0);
    pairings.set_clipboard("a", true);
    pairings.disk.release();
    pairings.wait_idle();
    assert_eq!(files.results(), [false, true], "the list has changed");
    let saved = PairedHostRecord { clipboard_enabled: true, ..saved };
    assert_eq!(pairings.shown().hosts, [saved, host("b", "1")]);
}

#[test]
fn a_failed_write_is_reported_and_can_be_repeated() {
    let files = Files::new(&[host("a", "1"), host("b", "1")]);
    let pairings = &files.pairings;
    let before = files.json();
    let busy = files.other().lock().unwrap();
    for unpair in [false, true] {
        match unpair {
            true => pairings.change(Change::Unpair(host("a", "1"))),
            false => pairings.pair(host("c", "1"), None, 0),
        }
        pairings.wait_idle();
        assert_eq!(files.results(), [false]);
        assert!(pairings.problem().is_some());
    }
    // Only the last position of the switch is reported.
    pairings.disk.hold();
    for enabled in [true, false] {
        pairings.set_clipboard("a", enabled);
    }
    pairings.disk.release();
    pairings.wait_idle();
    assert!(files.results() == [false] && files.json() == before);
    // It is off for as long as the app runs, and the file may still say on.
    assert!(!pairings.shown().hosts[0].clipboard_enabled && !pairings.is_saved());
    drop(busy);
    pairings.pair(host("c", "1"), None, 0);
    pairings.wait_idle();
    assert!(files.results() == [true] && pairings.is_saved() && pairings.problem().is_none());
    let saved = files.json();
    assert_eq!(saved["hosts"][0]["clipboardEnabled"], false);
    assert_eq!(saved["hosts"].as_array().unwrap().len(), 3);
    assert_eq!(saved["future"], 1);
}

#[test]
fn the_end_waits_for_every_change_however_long_the_file_is_busy() {
    let files = Files::new(&[host("a", "1"), host("b", "1")]);
    let pairings = &files.pairings;
    let busy = files.other().lock().unwrap();
    // This one has failed already and is only remembered.
    pairings.set_clipboard("b", false);
    pairings.wait_idle();
    assert_eq!(files.results(), [false]);
    pairings.disk.hold();
    pairings.change(Change::Unpair(host("a", "1")));
    let end = pairings.finish();
    pairings.pair(host("c", "1"), None, 0);
    pairings.disk.release();
    // Several tries fail, one of them after another program's change.
    pairings.wait("a second try", |state| {
        state.problem.is_some() && state.changes.iter().any(|entry| entry.tries > 1)
    });
    assert!(!pairings.is_saved() && files.results().is_empty());
    let mut json = files.json();
    json["hosts"].as_array_mut().unwrap().push(serde_json::to_value(host("d", "1")).unwrap());
    fs::write(files.dir.path().join("hosts"), json.to_string()).unwrap();
    drop(busy);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    runtime.block_on(async { tokio::time::timeout(Duration::from_secs(20), end).await.unwrap() });
    let saved = files.other().load().hosts;
    let list: Vec<_> = saved.iter().map(|h| (h.host_id.as_str(), h.clipboard_enabled)).collect();
    assert_eq!(list, [("b", false), ("d", true), ("c", true)]);
}

#[test]
fn the_app_may_not_end_between_two_writes() {
    let files = Files::new(&[host("a", "1")]);
    let pairings = &files.pairings;
    pairings.disk.hold();
    pairings.set_display("a", "0".into());
    std::thread::sleep(Duration::from_millis(50));
    let mut last = 0;
    for index in 1..50 {
        pairings.set_display("a", index.to_string());
        pairings.disk.allow(1);
        // At every moment either the change is on the disk or the app waits.
        let start = Instant::now();
        loop {
            // In this order, or the write could happen in between.
            let saved = pairings.is_saved();
            if pairings.disk.writes() != last {
                break;
            }
            assert!(!saved);
            assert!(start.elapsed() < Duration::from_secs(20), "no write");
        }
        last = pairings.disk.writes();
        if pairings.is_saved() {
            assert_eq!(files.json()["hosts"][0]["selectedDisplayId"], index.to_string());
        }
    }
    pairings.disk.release();
    files.end();
    assert_eq!(files.json()["hosts"][0]["selectedDisplayId"], "49");
}

#[test]
fn what_belongs_to_a_change_is_done_without_a_window() {
    let id = deskpane_iroh::SecretKey::generate().public();
    let address = format!(
        "{}{}",
        deskpane_iroh::PREFIX,
        deskpane_iroh::EndpointTicket::new(
            deskpane_iroh::EndpointAddr::new(id).with_ip_addr("192.0.2.20:39450".parse().unwrap()),
        )
    );
    let record = |token| PairedHostRecord {
        address: address.clone(),
        cert_fingerprint: id.to_string(),
        ..host(&deskpane_iroh::device_id(id), token)
    };
    let files = Files::new(&[record("1")]);
    let host_id = record("1").host_id;
    let mut stale = ClientPrefsData::default();
    stale.initialize_profiles(&[record("1")], Default::default());
    files.pairings.prefs.save(&stale).unwrap();
    // The certificate names a Host that was paired over TLS, not its address.
    let over_tls = PairedHostRecord { client_id: Some("tls:device".into()), ..host("other", "3") };
    let elsewhere =
        Place::Tls { host: "192.0.2.9".into(), port: 1, certificate: over_tls.cert_fingerprint.clone() };
    let quic = Place::Quic(address.clone());
    for (attempt, place) in [([1; 16], quic), ([2; 16], elsewhere.clone()), ([3; 16], elsewhere)] {
        files.pairings.pending.add(Pending::new(attempt, place)).unwrap();
    }
    files.written.close();

    files.pairings.disk.hold();
    files.pairings.change(Change::Unpair(record("1")));
    let new = record("2");
    files.pairings.pair(new, Some([1; 16]), 0);
    files.pairings.pair(over_tls.clone(), Some([3; 16]), 0);
    let end = files.pairings.finish();
    files.pairings.disk.release();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    runtime.block_on(async { tokio::time::timeout(Duration::from_secs(20), end).await.unwrap() });
    // The window did not hear of it and saves something else.
    files.pairings.prefs.save(&stale).unwrap();

    let (reopened, _) = Files::open(&files.dir);
    assert_eq!(reopened.shown().hosts, [record("2"), over_tls]);
    let left = reopened.pending.list();
    assert!(left.iter().all(|entry| entry.superseded), "still offered after a restart");
    assert_eq!(left.len(), 1);
    assert!(!reopened.prefs.load().host_profiles.contains_key(&host_id), "old preferences");
    // From here on the device has new ones.
    files.pairings.prefs.forgotten(&host_id);
    files.pairings.prefs.save(&stale).unwrap();
    assert!(reopened.prefs.load().host_profiles.contains_key(&host_id));
}

/// The old app cleans up after a pairing, with its window or while it ends. The
/// new one begins an attempt in the middle of that.
#[test]
fn an_attempt_of_another_process_survives_the_cleanup() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    for ends in [false, true] {
        let files = Files::new(&[host("a", "1")]);
        let paired = host("a", "2");
        let place = Place::Tls { host: "192.0.2.9".into(), port: 1, certificate: paired.cert_fingerprint.clone() };
        let attempt = |byte| Pending::new([byte; 16], place.clone());
        for byte in [1, 2] {
            files.pairings.pending.add(attempt(byte)).unwrap();
        }
        let other = crate::model::pending::tests::meanwhile(&files.pairings.pending, attempt(3));
        files.pairings.pair(paired.clone(), Some([2; 16]), 0);
        let saved = async {
            match ends {
                true => files.pairings.finish().await,
                false => assert!(files.written.recv().await.unwrap().result.is_ok()),
            }
        };
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(20), saved).await.unwrap() });
        other.join().unwrap();
        let (reopened, _) = Files::open(&files.dir);
        assert_eq!(reopened.shown().hosts, [paired]);
        let left: Vec<_> = reopened.pending.list().iter().map(|e| (e.attempt[0], e.superseded)).collect();
        assert_eq!(left, [(3, false), (1, true)], "{ends}");
    }
}

#[test]
fn a_queued_pairing_respects_what_another_client_did_meanwhile() {
    for removed in [false, true] {
        queued_pairing(removed);
    }
}

fn queued_pairing(removed: bool) {
    let replace = |files: &Files| {
        let mut json = files.json();
        match removed {
            true => _ = json["hosts"].as_array_mut().unwrap().remove(0),
            false => json["hosts"][0]["authToken"] = "other".into(),
        }
        fs::write(files.dir.path().join("hosts"), json.to_string()).unwrap();
    };
    let check = |files: &Files, results: &[bool]| {
        assert_eq!(files.results(), results);
        let (reopened, _) = Files::open(&files.dir);
        let left = [host("a", "other"), host("b", "1")];
        assert_eq!(reopened.shown().hosts, left[usize::from(removed)..]);
    };
    // The app ends before the first write, or while the file stays busy.
    for busy in [false, true] {
        let files = Files::new(&[host("a", "1"), host("b", "1")]);
        let pairings = &files.pairings;
        pairings.disk.hold();
        pairings.pair(host("a", "2"), None, 0);
        let lock = busy.then(|| files.other().lock().unwrap());
        let end = pairings.finish();
        if busy {
            pairings.disk.release();
            pairings.wait("a second try", |state| state.changes.iter().any(|entry| entry.tries > 1));
        }
        replace(&files);
        drop(lock);
        pairings.disk.release();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(20), end).await.unwrap() });
        check(&files, &[false]);
    }
    // An earlier write fails, and the writer reads the new list before it.
    let files = Files::new(&[host("a", "1"), host("b", "1")]);
    let pairings = &files.pairings;
    pairings.disk.hold();
    pairings.set_clipboard("b", true);
    pairings.wait_asked(1);
    pairings.pair(host("a", "2"), None, 0);
    let lock = files.other().lock().unwrap();
    replace(&files);
    pairings.disk.allow(1);
    pairings.wait_asked(2);
    drop(lock);
    pairings.disk.release();
    pairings.wait_idle();
    check(&files, &[false, false]);
}

/// The Host knows the token of a pairing only under the name it was made for.
#[test]
fn a_pairing_without_a_name_of_its_own_forgets_the_earlier_one() {
    let named = PairedHostRecord {
        client_id: Some("tls:device".into()),
        wake_interfaces: Vec::new(),
        power_capable: None,
        selected_display_id: Some("second".into()),
        ..host("a", "1")
    };
    let files = Files::new(&[named.clone()]);
    let mut json = files.json();
    json["hosts"][0]["future"] = 1.into();
    fs::write(files.dir.path().join("hosts"), json.to_string()).unwrap();
    let check = |token: &str, name: Option<&str>| {
        let list = files.other().load();
        let wanted = PairedHostRecord {
            auth_token: token.into(),
            client_id: name.map(Into::into),
            wake_interfaces: Vec::new(),
            power_capable: None,
            ..named.clone()
        };
        assert_eq!(list.hosts, [wanted]);
        let json = files.json();
        assert_eq!(json["hosts"][0].get("clientId").and_then(Value::as_str), name);
        assert_eq!(json["hosts"][0]["future"], 1);
    };
    // A saved pairing under the installation ID.
    files.pairings.pair(host("a", "2"), None, 0);
    files.pairings.wait_idle();
    check("2", None);
    files.pairings.pair(PairedHostRecord { auth_token: "3".into(), ..named.clone() }, None, 0);
    files.pairings.wait_idle();
    check("3", Some("tls:device"));
    assert_eq!(files.results(), [true; 2]);
    let record = PairedHostRecord { auth_token: "4".into(), client_id: None, ..named.clone() };
    files.other().upsert_host(record, &files.other().load()).unwrap();
    check("4", None);
}

/// The other client knows the same pairing, and changes only its settings.
#[test]
fn a_queued_pairing_keeps_the_settings_another_client_chose_meanwhile() {
    let choose = |files: &Files| {
        let mut json = files.json();
        json["hosts"][0]["clipboardEnabled"] = false.into();
        json["hosts"][0]["selectedDisplayId"] = "theirs".into();
        fs::write(files.dir.path().join("hosts"), json.to_string()).unwrap();
    };
    let check = |files: &Files| {
        assert!(files.results().iter().all(|saved| *saved));
        let mut wanted = serde_json::to_value(host("a", "2")).unwrap();
        wanted["clipboardEnabled"] = false.into();
        wanted["selectedDisplayId"] = "theirs".into();
        wanted["future"] = true.into();
        assert_eq!(files.json()["hosts"], serde_json::json!([wanted]));
    };
    // The app ends before the first write, or while the file stays busy.
    for busy in [false, true] {
        let files = Files::new(&[host("a", "1")]);
        let pairings = &files.pairings;
        pairings.disk.hold();
        pairings.pair(host("a", "2"), None, 0);
        let lock = busy.then(|| files.other().lock().unwrap());
        let end = pairings.finish();
        if busy {
            pairings.disk.release();
            pairings.wait("a second try", |state| state.changes.iter().any(|entry| entry.tries > 1));
        }
        choose(&files);
        drop(lock);
        pairings.disk.release();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(20), end).await.unwrap() });
        check(&files);
    }
    // The app goes on, and an earlier write has seen the choice.
    let files = Files::new(&[host("a", "1")]);
    let pairings = &files.pairings;
    pairings.disk.hold();
    pairings.set_display("a", "ours".into());
    pairings.wait_asked(1);
    pairings.pair(host("a", "2"), None, 0);
    let lock = files.other().lock().unwrap();
    choose(&files);
    // What was chosen here before the pairing still counts, and goes first.
    pairings.disk.allow(1);
    pairings.wait_asked(2);
    drop(lock);
    pairings.disk.release();
    pairings.wait_idle();
    assert_eq!(files.results(), [true, true]);
    let saved = &files.other().load().hosts[0];
    assert!(saved.auth_token == "2" && !saved.clipboard_enabled);
    assert_eq!(saved.selected_display_id.as_deref(), Some("ours"));
}

#[test]
fn a_screen_that_cannot_be_saved_waits_for_the_next_write_or_the_end() {
    for end in [false, true] {
        let files = Files::new(&[host("a", "1"), host("b", "1")]);
        let pairings = &files.pairings;
        let busy = files.other().lock().unwrap();
        for display in ["first", "last"] {
            pairings.set_display("a", display.into());
        }
        pairings.set_display("b", "b".into());
        // It is tried a few times, and does not keep the disk busy after that.
        pairings.wait_idle();
        let tries = pairings.disk.writes();
        assert!((TRIES.into()..=2 * usize::from(TRIES)).contains(&tries), "{tries}");
        assert!(files.results().is_empty(), "given up");
        assert!(!pairings.is_saved() && pairings.problem().is_some());
        assert_eq!(pairings.shown().hosts[0].selected_display_id.as_deref(), Some("last"));
        drop(busy);
        if end {
            files.end();
        } else {
            pairings.set_clipboard("b", false);
            pairings.wait_idle();
        }
        assert!(pairings.is_saved() && pairings.problem().is_none());
        let saved = files.other().load().hosts;
        assert_eq!(saved[0].selected_display_id.as_deref(), Some("last"));
        assert_eq!(saved[1].selected_display_id.as_deref(), Some("b"));
    }
    // A pairing that another client has replaced meanwhile gets no old choice.
    let files = Files::new(&[host("a", "1")]);
    let busy = files.other().lock().unwrap();
    files.pairings.set_display("a", "old".into());
    files.pairings.wait_idle();
    let mut json = files.json();
    json["hosts"][0]["authToken"] = "other".into();
    fs::write(files.dir.path().join("hosts"), json.to_string()).unwrap();
    drop(busy);
    files.end();
    assert_eq!(files.results(), [false]);
    assert_eq!(files.json(), json);
}

#[test]
fn a_new_pairing_and_one_after_a_removal_here_are_saved_at_the_end() {
    let files = Files::new(&[host("a", "1")]);
    let pairings = &files.pairings;
    pairings.disk.hold();
    pairings.change(Change::Unpair(host("a", "1")));
    pairings.pair(host("a", "2"), None, 0);
    // The first of these is not saved yet when the second one replaces it.
    pairings.pair(host("b", "1"), None, 0);
    pairings.pair(host("b", "2"), None, 0);
    let end = pairings.finish();
    pairings.disk.release();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    runtime.block_on(async { tokio::time::timeout(Duration::from_secs(20), end).await.unwrap() });
    assert_eq!(files.results(), [true; 4]);
    assert_eq!(files.other().load().hosts, [host("a", "2"), host("b", "2")]);
}

#[test]
fn a_pairing_is_saved_even_if_its_attempt_cannot_be_cleared() {
    let id = deskpane_iroh::SecretKey::generate().public();
    let record =
        PairedHostRecord { cert_fingerprint: id.to_string(), ..host(&deskpane_iroh::device_id(id), "1") };
    let files = Files::new(&[]);
    fs::create_dir(files.dir.path().join("pending")).unwrap();
    files.pairings.pair(record.clone(), Some([1; 16]), 0);
    files.pairings.wait_idle();
    assert_eq!(files.results(), [true]);
    // The same for the preferences of a removed device.
    fs::create_dir(files.dir.path().join("prefs")).unwrap();
    files.pairings.change(Change::Unpair(record));
    files.end();
    assert_eq!(files.results(), [true]);
    assert_eq!(files.other().load().hosts, []);
}

#[test]
fn wake_interfaces_are_recorded_backfilled_and_replaced() {
    use deskpane_protocol::{PhysicalInterface, PhysicalInterfaceKind};
    let wired = PhysicalInterface {
        name: "Ethernet".into(),
        mac_address: "aa:bb:cc:dd:ee:01".into(),
        kind: PhysicalInterfaceKind::Ethernet,
    };
    let wireless = PhysicalInterface {
        name: "Wi-Fi".into(),
        mac_address: "aa:bb:cc:dd:ee:02".into(),
        kind: PhysicalInterfaceKind::Wireless,
    };
    // A pairing made before wake information was recorded has none.
    let files = Files::new(&[host("a", "1")]);
    let pairings = &files.pairings;
    assert!(pairings.set_wake_interfaces("a", &[wired.clone(), wireless.clone()]));
    // The same report again changes nothing.
    assert!(!pairings.set_wake_interfaces("a", &[wired.clone(), wireless.clone()]));
    pairings.wait_idle();
    assert_eq!(files.results(), [true]);
    assert_eq!(
        pairings.shown().hosts[0].wake_interfaces,
        vec![wired.clone(), wireless.clone()]
    );
    assert_eq!(files.json()["hosts"][0]["wakeInterfaces"][0]["mac_address"], "aa:bb:cc:dd:ee:01");
    // An interface that disappears is dropped on the next report.
    assert!(pairings.set_wake_interfaces("a", &[wireless.clone()]));
    files.end();
    assert_eq!(files.other().load().hosts[0].wake_interfaces, vec![wireless]);
    // A host that is not paired is left alone: the queued change fails
    // on write and the saved list is untouched.
    let _ = pairings.set_wake_interfaces("missing", &[wired]);
    files.end();
    assert_eq!(files.other().load().hosts.len(), 1);
}

#[test]
fn an_empty_refresh_clears_stale_wake_interfaces() {
    use deskpane_protocol::{PhysicalInterface, PhysicalInterfaceKind};
    let wired = PhysicalInterface {
        name: "Ethernet".into(),
        mac_address: "aa:bb:cc:dd:ee:01".into(),
        kind: PhysicalInterfaceKind::Ethernet,
    };
    let mut record = host("a", "1");
    record.wake_interfaces = vec![wired];
    let files = Files::new(&[record]);
    let pairings = &files.pairings;
    // The Host reports no physical interfaces any more.
    assert!(pairings.set_wake_interfaces("a", &[]));
    pairings.wait_idle();
    assert!(pairings.shown().hosts[0].wake_interfaces.is_empty());
    files.end();
    assert!(files.other().load().hosts[0].wake_interfaces.is_empty());
    assert!(files.json()["hosts"][0].get("wakeInterfaces").is_none());
}

#[test]
fn re_pairing_with_no_interfaces_clears_the_old_record() {
    use deskpane_protocol::{PhysicalInterface, PhysicalInterfaceKind};
    let wired = PhysicalInterface {
        name: "Ethernet".into(),
        mac_address: "aa:bb:cc:dd:ee:01".into(),
        kind: PhysicalInterfaceKind::Ethernet,
    };
    let mut old = host("a", "1");
    old.wake_interfaces = vec![wired];
    let files = Files::new(&[old]);
    let pairings = &files.pairings;
    // Paired again, this time the Host reported no interfaces.
    pairings.pair(host("a", "2"), None, 0);
    files.end();
    assert!(files.other().load().hosts[0].wake_interfaces.is_empty());
}
