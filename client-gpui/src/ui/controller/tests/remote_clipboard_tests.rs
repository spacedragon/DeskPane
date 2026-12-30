//! Copies and pastes between this computer and a Host elsewhere. The
//! controller, the network and the clipboard on both ends are real, but the
//! local one is a private pasteboard and there is no window. The test tells
//! the Host fixture through a pipe what to do there. By default that is
//! `host_fixture` below, on loopback. To use another computer, set
//! `DESKPANE_TEST_HOST_COMMAND` to a command that starts a fixture there which
//! understands the same instructions.
use super::*;
use core::prelude::v1::test; // not the one of gpui
use deskpane_host::{
    config::HostStore,
    desktop::{
        DesktopBackend,
        mock::{MockDesktopBackend, RecordedInput},
    },
    iroh_server::IrohServer,
    session::HostRuntime,
};
use deskpane_protocol::KeyCode;
use gpui_kit::{Entity, TestAppContext};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
};

#[cfg(deskpane_isolated_tests)]
#[path = "recovery.rs"]
mod recovery;

const MODULE: &str = "remote_clipboard_tests";
const HOST_COMMAND: &str = "DESKPANE_TEST_HOST_COMMAND";
pub(super) const CHILD: &str = "DESKPANE_TEST_REMOTE_CLIPBOARD_CHILD";

fn reply(line: &str) {
    println!("\nfixture {line}");
    std::io::stdout().flush().unwrap();
}

/// Starts a test of this binary by itself, away from the user's profile.
pub(super) fn alone(module: &str, name: &str, profile: &std::path::Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &format!("ui::controller::{module}::{name}")])
        .args(["--ignored", "--nocapture"])
        .env(CHILD, "1")
        .env_remove("DESKPANE_PASTEBOARD")
        .env(crate::platform::PROFILE_VAR, profile);
    command
}

struct Host {
    child: Child,
    input: ChildStdin,
    lines: async_channel::Receiver<String>,
}

impl Host {
    fn start(mut command: Command) -> Self {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = async_channel::unbounded();
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                if let Some(line) = line.trim_end().strip_prefix("fixture ") {
                    let _ = tx.send_blocking(line.to_owned());
                }
            }
        });
        Self { input: child.stdin.take().unwrap(), child, lines }
    }

    fn read(&self) -> String {
        let read = async { tokio::time::timeout(Duration::from_secs(20), self.lines.recv()).await };
        let line = crate::transport::client::shared_runtime().block_on(read);
        line.expect("the Host did not answer").expect("the Host stopped")
    }

    fn command(&mut self, command: &str) -> String {
        writeln!(self.input, "{command}").unwrap();
        self.read()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An app that threads of the network wake. Without `allow_parking`, GPUI's
/// scheduler takes a backtrace with symbols on every such wake, and holds its
/// lock meanwhile. On macOS the first one can take over six seconds. The client
/// then sends no heartbeat in time, and the Host rightly ends the session.
pub(super) fn network_app() -> TestAppContext {
    let app = TestAppContext::single();
    app.executor().allow_parking();
    app.update(gpui_kit::init);
    app
}

/// This end. `H` is how the test reaches the other one.
pub(super) struct Session<'a, H> {
    pub app: &'a mut TestAppContext,
    pub ctrl: Entity<AppController>,
    pub host: H,
}

