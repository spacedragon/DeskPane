//! Drives a real shell through the Host session handler: ConPTY on Windows,
//! a Unix PTY elsewhere.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::{mock::MockDesktopBackend, DesktopBackend};
use deskpane_host::session::{handle_connection, HostRuntime};
use deskpane_host::terminal::{TerminalRegistry, MAX_TERMINALS_PER_CLIENT};
use deskpane_protocol::{
    decode_terminal_bytes, encode_terminal_bytes, read_message, write_message, Capabilities,
    ErrorCode, ErrorMessage, Hello, MessageBody, Ping, SessionRequest, TerminalClose, TerminalExit,
    TerminalInput, TerminalOutput, TerminalResize, TerminalResume, TerminalWelcome, WireMessage,
    TERMINAL_REPLAY_BUFFER_BYTES,
};
use tempfile::TempDir;
use tokio::io::{duplex, DuplexStream};
use tokio::time::{sleep, timeout, timeout_at};

#[cfg(windows)]
#[path = "support/windows_token.rs"]
mod windows_token;

const LONG: Duration = Duration::from_secs(30);
const WAIT: Duration = Duration::from_secs(30);

/// Shell input for the platform's default shell. The text typed never contains
/// the output it produces, so waiting for output cannot match the echo.
mod sh {
    fn pick(windows: String, unix: String) -> String {
        if cfg!(windows) {
            format!("{windows}\r")
        } else {
            format!("{unix}\r")
        }
    }

    pub fn join(a: &str, b: &str) -> String {
        pick(
            format!("'{a}'+'{b}'"),
            format!("printf '%s%s\\n' '{a}' '{b}'"),
        )
    }

    pub fn join_after(secs: f32, a: &str, b: &str) -> String {
        pick(
            format!("Start-Sleep {secs}; '{a}'+'{b}'"),
            format!("sleep {secs}; printf '%s%s\\n' '{a}' '{b}'"),
        )
    }

    /// Prints `PIDS=<shell>,<background child>;`.
    pub fn pids_with_background_child() -> String {
        pick(
            "$c=Start-Process powershell -WindowStyle Hidden -PassThru -ArgumentList 'Start-Sleep 300'; 'PI'+\"DS=$PID,$($c.Id);\"".into(),
            "sleep 300 & printf 'PI%s=%s,%s;\\n' DS $$ $!".into(),
        )
    }

