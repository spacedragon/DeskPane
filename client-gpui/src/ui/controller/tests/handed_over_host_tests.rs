//! Follows a fixed order of synthetic copies with a Host on another computer,
//! which acts on what arrives in its clipboard. The Host leaves its address and
//! pairing code in a private directory, and nobody prints them. Before the code
//! is used, the Host must have the public key that people agreed on.
//!
//! 1. `identity` makes the key of this end in `DESKPANE_TEST_PROFILE` and
//!    prints the digest of its public half for the other end to check. It also
//!    binds `DESKPANE_TEST_ADDRESS` once, and tries `DESKPANE_TEST_HANDOFF`.
//! 2. `the_agreed_order_works_with_a_handed_over_host` runs with
//!    `DESKPANE_TEST_HANDOFF` (`ssh-name:/directory`), `DESKPANE_TEST_HOST_DIGEST`,
//!    `DESKPANE_TEST_ADDRESS` (the one local address to use) and the profile.
//!    It deletes the profile at the end.
//!
//! The Host shows with an empty file of mode 0600 that it saw M2 on its own
//! clipboard, `m2-visible` or `DESKPANE_TEST_SEEN_M2`. Only then M3 follows.
//! `DESKPANE_TEST_READY` names a file that this end creates once it waits for
//! `session.json`.
//!
//! With `DESKPANE_TEST_MORE_STEPS` the Host also has to follow `pause`,
//! `resume`, `reopen` and `revoke`: such a file appears in the directory, and
//! the Host answers with `<name>.done`, mode 0600.
//!
//! Without these variables the test plays both ends on loopback.
use super::remote_clipboard_tests::{CHILD, Session, alone, network_app};
use super::*;
use crate::transport::client::wire_log::{self, Wire};
use core::prelude::v1::test; // not the one of gpui
use deskpane_host::{
    config::HostStore,
    desktop::{DesktopBackend, mock::{MockDesktopBackend, RecordedInput}},
    iroh_server::IrohServer,
    session::HostRuntime,
};
use deskpane_iroh::{EndpointId, iroh::TransportAddr};
use deskpane_protocol::KeyCode;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

const MODULE: &str = "handed_over_host_tests";
const HANDOFF: &str = "DESKPANE_TEST_HANDOFF";
const HOST_DIGEST: &str = "DESKPANE_TEST_HOST_DIGEST";
const PROFILE: &str = "DESKPANE_TEST_PROFILE";
const READY: &str = "DESKPANE_TEST_READY";
const SEEN_M2: &str = "DESKPANE_TEST_SEEN_M2";
/// The Host on loopback ends the control stream 2.25 s after the paste.
const LEAVES_EARLY: &str = "DESKPANE_TEST_HOST_LEAVES_EARLY";
const M2_VISIBLE: &str = "m2-visible";
/// Includes the wait until the Host has started.
const LIMIT: Duration = Duration::from_secs(240);
/// From the end of the paste. The Host looks for three seconds.
const OBSERVED: Duration = Duration::from_secs(4);
/// Pairing and the session each.
const STAGE: Duration = Duration::from_secs(120);

const M1: &str = "DP-M1-中文🙂";
const M2: &str = "DP-M2";
const M3: &str = "DP-M3";
const M4: &str = "DP-M4";
const M5: &str = "DP-M5";
const M6: &str = "DP-M6";
const D1: &str = "DP-D1-回传🚀";
const D2: &str = "DP-D2";
const D3: &str = "DP-D3";
/// These must never reach the Host.
const OFF: &str = "DP-OFF";
const PAUSED: &str = "DP-PAUSED";
const BETWEEN: &str = "DP-BETWEEN";
const REVOKED: &str = "DP-REVOKED";

