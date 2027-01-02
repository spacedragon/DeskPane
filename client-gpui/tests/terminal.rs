//! The terminal client against a real Host using ConPTY on Windows and a Unix
//! PTY elsewhere. The opt-in Linux LAN test uses a fixed responder as its shell.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::Receiver;
use deskpane_gpui::model::store::PairedHostRecord;
use deskpane_gpui::model::terminal::{TerminalEmulator, encode_paste};
use deskpane_gpui::transport::{
    DeskPaneTransport, HostTransport, InputRejected, IrohTransport, TerminalClientEvent,
    TerminalConnection, TerminalEvent, TerminalResumeState,
};
use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::iroh_server::IrohServer;
use deskpane_host::server::start_tls_server;
use deskpane_host::session::HostRuntime;
use deskpane_protocol::ErrorCode;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

#[path = "terminal/linux_quic.rs"]
mod linux_quic;

const WAIT: Duration = Duration::from_secs(30);

/// A command that prints `a` and `b` joined, which its echo does not contain.
fn join(a: &str, b: &str) -> String {
    if cfg!(windows) {
        format!("'{a}'+'{b}'")
    } else {
        format!("printf '%s%s\\n' '{a}' '{b}'")
    }
}

struct Fixture {
    runtime: Arc<HostRuntime>,
    fingerprint: String,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        let fingerprint = store
            .load_or_generate_tls("Test")
            .unwrap()
            .fingerprint_sha256;
        state.paired_clients = [("mac", true), ("denied", false)]
            .map(|(id, terminal_enabled)| PairedClient {
                kind: Default::default(),
                client_id: id.into(),
                client_name: id.into(),
                auth_token: format!("{id}-token"),
                clipboard_enabled: false,
                gamepad_enabled: false,
                gamepad_revision: 0,
                terminal_enabled,
                file_transfer_enabled: false,
                paired_at_unix: 1,
            })
            .into();
        let desktop = Arc::new(MockDesktopBackend::default());
        store.save_state(&state).unwrap();
        let runtime = Arc::new(HostRuntime::new(store, state, desktop, None));
        Self {
            runtime,
            fingerprint,
            dir,
        }
    }

    async fn listen(&self) -> deskpane_host::server::RunningHostServer {
        let tls = self.runtime.store.load_or_generate_tls("Test").unwrap();
        start_tls_server("127.0.0.1:0", &tls, self.runtime.clone())
            .await
            .unwrap()
    }

    fn transport(&self) -> Arc<dyn HostTransport> {
        Arc::new(DeskPaneTransport(IrohTransport::new(
            self.dir.path().join("client.key"),
        )))
    }

    fn record(&self, port: u16, client: &str) -> PairedHostRecord {
        PairedHostRecord {
            host_id: "tls-host".into(),
            host_name: "Test".into(),
            address: "127.0.0.1".into(),
            port,
            cert_fingerprint: self.fingerprint.clone(),
            auth_token: format!("{client}-token"),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }
    }

    async fn until_no_shells(&self) {
        timeout(WAIT, async {
            while self.runtime.terminals.running_count() != 0 {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("shells are still running");
    }
}

/// The Host never opens a terminal as Administrator, which is how some CI runners
/// work. There, require that exact refusal through the real client instead.
async fn refused_as_administrator(fixture: &Fixture) -> bool {
    #[cfg(windows)]
    if deskpane_host::elevation::is_process_elevated().unwrap() {
        let host = fixture.listen().await;
        let record = fixture.record(host.local_addr.port(), "mac");
        let mut tab = Tab::new(record, "mac", fixture.transport());
        loop {
            match tab.next().await {
                TerminalClientEvent::Connecting => {}
                TerminalClientEvent::Disconnected {
                    reason,
                    code: Some(ErrorCode::TerminalUnavailable),
                    retryable: false,
                } if reason.contains("Administrator privileges") => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(fixture.runtime.terminals.session_count(), 0);
        return true;
    }
    let _ = fixture;
    false
}

/// What a tab of the terminal window does, without the window.
struct Tab {
    connection: TerminalConnection,
    events: Receiver<TerminalEvent>,
    emulator: TerminalEmulator,
    session_id: String,
    last_seq: u64,
}

impl Tab {
    fn new(record: PairedHostRecord, client: &str, transport: Arc<dyn HostTransport>) -> Self {
        let (connection, events) =
            TerminalConnection::new(record, client.into(), "Mac".into(), transport);
        let tab = Self {
            connection,
            events,
            emulator: TerminalEmulator::new(100, 30),
            session_id: String::new(),
            last_seq: 0,
        };
        tab.connection.connect((100, 30), None);
        tab
    }

    async fn next(&mut self) -> TerminalClientEvent {
        loop {
            let event = timeout(WAIT, self.events.recv())
                .await
                .unwrap_or_else(|_| panic!("no event; screen:\n{}", self.emulator.visible_text()))
                .unwrap();
            if !self.connection.is_current(event.generation) {
                continue;
            }
            match &event.event {
                TerminalClientEvent::Ready(welcome) => {
                    self.session_id = welcome.session_id.clone();
                }
                TerminalClientEvent::Output { seq, bytes, .. } => {
                    assert!(*seq > self.last_seq, "output was replayed");
                    self.last_seq = *seq;
                    let replies = self.emulator.process(bytes);
                    if !replies.is_empty() {
                        self.connection.send_input(&replies).unwrap();
                    }
                }
                _ => {}
            }
            return event.event;
        }
    }

    async fn ready(&mut self) -> bool {
        loop {
            match self.next().await {
                TerminalClientEvent::Connecting => {}
                TerminalClientEvent::Ready(welcome) => return welcome.resumed,
                other => panic!("{other:?}"),
            }
        }
    }

    async fn until_screen(&mut self, what: impl Fn(&str) -> bool) {
        while !what(&self.emulator.visible_text()) {
            match self.next().await {
                TerminalClientEvent::Output { .. } => {}
                other => panic!("{other:?}\n{}", self.emulator.visible_text()),
            }
        }
    }

    async fn until_text(&mut self, text: &str) {
        self.until_screen(|screen| screen.contains(text)).await;
    }

    fn run(&self, command: &str) {
        self.connection
            .send_input(format!("{command}\r").as_bytes())
            .unwrap();
    }

    fn resume(&self) {
        self.connection.connect(
            self.emulator.size(),
            Some(TerminalResumeState {
                session_id: self.session_id.clone(),
                after_output_seq: self.last_seq,
            }),
        );
    }
}

/// Forwards to the Host until told to cut every connection.
async fn proxy(host_port: u16) -> (u16, watch::Sender<u32>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (cut, cut_rx) = watch::channel(0);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut cut = cut_rx.clone();
            cut.mark_unchanged();
            tokio::spawn(async move {
                let mut host = TcpStream::connect(("127.0.0.1", host_port)).await.unwrap();
                tokio::select! {
                    _ = cut.changed() => {}
                    _ = tokio::io::copy_bidirectional(&mut client, &mut host) => {}
                }
            });
        }
    });
    (port, cut)
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_desktop_menu_preserves_an_independent_shell() {
    use deskpane_gpui::transport::{HostClientEvent, HostSessionClient};
    use deskpane_host::local::{DisconnectTarget, LocalHost, Request};
    use deskpane_host::service_clipboard::ServiceClipboard;

    let mut fixture = Fixture::new();
    if refused_as_administrator(&fixture).await {
        return;
    }
    let runtime = Arc::get_mut(&mut fixture.runtime).unwrap();
    runtime.service_gate = Some(watch::channel(true).0);
    runtime.service_clipboard = Some(ServiceClipboard::new(false, || true));
    runtime.video_stream_provider = None;
    runtime.audio_stream_provider = None;
    let local = LocalHost::new(
        fixture.runtime.clone(),
        fixture.fingerprint.clone(),
        None,
        || None,
    );
    let server = fixture.listen().await;
    let record = fixture.record(server.local_addr.port(), "mac");
    let mut tab = Tab::new(record.clone(), "mac", fixture.transport());
    assert!(!tab.ready().await);
    let shell = tab.session_id.clone();
    let open = || async {
        let (desktop, events) = HostSessionClient::with_default_tls();
        desktop.connect(record.clone(), "mac".into(), "Mac".into());
        loop {
            match timeout(WAIT, events.recv()).await.unwrap().unwrap() {
                HostClientEvent::Connected { .. } => return (desktop, events),
                HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => (),
            }
        }
    };
    let (desktop, _events) = open().await;
    let original = local.apply(Request::TrayStatus {}).await.unwrap();
    assert_eq!(original.terminals, 1);
    let menu = original.disconnect_target().unwrap();
    assert!(matches!(menu, DisconnectTarget::Desktop(_)));
    let queued = menu.request(Some(&original)).unwrap();

    // The status read failed while the desktop and shell were both active.
    assert!(menu.request(None).is_none());
    tab.run(&join("status", "failed"));
    tab.until_text("statusfailed").await;

    // The desktop ended while the menu was open. Only the shell remains.
    desktop.disconnect();
    local.wait_until_released().await;
    let ended = local.apply(Request::TrayStatus {}).await.unwrap();
    assert_eq!(ended.disconnect_target(), Some(DisconnectTarget::All));
    assert!(menu.request(Some(&ended)).is_none());
    tab.run(&join("desktop", "ended"));
    tab.until_text("desktopended").await;

    // A queued request must not reach a replacement, even with the same name.
    let (_replacement, _events) = open().await;
    let current = local.apply(Request::TrayStatus {}).await.unwrap();
    assert!(menu.request(Some(&current)).is_none());
    local.apply(queued).await.unwrap();
    tab.run(&join("still", "attached"));
    tab.until_text("stillattached").await;
    assert_eq!(tab.session_id, shell);
    let latest = local.apply(Request::TrayStatus {}).await.unwrap();
    assert_eq!(latest.disconnect_target(), current.disconnect_target());
    local
        .apply(
            current
                .disconnect_target()
                .unwrap()
                .request(Some(&latest))
                .unwrap(),
        )
        .await
        .unwrap();
    local.wait_until_released().await;
    assert!(
        local
            .apply(Request::TrayStatus {})
            .await
            .unwrap()
            .controller
            .is_none()
    );
    tab.run(&join("desktop", "only"));
    tab.until_text("desktoponly").await;
    drop(tab);
    fixture.until_no_shells().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tabs_are_independent_and_closing_ends_the_shell() {
    let fixture = Fixture::new();
    if refused_as_administrator(&fixture).await {
        return;
    }
    let server = fixture.listen().await;
    let port = server.local_addr.port();
    let transport = fixture.transport();
    let mut first = Tab::new(fixture.record(port, "mac"), "mac", transport.clone());
    let mut second = Tab::new(fixture.record(port, "mac"), "mac", transport);
    assert!(!first.ready().await);
    assert!(!second.ready().await);
    assert_ne!(first.session_id, second.session_id);
    // Terminals do not occupy the graphical session.
    assert!(
        fixture
            .runtime
            .active_session_client_id
            .lock()
            .await
            .is_none()
    );

    first.run(&join("你好", "世界"));
    second.run(&join("second", "tab"));
    first.until_text("你好世界").await;
    second.until_text("secondtab").await;
    assert!(!first.emulator.visible_text().contains("secondtab"));

    // Ctrl+C reaches the program, not the shell.
    first.run(if cfg!(windows) {
        "ping -n 60 127.0.0.1"
    } else {
        "sleep 60"
    });
    sleep(Duration::from_secs(2)).await;
    first.connection.send_input(b"\x03").unwrap();
    // A console discards what was typed ahead when it is interrupted.
    sleep(Duration::from_secs(1)).await;
    first.run(&join("after", "interrupt"));
    first.until_text("afterinterrupt").await;

    first.emulator.resize(72, 20);
    first.connection.resize(72, 20);
    sleep(Duration::from_millis(500)).await;
    first.run(if cfg!(windows) {
        "$s=$Host.UI.RawUI.WindowSize; \"SI\"+\"ZE=$($s.Height)x$($s.Width);\""
    } else {
        "printf 'SI%s=%sx%s;\\n' ZE $(stty size)"
    });
    first
        .until_screen(|screen| screen.contains("SIZE=20x72;") || screen.contains("SIZE=20 72;"))
        .await;

    second.run("exit 7");
    let exit = loop {
        if let TerminalClientEvent::Exit(exit) = second.next().await {
            break exit;
        }
    };
    assert_eq!(exit.exit_code, Some(7));
    assert_eq!(
        second.connection.send_input(b"x"),
        Err(InputRejected::NotConnected)
    );

    // Dropping the tab is how the window closes it.
    drop(first);
    fixture.until_no_shells().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lost_connection_resumes_the_same_shell_without_replaying() {
    let fixture = Fixture::new();
    if refused_as_administrator(&fixture).await {
        return;
    }
    let server = fixture.listen().await;
    let (port, cut) = proxy(server.local_addr.port()).await;
    let mut tab = Tab::new(fixture.record(port, "mac"), "mac", fixture.transport());
    tab.ready().await;
    tab.run(if cfg!(windows) {
        "$kept='va'+'lue'; 'set'+'done'"
    } else {
        "kept=va; kept=${kept}lue; printf '%s%s\\n' set done"
    });
    tab.until_text("setdone").await;
    let session = tab.session_id.clone();

    cut.send_modify(|cuts| *cuts += 1);
    loop {
        match tab.next().await {
            TerminalClientEvent::Disconnected {
                retryable, code, ..
            } => {
                assert!(retryable);
                assert_eq!(code, None);
                break;
            }
            TerminalClientEvent::Output { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    // Typed while offline: reported, and never delivered later.
    assert_eq!(
        tab.connection.send_input(b"lost\r"),
        Err(InputRejected::NotConnected)
    );

    tab.resume();
    assert!(tab.ready().await);
    assert_eq!(tab.session_id, session);
    tab.run(if cfg!(windows) {
        "\"kept=$kept;\""
    } else {
        "printf 'kept=%s;\\n' $kept"
    });
    tab.until_text("kept=value;").await;
    assert!(!tab.emulator.visible_text().contains("lost"));
    drop(tab);
    fixture.until_no_shells().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn refusals_are_final_and_name_their_cause() {
    let fixture = Fixture::new();
    let server = fixture.listen().await;
    let port = server.local_addr.port();
    let refused = async |record: PairedHostRecord, client: &str, resume| {
        let mut tab = Tab::new(record, client, fixture.transport());
        if resume {
            tab.session_id = "gone".into();
            tab.resume();
        }
        loop {
            match tab.next().await {
                TerminalClientEvent::Connecting => {}
                TerminalClientEvent::Disconnected {
                    code, retryable, ..
                } => {
                    assert!(!retryable);
                    break code;
                }
                other => panic!("{other:?}"),
            }
        }
    };
    let denied = fixture.record(port, "denied");
    assert_eq!(
        refused(denied, "denied", false).await,
        Some(ErrorCode::TerminalPermissionDenied)
    );
    let mut stranger = fixture.record(port, "mac");
    stranger.auth_token = "wrong".into();
    assert_eq!(
        refused(stranger, "mac", false).await,
        Some(ErrorCode::Unauthorized)
    );
    assert_eq!(
        refused(fixture.record(port, "mac"), "mac", true).await,
        Some(ErrorCode::TerminalSessionNotFound)
    );
    // Another certificate: the token is never sent.
    let mut impostor = fixture.record(port, "mac");
    impostor.cert_fingerprint = "00".repeat(32);
    assert_eq!(refused(impostor, "mac", false).await, None);
    fixture.until_no_shells().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_input_is_rejected_whole_and_long_pastes_arrive() {
    let fixture = Fixture::new();
    if refused_as_administrator(&fixture).await {
        return;
    }
    let server = fixture.listen().await;
    let port = server.local_addr.port();
    let mut tab = Tab::new(fixture.record(port, "mac"), "mac", fixture.transport());
    tab.ready().await;
    tab.run(&join("pro", "mpt"));
    tab.until_text("prompt").await;
    assert_eq!(
        tab.connection.send_input(&vec![b'x'; 1024 * 1024 + 1]),
        Err(InputRejected::TooLarge)
    );
    // Many short lines, as from a copied script.
    let lines: String = (0..60).map(|i| format!("$null = {i} # 注释\r\n")).collect();
    let lines = if cfg!(windows) {
        lines
    } else {
        lines.replace("$null = ", ": ")
    };
    let script = format!("{lines}{}\n", join("paste", "complete"));
    let bytes = encode_paste(&script, tab.emulator.bracketed_paste());
    tab.connection.send_input(&bytes).unwrap();
    if tab.emulator.bracketed_paste() {
        tab.connection.send_input(b"\r").unwrap();
    }
    tab.until_text("pastecomplete").await;
    drop(tab);
    fixture.until_no_shells().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn iroh_tabs_share_one_identity_and_close_separately() {
    let fixture = Fixture::new();
    if refused_as_administrator(&fixture).await {
        return;
    }
    let transport = fixture.transport();
    // Any free port: an installed service uses the usual one.
    let server = IrohServer::start_with_default_port(fixture.runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    let ticket = timeout(WAIT, async {
        loop {
            if let Some(ticket) = server.status().ticket {
                break ticket;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let endpoint_id = server.status().endpoint_id;
    let mut record = fixture.record(0, "mac");
    record.address = format!("iroh:{ticket}");
    record.host_id = format!("iroh:{endpoint_id}");
    record.cert_fingerprint = endpoint_id;
    // Over iroh the device is known by its key instead of a chosen name.
    let connected = transport
        .connect(&deskpane_gpui::transport::TransportTarget::new(
            &record.address,
            0,
            Some(record.cert_fingerprint.clone()),
        ))
        .await
        .unwrap();
    let client_id = connected.client_id("mac".into());
    drop(connected);
    {
        let mut state = fixture.runtime.state.lock().await;
        state.paired_clients[0].client_id = client_id;
        fixture.runtime.store.save_state(&state).unwrap();
    }

    let mut first = Tab::new(record.clone(), "mac", transport.clone());
    let mut second = Tab::new(record, "mac", transport);
    first.ready().await;
    second.ready().await;
    first.run(&join("one", "iroh"));
    second.run(&join("two", "iroh"));
    first.until_text("oneiroh").await;
    second.until_text("twoiroh").await;

    drop(first);
    let deadline = Instant::now() + WAIT;
    while fixture.runtime.terminals.running_count() != 1 {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(20)).await;
    }
    second.run(&join("still", "here"));
    second.until_text("stillhere").await;
    second.resume();
    assert!(second.ready().await);
    second.run(&join("resumed", "iroh"));
    second.until_text("resumediroh").await;
    drop(second);
    fixture.until_no_shells().await;
    server.shutdown().await;
}