    pub fn flood(lines: u32, a: &str, b: &str) -> String {
        pick(
            format!("1..{lines} | % {{ \"line $_ \" + 'x'*60 }}; '{a}'+'{b}'"),
            format!("i=0; while [ $i -lt {lines} ]; do i=$((i+1)); echo \"line $i xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"; done; printf '%s%s\\n' '{a}' '{b}'"),
        )
    }

    pub fn size() -> String {
        pick(
            "$s=$Host.UI.RawUI.WindowSize; \"SI\"+\"ZE=$($s.Height)x$($s.Width);\"".into(),
            "printf 'SI%s=%sx%s;\\n' ZE $(stty size)".into(),
        )
    }

    pub fn long_running() -> String {
        pick(
            "ping -n 60 127.0.0.1".into(),
            "ping 127.0.0.1 || sleep 60".into(),
        )
    }
}

struct Fixture {
    runtime: Arc<HostRuntime>,
    _dir: TempDir,
}

fn device(client_id: &str, terminal_enabled: bool) -> PairedClient {
    PairedClient {
        kind: Default::default(),
        client_id: client_id.into(),
        client_name: client_id.into(),
        auth_token: format!("{client_id}-token"),
        clipboard_enabled: false,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled,
        file_transfer_enabled: false,
        paired_at_unix: 1,
    }
}

fn fixture_with(retention: Duration, change: impl FnOnce(&mut HostRuntime)) -> Fixture {
    fixture_with_backend(
        retention,
        Arc::new(MockDesktopBackend::default()),
        change,
    )
}

fn fixture_with_backend(
    retention: Duration,
    desktop: Arc<dyn DesktopBackend>,
    change: impl FnOnce(&mut HostRuntime),
) -> Fixture {
    let dir = TempDir::new().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients = vec![
        device("mac", true),
        device("other", true),
        device("denied", false),
    ];
    store.save_state(&state).unwrap();
    let mut runtime = HostRuntime::new(store, state, desktop, None);
    runtime.heartbeat_timeout = Duration::from_secs(60);
    runtime.terminals = TerminalRegistry::new(retention);
    change(&mut runtime);
    Fixture {
        runtime: Arc::new(runtime),
        _dir: dir,
    }
}

fn fixture(retention: Duration) -> Fixture {
    fixture_with(retention, |_| ())
}

fn open(cols: u16, rows: u16) -> SessionRequest {
    SessionRequest::Terminal {
        cols,
        rows,
        resume: None,
    }
}

fn resume(session_id: &str, after_output_seq: u64) -> SessionRequest {
    SessionRequest::Terminal {
        cols: 100,
        rows: 24,
        resume: Some(TerminalResume {
            session_id: session_id.into(),
            after_output_seq,
        }),
    }
}

struct Client {
    stream: DuplexStream,
    last_seq: u64,
    text: String,
    outputs: Vec<TerminalOutput>,
}

impl Client {
    async fn hello(fixture: &Fixture, device: &str, session: Option<SessionRequest>) -> Self {
        let (mut stream, server) = duplex(64 * 1024);
        tokio::spawn(handle_connection(server, fixture.runtime.clone()));
        let hello = Hello {
            client_id: device.into(),
            client_name: device.into(),
            auth_token: format!("{device}-token"),
            capabilities: Capabilities {
                terminal: true,
                ..Default::default()
            },
            session,
        };
        write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello)))
            .await
            .unwrap();
        Self {
            stream,
            last_seq: 0,
            text: String::new(),
            outputs: Vec::new(),
        }
    }

    async fn connect(fixture: &Fixture, request: SessionRequest) -> (Self, TerminalWelcome) {
        let mut client = Self::hello(fixture, "mac", Some(request)).await;
        match client.next().await {
            MessageBody::Welcome(welcome) => {
                assert!(welcome.capabilities.terminal && !welcome.capabilities.keyboard);
                assert!(!welcome.capabilities.remote_apps && !welcome.capabilities.remote_app_audio);
                assert!(welcome.app_catalog.is_none() && welcome.remote_app.is_none());
                assert!(!welcome.control_enabled && welcome.displays.is_empty());
                let welcome = welcome.terminal.expect("terminal welcome");
                (client, welcome)
            }
            other => panic!("expected terminal welcome, got {other:?}"),
        }
    }

    async fn refused(fixture: &Fixture, device: &str, request: SessionRequest) -> ErrorCode {
        let mut client = Self::hello(fixture, device, Some(request)).await;
        client.error().await.code
    }

    async fn send(&mut self, body: MessageBody) {
        write_message(&mut self.stream, &WireMessage::v1(body))
            .await
            .unwrap();
    }

    async fn type_text(&mut self, text: &str) {
        self.send(MessageBody::TerminalInput(TerminalInput {
            data: encode_terminal_bytes(text.as_bytes()),
        }))
        .await;
    }

    async fn next(&mut self) -> MessageBody {
        timeout(WAIT, read_message(&mut self.stream))
            .await
            .expect("timed out")
            .unwrap()
            .expect("connection closed")
            .body
    }

    fn record(&mut self, output: TerminalOutput) {
        assert!(output.seq > self.last_seq, "output was repeated");
        assert!(output.truncated || output.seq == self.last_seq + 1);
        self.last_seq = output.seq;
        self.text.push_str(&String::from_utf8_lossy(
            &decode_terminal_bytes(&output.data).unwrap(),
        ));
        self.outputs.push(output);
    }

    async fn wait_for(&mut self, needle: &str) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !self.text.contains(needle) {
            let message = timeout_at(deadline, read_message(&mut self.stream))
                .await
                .unwrap_or_else(|_| panic!("no {needle:?} in {:?}", self.text))
                .unwrap()
                .unwrap_or_else(|| panic!("closed before {needle:?}: {:?}", self.text));
            match message.body {
                MessageBody::TerminalOutput(output) => self.record(output),
                MessageBody::Pong(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    async fn run(&mut self, command: &str, expect: &str) {
        self.text.clear();
        self.type_text(command).await;
        self.wait_for(expect).await;
    }

    async fn until_exit(&mut self) -> TerminalExit {
        loop {
            match self.next().await {
                MessageBody::TerminalOutput(output) => self.record(output),
                MessageBody::TerminalExit(exit) => return exit,
                other => panic!("expected exit, got {other:?}"),
            }
        }
    }

    async fn error(&mut self) -> ErrorMessage {
        loop {
            match self.next().await {
                MessageBody::TerminalOutput(_) => {}
                MessageBody::Error(error) => return error,
                other => panic!("expected error, got {other:?}"),
            }
        }
    }

    /// The shell and a background child it left running.
    async fn pids(&mut self) -> Vec<u32> {
        self.run(&sh::pids_with_background_child(), ";").await;
        // The echoed command also contains ";".
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(list) = self
                .text
                .split("PIDS=")
                .nth(1)
                .and_then(|rest| rest.split_once(';'))
            {
                let pids: Vec<u32> = list.0.split(',').map(|p| p.parse().unwrap()).collect();
                assert_eq!(pids.len(), 2);
                assert!(pids.iter().all(|&pid| alive(pid)), "{pids:?}");
                return pids;
            }
            assert!(Instant::now() < deadline, "{:?}", self.text);
            if let MessageBody::TerminalOutput(output) = self.next().await {
                self.record(output);
            }
        }
    }
}

fn alive(pid: u32) -> bool {
    if cfg!(windows) {
        let output = Command::new("tasklist")
            .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    } else {
        // A killed child stays a zombie until its parent reaps it.
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&output.stdout);
        !state.trim().is_empty() && !state.trim().starts_with('Z')
    }
}