/// SHA-256 of the 32 bytes of the public key, in lower case.
fn digest(id: &EndpointId) -> String {
    Sha256::digest(id.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(serde::Deserialize)]
struct Handed {
    address: String,
    code: String,
    port: Option<u16>,
}

/// Prints what went over the network, whether or not the run succeeds.
struct PrintLog(Instant);

impl Drop for PrintLog {
    fn drop(&mut self) {
        for (at, entry) in wire_log::since(0) {
            println!("\nstep wire {:.3}s {entry:?}", (at - self.0).as_secs_f32());
        }
    }
}

/// A directory with mode 0700, on this computer or behind an SSH name.
#[derive(Clone)]
struct Handoff {
    ssh: Option<String>,
    dir: String,
}

impl Handoff {
    fn new(place: &str) -> Self {
        match place.split_once(':') {
            Some((name, dir)) => Self { ssh: Some(name.into()), dir: dir.into() },
            None => Self { ssh: None, dir: place.into() },
        }
    }

    /// Waits for a file with mode 0600, and deletes it once read. The output
    /// is never part of an error.
    fn take(&self, before: &str, file: &str, limit: Duration) -> Vec<u8> {
        self.wait(before, file, &format!("cat {file}; rm {file}"), limit).expect(file)
    }

    /// Nothing if there is no such file within `limit`.
    fn wait(&self, before: &str, file: &str, then: &str, limit: Duration) -> Option<Vec<u8>> {
        assert!(self.dir.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c)));
        let script = format!(
            r#"set -e; umask 077; cd {}; [ -n "$(find . -maxdepth 0 -perm 700)" ]; {before}
            n=0; until [ -e {file} ]; do n=$((n+1)); [ $n -lt {} ]; sleep 0.2; done
            [ -n "$(find {file} -type f -perm 600)" ]; {then}"#,
            self.dir,
            limit.as_secs() * 5
        );
        let mut command = match &self.ssh {
            Some(name) => {
                let mut ssh = Command::new("ssh");
                ssh.args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", name]);
                ssh
            }
            None => {
                let mut shell = Command::new("/bin/sh");
                shell.arg("-c");
                shell
            }
        };
        let output = command.arg(script).output().unwrap();
        output.status.success().then_some(output.stdout)
    }

    /// Has the other end do something that no copied text can tell it.
    fn ask(&self, step: &str) {
        self.take(&format!(": > {step}"), &format!("{step}.done"), Duration::from_secs(20));
    }
}

/// The key, the pairing and the pasteboard are gone after the run.
struct Cleanup {
    profile: PathBuf,
    pasteboard: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let release = format!(
            r#"ObjC.import("AppKit"); $.NSPasteboard.pasteboardWithName("{}").releaseGlobally"#,
            self.pasteboard
        );
        let _ = Command::new("/usr/bin/osascript").args(["-l", "JavaScript", "-e", &release]).output();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

fn private_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::Permissions::from_mode(0o700);
    tempfile::Builder::new().permissions(mode).tempdir().unwrap()
}

fn private(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    dir.symlink_metadata().is_ok_and(|meta| meta.is_dir() && meta.permissions().mode() & 0o777 == 0o700)
}

/// What another program finds on the pasteboard of this test.
fn seen_by_others(pasteboard: &str) -> String {
    let script = format!(
        r#"ObjC.import("AppKit");
        ObjC.unwrap($.NSPasteboard.pasteboardWithName("{pasteboard}")
            .stringForType("public.utf8-plain-text"))"#
    );
    let output = Command::new("/usr/bin/osascript").args(["-l", "JavaScript", "-e", &script]).output().unwrap();
    String::from_utf8(output.stdout).unwrap().trim_end().to_owned()
}