impl<H> Session<'_, H> {
    /// Handles what the network delivered, until `done`.
    #[track_caller]
    pub fn until(&mut self, what: &str, done: impl Fn(&AppController) -> bool) {
        let start = Instant::now();
        loop {
            self.app.run_until_parked();
            self.ctrl.update(self.app, |ctrl, _| {
                // The window would draw the picture and report it.
                if let Some(frame) = ctrl.current_frame.as_ref().map(|frame| frame.sequence) {
                    ctrl.stream.draw_without_window(frame);
                }
                ctrl.on_periodic_tick(1);
            });
            if self.ctrl.read_with(self.app, |ctrl, _| done(ctrl)) {
                return;
            }
            let link = self.ctrl.read_with(self.app, |ctrl, _| ctrl.host_link().clone());
            assert!(start.elapsed() < Duration::from_secs(15), "timed out: {what}, {link:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn copy(&mut self, text: &str) {
        assert!(NativeBridge::local_clipboard_write_string(text));
    }

    pub fn shortcut(&mut self) {
        for (key, pressed) in [
            (KeyCode::ControlLeft, true),
            (KeyCode::KeyV, true),
            (KeyCode::KeyV, false),
            (KeyCode::ControlLeft, false),
        ] {
            let key = crate::bridge::RawKeyEvent {
                captured: Instant::now(),
                key,
                pressed,
                is_repeat: false,
                modifier_bits: 0,
            };
            self.ctrl
                .update(self.app, |ctrl, cx| ctrl.handle_bridge_event(BridgeEvent::RawKey(key), cx));
        }
    }

    pub fn waiting(&self) -> bool {
        self.ctrl.read_with(self.app, |ctrl, _| ctrl.input_controller.paste_waiting_since().is_some())
    }

    pub fn connect(&mut self, host_id: &str) {
        self.ctrl.update(self.app, |ctrl, _| {
            ctrl.selected_host_id = Some(host_id.to_owned());
            ctrl.media_host_id = Some(host_id.to_owned());
            // No sound here, whatever the Host offers.
            ctrl.video_router.preference = VideoSourcePreference::NetworkIroh;
            ctrl.video_router.network_audio_active = true;
            assert!(ctrl.lifecycle.enter_desktop(Some(host_id)).is_some());
            ctrl.connect_host_by_id(host_id);
        });
        self.until("connection", |ctrl| ctrl.host_link().is_connected());
        self.until("a picture, if there is video", |ctrl| {
            !ctrl.network_video_active() || ctrl.current_frame.is_some()
        });
        self.ctrl.update(self.app, |ctrl, _| {
            ctrl.set_session_window_focused(true);
            if !ctrl.network_video_active() {
                // Without a picture nothing may judge its health.
                ctrl.stream.legacy = true;
                let msgs = ctrl.input_controller.set_video_signal_active(true);
                ctrl.send_control(msgs);
            }
            ctrl.sync_native_control_hooks();
        });
        self.until("clipboard access", |ctrl| ctrl.access.lease.permitted());
    }

    pub fn save(&mut self, record: &PairedHostRecord) {
        self.ctrl.update(self.app, |ctrl, _| {
            ctrl.pair_now(record.clone());
            ctrl.prefs.initialize_profiles(&ctrl.store_data.hosts, Default::default());
        });
    }
}

impl Session<'_, Host> {
    /// Lets the Host act, while events here keep being handled.
    #[track_caller]
    fn check(&mut self, command: &str) {
        writeln!(self.host.input, "{command}").unwrap();
        let lines = self.host.lines.clone();
        self.until(command, |_| !lines.is_empty());
        assert_eq!(self.host.read(), "ok", "{command}");
    }

    #[track_caller]
    fn paste(&mut self, text: &str) {
        self.copy(text);
        self.shortcut();
        self.until("paste", |ctrl| ctrl.input_controller.paste_waiting_since().is_none());
        self.check(&format!("expect {text}"));
    }
}

#[test]
fn a_private_pasteboard_syncs_with_a_host_over_quic() {
    NativeBridge::isolate_test_process();
    let profile = tempfile::tempdir().unwrap();
    let mut command = alone(MODULE, "child", profile.path());
    command.env("DESKPANE_PASTEBOARD", format!("com.deskpane.test.{}", uuid::Uuid::new_v4()));
    if std::env::var_os(HOST_COMMAND).is_none() {
        command.env("DESKPANE_LOOPBACK_ONLY", "1");
    }
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && text.contains("1 passed"), "{text}");
}

#[test]
#[ignore = "started by a_private_pasteboard_syncs_with_a_host_over_quic"]
fn child() {
    NativeBridge::isolate_test_process();
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    assert!(NativeBridge::clipboard_supported(), "expected a private test pasteboard");
    let host_profile = tempfile::tempdir().unwrap();
    let remote = std::env::var(HOST_COMMAND).ok();
    let mut host = Host::start(match &remote {
        Some(command) => {
            let mut shell = Command::new("/bin/sh");
            shell.args(["-c", command]);
            shell
        }
        None => alone(MODULE, "host_fixture", host_profile.path()),
    });

    let mut app = network_app();
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    use crate::transport::code::{Plan, Request, Way};
    let codes = ctrl.read_with(&app, |ctrl, _| ctrl.codes.clone());
    let ticket = host.read();
    let code = host.read();
    let way = if remote.is_some() {
        Way::Nearby(ticket)
    } else {
        Way::Address { host: "127.0.0.1".into(), port: host.read().parse().unwrap() }
    };
    let pairing = codes.run(Request {
        plan: Plan::New(way), code: zeroize::Zeroizing::new(code), name: "Clipboard test".into(),
    });
    let mut record = crate::transport::client::shared_runtime().block_on(pairing).unwrap().record;
    let host_id = record.host_id.clone();
    record.address = host.command("paired");
    record.clipboard_enabled = true;
    let mut session = Session { app: &mut app, ctrl, host };
    session.save(&record);

    // What was there before the session stays here.
    session.copy("private before the session");
    session.connect(&host_id);
    session.check("active");
    session.check("quiet");

    // From here to the Host, pasted once each.
    for text in ["one 中文 🦀", "two\tタブ 😀"] {
        session.paste(text);
    }
    if remote.is_none() {
        session.check("pasted 2");
    }

    // Too long once encoded. The session goes on.
    session.copy(&"\u{1}".repeat(22_000));
    session.shortcut();
    session.check("quiet");
    session.paste("after the long text");

    // From the Host to here, and not back again.
    for text in ["from the Host 🐳", "again 主机"] {
        session.check(&format!("copy {text}"));
        session.until("Host text", |_| {
            NativeBridge::local_clipboard_read_string().as_deref() == Some(text)
        });
        session.check("quiet");
    }

    // The answer about A is already here, unread, when the user copies B.
    session.copy("A");
    session.shortcut();
    assert!(session.waiting());
    assert_eq!(session.host.command("expect A"), "ok");
    std::thread::sleep(Duration::from_millis(500));
    session.copy("B");
    session.until("the old paste to end", |ctrl| {
        ctrl.input_controller.paste_waiting_since().is_none()
    });
    session.check("expect B");
    if remote.is_none() {
        session.check("pasted 3");
    }

    // Withdrawn on the Host. Neither side gets anything any more.
    session.check("withdraw");
    session.copy("private here");
    session.check("quiet");
    session.check("copy private there");
    session.check("quiet");
    assert_eq!(NativeBridge::local_clipboard_read_string().as_deref(), Some("private here"));

    // A new connection starts over.
    session.ctrl.update(session.app, |ctrl, _| ctrl.disconnect_host());
    session.copy("private between sessions");
    record.address = session.host.command("disconnect");
    session.save(&record);
    session.connect(&host_id);
    session.check("active");
    session.check("quiet");
    session.paste("connected again");
    assert_eq!(session.host.command("revoke"), "revoked");
}