async fn assert_gone(pids: &[u32]) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while pids.iter().any(|&pid| alive(pid)) {
        assert!(Instant::now() < deadline, "still running: {pids:?}");
        sleep(Duration::from_millis(100)).await;
    }
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "{what}");
        sleep(Duration::from_millis(20)).await;
    }
}

macro_rules! require_console {
    ($fixture:expr) => {
        #[cfg(windows)]
        if assert_restricted_context(&$fixture).await {
            return;
        }
    };
}

// A service runner cannot exercise the interactive console. In that case
// send an authenticated open through the real handler and require the
// specific policy denial and an empty registry. Never accept an arbitrary
// spawn failure in place of a working shell on an interactive machine.
#[cfg(windows)]
async fn assert_restricted_context(fixture: &Fixture) -> bool {
    use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;

    let sid = windows_token::user_sid();
    if sid == "S-1-5-18" {
        // The SYSTEM agent can acquire somebody else's console token.
        // Never run test commands on that user's desktop.
        assert_eq!(
            Client::refused(fixture, "mac", resume("missing", 0)).await,
            ErrorCode::TerminalSessionNotFound
        );
    } else {
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        let reason = if matches!(console, 0 | u32::MAX) {
            "no active console session"
        } else if matches!(sid, "S-1-5-19" | "S-1-5-20") {
            "SYSTEM or a service account"
        } else if windows_token::process_session() != console {
            "outside the active console session"
        } else if deskpane_host::elevation::is_process_elevated().unwrap() {
            "Administrator privileges"
        } else {
            return false;
        };
        let mut client = Client::hello(fixture, "mac", Some(open(80, 24))).await;
        let error = client.error().await;
        assert_eq!(error.code, ErrorCode::TerminalUnavailable);
        assert!(error.fatal && error.message.contains(reason), "{error:?}");
    }
    assert_eq!(fixture.runtime.terminals.session_count(), 0);
    true
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_are_isolated_resizable_and_report_exit() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut one, _) = Client::connect(&fixture, open(100, 24)).await;
    let (mut two, _) = Client::connect(&fixture, open(80, 24)).await;
    one.run(&sh::join("ONE_", "OK"), "ONE_OK").await;
    two.run(&sh::join("TWO_", "OK"), "TWO_OK").await;
    assert!(!one.text.contains("TWO_") && !two.text.contains("ONE_"));
    one.run(&sh::join("你好", "世界"), "你好世界").await;

    one.send(MessageBody::TerminalResize(TerminalResize {
        cols: 113,
        rows: 37,
    }))
    .await;
    one.run(&sh::size(), "SIZE=37x113;").await;
    two.run(&sh::size(), "SIZE=24x80;").await;

    two.type_text(&sh::join("FINAL_", "OUTPUT")).await;
    two.type_text("exit 7\r").await;
    assert_eq!(two.until_exit().await.exit_code, Some(7));
    assert!(two.text.contains("FINAL_OUTPUT"));
    one.run(&sh::join("STILL_", "HERE"), "STILL_HERE").await;
    assert_eq!(fixture.runtime.terminals.running_count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_do_not_take_or_need_the_desktop_control_slot() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut terminal, _) = Client::connect(&fixture, open(80, 24)).await;
    assert!(fixture
        .runtime
        .active_session_client_id
        .lock()
        .await
        .is_none());
    let mut desktop = Client::hello(&fixture, "other", None).await;
    assert!(matches!(desktop.next().await, MessageBody::Welcome(w) if w.terminal.is_none()));
    let (mut second, _) = Client::connect(&fixture, open(80, 24)).await;
    terminal.run(&sh::join("A_", "OK"), "A_OK").await;
    second.run(&sh::join("B_", "OK"), "B_OK").await;
    assert_eq!(
        fixture
            .runtime
            .active_session_client_id
            .lock()
            .await
            .as_deref(),
        Some("other")
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn linux_headless_host_serves_terminal_without_advertising_desktop_features() {
    use deskpane_host::desktop::unsupported::UnsupportedDesktopBackend;

    let fixture = fixture_with_backend(
        LONG,
        Arc::new(UnsupportedDesktopBackend::new("Linux")),
        |_| (),
    );
    let (mut terminal, _) = Client::connect(&fixture, open(100, 24)).await;
    terminal
        .run(&sh::join("HEADLESS_", "OK"), "HEADLESS_OK")
        .await;

    let status = fixture.runtime.status().await;
    assert!(status.control_client_id.is_none());
    assert_eq!((status.attached_terminals, status.detached_terminals), (1, 0));
    let mut desktop = Client::hello(&fixture, "other", None).await;
    match desktop.next().await {
        MessageBody::Welcome(welcome) => {
            assert!(!welcome.capabilities.keyboard);
            assert!(!welcome.capabilities.mouse_absolute);
            assert!(!welcome.capabilities.clipboard_text);
            assert!(!welcome.capabilities.video_stream);
            assert!(!welcome.capabilities.audio_stream);
            assert!(welcome.displays.is_empty());
            assert!(welcome.selected_display.is_none());
        }
        other => panic!("expected control welcome, got {other:?}"),
    }

    let status = fixture.runtime.status().await;
    assert_eq!(status.control_client_id.as_deref(), Some("other"));
    assert!(!status.capabilities.video_stream);
    terminal
        .run(&sh::join("STILL_", "ALIVE"), "STILL_ALIVE")
        .await;
    drop(terminal);
    tokio::time::timeout(Duration::from_secs(3), async {
        while fixture.runtime.status().await.detached_terminals != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    fixture.runtime.set_control_enabled(false).await.unwrap();
    let paused = fixture.runtime.status().await;
    assert!(!paused.control_enabled);
    assert_eq!((paused.attached_terminals, paused.detached_terminals), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_interrupts_the_program_and_keeps_the_shell() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut client, _) = Client::connect(&fixture, open(100, 24)).await;
    client.run(&sh::join("READY_", "1"), "READY_1").await;
    client.run(&sh::long_running(), "127.0.0.1").await;
    sleep(Duration::from_millis(1500)).await;
    client.type_text("\x03").await;
    sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    client.run(&sh::join("AFTER_", "INT"), "AFTER_INT").await;
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnect_replays_missed_output_once_and_never_input() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut first, welcome) = Client::connect(&fixture, open(100, 24)).await;
    first.run(&sh::join("BEFORE_", "CUT"), "BEFORE_CUT").await;
    first
        .type_text(&sh::join_after(1.0, "WHILE_", "AWAY"))
        .await;
    // Make sure the input reached the Host before the connection drops.
    first
        .send(MessageBody::Ping(Ping {
            seq: 1,
            sent_at_ms: 0,
        }))
        .await;
    while !matches!(first.next().await, MessageBody::Pong(_)) {}
    let seen = first.last_seq;
    drop(first);
    sleep(Duration::from_millis(2500)).await;
    assert_eq!(fixture.runtime.terminals.running_count(), 1);

    let (mut second, resumed) = Client::connect(&fixture, resume(&welcome.session_id, seen)).await;
    assert!(resumed.resumed);
    assert_eq!(resumed.session_id, welcome.session_id);
    second.last_seq = seen;
    second.wait_for("WHILE_AWAY").await;
    assert!(second.outputs[0].replay && !second.outputs[0].truncated);
    assert!(!second.text.contains("BEFORE_CUT"));
    second.run(&sh::join("LIVE_", "AGAIN"), "LIVE_AGAIN").await;
    assert!(!second.text.contains("WHILE_AWAY"), "input ran twice");
    assert!(!second.outputs.last().unwrap().replay);
}

#[tokio::test(flavor = "multi_thread")]
async fn resuming_replaces_the_previous_connection() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut first, welcome) = Client::connect(&fixture, open(100, 24)).await;
    first.run(&sh::join("FIRST_", "OK"), "FIRST_OK").await;
    let (mut second, _) =
        Client::connect(&fixture, resume(&welcome.session_id, first.last_seq)).await;
    assert_eq!(first.error().await.code, ErrorCode::TerminalClosed);
    second.last_seq = first.last_seq;
    second.run(&sh::join("SECOND_", "OK"), "SECOND_OK").await;
    assert_eq!(fixture.runtime.terminals.running_count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_reader_loses_nothing_and_detached_output_is_bounded() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut client, welcome) = Client::connect(&fixture, open(100, 24)).await;
    client.run(&sh::join("READY_", "1"), "READY_1").await;
    // More than the replay buffer, read only after a pause.
    client.text.clear();
    client.type_text(&sh::flood(6000, "FLOOD_", "END")).await;
    sleep(Duration::from_secs(2)).await;
    client.wait_for("FLOOD_END").await;
    assert!(client.outputs.iter().all(|output| !output.truncated));

    let seen = client.last_seq;
    client.type_text(&sh::flood(9000, "SECOND_", "END")).await;
    client
        .send(MessageBody::Ping(Ping {
            seq: 1,
            sent_at_ms: 0,
        }))
        .await;
    while !matches!(client.next().await, MessageBody::Pong(_)) {}
    drop(client);
    sleep(Duration::from_secs(6)).await;
    let (mut client, welcome) = Client::connect(&fixture, resume(&welcome.session_id, seen)).await;
    assert!(welcome.buffer_start_seq > seen + 1);
    client.last_seq = seen;
    client.wait_for("SECOND_END").await;
    assert!(client.outputs[0].truncated);
    assert!(client.outputs[1..].iter().all(|output| !output.truncated));
    let replayed: usize = client
        .outputs
        .iter()
        .filter(|output| output.replay)
        .map(|output| decode_terminal_bytes(&output.data).unwrap().len())
        .sum();
    assert!(replayed <= TERMINAL_REPLAY_BUFFER_BYTES);
}