#[test]
#[ignore = "prepares a run with another computer"]
fn identity() {
    let profile = PathBuf::from(std::env::var_os(PROFILE).unwrap());
    assert!(private(&profile));
    let key = profile.join("client_iroh.key");
    println!("digest {}", digest(&deskpane_iroh::load_secret(&key).unwrap().public()));

    let runtime = crate::transport::client::shared_runtime();
    let endpoint = runtime.block_on(crate::transport::IrohTransport::new(key).rehearse());
    only_one_address();
    println!("bound to {:?} only", endpoint.bound_sockets());
    runtime.block_on(endpoint.close());

    // Use an own directory there, not the one of the Host.
    if let Ok(place) = std::env::var(HANDOFF) {
        let found = Handoff::new(&place).take("echo 中文🙂 > probe", "probe", Duration::from_secs(5));
        assert_eq!(found, "中文🙂\n".as_bytes());
        println!("picked up a file and deleted it");
    }
}

#[test]
fn an_early_end_leaves_the_observation_incomplete() {
    NativeBridge::isolate_test_process();
    if std::env::var_os(HANDOFF).is_some() {
        return;
    }
    let (ok, text) = run_child(true);
    // The end of the stream was read as such, not as an error of QUIC. The Host
    // closes the connection right after that, so its reason may be here or not.
    let closed = format!("{}, ", deskpane_i18n::host_closed_connection());
    let ended = |line: &str| {
        let rest = line.strip_prefix("observation incomplete, control stream ended after ")?;
        let (after, why) = rest.split_once("s: ")?;
        why.starts_with(&closed).then(|| after.parse::<f32>().unwrap())
    };
    assert!(!ok && text.lines().find_map(ended).is_some_and(|after| after >= 2.0), "{text}");
}

#[test]
fn the_agreed_order_works_with_a_handed_over_host() {
    NativeBridge::isolate_test_process();
    let (ok, text) = run_child(false);
    assert!(ok && text.contains("1 passed"), "{text}");
    for line in text.lines().filter(|line| line.starts_with("step ")) {
        println!("{line}");
    }
}

fn run_child(leaves_early: bool) -> (bool, String) {
    let remote = std::env::var_os(HANDOFF).is_some();
    let profile = match std::env::var_os(PROFILE).filter(|_| remote) {
        Some(profile) => PathBuf::from(profile),
        None => private_dir().keep(),
    };
    assert!(private(&profile));
    let cleanup = Cleanup {
        pasteboard: format!("com.deskpane.test.{}", uuid::Uuid::new_v4()),
        profile,
    };
    let mut command = alone(MODULE, "child", &cleanup.profile);
    command.env("DESKPANE_PASTEBOARD", &cleanup.pasteboard);
    if remote {
        assert!(cleanup.profile.join("client_iroh.key").exists());
        assert!(std::env::var_os("DESKPANE_TEST_ADDRESS").is_some());
        command.env_remove("DESKPANE_LOOPBACK_ONLY");
    } else {
        command.env("DESKPANE_LOOPBACK_ONLY", "1").env_remove("DESKPANE_TEST_ADDRESS");
    }
    if leaves_early {
        command.env(LEAVES_EARLY, "1");
    }
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    (output.status.success(), text.into_owned())
}