/// The Host for loopback, with a desktop that exists only in memory.
#[test]
#[ignore = "started by a_private_pasteboard_syncs_with_a_host_over_quic"]
fn host_fixture() {
    NativeBridge::isolate_test_process();
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    assert!(deskpane_iroh::loopback_only());
    assert!(!NativeBridge::clipboard_supported());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = std::env::var_os(crate::platform::PROFILE_VAR).unwrap();
        let store = HostStore::new(std::path::Path::new(&dir)).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let start = || async {
            let state = store.load_state().unwrap();
            let host = Arc::new(HostRuntime::new(store.clone(), state, desktop.clone(), None));
            let server = IrohServer::start_with_options(host.clone(), 0, true).await.unwrap().unwrap();
            while server.status().ticket.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            reply(&format!("iroh:{}", server.status().ticket.unwrap()));
            (host, server)
        };
        let (mut host, mut server) = start().await;
        let identity = store.load_or_generate_tls("Test").unwrap();
        let tls = deskpane_host::server::start_tls_server("127.0.0.1:0", &identity, host.clone()).await.unwrap();
        reply(&host.create_code(deskpane_code::Purpose::LongTerm, false).await.unwrap());
        reply(&tls.local_addr.port().to_string());
        let mut lines = std::io::stdin().lock().lines().map(Result::unwrap);
        assert_eq!(lines.next().as_deref(), Some("paired"));
        tls.shutdown().await;
        let device = host.state.lock().await.paired_clients[0].clone();
        server.shutdown().await;
        (host, server) = start().await;
        let text = || desktop.get_clipboard_text().unwrap();
        let mut known = text();
        while let Some(line) = tokio::task::block_in_place(|| lines.next()) {
            let (command, rest) = line.split_once(' ').unwrap_or((&line, ""));
            let wait = async |done: &dyn Fn() -> bool| {
                let end = Instant::now() + Duration::from_secs(5);
                while !done() && Instant::now() < end {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(done(), "{line}");
            };
            match command {
                "active" => {}
                "expect" => {
                    wait(&|| text().as_deref() == Some(rest)).await;
                    known = text();
                }
                "copy" => {
                    desktop.simulate_local_clipboard_copy(rest);
                    known = text();
                }
                "quiet" => {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    assert_eq!(text(), known);
                }
                "pasted" => {
                    let paste = RecordedInput::Key { key: KeyCode::KeyV, pressed: true, repeat: false };
                    let count = || desktop.recorded_inputs().iter().filter(|i| **i == paste).count();
                    wait(&|| count() >= rest.parse().unwrap()).await;
                    assert_eq!(count(), rest.parse::<usize>().unwrap());
                }
                "withdraw" => {
                    let off = host.set_clipboard_enabled(&device.client_id, &device.auth_token, false);
                    assert!(off.await.unwrap());
                }
                "disconnect" => {
                    server.shutdown().await;
                    (host, server) = start().await;
                    continue;
                }
                "revoke" => {
                    assert!(host.revoke_client(&device.client_id).await.unwrap());
                    server.shutdown().await;
                    reply("revoked");
                    return;
                }
                other => panic!("unknown instruction {other}"),
            }
            reply("ok");
        }
    });
}