#[tokio::test(flavor = "multi_thread")]
async fn close_exit_and_expiry_end_the_whole_process_tree() {
    let fixture = fixture(Duration::from_millis(1500));
    require_console!(fixture);
    let (mut closed, welcome) = Client::connect(&fixture, open(200, 24)).await;
    let pids = closed.pids().await;
    closed
        .send(MessageBody::TerminalClose(TerminalClose {
            reason: "tab_closed".into(),
        }))
        .await;
    assert_eq!(closed.until_exit().await.session_id, welcome.session_id);
    assert_gone(&pids).await;
    assert_eq!(fixture.runtime.terminals.session_count(), 0);

    let (mut exited, _) = Client::connect(&fixture, open(200, 24)).await;
    let pids = exited.pids().await;
    exited.type_text("exit\r").await;
    // Some Unix shells refuse the first exit while jobs are running.
    if cfg!(unix) {
        exited.type_text("exit\r").await;
    }
    exited.until_exit().await;
    assert_gone(&pids).await;

    let (mut lost, welcome) = Client::connect(&fixture, open(200, 24)).await;
    let pids = lost.pids().await;
    let seen = lost.last_seq;
    drop(lost);
    assert_gone(&pids).await;
    eventually("expired terminals are released", || {
        fixture.runtime.terminals.session_count() == 0
    })
    .await;
    assert_eq!(
        Client::refused(&fixture, "mac", resume(&welcome.session_id, seen)).await,
        ErrorCode::TerminalSessionNotFound
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn revocation_ends_attached_detached_and_stalled_terminals() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut attached, _) = Client::connect(&fixture, open(200, 24)).await;
    let (mut detached, _) = Client::connect(&fixture, open(200, 24)).await;
    let (mut stalled, _) = Client::connect(&fixture, open(200, 24)).await;
    let mut pids = attached.pids().await;
    pids.extend(detached.pids().await);
    pids.extend(stalled.pids().await);
    let mut other = Client::hello(&fixture, "other", Some(open(80, 24))).await;
    assert!(matches!(other.next().await, MessageBody::Welcome(_)));
    drop(detached);
    // Fill the connection while nothing reads it.
    stalled.type_text(&sh::flood(6000, "NEVER_", "READ")).await;
    sleep(Duration::from_secs(1)).await;

    assert!(fixture.runtime.revoke_client("mac").await.unwrap());
    assert_eq!(attached.error().await.code, ErrorCode::Unauthorized);
    assert_gone(&pids).await;
    assert_eq!(fixture.runtime.terminals.session_count(), 1);
    other.run(&sh::join("OTHER_", "OK"), "OTHER_OK").await;
    assert_eq!(
        Client::refused(&fixture, "mac", open(80, 24)).await,
        ErrorCode::Unauthorized
    );
    drop(stalled);
}