#[test]
#[ignore = "started by the_agreed_order_works_with_a_handed_over_host"]
fn child() {
    NativeBridge::isolate_test_process();
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let pasteboard = std::env::var("DESKPANE_PASTEBOARD").unwrap();
    assert!(NativeBridge::clipboard_supported(), "expected a private test pasteboard");
    std::thread::spawn(|| {
        std::thread::sleep(LIMIT);
        eprintln!("the run took too long");
        std::process::exit(1);
    });
    let more = std::env::var_os(HANDOFF).is_none() || std::env::var_os("DESKPANE_TEST_MORE_STEPS").is_some();
    let start = Instant::now();
    let _log = PrintLog(start);
    let step = |name: &str| println!("\nstep {:.1}s {name}", start.elapsed().as_secs_f32());

    let local = private_dir();
    let (handoff, expected, other_end) = match std::env::var(HANDOFF) {
        Ok(place) => (Handoff::new(&place), std::env::var(HOST_DIGEST).unwrap(), None),
        Err(_) => {
            let early = std::env::var_os(LEAVES_EARLY).is_some();
            let start = if early { end_that_leaves_early } else { other_end };
            let (digest, end) = start(local.path());
            (Handoff::new(local.path().to_str().unwrap()), digest, Some(end))
        }
    };
    let remote = other_end.is_none();
    let seen_m2 = std::env::var(SEEN_M2).unwrap_or(M2_VISIBLE.into());

    // The pairing code goes only to the key that was agreed on.
    let handed: Handed = {
        let ready = std::env::var(READY).map(|name| format!("[ ! -e {name} ]; : > {name}"));
        let before = format!("[ ! -e {seen_m2} ]; {}", ready.unwrap_or(":".into()));
        serde_json::from_slice(&handoff.take(&before, "session.json", STAGE)).unwrap()
    };
    let ticket = handed.address.strip_prefix(deskpane_iroh::PREFIX).unwrap();
    let address = deskpane_iroh::parse_ticket(ticket).ok().unwrap();
    assert_eq!(digest(&address.id), expected);
    let routes: Vec<_> = address.addrs.iter().collect();
    assert!(
        matches!(routes[..], [TransportAddr::Ip(std::net::SocketAddr::V4(route))]
            if if remote { route.ip().is_private() } else { route.ip().is_loopback() }),
        "not a single private address"
    );
    step("identity of the Host checked");

    let mut app = network_app();
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    use crate::transport::code::{Plan, Request, Way};
    let codes = ctrl.read_with(&app, |ctrl, _| ctrl.codes.clone());
    let way = if remote {
        Way::Nearby(handed.address.clone())
    } else {
        Way::Address { host: "127.0.0.1".into(), port: handed.port.unwrap() }
    };
    let pairing = codes.run(Request {
        plan: Plan::New(way), code: zeroize::Zeroizing::new(handed.code), name: "Clipboard test".into(),
    });
    let pairing = async { tokio::time::timeout(STAGE, pairing).await };
    let mut record = crate::transport::client::shared_runtime().block_on(pairing).unwrap().unwrap().record;
    assert_eq!(record.cert_fingerprint, address.id.to_string());
    record.address = handed.address;
    record.clipboard_enabled = true;
    let host_id = record.host_id.clone();
    let mut session = Session { app: &mut app, ctrl, host: handoff };
    session.save(&record);
    session.copy("private before the session");
    let session_start = Instant::now();
    session.connect(&host_id);
    let size = session.ctrl.read_with(session.app, |ctrl, _| {
        ctrl.current_frame.as_ref().map(|frame| (frame.width, frame.height, ctrl.network_video_codec))
    });
    step(&format!("in control, picture {size:?}"));
    session.settle();

    only_one_address();

    session.copy(M1);
    assert_eq!(seen_by_others(&pasteboard), M1);
    session.arrives(D1);
    assert_eq!(seen_by_others(&pasteboard), D1);
    step("M1 there and D1 back");
    session.confirmed(M2);
    step("M2 confirmed");
    session.seen(&seen_m2);
    step("M2 seen by the Host's own reader");
    session.confirmed(M3);
    session.arrives(D2);
    step("M2 and M3 confirmed, D2 back");

    let copies = wire_log::since(0);
    let copies = copies.iter().filter(|(_, entry)| matches!(entry, Wire::Copy { .. })).count();
    assert_eq!(copies, 3, "something went back");
    let before = wire_log::since(0).len();
    session.switch(&host_id, false);
    session.copy(OFF);
    session.settle();
    session.switch(&host_id, true);
    session.pasted(M4, before);
    session.observe(OBSERVED);
    assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some(M4));
    step("OFF kept here, no echo of M4 for 4 s in the open session");
    assert!(session_start.elapsed() < STAGE);
    if !more {
        session.ctrl.update(session.app, |ctrl, _| ctrl.disconnect_host());
        session.settle();
        step("disconnected");
        return;
    }

    session.host.ask("pause");
    session.copy(PAUSED);
    session.settle();
    session.host.ask("resume");
    session.settle();
    session.confirmed(M5);
    step("PAUSED not written, M5 confirmed after access came back");

    session.ctrl.update(session.app, |ctrl, _| ctrl.disconnect_host());
    session.copy(BETWEEN);
    session.host.ask("reopen");
    session.connect(&host_id);
    only_one_address();
    session.settle();
    session.confirmed(M6);
    session.arrives(D3);
    step("connected again, BETWEEN kept here, M6 there and D3 back");

    session.host.ask("revoke");
    session.until("the end of the session", |ctrl| !ctrl.host_link().is_connected());
    session.copy(REVOKED);
    session.settle();
    assert_eq!(seen_by_others(&pasteboard), REVOKED);
    step("revoked");
    if let Some(end) = other_end {
        assert_eq!(end.join().unwrap(), [M1, D1, M2, M3, D2, M4, M5, M6, D3]);
    }
}