#[tokio::test(flavor = "multi_thread")]
async fn host_refuses_terminal_when_withheld_for_earlier_version_compat() {
    let fixture = fixture(LONG);
    assert_eq!(
        Client::refused(&fixture, "denied", open(80, 24)).await,
        ErrorCode::TerminalPermissionDenied
    );
    // The same device may still use the desktop.
    let mut desktop = Client::hello(&fixture, "denied", None).await;
    assert!(matches!(desktop.next().await, MessageBody::Welcome(_)));

    let runtime = &fixture.runtime;
    assert!(runtime.set_terminal_enabled("denied", true).await.unwrap());
    assert!(!runtime.set_terminal_enabled("unknown", true).await.unwrap());
    // A resume lookup proves the grant took effect even without a console.
    assert_eq!(
        Client::refused(&fixture, "denied", resume("missing", 0)).await,
        ErrorCode::TerminalSessionNotFound
    );
    assert!(runtime.set_terminal_enabled("denied", false).await.unwrap());
    assert_eq!(
        Client::refused(&fixture, "denied", open(80, 24)).await,
        ErrorCode::TerminalPermissionDenied
    );
    assert_eq!(runtime.terminals.session_count(), 0);
    let saved = runtime.store.load_state().unwrap();
    assert!(saved
        .paired_clients
        .iter()
        .any(|c| c.client_id == "denied" && !c.terminal_enabled));
}