impl Session<'_, Handoff> {
    fn text() -> Option<String> {
        NativeBridge::local_clipboard_read_string()
    }

    /// The session goes on while this waits for the Host's file.
    #[track_caller]
    fn seen(&mut self, file: &str) {
        let (tx, answer) = std::sync::mpsc::channel();
        let (handoff, name) = (self.host.clone(), file.to_owned());
        std::thread::spawn(move || {
            let found = handoff.wait("", &name, &format!("[ ! -s {name} ]"), Duration::from_secs(10));
            let _ = tx.send(found.is_some());
        });
        let answer = std::cell::RefCell::new((answer, None));
        self.until(file, |_| {
            let (receiver, result) = &mut *answer.borrow_mut();
            *result = result.or(receiver.try_recv().ok());
            result.is_some()
        });
        assert_eq!(answer.into_inner().1, Some(true), "the Host did not show within 10 s that it saw M2");
    }

    /// Time for anything unwanted to happen.
    fn settle(&mut self) {
        let start = Instant::now();
        self.until("a second", |_| start.elapsed() > Duration::from_secs(1));
    }

    /// Text of the Host, which must not go back there.
    #[track_caller]
    fn arrives(&mut self, text: &str) {
        self.until(text, |_| Self::text().as_deref() == Some(text));
        let count = NativeBridge::clipboard_change_count();
        self.settle();
        assert_eq!(NativeBridge::clipboard_change_count(), count);
    }

    #[track_caller]
    fn confirmed(&mut self, text: &str) {
        let synced = |ctrl: &AppController| ctrl.clipboard_controller.last_synced_at;
        let before = self.ctrl.read_with(self.app, |ctrl, _| synced(ctrl));
        self.copy(text);
        // The next text of the Host may already be here, but does not count.
        self.until(text, |ctrl| synced(ctrl) != before && !ctrl.clipboard_controller.unconfirmed());
    }

    fn switch(&mut self, host_id: &str, on: bool) {
        self.ctrl.update(self.app, |ctrl, _| ctrl.set_clipboard_sync(host_id, on));
    }

    /// Nothing comes back for `time` after the paste left. An answer is only
    /// possible while the control stream is open, so its end leaves this open.
    #[track_caller]
    fn observe(&mut self, time: Duration) {
        let log = wire_log::since(0);
        let released = |(_, entry): &(Instant, Wire)| *entry == Wire::Key(KeyCode::KeyV, false);
        let last = log.iter().rposition(released).expect("no paste");
        let (start, count) = (log[last].0, NativeBridge::clipboard_change_count());
        self.until("the end of the observation", |_| {
            for (at, entry) in wire_log::since(last + 1) {
                // A stalled thread looks late, and finds more than belongs here.
                if at - start > time {
                    continue;
                }
                let after = (at - start).as_secs_f32();
                match entry {
                    Wire::End(why) => panic!("observation incomplete, control stream ended after {after:.3}s: {why}"),
                    Wire::HostCopy { name, .. } => panic!("{name} came back after {after:.3}s"),
                    _ => {}
                }
            }
            assert_eq!(NativeBridge::clipboard_change_count(), count);
            start.elapsed() >= time
        });
    }

    /// Copies and pastes at once. The shortcut waits for the confirmation.
    #[track_caller]
    fn pasted(&mut self, text: &str, log_before: usize) {
        let synced = |ctrl: &AppController| ctrl.clipboard_controller.last_synced_at;
        let before = self.ctrl.read_with(self.app, |ctrl, _| synced(ctrl));
        self.copy(text);
        self.shortcut();
        assert!(self.waiting());
        self.until("paste", |ctrl| {
            let waiting = ctrl.input_controller.paste_waiting_since().is_some();
            assert!(waiting || synced(ctrl) != before, "sent without a confirmation");
            !waiting
        });
        let refused = self.ctrl.read_with(self.app, |ctrl, _| {
            ctrl.session_toast.as_ref().is_some_and(|toast| toast.level == NoticeLevel::Warning)
        });
        assert!(!refused);
        self.settle();
        // Control alone may leave earlier. It does nothing by itself.
        let mut log: Vec<_> = wire_log::since(log_before).into_iter().map(|(_, entry)| entry).collect();
        log.retain(|entry| !matches!(entry, Wire::Key(KeyCode::ControlLeft, _)));
        let [Wire::Copy { id: sent, .. }, Wire::Answer { id: answered, applied: true, .. }, keys @ ..] = &log[..] else {
            panic!("{log:?}")
        };
        assert_eq!(sent, answered);
        assert_eq!(keys, [Wire::Key(KeyCode::KeyV, true), Wire::Key(KeyCode::KeyV, false)]);
        println!("\nstep on the wire: 1 copy, its answer \"written\", then V down and up once");
    }
}

/// This process has no socket on any other address, also not for discovery.
#[track_caller]
fn only_one_address() {
    let mine = std::env::var("DESKPANE_TEST_ADDRESS").unwrap_or("127.0.0.1".into());
    let pid = std::process::id().to_string();
    let output = Command::new("/usr/sbin/lsof").args(["-nP", "-a", "-p", &pid, "-i", "-Fn"]).output().unwrap();
    let output = String::from_utf8(output.stdout).unwrap();
    let sockets: Vec<_> = output.lines().filter_map(|line| line.strip_prefix('n')).collect();
    assert!(!sockets.is_empty() && sockets.iter().all(|s| s.starts_with(&format!("{mine}:"))), "{sockets:?}");
}

/// The file is complete as soon as it has its name.
fn write_file(dir: &Path, file: &str, text: &str) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let part = dir.join(format!("{file}.part"));
    let mut options = std::fs::OpenOptions::new();
    let mut out = options.write(true).create_new(true).mode(0o600).open(&part).unwrap();
    out.write_all(text.as_bytes()).unwrap();
    std::fs::rename(part, dir.join(file)).unwrap();
}

/// What the other end does when its clipboard shows `text`.
fn react(desktop: &MockDesktopBackend, dir: &Path, text: &str) {
    match text {
        M1 => desktop.simulate_local_clipboard_copy(D1),
        M2 => write_file(dir, M2_VISIBLE, ""),
        M3 => desktop.simulate_local_clipboard_copy(D2),
        M6 => desktop.simulate_local_clipboard_copy(D3),
        _ => {}
    }
}