#[tokio::test(flavor = "multi_thread")]
async fn withdrawing_a_grant_disconnects_the_shell() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let runtime = &fixture.runtime;
    assert!(runtime.set_terminal_enabled("denied", true).await.unwrap());
    let mut granted = Client::hello(&fixture, "denied", Some(open(80, 24))).await;
    assert!(matches!(granted.next().await, MessageBody::Welcome(_)));
    assert!(runtime.set_terminal_enabled("denied", false).await.unwrap());
    assert_eq!(
        granted.error().await.code,
        ErrorCode::TerminalPermissionDenied
    );
    assert_eq!(runtime.terminals.session_count(), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn storage_failure_still_disconnects_revoked_and_paused_terminals() {
    let fixture = fixture(LONG);
    let (mut first, _) = Client::connect(&fixture, open(80, 24)).await;
    let mut second = Client::hello(&fixture, "other", Some(open(80, 24))).await;
    assert!(matches!(second.next().await, MessageBody::Welcome(_)));
    let runtime = &fixture.runtime;
    // Force atomic replacement to fail inside the fixture's private directory.
    let path = runtime.store.dir().join("host_state.json");
    std::fs::rename(&path, path.with_extension("backup")).unwrap();
    std::fs::create_dir(path).unwrap();
    assert!(runtime.revoke_client("mac").await.is_err());
    assert_eq!(first.error().await.code, ErrorCode::Unauthorized);
    assert!(runtime.set_control_enabled(false).await.is_err());
    assert_eq!(second.error().await.code, ErrorCode::ControlDisabled);
    assert!(runtime.set_control_enabled(true).await.is_err());
    assert!(!runtime.status().await.control_enabled);
    assert_eq!(runtime.terminals.session_count(), 0);
}

#[test]
fn paired_client_deserializes_missing_terminal_flag_as_false_before_migration() {
    let old = r#"{"client_id":"mac","client_name":"Mac","auth_token":"t",
                  "clipboard_enabled":true,"paired_at_unix":1}"#;
    let client: PairedClient = serde_json::from_str(old).unwrap();
    assert!(!client.terminal_enabled);

    // Loading the full state file through HostStore migrates earlier pairings.
    let dir = TempDir::new().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let old_state = format!(
        r#"{{"host_id":"h","host_name":"PC","selected_display_id":null,"control_enabled":true,"paired_clients":[{old}]}}"#
    );
    std::fs::write(dir.path().join("host_state.json"), old_state).unwrap();
    let migrated = store.load_state().unwrap();
    assert!(migrated.paired_clients[0].terminal_enabled);
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_devices_missing_sessions_and_a_paused_host_are_refused() {
    let fixture = fixture(LONG);
    assert_eq!(
        Client::refused(&fixture, "stranger", open(80, 24)).await,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        Client::refused(&fixture, "other", resume("missing", 0)).await,
        ErrorCode::TerminalSessionNotFound
    );
    fixture.runtime.set_control_enabled(false).await.unwrap();
    assert_eq!(
        Client::refused(&fixture, "mac", open(80, 24)).await,
        ErrorCode::ControlDisabled
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_requires_the_owner_and_valid_sequence_and_pause_ends_the_shell() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut owner, welcome) = Client::connect(&fixture, open(80, 24)).await;
    assert_eq!(
        Client::refused(&fixture, "other", resume(&welcome.session_id, 0)).await,
        ErrorCode::TerminalSessionNotFound
    );
    assert_eq!(
        Client::refused(&fixture, "mac", resume(&welcome.session_id, 1 << 40)).await,
        ErrorCode::InvalidMessage
    );

    fixture.runtime.set_control_enabled(false).await.unwrap();
    assert_eq!(owner.error().await.code, ErrorCode::ControlDisabled);
    assert_eq!(fixture.runtime.terminals.session_count(), 0);
    assert_eq!(
        Client::refused(&fixture, "mac", open(80, 24)).await,
        ErrorCode::ControlDisabled
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_cancelled_by_the_service_still_expires() {
    let gate = tokio::sync::watch::channel(true).0;
    let fixture = fixture_with(Duration::from_millis(800), |runtime| {
        runtime.service_gate = Some(gate.clone());
    });
    require_console!(fixture);
    let (mut client, _) = Client::connect(&fixture, open(200, 24)).await;
    let pids = client.pids().await;
    // What the Windows service does on "disconnect": drop the whole future.
    gate.send_modify(|_| ());
    assert_gone(&pids).await;
    eventually("cancelled terminal is released", || {
        fixture.runtime.terminals.session_count() == 0
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn silent_connections_detach_and_open_terminals_are_limited() {
    let fixture = fixture_with(LONG, |runtime| {
        runtime.heartbeat_timeout = Duration::from_secs(1);
    });
    require_console!(fixture);
    let (mut silent, _) = Client::connect(&fixture, open(80, 24)).await;
    timeout(WAIT, async {
        while let Ok(Some(_)) = read_message(&mut silent.stream).await {}
    })
    .await
    .expect("silent connection is closed");
    assert_eq!(fixture.runtime.terminals.running_count(), 1);

    let mut held = Vec::new();
    for _ in 1..MAX_TERMINALS_PER_CLIENT {
        held.push(Client::connect(&fixture, open(80, 24)).await);
    }
    assert_eq!(
        Client::refused(&fixture, "mac", open(80, 24)).await,
        ErrorCode::TerminalUnavailable
    );
    assert_eq!(
        fixture.runtime.terminals.close_all(),
        MAX_TERMINALS_PER_CLIENT
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn the_shell_runs_as_the_signed_in_user_without_administrator_rights() {
    let fixture = fixture(LONG);
    require_console!(fixture);
    let (mut client, _) = Client::connect(&fixture, open(200, 24)).await;
    let user = String::from_utf8_lossy(&Command::new("whoami").output().unwrap().stdout)
        .trim()
        .to_string();
    client.run("whoami\r", &user).await;
    client
        .run(
            "'AD'+'MIN='+([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)+';'\r",
            "ADMIN=False;",
        )
        .await;
    // S-1-16-8192 is medium integrity.
    client
        .run(
            "'LE'+'VEL='+((whoami /groups) -match 'S-1-16-8192').Count+';'\r",
            "LEVEL=1;",
        )
        .await;
    // Starts in the user's profile with the user's own environment.
    client
        .run(
            "'HO'+'ME='+($PWD.Path -eq $env:USERPROFILE)+$env:CARGO_MANIFEST_DIR+';'\r",
            "HOME=True;",
        )
        .await;
}

// An interactive shell can leave a process group behind with no open PTY
// descriptors and no live parent. Neither a PTY hangup nor killing the
// shell's process group is sufficient to clean it up.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn shell_exit_reaps_disowned_jobs_without_disturbing_other_sessions() {
    struct Unrelated(std::process::Child);
    impl Drop for Unrelated {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut unrelated = Unrelated(Command::new("/bin/sleep").arg("45").spawn().unwrap());
    let fixture = fixture(LONG);
    let mut desktop = Client::hello(&fixture, "other", None).await;
    assert!(matches!(desktop.next().await, MessageBody::Welcome(_)));
    let (mut survivor, welcome) = Client::connect(&fixture, open(200, 24)).await;
    let other = survivor.pids().await;
    let (mut exiting, _) = Client::connect(&fixture, open(200, 24)).await;
    exiting
        .run(
            concat!(
                "set -m; (trap '' HUP; printf 'AR%s\\n' MED; ",
                "exec /bin/sleep 45 </dev/null >/dev/null 2>&1) & ",
                "printf 'JOB%s=%s,%s;DO%s\\n' S $$ $! NE\r",
            ),
            "DONE",
        )
        .await;
    exiting.wait_for("ARMED").await;
    let ids: Vec<u32> = exiting
        .text
        .split_once("JOBS=")
        .unwrap()
        .1
        .split_once(';')
        .unwrap()
        .0
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    let job = ids[1] as i32;
    assert_eq!(unsafe { libc::getsid(job) }, ids[0] as i32);
    assert_eq!(unsafe { libc::getpgid(job) }, job);
    exiting.run("disown; printf 'RE%s\\n' ADY\r", "READY").await;
    exiting.type_text("exit 17\r").await;
    assert_eq!(exiting.until_exit().await.exit_code, Some(17));
    assert_gone(&ids).await;
    assert!(other.iter().copied().all(alive));
    assert!(unrelated.0.try_wait().unwrap().is_none());

    desktop
        .send(MessageBody::Ping(Ping {
            seq: 85,
            sent_at_ms: 1,
        }))
        .await;
    timeout(WAIT, async {
        while !matches!(desktop.next().await, MessageBody::Pong(p) if p.seq == 85) {}
    })
    .await
    .unwrap();
    drop(desktop);
    timeout(WAIT, async {
        while fixture
            .runtime
            .active_session_client_id
            .lock()
            .await
            .is_some()
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    survivor
        .run(&sh::join("STILL_", "HERE"), "STILL_HERE")
        .await;
    // Race natural exit with an explicit close. A repeated close must not
    // be able to target a process once this session is gone.
    survivor.type_text("exec /usr/bin/true\r").await;
    fixture.runtime.terminals.close("mac", &welcome.session_id);
    assert_gone(&other).await;
    assert!(!fixture.runtime.terminals.close("mac", &welcome.session_id));
    assert!(unrelated.0.try_wait().unwrap().is_none());
}

/// Another Host process on the same state directory, with what it read so far.
fn second_host(fixture: &Fixture) -> HostRuntime {
    let store = HostStore::new(fixture.runtime.store.dir()).unwrap();
    let state = store.load_state().unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    HostRuntime::new(store, state, desktop, None)
}

#[tokio::test(flavor = "multi_thread")]
async fn interleaved_revocations_survive_a_restart() {
    let fixture = fixture(LONG);
    let console = &fixture.runtime;
    let offline = second_host(&fixture);
    assert!(offline.revoke_client("other").await.unwrap());
    // Every change made from the older copy keeps the revocation.
    let display = console.desktop.list_displays().unwrap()[0].id.clone();
    console.select_display(&display).await.unwrap();
    console.set_control_enabled(true).await.unwrap();
    assert!(!console.set_terminal_enabled("other", true).await.unwrap());
    assert!(console.revoke_client("mac").await.unwrap());
    let restarted = Fixture {
        runtime: Arc::new(second_host(&fixture)),
        _dir: TempDir::new().unwrap(),
    };
    for host in [&fixture, &restarted] {
        for device in ["mac", "other"] {
            assert_eq!(
                Client::refused(host, device, open(80, 24)).await,
                ErrorCode::Unauthorized
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_by_another_process_end_only_the_affected_session() {
    let fixture = fixture(LONG);
    let store = &fixture.runtime.store;
    let identity = store.load_or_generate_tls("test").unwrap();
    let server =
        deskpane_host::server::start_tls_server("127.0.0.1:0", &identity, fixture.runtime.clone())
            .await
            .unwrap();
    require_console!(fixture);
    let (mut kept, _) = Client::connect(&fixture, open(80, 24)).await;
    let mut revoked = Client::hello(&fixture, "other", Some(open(80, 24))).await;
    assert!(matches!(revoked.next().await, MessageBody::Welcome(_)));
    assert!(second_host(&fixture).revoke_client("other").await.unwrap());
    let error = timeout(Duration::from_secs(5), revoked.error()).await;
    assert_eq!(error.unwrap().code, ErrorCode::Unauthorized);
    kept.run(&sh::join("KEPT_", "OK"), "KEPT_OK").await;

    // Pairing again elsewhere replaces the credential of the open session.
    let mut state = store.load_state().unwrap();
    let mac = state
        .paired_clients
        .iter_mut()
        .find(|c| c.client_id == "mac");
    mac.unwrap().auth_token = "replaced".into();
    store.save_state(&state).unwrap();
    assert_eq!(
        Client::refused(&fixture, "mac", open(80, 24)).await,
        ErrorCode::Unauthorized
    );
    assert_eq!(kept.error().await.code, ErrorCode::Unauthorized);
    server.shutdown().await;
}