/// A Host whose local user ends the visit 2.25 s after the paste arrived.
fn end_that_leaves_early(dir: &Path) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use deskpane_host::local::{ForegroundHost, ForegroundOptions, Request};
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut changes = desktop.subscribe_clipboard_changes();
    let state = tempfile::tempdir().unwrap();
    let host = ForegroundHost::start(ForegroundOptions {
        dir: state.path().into(),
        listen: ([127, 0, 0, 1], 0).into(),
        desktop: desktop.clone(),
        input_error: Box::new(|| None),
        ordinary: || true,
        configure: Box::new(|host| {
            crate::platform::mock_media::install(host);
        }),
    })
    .unwrap();
    let status = host.call(deskpane_host::local::Use::Pair.request(false)).unwrap();
    let iroh = status.iroh.unwrap();
    let address = format!("iroh:{}", iroh.ticket.unwrap());
    let handed = serde_json::json!({ "address": address, "port": host.address.port(), "code": status.code.unwrap() });
    write_file(dir, "session.json", &handed.to_string());
    let dir = dir.to_owned();
    let end = std::thread::spawn(move || {
        let _state = state;
        let released = RecordedInput::Key { key: KeyCode::KeyV, pressed: false, repeat: false };
        while !desktop.recorded_inputs().contains(&released) {
            while let Ok(text) = changes.try_recv() {
                react(&desktop, &dir, &text);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(2250));
        host.call(Request::Disconnect {}).unwrap();
        // The connection itself stays for a moment.
        std::thread::sleep(Duration::from_secs(5));
        Vec::new()
    });
    (digest(&iroh.endpoint_id.parse().unwrap()), end)
}

/// The other end for loopback. It returns every text its clipboard had.
fn other_end(dir: &Path) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let (ready, started) = std::sync::mpsc::channel();
    let dir = dir.to_owned();
    let end = std::thread::spawn(move || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let write = |file: &str, text: &str| write_file(&dir, file, text);
            let store = HostStore::new(tempfile::tempdir().unwrap().keep()).unwrap();
            let state = store.load_state().unwrap();
            let desktop = Arc::new(MockDesktopBackend::default());
            let mut changes = desktop.subscribe_clipboard_changes();
            let mut host = HostRuntime::new(store.clone(), state, desktop.clone(), None);
            crate::platform::mock_media::install(&mut host);
            let host = Arc::new(host);
            let server = IrohServer::start_with_options(host.clone(), 0, true).await.unwrap().unwrap();
            while server.status().ticket.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let status = server.status();
            ready.send(digest(&status.endpoint_id.parse().unwrap())).unwrap();
            let identity = store.load_or_generate_tls("Test").unwrap();
            let tls = deskpane_host::server::start_tls_server("127.0.0.1:0", &identity, host.clone()).await.unwrap();
            let code = host.create_code(deskpane_code::Purpose::LongTerm, false).await.unwrap().to_string();
            let address = format!("iroh:{}", status.ticket.unwrap());
            write("session.json", &serde_json::json!({ "address": address, "port": tls.local_addr.port(), "code": code }).to_string());

            let mut seen = Vec::new();
            let mut steps = ["pause", "resume", "reopen", "revoke"].into_iter().peekable();
            loop {
                while let Ok(text) = changes.try_recv() {
                    react(&desktop, &dir, &text);
                    seen.push(text);
                }
                if let Some(step) = steps.next_if(|step| std::fs::remove_file(dir.join(step)).is_ok()) {
                    let device = host.state.lock().await.paired_clients[0].clone();
                    let (id, token) = (&device.client_id, &device.auth_token);
                    match step {
                        "pause" => {
                            let paste =
                                RecordedInput::Key { key: KeyCode::KeyV, pressed: true, repeat: false };
                            assert_eq!(desktop.recorded_inputs().iter().filter(|i| **i == paste).count(), 1);
                            assert!(host.set_clipboard_enabled(id, token, false).await.unwrap());
                        }
                        "resume" => assert!(host.set_clipboard_enabled(id, token, true).await.unwrap()),
                        "revoke" => assert!(host.revoke_client(id).await.unwrap()),
                        _ => {}
                    }
                    write(&format!("{step}.done"), "");
                } else if steps.peek().is_none() {
                    // Long enough for the last copy of the other end.
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    seen.extend(std::iter::from_fn(|| changes.try_recv().ok()));
                    server.shutdown().await;
                    let _ = std::fs::remove_dir_all(store.dir());
                    return seen;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    });
    (started.recv().unwrap(), end)
}
