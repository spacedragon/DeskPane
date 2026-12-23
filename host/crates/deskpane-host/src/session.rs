use std::sync::Arc;
use std::time::{Duration, Instant};

use deskpane_i18n::session_diagnostic;
use deskpane_protocol::{
    read_message, write_message, AudioCaptureMode, AudioStreamState, AudioStreamStatus,
    Capabilities, CaptureTarget, ControlState, DisplayInfo, DisplayState, ErrorCode, ErrorMessage,
    MessageBody, Pong, PrioritizedOutboundQueue, VideoStreamState, VideoStreamStatus, Welcome,
    WireMessage, DEFAULT_HEARTBEAT_INTERVAL_MS, DEFAULT_HEARTBEAT_TIMEOUT_MS,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, Mutex};
use uuid::Uuid;

use crate::audio_stream::{default_audio_stream_provider, ActiveAudioStream, AudioStreamProvider};
use crate::clipboard::ClipboardCoordinator;
use crate::config::{now_unix_secs, HostState, HostStore, PairedClient};
use crate::desktop::DesktopBackend;
use crate::input_state::InputStateTracker;
use crate::pairing::Decision;
use crate::pairing::{
    constant_time_eq, generate_auth_token, ActivePairingWindow, PendingPairingApproval,
};
use crate::policy::{Credential, Withdrawal};
use crate::video_stream::{default_video_stream_provider, ActiveVideoStream, VideoStreamProvider};

#[derive(Debug, Clone)]
pub enum HostControlCommand {
    SetControlEnabled(bool),
    SelectDisplay(String),
    RevokeClient(String),
    SetClipboardEnabled {
        client_id: String,
        enabled: bool,
    },
    SetClipboardAllowed(bool),
    RefreshDisplays,
    /// Saved terminal permissions changed. Open terminals check them again.
    TerminalAccessChanged,
    /// Saved file transfer permissions changed. Active file transfers and file clipboard recheck.
    FileTransferAccessChanged { client_id: String, enabled: bool },
    ClipboardPolicyChanged,
}

/// Public connection hints only. Never publish authentication tokens here.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostAddresses {
    pub lan: Option<String>,
    pub ticket: Option<String>,
}

/// The stop channel belongs to one accepted desktop, never to a later visitor.
pub(crate) struct DesktopSession {
    pub id: String,
    pub started: Instant,
    pub controlled_since: Option<Instant>,
    pub acquisition: u64,
    pub stop: tokio::sync::watch::Sender<()>,
}

impl DesktopSession {
    fn control(&mut self, active: bool, now: Instant) {
        if !active {
            self.controlled_since = None;
        } else if self.controlled_since.is_none() {
            self.controlled_since = Some(now);
            self.acquisition += 1;
        }
    }
}

#[test]
fn delayed_control_restarts_only_the_notice_clock() {
    let start = Instant::now();
    let mut session = DesktopSession {
        id: "test".into(),
        started: start,
        controlled_since: None,
        acquisition: 0,
        stop: tokio::sync::watch::channel(()).0,
    };
    let later = start + Duration::from_secs(60);
    session.control(false, start);
    session.control(true, later);
    session.control(true, later + Duration::from_secs(2));
    assert_eq!(session.controlled_since, Some(later));
    assert_eq!(session.started, start);
    assert_eq!(session.acquisition, 1);
    session.control(false, later + Duration::from_secs(4));
    assert_eq!(session.controlled_since, None);
    let again = later + Duration::from_secs(10);
    session.control(true, again);
    assert_eq!(session.controlled_since, Some(again));
    assert_eq!(session.acquisition, 2);
}

#[cfg(test)]
mod control_notice_tests {
    use super::*;
    use crate::{config::PairedClient, desktop::mock::MockDesktopBackend};
    use deskpane_protocol::{Hello, InputEvent, InputEventMessage, KeyCode, SelectDisplay};

    struct Visit {
        runtime: Arc<HostRuntime>,
        stream: tokio::io::DuplexStream,
        _dir: tempfile::TempDir,
    }

    impl Visit {
        async fn start(capabilities: Capabilities) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = HostStore::new(dir.path()).unwrap();
            let mut state = store.load_state().unwrap();
            state.paired_clients.push(PairedClient {
                client_id: "visitor".into(),
                client_name: "Visitor".into(),
                auth_token: "token".into(),
                clipboard_enabled: false,
                gamepad_enabled: false,
                gamepad_revision: 0,
                terminal_enabled: false,
                file_transfer_enabled: false,
                paired_at_unix: 1,
            });
            store.save_state(&state).unwrap();
            let desktop = Arc::new(MockDesktopBackend::default());
            let runtime = Arc::new(HostRuntime::new(store, state, desktop, false, None));
            let (stream, server) = tokio::io::duplex(64 * 1024);
            tokio::spawn(handle_connection(server, runtime.clone()));
            let mut visit = Self {
                runtime,
                stream,
                _dir: dir,
            };
            visit
                .send(MessageBody::Hello(Hello {
                    client_id: "visitor".into(),
                    client_name: "Visitor".into(),
                    auth_token: "token".into(),
                    capabilities,
                    session: None,
                }))
                .await;
            let welcome = read_message(&mut visit.stream).await.unwrap().unwrap();
            assert!(matches!(welcome.body, MessageBody::Welcome(_)));
            visit
        }

        async fn send(&mut self, body: MessageBody) {
            write_message(&mut self.stream, &WireMessage::v1(body))
                .await
                .unwrap();
        }

        async fn mode(&mut self, active: bool) {
            let reason = "test".into();
            self.send(MessageBody::ControlState(ControlState { active, reason }))
                .await;
        }

        /// Whether the visit has control and how often it was announced, once
        /// the Host has handled everything sent so far.
        async fn control(&mut self) -> (bool, u64) {
            let ping = deskpane_protocol::Ping {
                seq: 1,
                sent_at_ms: 0,
            };
            self.send(MessageBody::Ping(ping)).await;
            while !matches!(
                read_message(&mut self.stream).await.unwrap().unwrap().body,
                MessageBody::Pong(_)
            ) {}
            let slot = self.runtime.desktop_session.lock().unwrap();
            let visit = slot.as_ref().unwrap();
            (visit.controlled_since.is_some(), visit.acquisition)
        }
    }

    fn reporting() -> [Capabilities; 2] {
        [
            Capabilities {
                control_state: true,
                ..Default::default()
            },
            // Released clients report their mode without saying so.
            Capabilities {
                desktop_input: true,
                ..Default::default()
            },
        ]
    }

    #[tokio::test]
    async fn a_late_view_only_report_announces_nothing_until_control_is_taken() {
        for capabilities in reporting() {
            let mut visit = Visit::start(capabilities).await;
            assert_eq!(visit.control().await, (false, 0), "not reported yet");
            // The client restores its display before it reports its mode.
            let display_id = visit.runtime.desktop.list_displays().unwrap()[0].id.clone();
            visit
                .send(MessageBody::SelectDisplay(SelectDisplay { display_id }))
                .await;
            assert_eq!(visit.control().await, (false, 0));
            let resumed = HostControlCommand::SetControlEnabled(true);
            visit.runtime.control_tx.send(resumed).unwrap();
            // The answer proves that the command was handled.
            while !matches!(
                read_message(&mut visit.stream).await.unwrap().unwrap().body,
                MessageBody::ControlState(_)
            ) {}
            assert_eq!(visit.control().await, (false, 0));

            visit.mode(false).await;
            assert_eq!(visit.control().await, (false, 0), "only watching");
            visit.mode(true).await;
            assert_eq!(visit.control().await, (true, 1), "announced");
            visit.mode(true).await;
            assert_eq!(visit.control().await, (true, 1), "announced once");
        }
    }

    #[tokio::test]
    async fn accepted_input_is_never_shown_as_watching() {
        for capabilities in reporting() {
            let mut visit = Visit::start(capabilities).await;
            assert_eq!(visit.control().await, (false, 0));
            let key = InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            };
            visit
                .send(MessageBody::InputEvent(InputEventMessage::display(1, key)))
                .await;
            assert_eq!(visit.control().await, (true, 1));
        }
    }

    #[tokio::test]
    async fn a_client_that_never_reports_is_announced_at_once() {
        let mut visit = Visit::start(Capabilities::default()).await;
        assert_eq!(visit.control().await, (true, 1));
        visit.mode(false).await;
        assert_eq!(visit.control().await, (false, 1));
        visit.mode(true).await;
        assert_eq!(visit.control().await, (true, 2));
    }
}

pub struct HostRuntime {
    lan_prompts: std::sync::Mutex<std::collections::VecDeque<Instant>>,
    lan_slot: tokio::sync::Semaphore,
    pub store: HostStore,
    pub state: Mutex<HostState>,
    pub(crate) unsaved: std::sync::Mutex<Vec<Withdrawal>>,
    pub desktop: Arc<dyn DesktopBackend>,
    pub active_pairing: Mutex<Option<ActivePairingWindow>>,
    pub auto_approve_pairing: bool,
    pub terminal_only: bool,
    /// Permanent revocation independent of the pause/resume service switch.
    pub panel_closed: Option<tokio::sync::watch::Receiver<bool>>,
    pub approval_tx: Option<mpsc::Sender<PendingPairingApproval>>,
    pub active_session_client_id: Mutex<Option<String>>,
    pub(crate) desktop_session: std::sync::Mutex<Option<DesktopSession>>,
    pub control_tx: broadcast::Sender<HostControlCommand>,
    pub heartbeat_timeout: Duration,
    /// Service only. Changing the generation cancels even a blocked read/write.
    pub service_gate: Option<tokio::sync::watch::Sender<bool>>,
    pub service_clipboard: Option<crate::service_clipboard::ServiceClipboard>,
    pub(crate) clipboard_epochs: std::sync::Mutex<crate::clipboard::ClipboardEpochs>,
    pub addresses: tokio::sync::watch::Sender<HostAddresses>,
    pub video_stream_provider: Option<Arc<dyn VideoStreamProvider>>,
    /// Test override for probed Host HEVC 4:4:4 support (`None` runs the real local probe).
    pub office_chroma_444_override: Option<bool>,
    pub scene_source: Option<fn() -> Result<crate::scene::Source, String>>,
    pub audio_stream_provider: Option<Arc<dyn AudioStreamProvider>>,
    /// Service only: the dedicated display of the visitor with control.
    pub virtual_display: Option<Arc<crate::virtual_display::VirtualDisplays>>,
    pub gamepad_source: Option<crate::gamepad::Open>,
    /// Lock it after `state`, never the other way round.
    pub(crate) gamepad: std::sync::Mutex<crate::gamepad::Pad>,
    #[cfg(target_os = "linux")]
    pub(crate) linux_share: Option<Arc<crate::linux::Portal>>,
    #[cfg(target_os = "linux")]
    pub(crate) on_demand: Option<crate::linux::OnDemand>,
    #[cfg(target_os = "linux")]
    pub(crate) pairing_lock: Option<crate::config::FileLock>,
    pub terminals: crate::terminal::TerminalRegistry,
    #[cfg(windows)]
    pub(crate) service_file_user: bool,
    pub file_transfers: crate::file_transfer::FileTransferRegistry,
    pub file_clipboard_offers: crate::file_transfer::FileClipboardOfferStore,
    pub video_pressure: crate::file_transfer::VideoQueuePressure,
    /// Optional sandbox root override for file transfer sessions (primarily for tests or restricted setups).
    pub file_transfer_root: Option<std::path::PathBuf>,
}

impl HostRuntime {
    pub fn new(
        store: HostStore,
        state: HostState,
        desktop: Arc<dyn DesktopBackend>,
        auto_approve_pairing: bool,
        approval_tx: Option<mpsc::Sender<PendingPairingApproval>>,
    ) -> Self {
        let (control_tx, _) = broadcast::channel(32);
        Self {
            store,
            state: Mutex::new(state),
            unsaved: Default::default(),
            desktop,
            active_pairing: Mutex::new(None),
            lan_prompts: Default::default(),
            lan_slot: tokio::sync::Semaphore::new(1),
            auto_approve_pairing,
            terminal_only: false,
            panel_closed: None,
            approval_tx,
            active_session_client_id: Mutex::new(None),
            desktop_session: Default::default(),
            control_tx,
            heartbeat_timeout: Duration::from_millis(DEFAULT_HEARTBEAT_TIMEOUT_MS as u64),
            service_gate: None,
            service_clipboard: None,
            clipboard_epochs: Default::default(),
            addresses: tokio::sync::watch::channel(HostAddresses::default()).0,
            video_stream_provider: default_video_stream_provider(),
            office_chroma_444_override: None,
            #[cfg(windows)]
            scene_source: Some(crate::scene::source),
            #[cfg(not(windows))]
            scene_source: None,
            audio_stream_provider: default_audio_stream_provider(),
            virtual_display: None,
            gamepad_source: crate::gamepad::source(),
            gamepad: Default::default(),
            #[cfg(target_os = "linux")]
            linux_share: None,
            #[cfg(target_os = "linux")]
            on_demand: None,
            #[cfg(target_os = "linux")]
            pairing_lock: None,
            terminals: crate::terminal::TerminalRegistry::new(Duration::from_millis(
                deskpane_protocol::TERMINAL_RETENTION_MS,
            )),
            #[cfg(windows)]
            service_file_user: false,
            file_transfers: crate::file_transfer::FileTransferRegistry::new(),
            file_clipboard_offers: crate::file_transfer::FileClipboardOfferStore::new(),
            video_pressure: crate::file_transfer::VideoQueuePressure::new(),
            file_transfer_root: None,
        }
    }

    pub fn supports_office_chroma_444(&self) -> bool {
        if let Some(override_val) = self.office_chroma_444_override {
            return override_val;
        }
        static PROBED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *PROBED.get_or_init(deskpane_media_win::probe_hevc_444_support)
    }

    pub async fn start_pairing_window(&self, code: Option<String>, ttl: Duration) -> String {
        let window = match code {
            Some(c) => ActivePairingWindow::new(c, ttl),
            None => ActivePairingWindow::generate(ttl),
        };
        let code_out = window.code.clone();
        *self.active_pairing.lock().await = Some(window);
        code_out
    }

    /// Returns whether the device was paired. After an error the device stays
    /// locked out of this Host, and calling this again retries the save.
    pub async fn revoke_client(&self, client_id: &str) -> Result<bool, String> {
        let mut st = self.state.lock().await;
        // The device may have been paired again by another process.
        let refreshed = self.refresh_state(&mut st);
        let mut revocations = self.unsaved_revocations(client_id);
        revocations.extend(Credential::of(&st, client_id).map(Withdrawal::Pairing));
        if revocations.is_empty() {
            refreshed?;
            // Already revoked, but perhaps by a process that could not finish.
            #[cfg(target_os = "linux")]
            self.forget_unpaired(client_id)?;
            return Ok(false);
        }
        let mut result = Ok(true);
        for revocation in revocations {
            result = result.and(self.withdraw(&mut st, revocation).map(|()| true));
        }
        result
    }

    /// Terminal permission is granted per paired device on the Host, and is
    /// separate from pairing. Returns whether the device is paired.
    pub async fn set_terminal_enabled(
        &self,
        client_id: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        let mut st = self.state.lock().await;
        let refreshed = self.refresh_state(&mut st);
        let Some(device) = Credential::of(&st, client_id) else {
            return refreshed.map(|()| false);
        };
        let withdrawal = Withdrawal::Terminal(device.clone());
        if enabled {
            return self.grant(&mut st, withdrawal, |latest| {
                device.find(latest).map(|c| c.terminal_enabled = true)
            });
        }
        self.withdraw(&mut st, withdrawal).map(|()| true)
    }

    /// File transfer permission is granted per paired device on the Host, and is
    /// separate from pairing. Returns whether the device is paired.
    pub async fn set_file_transfer_enabled(
        &self,
        client_id: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        let mut st = self.state.lock().await;
        let refreshed = self.refresh_state(&mut st);
        let Some(device) = Credential::of(&st, client_id) else {
            return refreshed.map(|()| false);
        };
        let withdrawal = Withdrawal::FileTransfer(device.clone());
        if enabled {
            return self.grant(&mut st, withdrawal, |latest| {
                device.find(latest).map(|c| c.file_transfer_enabled = true)
            });
        }
        self.withdraw(&mut st, withdrawal).map(|()| true)
    }

    pub async fn set_gamepad_enabled(
        &self,
        client_id: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        let mut st = self.state.lock().await;
        let refreshed = self.refresh_state(&mut st);
        let Some(device) = Credential::of(&st, client_id) else {
            return refreshed.map(|()| false);
        };
        let withdrawal = Withdrawal::Gamepad(device.clone());
        if enabled {
            return self.grant(&mut st, withdrawal, |latest| {
                device.find(latest).map(|c| c.gamepad_enabled = true)
            });
        }
        self.withdraw(&mut st, withdrawal).map(|()| true)
    }

    /// Clipboard sharing of one device, as chosen by the holder of this
    /// credential. Returns whether it is still paired.
    pub async fn set_clipboard_enabled(
        &self,
        client_id: &str,
        auth_token: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        let mut st = self.state.lock().await;
        let refreshed = self.refresh_state(&mut st);
        let device = Credential::of(&st, client_id)
            .filter(|c| constant_time_eq(c.auth_token.as_bytes(), auth_token.as_bytes()));
        let Some(device) = device else {
            return refreshed.map(|()| false);
        };
        let withdrawal = Withdrawal::DeviceClipboard(device.clone());
        if enabled {
            return self.grant(&mut st, withdrawal, |latest| {
                device.find(latest).map(|c| c.clipboard_enabled = true)
            });
        }
        self.withdraw(&mut st, withdrawal).map(|()| true)
    }

    /// Checked when a terminal opens or resumes and again whenever pairing,
    /// permission or the remote control switch changes.
    pub(crate) async fn authorize_terminal(
        &self,
        hello: &deskpane_protocol::Hello,
    ) -> Result<(), crate::terminal::Rejection> {
        let st = self.state.lock().await;
        if self.panel_closed.as_ref().is_some_and(|closed| *closed.borrow()) {
            return Err((ErrorCode::ControlDisabled, "Host panel closed".into()));
        }
        let client = st
            .paired_clients
            .iter()
            .find(|c| c.client_id == hello.client_id)
            .filter(|c| constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes()))
            .ok_or_else(|| {
                (
                    ErrorCode::Unauthorized,
                    session_diagnostic("deskpane:invalid_token", hello.capabilities.diagnostic_ids).into(),
                )
            })?;
        if !st.control_enabled {
            return Err((
                ErrorCode::ControlDisabled,
                "remote control is paused on this Host".into(),
            ));
        }
        if !client.terminal_enabled {
            return Err((
                ErrorCode::TerminalPermissionDenied,
                "terminal permission has not been granted to this device on the Host".into(),
            ));
        }
        Ok(())
    }

    /// Checked when a file transfer session opens and whenever pairing,
    /// file transfer permission, or the remote control switch changes.
    pub(crate) async fn authorize_file_transfer(
        &self,
        hello: &deskpane_protocol::Hello,
    ) -> Result<(), crate::file_transfer::Rejection> {
        let st = self.state.lock().await;
        if self.panel_closed.as_ref().is_some_and(|closed| *closed.borrow()) {
            return Err((ErrorCode::ControlDisabled, "Host panel closed".into()));
        }
        let client = st
            .paired_clients
            .iter()
            .find(|c| c.client_id == hello.client_id)
            .filter(|c| constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes()))
            .ok_or_else(|| {
                (
                    ErrorCode::Unauthorized,
                    session_diagnostic("deskpane:invalid_token", hello.capabilities.diagnostic_ids).into(),
                )
            })?;
        if !st.control_enabled {
            return Err((
                ErrorCode::ControlDisabled,
                "remote control is paused on this Host".into(),
            ));
        }
        if !client.file_transfer_enabled {
            return Err((
                ErrorCode::FileTransferPermissionDenied,
                "file transfer permission has not been granted to this device on the Host".into(),
            ));
        }
        Ok(())
    }

    /// Voids what was captured under a clipboard permission of one device, or of all.
    /// The caller holds the state lock.
    pub(crate) fn retire_clipboard(&self, client_id: Option<&str>) {
        self.clipboard_epochs.lock().unwrap().retire(client_id);
        // The relay serves only the session in control. If that cannot be told
        // right now, a copy too many is dropped rather than sent.
        let elsewhere = client_id.is_some_and(|id| {
            self.active_session_client_id
                .try_lock()
                .is_ok_and(|active| active.as_deref() != Some(id))
        });
        if let Some(relay) = self.service_clipboard.as_ref().filter(|_| !elsewhere) {
            relay.retire();
        }
    }

    /// The epoch in which this device may share text, or zero.
    pub(crate) async fn text_clipboard_epoch(&self, hello: &deskpane_protocol::Hello) -> u64 {
        let mut state = self.state.lock().await;
        let allowed = state.control_enabled
            && !state.clipboard_blocked
            && paired(&mut state, hello).is_some_and(|c| c.clipboard_enabled);
        if !allowed {
            return 0;
        }
        self.clipboard_epochs.lock().unwrap().text(&hello.client_id)
    }

    pub(crate) async fn file_clipboard_allowed(&self, hello: &deskpane_protocol::Hello) -> bool {
        self.file_clipboard_generation(hello).await != 0
    }

    pub(crate) async fn file_clipboard_generation(&self, hello: &deskpane_protocol::Hello) -> u64 {
        let mut state = self.state.lock().await;
        if !state.control_enabled || state.clipboard_blocked
            || !paired(&mut state, hello).is_some_and(|c| c.clipboard_enabled && c.file_transfer_enabled)
        {
            return 0;
        }
        let epoch = self.clipboard_epochs.lock().unwrap().files(&hello.client_id);
        self.service_clipboard.as_ref().map_or(epoch, |b| b.stamp(epoch))
    }

    pub async fn set_control_enabled(&self, enabled: bool) -> Result<(), String> {
        let mut st = self.state.lock().await;
        if enabled {
            return self
                .grant(&mut st, Withdrawal::Control, |latest| {
                    latest.control_enabled = true;
                    Some(())
                })
                .map(|_| ());
        }
        self.withdraw(&mut st, Withdrawal::Control)
    }

    /// Service and foreground Host only: the local switch for every device.
    pub(crate) async fn set_clipboard_allowed(&self, allowed: bool) -> Result<(), String> {
        let mut st = self.state.lock().await;
        if allowed {
            return self
                .grant(&mut st, Withdrawal::Clipboard, |latest| {
                    latest.clipboard_blocked = false;
                    Some(())
                })
                .map(|_| ());
        }
        self.withdraw(&mut st, Withdrawal::Clipboard)
    }

    pub async fn select_display(&self, display_id: &str) -> Result<DisplayInfo, String> {
        #[cfg(target_os = "linux")]
        let displays = self.current_desktop().list_displays()?;
        #[cfg(not(target_os = "linux"))]
        let displays = self.desktop.list_displays()?;
        let found = displays
            .into_iter()
            .find(|d| d.id == display_id)
            .ok_or_else(|| format!("display '{display_id}' not found"))?;
        let mut st = self.state.lock().await;
        self.change_state(&mut st, |latest| {
            latest.selected_display_id = Some(found.id.clone());
            Some(())
        })?;
        let _ = self
            .control_tx
            .send(HostControlCommand::SelectDisplay(found.id.clone()));
        Ok(found)
    }
}

/// Whether the credential of this connection is still the paired one.
fn paired<'a>(
    state: &'a mut HostState,
    hello: &deskpane_protocol::Hello,
) -> Option<&'a mut PairedClient> {
    state.paired_clients.iter_mut().find(|c| {
        c.client_id == hello.client_id
            && constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes())
    })
}

pub async fn handle_connection<S>(stream: S, runtime: Arc<HostRuntime>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handle_peer(stream, runtime, None, None).await;
}

// Reserve a separate client namespace for QUIC. Neither a TLS client nor a
// holder of another endpoint key can pair over or use an existing binding.
fn matches_peer(peer: Option<deskpane_iroh::EndpointId>, claimed: &str) -> bool {
    match peer {
        Some(id) => claimed == deskpane_iroh::device_id(id),
        None => !claimed.starts_with(deskpane_iroh::PREFIX),
    }
}

pub(crate) async fn handle_peer<S>(
    mut stream: S,
    runtime: Arc<HostRuntime>,
    iroh_conn: Option<deskpane_iroh::Connection>,
    route_ticket: Option<String>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut closed = runtime.panel_closed.clone();
    if let Some(closed) = &mut closed {
        if *closed.borrow_and_update() {
            return;
        }
    }
    let cancelled = async {
        match closed {
            Some(mut closed) => { let _ = closed.changed().await; }
            None => std::future::pending::<()>().await,
        }
    };
    if let Some(gate) = &runtime.service_gate {
        let mut permit = gate.subscribe();
        if *permit.borrow() {
            tokio::select! {
                biased;
                _ = cancelled => (),
                _ = permit.changed() => (),
                _ = dispatch(&mut stream, runtime, iroh_conn, route_ticket) => (),
            }
        }
    } else {
        dispatch(&mut stream, runtime, iroh_conn, route_ticket).await;
    }
}

async fn dispatch<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    runtime: Arc<HostRuntime>,
    iroh_conn: Option<deskpane_iroh::Connection>,
    route_ticket: Option<String>,
) {
    if let Some(conn) = iroh_conn
        .as_ref()
        .filter(|c| c.alpn() == deskpane_iroh::approval::ALPN)
    {
        handle_lan(&mut stream, &runtime, conn).await;
        return;
    }
    // First message must be either PairRequest or Hello.
    let first_msg =
        match tokio::time::timeout(Duration::from_secs(10), read_message(&mut stream)).await {
            Ok(Ok(Some(msg))) => msg,
            Ok(Ok(None)) => return,
            Ok(Err(e)) => {
                tracing::warn!("invalid initial message: {e}");
                let _ = write_message(
                    &mut stream,
                    &WireMessage::v1(MessageBody::Error(ErrorMessage {
                        code: ErrorCode::InvalidMessage,
                        message: e.to_string(),
                        fatal: true,
                    })),
                )
                .await;
                return;
            }
            Err(_) => {
                tracing::warn!("initial handshake timed out");
                return;
            }
        };

    let peer = iroh_conn.as_ref().map(|conn| conn.remote_id());
    let diagnostic_ids = matches!(&first_msg.body,
        MessageBody::Hello(hello) if hello.capabilities.diagnostic_ids);
    let identity_ok = match &first_msg.body {
        MessageBody::PairRequest(req) => matches_peer(peer, &req.client_id),
        MessageBody::Hello(hello) => matches_peer(peer, &hello.client_id),
        _ => true,
    };
    if !identity_ok {
        let _ = write_message(
            &mut stream,
            &WireMessage::v1(MessageBody::Error(ErrorMessage {
                code: ErrorCode::Unauthorized,
                message: session_diagnostic("deskpane:identity_invalid", diagnostic_ids).into(),
                fatal: true,
            })),
        )
        .await;
        return;
    }

    match first_msg.body {
        MessageBody::PairRequest(req) => {
            handle_pairing(&mut stream, runtime, req).await;
        }
        MessageBody::Hello(hello) => {
            let independent_session = matches!(
                hello.session,
                Some(
                    deskpane_protocol::SessionRequest::Terminal { .. }
                        | deskpane_protocol::SessionRequest::FileTransfer { .. }
                )
            );
            let (disconnect, mut stop) = tokio::sync::watch::channel(());
            // Drop the whole session future, even during a blocked write. The
            // slot guard releases held input and stops both media streams.
            tokio::select! {
                biased;
                _ = stop.changed(), if !independent_session => (),
                _ = handle_control_session(&mut stream, runtime, hello, iroh_conn, route_ticket, disconnect) => (),
            }
        }
        _ => {
            let _ = write_message(
                &mut stream,
                &WireMessage::v1(MessageBody::Error(ErrorMessage {
                    code: ErrorCode::InvalidMessage,
                    message: session_diagnostic("deskpane:invalid_request", false).into(),
                    fatal: true,
                })),
            )
            .await;
        }
    }
}

async fn handle_pairing<S>(
    stream: &mut S,
    runtime: Arc<HostRuntime>,
    req: deskpane_protocol::PairRequest,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let code_valid = {
        let mut guard = runtime.active_pairing.lock().await;
        match guard.as_mut() {
            Some(win) if win.is_valid(&req.pairing_code) => {
                // One-time credential: consume immediately once matched.
                *guard = None;
                true
            }
            Some(win) => {
                win.attempts_left -= 1;
                if win.attempts_left == 0 {
                    *guard = None;
                }
                false
            }
            None => false,
        }
    };

    let (host_id, host_name) = {
        let st = runtime.state.lock().await;
        (st.host_id.clone(), st.host_name.clone())
    };

    if !code_valid {
        let _ = write_message(
            stream,
            &WireMessage::v1(MessageBody::PairResponse(deskpane_protocol::PairResponse {
                approved: false,
                host_id,
                host_name,
                auth_token: None,
                reason: Some("pairing_code_invalid_or_expired".to_string()),
            })),
        )
        .await;
        return;
    }

    let decision = if runtime.auto_approve_pairing {
        Decision::Allow
    } else {
        ask(&runtime, &req.client_id, &req.client_name, None).await
    };
    complete_pairing(
        stream,
        &runtime,
        req.client_id,
        req.client_name,
        decision,
        None,
    )
    .await;
}

async fn ask(runtime: &HostRuntime, id: &str, name: &str, comparison: Option<String>) -> Decision {
    let Some(tx) = runtime.approval_tx.as_ref() else {
        return Decision::Unavailable;
    };
    let (responder, answer) = tokio::sync::oneshot::channel();
    let request = PendingPairingApproval {
        client_id: id.into(),
        client_name: name.into(),
        comparison,
        responder,
    };
    if let Err(err) = tx.try_send(request) {
        return match err {
            mpsc::error::TrySendError::Full(_) => Decision::Busy,
            mpsc::error::TrySendError::Closed(_) => Decision::Unavailable,
        };
    }
    match tokio::time::timeout(Duration::from_secs(60), answer).await {
        Ok(Ok(d)) => d,
        Ok(Err(_)) => Decision::Unavailable,
        Err(_) => Decision::Expired,
    }
}

fn allow_prompt(history: &mut std::collections::VecDeque<Instant>, now: Instant) -> bool {
    while history
        .front()
        .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
    {
        history.pop_front();
    }
    if history.len() >= 3
        || history
            .back()
            .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(8))
    {
        return false;
    }
    history.push_back(now);
    true
}

// Fail closed without disclosing host identity or credentials on an unverified path.
async fn reject_lan<S: AsyncWrite + Unpin>(stream: &mut S, reason: &'static str) {
    tracing::warn!(reason, "LAN pairing stopped");
    let _ = write_message(
        stream,
        &WireMessage::v1(MessageBody::PairResponse(deskpane_protocol::PairResponse {
            approved: false,
            host_id: String::new(),
            host_name: String::new(),
            auth_token: None,
            reason: Some(reason.into()),
        })),
    )
    .await;
}

async fn handle_lan<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    rt: &HostRuntime,
    conn: &deskpane_iroh::Connection,
) {
    use deskpane_iroh::approval;
    use tokio::io::AsyncReadExt;
    if rt.auto_approve_pairing
        || rt.approval_tx.is_none()
        || !rt.service_gate.as_ref().is_some_and(|s| *s.borrow())
    {
        return;
    }
    let addr = match approval::wait_direct(conn).await {
        Ok(addr) if approval::nearby(addr.ip()) => addr,
        Ok(_) => return reject_lan(stream, approval::ROUTE_INVALID).await,
        Err(reason) => return reject_lan(stream, reason).await,
    };
    let lost = approval::path_lost(conn, addr);
    tokio::pin!(lost);
    let (name, tag) = tokio::select! {
        biased;
        _ = &mut lost => return reject_lan(stream, approval::ROUTE_CHANGED).await,
        result = tokio::time::timeout(Duration::from_secs(5), approval::receive(stream, conn)) => {
            match result {
                Ok(Some(request)) => request,
                _ => return reject_lan(stream, approval::REQUEST_INVALID).await,
            }
        }
    };
    let id = deskpane_iroh::device_id(conn.remote_id());
    let slot = rt.lan_slot.try_acquire();
    let decision = if slot.is_err()
        || rt.active_session_client_id.lock().await.is_some()
        || rt
            .active_pairing
            .lock()
            .await
            .as_ref()
            .is_some_and(|w| w.remaining_secs() > 0)
        || rt
            .state
            .lock()
            .await
            .paired_clients
            .iter()
            .any(|p| p.client_id == id)
        || !allow_prompt(&mut rt.lan_prompts.lock().unwrap(), Instant::now())
    {
        Decision::Busy
    } else {
        let pending = ask(rt, &id, &name, Some(tag));
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = conn.closed() => return,
            _ = stream.read_u8() => return,
            _ = &mut lost => return reject_lan(stream, approval::ROUTE_CHANGED).await,
            result = &mut pending => result,
        }
    };
    if approval::direct(conn) != Some(addr) || conn.close_reason().is_some() {
        return reject_lan(stream, approval::ROUTE_CHANGED).await;
    }
    complete_pairing(stream, rt, id, name, decision, Some((conn, addr))).await
}

async fn complete_pairing<S: AsyncWrite + Unpin>(
    stream: &mut S,
    runtime: &HostRuntime,
    client_id: String,
    client_name: String,
    decision: Decision,
    lan: Option<(&deskpane_iroh::Connection, std::net::SocketAddr)>,
) {
    let (host_id, host_name) = {
        let st = runtime.state.lock().await;
        (st.host_id.clone(), st.host_name.clone())
    };
    if let Some(reason) = decision.reason() {
        let _ = write_message(
            stream,
            &WireMessage::v1(MessageBody::PairResponse(deskpane_protocol::PairResponse {
                approved: false,
                host_id,
                host_name,
                auth_token: None,
                reason: Some(reason.into()),
            })),
        )
        .await;
        return;
    }

    let token = generate_auth_token();
    let saved = {
        let mut current = runtime.state.lock().await;
        if let Some((conn, addr)) = lan {
            if conn.close_reason().is_some()
                || deskpane_iroh::approval::direct(conn) != Some(addr)
                || !deskpane_iroh::approval::nearby(addr.ip())
            {
                drop(current);
                return reject_lan(stream, deskpane_iroh::approval::ROUTE_CHANGED).await;
            }
            if !runtime.service_gate.as_ref().is_some_and(|s| *s.borrow()) {
                return;
            }
        }
        let client = PairedClient {
            client_id: client_id.clone(),
            client_name: client_name.clone(),
            auth_token: token.clone(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: now_unix_secs(),
        };
        // Replacing a credential ends the sessions that used the old one.
        match runtime.pair(&mut current, client, lan.is_some()) {
            Ok(true) => true,
            Ok(false) => return,
            Err(e) => {
                tracing::error!("failed to save paired client: {e}");
                false
            }
        }
    };
    if !saved {
        let _ = write_message(
            stream,
            &WireMessage::v1(MessageBody::PairResponse(deskpane_protocol::PairResponse {
                approved: false,
                host_id,
                host_name,
                auth_token: None,
                reason: Some("pairing_save_failed".into()),
            })),
        )
        .await;
        return;
    }

    tracing::info!(
        client_id = %client_id,
        client_name = %client_name,
        "approved pairing request"
    );

    let _ = write_message(
        stream,
        &WireMessage::v1(MessageBody::PairResponse(deskpane_protocol::PairResponse {
            approved: true,
            host_id,
            host_name,
            auth_token: Some(token),
            reason: None,
        })),
    )
    .await;
}

async fn handle_control_session<S>(
    stream: &mut S,
    runtime: Arc<HostRuntime>,
    hello: deskpane_protocol::Hello,
    iroh_conn: Option<deskpane_iroh::Connection>,
    route_ticket: Option<String>,
    disconnect: tokio::sync::watch::Sender<()>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let diagnostic_ids = hello.capabilities.diagnostic_ids;
    let diagnostic = |id| session_diagnostic(id, diagnostic_ids).to_owned();
    // 1. Verify paired client identity & token against the saved state, which
    // another process may have changed. Subscribe under the same lock: every
    // later revocation is seen, and none that led to this pairing.
    let verified = {
        let mut st = runtime.state.lock().await;
        let refreshed = runtime.refresh_state(&mut st);
        let client_flags =
            paired(&mut st, &hello).map(|c| (c.clipboard_enabled, c.file_transfer_enabled));
        match (refreshed, client_flags) {
            (Err(e), _) => {
                tracing::warn!("cannot read the saved pairings: {e}");
                Err("deskpane:pairing_verification_failed")
            }
            (Ok(()), None) => Err("deskpane:invalid_token"),
            (Ok(()), Some((clipboard_enabled, file_transfer_enabled))) => Ok((
                runtime.control_tx.subscribe(),
                st.host_id.clone(),
                st.host_name.clone(),
                st.control_enabled,
                !st.clipboard_blocked,
                clipboard_enabled,
                file_transfer_enabled,
                st.selected_display_id.clone(),
            )),
        }
    };
    let (
        mut control_rx,
        host_id,
        host_name,
        mut host_control_enabled,
        mut host_clipboard_allowed,
        mut clipboard_enabled,
        mut file_transfer_enabled,
        preferred_display_id,
    ) = match verified {
        Ok(verified) => verified,
        Err(message) => {
            let _ = write_message(
                stream,
                &WireMessage::v1(MessageBody::Error(ErrorMessage {
                    code: ErrorCode::Unauthorized,
                    message: diagnostic(message),
                    fatal: true,
                })),
            )
            .await;
            return;
        }
    };

    // Terminal connections never take the desktop control slot or initialize
    // displays, capture, audio, input injection, or clipboard bridging.
    if let Some(deskpane_protocol::SessionRequest::Terminal { cols, rows, resume }) =
        hello.session.clone()
    {
        crate::terminal::handle_terminal_session(
            stream,
            runtime,
            hello,
            crate::terminal::TerminalOpen { cols, rows, resume },
            control_rx,
        )
        .await;
        return;
    }

    // Independent file transfer sessions never take the desktop control slot or
    // initialize displays, capture, audio, input injection, or desktop clipboard.
    if let Some(deskpane_protocol::SessionRequest::FileTransfer { root_hint }) =
        hello.session.clone()
    {
        crate::file_transfer::handle_file_transfer_session(
            stream,
            runtime,
            hello,
            root_hint,
            control_rx,
        )
        .await;
        return;
    }

    if runtime.terminal_only {
        let _ = write_message(stream, &WireMessage::v1(MessageBody::Error(ErrorMessage {
            code: ErrorCode::Unauthorized,
            message: diagnostic("deskpane:only_terminals"),
            fatal: true,
        }))).await;
        return;
    }

    // Local portal policy is scoped to one paired iroh identity.
    // Independent PTYs have already branched off under their own policy.
    #[cfg(target_os = "linux")]
    if (runtime.linux_share.is_some() || runtime.on_demand.is_some())
        && (!host_control_enabled
            || iroh_conn.is_none()
            || runtime
                .linux_share
                .as_ref()
                .is_some_and(|p| !p.allows(&hello.client_id))
            || runtime
                .on_demand
                .as_ref()
                .is_some_and(|p| !p.allows(&hello)))
    {
        let _ = write_message(
            stream,
            &WireMessage::v1(MessageBody::Error(ErrorMessage {
                code: ErrorCode::Unauthorized,
                message: diagnostic("deskpane:sharing_required"),
                fatal: true,
            })),
        )
        .await;
        return;
    }

    // 2. Enforce single active control session for v1.
    {
        let mut active = runtime.active_session_client_id.lock().await;
        if active.is_some() {
            drop(active);
            let _ = write_message(
                stream,
                &WireMessage::v1(MessageBody::Error(ErrorMessage {
                    code: ErrorCode::SessionBusy,
                    message: diagnostic("deskpane:control_busy"),
                    fatal: true,
                })),
            )
            .await;
            return;
        }
        *active = Some(hello.client_id.clone());
        *runtime.desktop_session.lock().unwrap() = Some(DesktopSession {
            id: Uuid::new_v4().to_string(),
            started: Instant::now(),
            controlled_since: None,
            acquisition: 0,
            stop: disconnect,
        });
    }

    // Guard to always clear active session slot and stop video/audio streaming on exit.
    struct SessionSlotGuard {
        runtime: Arc<HostRuntime>,
        desktop: Arc<dyn DesktopBackend>,
        held: InputStateTracker,
        /// The video input token that everything held was accepted with.
        input_epoch: Option<u32>,
        /// This session's own claim, if it may use the gamepad.
        gamepad: Option<crate::gamepad::Claim>,
        active_video: Option<ActiveVideoStream>,
        active_audio: Option<ActiveAudioStream>,
    }
    impl Drop for SessionSlotGuard {
        fn drop(&mut self) {
            if let Some(video) = self.active_video.take() {
                video.stop();
            }
            if let Some(audio) = self.active_audio.take() {
                audio.stop();
            }
            if let Some(bridge) = &self.runtime.service_clipboard {
                bridge.requested(false);
            }
            self.runtime.file_clipboard_offers.clear_all();
            if let Some(claim) = self.gamepad {
                self.runtime.gamepad.lock().unwrap().release(claim);
            }
            self.held.release_all(self.desktop.as_ref());
            #[cfg(target_os = "linux")]
            self.runtime.end_linux_share(None);
            let rt = self.runtime.clone();
            tokio::spawn(async move {
                let mut active = rt.active_session_client_id.lock().await;
                *rt.desktop_session.lock().unwrap() = None;
                *active = None;
            });
        }
    }
    impl SessionSlotGuard {
        /// Accepts a token. Nothing held under an earlier one carries over.
        fn hold(&mut self, epoch: Option<u32>) {
            if self.input_epoch != epoch {
                self.release_input();
                self.input_epoch = epoch;
            }
        }

        /// Releases everything this session holds down, on every device.
        fn release_input(&mut self) -> usize {
            if let Some(claim) = self.gamepad {
                self.runtime.gamepad.lock().unwrap().update(claim, None);
            }
            self.held.release_all(self.desktop.as_ref())
        }

        /// The same for a changed display. Input sent for the old one is void.
        fn retire_input(&mut self) {
            self.release_input();
            if let Some(video) = &self.active_video {
                video.retire_input();
            }
        }
    }
    let mut slot_guard = SessionSlotGuard {
        runtime: runtime.clone(),
        desktop: runtime.desktop.clone(),
        held: InputStateTracker::default(),
        input_epoch: None,
        gamepad: None,
        active_video: None,
        active_audio: None,
    };

    let providers = (
        runtime.video_stream_provider.clone(),
        runtime.audio_stream_provider.clone(),
    );
    #[cfg(target_os = "linux")]
    let (providers, linux_share) = if let Some(policy) = &runtime.on_demand {
        // No pipelining before Welcome. EOF cancels even an open consent
        // dialog. A sparse Ping keeps QUIC alive during human interaction.
        use tokio::io::AsyncReadExt;
        let pending = policy.request(&runtime, &hello);
        tokio::pin!(pending);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
        heartbeat.tick().await;
        let result = loop {
            tokio::select! {
                biased;
                _ = stream.read_u8() => return,
                result = &mut pending => break result,
                _ = heartbeat.tick() => {
                    let ping = WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {seq: 0, sent_at_ms: 0}));
                    if write_message(stream, &ping).await.is_err() { return; }
                }
            }
        };
        let Ok(portal) = result else {
            let _ = write_message(
                stream,
                &WireMessage::v1(MessageBody::Error(ErrorMessage {
                    code: ErrorCode::Unauthorized,
                    message: diagnostic("deskpane:kde_denied"),
                    fatal: true,
                })),
            )
            .await;
            return;
        };
        slot_guard.desktop = portal.clone();
        let video = Some(portal.clone() as Arc<dyn VideoStreamProvider>);
        let audio = portal
            .audio
            .then(|| portal.clone() as Arc<dyn AudioStreamProvider>);
        ((video, audio), Some(portal))
    } else {
        (providers, runtime.linux_share.clone())
    };
    let (video_provider, audio_provider) = providers;
    let desktop = slot_guard.desktop.clone();
    let mut displays = desktop.list_displays().unwrap_or_default();
    let mut selected_display_id =
        resolve_selected_display_id(&displays, preferred_display_id.as_deref());
    let mut layout_revision: u64 = 1;

    let session_id = Uuid::new_v4().to_string();
    let bridge = runtime.service_clipboard.as_ref();
    let supports_desktop_input = desktop.desktop_control_supported();
    let supports_clipboard = desktop.clipboard_supported()
        && (runtime.service_gate.is_none()
            || (hello.capabilities.clipboard_text && bridge.is_some()));
    let supports_video_stream = iroh_conn.is_some() && video_provider.is_some();
    let supports_audio_stream = iroh_conn.is_some() && audio_provider.is_some();
    let supports_hevc_recovery = hello.capabilities.hevc_recovery;
    #[cfg(target_os = "linux")]
    let supports_hevc_recovery = supports_hevc_recovery && linux_share.is_none();
    let visibility = hello.capabilities.video_visibility && supports_video_stream;
    let independent = visibility && hello.capabilities.desktop_input && supports_desktop_input;
    let video_policy = hello.capabilities.video_policy && independent && supports_hevc_recovery;
    let office_chroma_444 = hello.capabilities.office_chroma_444
        && video_policy
        && runtime.supports_office_chroma_444();
    let pcm =
        hello.capabilities.pcm_s16le && hello.capabilities.audio_stream && supports_audio_stream;
    let host_scene =
        hello.capabilities.host_scene && video_policy && runtime.scene_source.is_some();
    let virtual_display = runtime
        .virtual_display
        .clone()
        .filter(|_| hello.capabilities.virtual_display && supports_desktop_input);
    let mut preferences = (host_scene && hello.capabilities.app_scene)
        .then(|| crate::scene::Preferences::load(&runtime.store, &hello.client_id))
        .and_then(|loaded| {
            loaded
                .inspect_err(|e| tracing::warn!("scene preferences are unavailable: {e}"))
                .ok()
        });
    let mut last_app = None;
    slot_guard.gamepad = {
        let mut st = runtime.state.lock().await;
        let allowed = independent
            && hello.capabilities.gamepad
            && paired(&mut st, &hello).is_some_and(|c| c.gamepad_enabled);
        match &runtime.gamepad_source {
            Some(open) if allowed => {
                let mut pad = runtime.gamepad.lock().unwrap();
                Some(pad.claim(&hello.client_id, open.clone()))
            }
            _ => None,
        }
    };
    clipboard_enabled &= supports_clipboard;
    // Until such a client reports its mode, the visit counts as watching.
    // Clients with `desktop_input` did this before the capability existed.
    // Older ones may never report, so they count as controlling at once.
    // A peer negotiating virtual displays must always confirm control.
    let mut control_confirmed =
        !(hello.capabilities.control_state || hello.capabilities.desktop_input || virtual_display.is_some());
    let mut display_control = control_confirmed;
    let initial_effective_clipboard =
        supports_clipboard && host_control_enabled && display_control && host_clipboard_allowed && clipboard_enabled;
    if let Some(bridge) = bridge {
        bridge.requested(initial_effective_clipboard);
    }
    let file_state = hello.capabilities.file_clipboard_state && hello.capabilities.clipboard_text
        && hello.capabilities.keyboard && hello.capabilities.mouse_absolute
        && supports_clipboard && supports_desktop_input && file_transfer_enabled;
    // Legacy clients interpret capability alone as permission. Only advertise
    // to them if access is already effective, and withdraw on first loss.
    let legacy_files = hello.capabilities.file_clipboard && supports_clipboard
        && !hello.capabilities.control_state && !hello.capabilities.desktop_input
        && clipboard_enabled && file_transfer_enabled && host_control_enabled
        && runtime.file_clipboard_allowed(&hello).await;
    let negotiated_caps = Capabilities {
        gamepad: slot_guard.gamepad.is_some(),
        app_scene: preferences.is_some(),
        host_scene,
        pcm_s16le: pcm,
        video_policy,
        video_max_mbps: video_policy.then_some(deskpane_protocol::VideoPolicy::MAX),
        video_max_fps: video_policy.then_some(deskpane_media_win::pipeline::MAX_FPS as u16),
        keyboard: hello.capabilities.keyboard && supports_desktop_input,
        mouse_absolute: hello.capabilities.mouse_absolute && supports_desktop_input,
        mouse_relative: false,
        clipboard_text: hello.capabilities.clipboard_text && supports_clipboard,
        video_stream: hello.capabilities.video_stream && supports_video_stream,
        audio_stream: hello.capabilities.audio_stream && supports_audio_stream,
        video_visibility: visibility,
        hevc_recovery: supports_hevc_recovery && independent,
        desktop_input: independent,
        gpui_bt601_surface: hello.capabilities.gpui_bt601_surface && supports_video_stream,
        terminal: false,
        diagnostic_ids,
        control_state: false,
        office_chroma_444,
        virtual_display: virtual_display.is_some(),
        file_transfer: false,
        file_clipboard: file_state || legacy_files,
        file_clipboard_state: file_state,
    };
    let welcome = WireMessage::v1(MessageBody::Welcome(Welcome {
        session_id: session_id.clone(),
        host_id: host_id.clone(),
        host_name,
        capabilities: negotiated_caps,
        route_ticket,
        heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
        heartbeat_timeout_ms: runtime.heartbeat_timeout.as_millis() as u32,
        control_enabled: host_control_enabled,
        clipboard_enabled: clipboard_enabled
            && host_clipboard_allowed
            && host_control_enabled
            && bridge.is_none_or(|b| b.available_for_welcome()),
        selected_display: selected_display_id
            .as_deref()
            .and_then(|id| displays.iter().find(|d| d.id == id).cloned()),
        displays: displays.clone(),
        terminal: None,
        file_transfer: None,
    }));

    if write_message(stream, &welcome).await.is_err() {
        return;
    }

    tracing::info!(
        session_id = %session_id,
        client_id = %hello.client_id,
        client_name = %hello.client_name,
        "control session established"
    );

    let self_write_filtered = bridge.map_or_else(
        || desktop.clipboard_filters_self_writes(),
        |b| b.filters_self_writes(),
    );
    let mut clipboard = ClipboardCoordinator::with_self_write_filter(self_write_filtered);
    clipboard.reset_for_new_session();
    let mut file_clipboard = crate::file_transfer::FileClipboardCoordinator::default();
    let client_supports_file_clipboard = hello.capabilities.file_clipboard || file_state;
    let mut file_revision = 0u64;
    let mut file_generation = 0;
    let mut confirmed_revision = Some(0);
    let mut check_files = true;
    let mut legacy_active = legacy_files && !file_state;
    let mut outbound = PrioritizedOutboundQueue::default();
    let (video_status_tx, mut video_status_rx) = mpsc::unbounded_channel();
    let mut pcm_address = None;
    let mut route_rx = iroh_conn
        .clone()
        .filter(|_| pcm)
        .map(deskpane_iroh::pcm::monitor)
        .unwrap_or_else(|| tokio::sync::watch::channel(None).1);
    let mut detector = crate::scene::Detector::default();
    let mut scene_read: Option<crate::scene::Source> = None;
    let mut scene_retry = Instant::now();
    let mut scene_tick = tokio::time::interval(Duration::from_millis(100));
    scene_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cadence = crate::scene::Cadence::default();
    let mut reported = None;
    let mut network_selected = false;
    let mut last_input = None;
    let (audio_status_tx, mut audio_status_rx) = mpsc::unbounded_channel::<AudioStreamStatus>();

    let mut client_control_active = true;
    // Ordered, bounded, and void once control ends. Dropping it on any exit,
    // including errors and cancellation, starts the display's grace period.
    // Created before the resume below, so a session cancelled while resuming
    // still gives the display back.
    let virtual_requests = virtual_display
        .as_ref()
        .map(|vd| crate::virtual_display::SessionRequests::new(vd.clone(), hello.client_id.clone()));
    let publish_control = |active| {
        if let Some(session) = runtime.desktop_session.lock().unwrap().as_mut() {
            session.control(active, Instant::now());
        }
    };
    // The virtual display belongs to the visitor in control, also while input
    // pauses because the displays change or the picture restarts, which the
    // display itself may cause. Its mode is only restored during that time.
    let publish_display_control = |active| {
        if let Some(q) = virtual_requests.as_ref() {
            q.control(active);
        }
    };
    // Input pauses while the displays change, so that a moved or resized
    // display never receives input meant for the old layout. The visitor
    // keeps control of the virtual display meanwhile: the change may be the
    // virtual display itself, or a monitor coming back next to it.
    let pause_input_for_display_change = || {
        if let Some(session) = runtime.desktop_session.lock().unwrap().as_mut() {
            session.control(false, Instant::now());
        }
    };
    publish_control(host_control_enabled && control_confirmed);
    publish_display_control(host_control_enabled && display_control);
    let mut control_paused_for_display_change = false;
    let mut last_activity = Instant::now();

    let mut clipboard_files_rx: Option<broadcast::Receiver<Vec<std::path::PathBuf>>> = None;
    let mut effective_clipboard_active = initial_effective_clipboard;
    // The policy epoch that text is captured under, zero while it may not be shared,
    // and what the update waiting in `outbound` was captured with.
    let mut text_epoch = if effective_clipboard_active {
        runtime.text_clipboard_epoch(&hello).await
    } else {
        0
    };
    let mut managed_rx = bridge.filter(|_| text_epoch != 0).map(|b| b.subscribe());
    let mut clipboard_rx = (text_epoch != 0 && bridge.is_none())
        .then(|| desktop.subscribe_clipboard_changes());
    let mut queued_text: Option<(u64, Option<u64>)> = None;
    let mut check_text = true;
    // Discard any pre-transition clipboard events buffered in broadcast receivers
    // whenever authorization changes (turning off OR turning on).
    macro_rules! drain_clipboard_buffers {
        () => {{
            if let Some(rx) = clipboard_rx.as_mut() {
                while !matches!(
                    rx.try_recv(),
                    Err(broadcast::error::TryRecvError::Empty
                        | broadcast::error::TryRecvError::Closed)
                ) {}
            }
            if let Some(rx) = managed_rx.as_mut() {
                while !matches!(
                    rx.try_recv(),
                    Err(broadcast::error::TryRecvError::Empty
                        | broadcast::error::TryRecvError::Closed)
                ) {}
            }
            if let Some(rx) = clipboard_files_rx.as_mut() {
                while !matches!(
                    rx.try_recv(),
                    Err(broadcast::error::TryRecvError::Empty
                        | broadcast::error::TryRecvError::Closed)
                ) {}
            }
        }};
    }
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut display_poll = tokio::time::interval(Duration::from_secs(2));

    // The dedicated display survives a reconnect within its grace period.
    let mut virtual_updates = virtual_display.as_ref().map(|vd| vd.subscribe());
    let mut virtual_id: Option<String> = None;
    // Once per visit, the Host tells a visitor with control that it has no
    // display at all. A visitor who has one, or asked for one, need not know.
    let mut explicit_exit = false;
    let mut look_for_display = virtual_display.is_some();
    let mut looking: Option<std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send + '_>>> = None;
    if let Some(vd) = virtual_display.as_ref() {
        let resumed = match virtual_requests.as_ref() {
            Some(q) => q.resume().await,
            None => None,
        };
        look_for_display = resumed.is_none();
        let status = match resumed {
            Some(kept) => kept,
            None => vd.current().await,
        };
        if let Some(updates) = virtual_updates.as_mut() {
            updates.borrow_and_update();
        }
        if status.state == deskpane_protocol::VirtualDisplayState::Active {
            if let Some(id) = status.display_id.clone() {
                let mut changed = false;
                if let Ok(latest) = desktop.list_displays() {
                    changed = latest != displays;
                    displays = latest;
                }
                if displays.iter().any(|d| d.id == id) {
                    selected_display_id = Some(id.clone());
                    changed = true;
                }
                if changed {
                    selected_display_id = resolve_selected_display_id(&displays, selected_display_id.as_deref());
                    layout_revision += 1;
                    outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                        displays: displays.clone(),
                        selected_display_id: selected_display_id.clone(),
                        layout_revision,
                    })));
                }
                virtual_id = Some(id);
            }
        }
        outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(status)));
    }
    let (reader, mut writer) = tokio::io::split(stream);
    let next = deskpane_protocol::framing::read_next(reader);
    tokio::pin!(next);

    loop {
        let queued_generation = file_generation;
        if check_text {
            check_text = false;
            let next_effective = supports_clipboard
                && host_control_enabled
                && display_control
                && host_clipboard_allowed
                && clipboard_enabled;
            if next_effective != effective_clipboard_active {
                effective_clipboard_active = next_effective;
                if let Some(bridge) = bridge {
                    bridge.requested(effective_clipboard_active);
                }
            }
            let live = if effective_clipboard_active {
                runtime.text_clipboard_epoch(&hello).await
            } else {
                0
            };
            if live != text_epoch {
                text_epoch = live;
                outbound.clear_clipboard_updates();
                clipboard.reset_for_new_session();
                // New receivers only see what is copied from now on.
                managed_rx = bridge.filter(|_| live != 0).map(|b| b.subscribe());
                clipboard_rx = (live != 0 && bridge.is_none())
                    .then(|| desktop.subscribe_clipboard_changes());
                if live == 0 {
                    file_clipboard.clear();
                    runtime.file_clipboard_offers.clear_client(&hello.client_id);
                }
            }
        }
        if check_files && (file_state || legacy_active) {
            check_files = false;
            let generation = if effective_clipboard_active && host_control_enabled && clipboard_enabled && file_transfer_enabled
                && control_confirmed && client_control_active && !control_paused_for_display_change
            {
                runtime.file_clipboard_generation(&hello).await
            } else {
                0
            };
            if generation != file_generation || Some(file_revision) != confirmed_revision {
                file_clipboard.clear();
                runtime.file_clipboard_offers.clear_client(&hello.client_id);
                clipboard_files_rx = if generation != 0 {
                    desktop.subscribe_clipboard_file_changes()
                } else {
                    None
                };
                if file_state {
                    outbound.push(WireMessage::v1(MessageBody::FileClipboardState {
                        revision: file_revision,
                        enabled: generation != 0,
                    }));
                } else if file_generation != 0 {
                    legacy_active = false;
                    clipboard_files_rx = None;
                    outbound.push(WireMessage::v1(MessageBody::FileClipboardAck(
                        deskpane_protocol::FileClipboardAck {
                            update_id: String::new(),
                            host_seq: file_clipboard.current_seq(),
                            applied: false,
                            reason: Some("file_transfer_revoked".into()),
                        },
                    )));
                }
                confirmed_revision = Some(file_revision);
                file_generation = generation;
            }
        }
        // Drain prioritized outbound messages first.
        while let Some(msg) = outbound.pop() {
            // The permission may have changed since the text was queued, also twice.
            if matches!(msg.body, MessageBody::ClipboardUpdate(_)) {
                let captured = queued_text.take().filter(|(epoch, relayed)| {
                    *epoch == text_epoch
                        && relayed.is_none_or(|g| bridge.is_some_and(|b| b.generation() == g))
                });
                if captured.is_none() || text_epoch == 0
                    || runtime.text_clipboard_epoch(&hello).await != text_epoch
                {
                    check_text = true;
                    continue;
                }
            }
            // Metadata collection may have spanned a relay or policy change.
            if matches!(msg.body, MessageBody::FileClipboardUpdate(_))
                && (file_generation == 0 || file_generation != queued_generation
                    || runtime.file_clipboard_generation(&hello).await != file_generation)
            {
                runtime.file_clipboard_offers.clear_client(&hello.client_id);
                continue;
            }
            if let Err(e) = write_message(&mut writer, &msg).await {
                tracing::info!("session write failed: {e}");
                slot_guard.release_input();
                return;
            }
        }
        if !(look_for_display && host_control_enabled && display_control) {
            looking = None;
        } else if let Some(vd) = virtual_display.as_ref().filter(|_| looking.is_none()) {
            let desktop = desktop.clone();
            looking = Some(Box::pin(vd.without_display(hello.client_id.clone(), move || desktop.wake_displays())));
        }

        tokio::select! {
            (reader, incoming) = &mut next => {
                next.set(deskpane_protocol::framing::read_next(reader));
                match incoming {
                    Ok(Some(msg)) => {
                        last_activity = Instant::now();
                        match msg.body {
                            MessageBody::Ping(ping) => {
                                outbound.push(WireMessage::v1(MessageBody::Pong(Pong {
                                    seq: ping.seq,
                                    sent_at_ms: ping.sent_at_ms,
                                })));
                            }
                            MessageBody::Pong(_) => {}
                            MessageBody::SelectDisplay(sel) => {
                                if let Some(found) = displays.iter().find(|d| d.id == sel.display_id) {
                                    selected_display_id = Some(found.id.clone());
                                    layout_revision += 1;
                                    slot_guard.retire_input();
                                    control_paused_for_display_change = false;
                                    publish_control(host_control_enabled && client_control_active && control_confirmed);
                                    {
                                        let mut st = runtime.state.lock().await;
                                        let _ = runtime.change_state(&mut st, |latest| {
                                            paired(latest, &hello)?;
                                            latest.selected_display_id = selected_display_id.clone();
                                            Some(())
                                        });
                                    }
                                    outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                                        displays: displays.clone(),
                                        selected_display_id: selected_display_id.clone(),
                                        layout_revision,
                                    })));
                                }
                            }
                            MessageBody::VirtualDisplay(request) => {
                                let Some(vd) = virtual_display.as_ref() else {
                                    outbound.push(WireMessage::v1(MessageBody::Error(ErrorMessage {
                                        code: ErrorCode::Unsupported,
                                        message: diagnostic(crate::virtual_display::reason::SERVICE_REQUIRED),
                                        fatal: false,
                                    })));
                                    continue;
                                };
                                // Only the visitor with control may change displays.
                                if !(host_control_enabled && display_control) {
                                    let mut refused = vd.subscribe().borrow().status.clone();
                                    refused.state = deskpane_protocol::VirtualDisplayState::Failed;
                                    refused.requested = request.mode;
                                    refused.reason = Some(diagnostic(crate::virtual_display::reason::CONTROLLER_ONLY));
                                    outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(refused)));
                                    continue;
                                }
                                if request.exit && request.mode.is_none() {
                                    explicit_exit = true;
                                    break;
                                }
                                look_for_display = false;
                                // Runs apart from this loop, which must keep
                                // answering heartbeats. The result arrives as an update.
                                if !virtual_requests.as_ref().is_some_and(|q| q.submit(request.mode, request.layout)) {
                                    let mut busy = vd.subscribe().borrow().status.clone();
                                    busy.state = deskpane_protocol::VirtualDisplayState::Failed;
                                    busy.requested = request.mode;
                                    busy.reason = Some(diagnostic(crate::virtual_display::reason::BUSY));
                                    outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(busy)));
                                }
                            }
                            MessageBody::ControlState(state) => {
                                check_text = true;
                                check_files = true;
                                if file_state { file_revision += 1; }
                                // A picture that stops takes no control away,
                                // and gives a watching visitor none.
                                // One who took control before there is a
                                // picture has the display, but no input yet.
                                if state.active || state.reason != "signal_lost" {
                                    display_control = state.active || state.reason == "awaiting_picture";
                                }
                                client_control_active = state.active;
                                control_confirmed = true;
                                publish_control(host_control_enabled && state.active);
                                publish_display_control(host_control_enabled && display_control);
                                let next_clipboard_active = supports_clipboard
                                    && host_control_enabled
                                    && display_control
                                    && host_clipboard_allowed
                                    && clipboard_enabled;
                                if next_clipboard_active != effective_clipboard_active {
                                    effective_clipboard_active = next_clipboard_active;
                                    drain_clipboard_buffers!();
                                    if !effective_clipboard_active {
                                        outbound.clear_clipboard_updates();
                                        clipboard.reset_for_new_session();
                                        file_clipboard.clear();
                                        runtime.file_clipboard_offers.clear_client(&hello.client_id);
                                    }
                                    if let Some(bridge) = bridge {
                                        bridge.requested(effective_clipboard_active);
                                    }
                                }
                                if state.active {
                                    control_paused_for_display_change = false;
                                } else {
                                    let released = slot_guard.release_input();
                                    if released > 0 {
                                        tracing::debug!(released, reason = %state.reason, "released held inputs on control pause");
                                    }
                                }
                            }
                            MessageBody::ReleaseAllInput(rel) => {
                                let released = slot_guard.release_input();
                                tracing::debug!(released, reason = %rel.reason, "processed release_all_input");
                            }
                            MessageBody::VideoPresented(ack) if visibility => {
                                if let Some(video) = &slot_guard.active_video { video.ack(ack); }
                            }
                            MessageBody::Gamepad(report) => {
                                let Some(claim) = slot_guard.gamepad else { continue };
                                // Held until the update is handed over, so that a
                                // withdrawal comes either before or after it.
                                let mut st = runtime.state.lock().await;
                                let permit = slot_guard.active_video.as_ref()
                                    .map(|video| video.permit(report.video_epoch, independent))
                                    .filter(|permit| network_selected && permit.valid());
                                let allowed = st.control_enabled && host_control_enabled
                                    && client_control_active && control_confirmed
                                    && !control_paused_for_display_change
                                    && paired(&mut st, &hello).is_some_and(|c| c.gamepad_enabled);
                                let permit = permit.filter(|_| allowed);
                                if permit.is_some() { slot_guard.hold(report.video_epoch); }
                                let next = report.state.zip(permit).map(|(state, permit)| {
                                    crate::gamepad::Snapshot { state, received: last_activity, permit }
                                });
                                runtime.gamepad.lock().unwrap().update(claim, next);
                            }
                            MessageBody::InputEvent(ev) => {
                                if last_input.is_some_and(|last| ev.seq <= last) { continue; }
                                last_input = Some(ev.seq);
                                let accepted = if network_selected {
                                    visibility && slot_guard.active_video.as_ref().is_some_and(|video| video.permits(ev.video_epoch, independent))
                                } else {
                                    ev.video_epoch.is_none()
                                };
                                if !accepted {
                                    if !independent { slot_guard.release_input(); }
                                    continue;
                                }
                                if host_control_enabled && client_control_active && !control_paused_for_display_change {
                                    if independent { slot_guard.hold(ev.video_epoch); }
                                    // Input must never pass as watching.
                                    if !control_confirmed {
                                        control_confirmed = true;
                                        display_control = true;
                                        check_text = true;
                                        check_files = true;
                                        publish_control(true);
                                        publish_display_control(true);
                                        let next_clipboard_active = supports_clipboard
                                            && host_control_enabled
                                            && display_control
                                            && host_clipboard_allowed
                                            && clipboard_enabled;
                                        if next_clipboard_active != effective_clipboard_active {
                                            effective_clipboard_active = next_clipboard_active;
                                            drain_clipboard_buffers!();
                                            if let Some(bridge) = bridge {
                                                bridge.requested(effective_clipboard_active);
                                            }
                                        }
                                    }
                                    let began = Instant::now();
                                    let target = selected_display_id
                                        .as_deref()
                                        .and_then(|id| displays.iter().find(|d| d.id == id));
                                    let result = {
                                        #[cfg(windows)]
                                        let Ok(_scope) = slot_guard.active_video.as_ref()
                                            .map(|video| video.input_scope(ev.video_epoch, independent)).transpose() else {
                                                slot_guard.release_input();
                                                continue;
                                            };
                                        if host_scene { detector.input(&ev.event); }
                                        slot_guard.held.apply_event(
                                            &ev.event, target, &displays, desktop.as_ref(),
                                        )
                                    };
                                    if let Err(e) = result {
                                        slot_guard.held.release_all(desktop.as_ref());
                                        tracing::warn!("input injection error: {e}");
                                    }
                                    if let Some(video) = &slot_guard.active_video { video.record_input(began.elapsed()); }
                                }
                            }
                            MessageBody::ClipboardToggle(toggle) if supports_clipboard => {
                                check_text = true;
                                check_files = true;
                                if file_state { file_revision += 1; }
                                let saved = runtime
                                    .set_clipboard_enabled(&hello.client_id, &hello.auth_token, toggle.enabled)
                                    .await;
                                // Turning it on counts only once it is saved.
                                clipboard_enabled = toggle.enabled && matches!(saved, Ok(true));
                                if let Err(e) = saved {
                                    tracing::warn!("clipboard permission could not be saved: {e}");
                                }
                                let next_clipboard_active = supports_clipboard
                                    && host_control_enabled
                                    && display_control
                                    && host_clipboard_allowed
                                    && clipboard_enabled;
                                if next_clipboard_active != effective_clipboard_active {
                                    effective_clipboard_active = next_clipboard_active;
                                    drain_clipboard_buffers!();
                                    if !effective_clipboard_active {
                                        outbound.clear_clipboard_updates();
                                        clipboard.reset_for_new_session();
                                        file_clipboard.clear();
                                        runtime.file_clipboard_offers.clear_client(&hello.client_id);
                                    }
                                    if let Some(bridge) = bridge {
                                        bridge.requested(effective_clipboard_active);
                                    }
                                }
                            }
                            MessageBody::ClipboardUpdate(update) => {
                                // Recheck live policy under the state lock so a concurrent pause,
                                // global clipboard block, per-device disable, or revocation can
                                // never race behind a queued control_rx notification.
                                let (live_control, live_host_clip, live_device_clip) = {
                                    let mut st = runtime.state.lock().await;
                                    (
                                        st.control_enabled,
                                        !st.clipboard_blocked,
                                        paired(&mut st, &hello)
                                            .is_some_and(|c| c.clipboard_enabled),
                                    )
                                };
                                let disabled_reason = if !supports_clipboard {
                                    Some("clipboard_unsupported")
                                } else if !host_control_enabled || !live_control {
                                    Some("control_paused")
                                } else if !display_control {
                                    Some("clipboard_view_only")
                                } else if !host_clipboard_allowed || !live_host_clip {
                                    Some("clipboard_blocked_by_host")
                                } else if !clipboard_enabled || !live_device_clip {
                                    Some("clipboard_sync_disabled")
                                } else {
                                    None
                                };
                                let ack = match clipboard.validate_remote_update(&update, disabled_reason) {
                                    Err(ack) => ack,
                                    Ok(()) => {
                                        clipboard.begin_remote_write(&update.text);
                                        let result = match bridge {
                                            Some(bridge) => bridge.write(&update.text).await,
                                            None => desktop.set_clipboard_text(&update.text),
                                        };
                                        clipboard.finish_remote_write(&update, result)
                                    }
                                };
                                outbound.push(WireMessage::v1(MessageBody::ClipboardAck(ack)));
                            }
                            MessageBody::ClipboardAck(_) => {}
                            MessageBody::FileClipboardUpdate(update) if client_supports_file_clipboard => {
                                check_files = true;
                                let authorized = effective_clipboard_active
                                    && (file_state || legacy_active)
                                    && file_generation != 0
                                    && runtime.file_clipboard_generation(&hello).await == file_generation;
                                let ack = file_clipboard.handle_remote_update(&update, authorized);
                                outbound.push(WireMessage::v1(MessageBody::FileClipboardAck(ack)));
                            }
                            MessageBody::FileClipboardAck(_) => {}
                            MessageBody::SetAppScene(request) if preferences.is_some() => {
                                let display = slot_guard.active_video.as_ref().and_then(|video| displays.iter().find(|d| d.id == video.display_id));
                                let sample = scene_read.as_ref().map(|read| read()).unwrap_or_default();
                                let sample = crate::scene::visible(sample,display);
                                if let Some(prefs)=preferences.as_mut() {
                                    if !host_control_enabled || !client_control_active || control_paused_for_display_change
                                        || slot_guard.active_video.is_none() || prefs.update(request,sample).is_err() {
                                        outbound.push(WireMessage::v1(MessageBody::Error(ErrorMessage{
                                            code: ErrorCode::InvalidMessage, fatal:false,
                                            message: diagnostic("deskpane:scene_failed")
                                        })));
                                    }
                                    last_app=None;
                                }
                            }
                            MessageBody::SceneLock(mode) if host_scene => {
                                detector.set_manual(mode);
                                if let Some(video) = slot_guard.active_video.as_ref() {
                                    video.set_scene(detector.current);
                                }
                                reported = None;
                            }
                            MessageBody::SetVideoPolicy(mut policy) => {
                                if host_scene {
                                    policy.game = detector.current == deskpane_protocol::Scene::Game;
                                }
                                if !office_chroma_444 {
                                    policy.office_chroma_444 = false;
                                }
                                if video_policy && policy.valid() {
                                    if let Some(video) = slot_guard.active_video.as_ref() {
                                        video.set_policy(policy);
                                    }
                                }
                            }
                            MessageBody::StartStream(mut req) => {
                                if !video_policy { req.policy = None; }
                                if !office_chroma_444 {
                                    if let Some(policy) = req.policy.as_mut() {
                                        policy.office_chroma_444 = false;
                                    }
                                }
                                if matches!(req.target, CaptureTarget::Window { .. }) {
                                    outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                        VideoStreamStatus {
                                            stream_id: req.stream_id,
                                            state: VideoStreamState::Unsupported,
                                            codec: None,
                                            encoder_name: None,
                                            width: None,
                                            height: None,
                                            fps: None,
                                            reason: Some(
                                                diagnostic("deskpane:single_window_unsupported"),
                                            ),
                                            chroma: None,
                                            chroma_reason: None,
                                            encoder_diagnostics: None,
                                        },
                                    )));
                                    outbound.push(WireMessage::v1(MessageBody::Error(ErrorMessage {
                                        code: ErrorCode::Unsupported,
                                        message: diagnostic("deskpane:single_window_unsupported"),
                                        fatal: false,
                                    })));
                                } else if let (Some(conn), Some(provider)) =
                                    (iroh_conn.as_ref(), video_provider.as_deref())
                                {
                                    if host_scene {
                                        let policy = req.policy.get_or_insert_with(Default::default);
                                        policy.game = detector.current == deskpane_protocol::Scene::Game;
                                    }
                                    network_selected = true;
                                    slot_guard.release_input();
                                    if let Some(prev) = slot_guard.active_video.take() {
                                        prev.stop();
                                    }
                                    outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                        VideoStreamStatus {
                                            stream_id: req.stream_id,
                                            state: VideoStreamState::Starting,
                                            codec: None,
                                            encoder_name: None,
                                            width: None,
                                            height: None,
                                            fps: None,
                                            reason: None,
                                            chroma: None,
                                            chroma_reason: None,
                                            encoder_diagnostics: None,
                                        },
                                    )));
                                    match ActiveVideoStream::start(
                                        provider,
                                        &req,
                                        selected_display_id.as_deref(),
                                        hello.capabilities.gpui_bt601_surface,
                                        conn.clone(),
                                        video_status_tx.clone(),
                                        (visibility,independent && supports_hevc_recovery),
                                    ) {
                                        Ok(active) => {
                                            if host_scene {
                                                if scene_read.is_none() { scene_read = open_scene_source(&runtime); }
                                                scene_retry = Instant::now() + Duration::from_secs(1);
                                                cadence = crate::scene::Cadence::default();
                                                if let Some(prefs) = preferences.as_mut() {
                                                    prefs.focus(Default::default());
                                                }
                                                last_app = None;
                                                reported = None;
                                            }
                                            active.set_pcm(slot_guard.active_audio.as_ref().is_some_and(|a| a.pcm));
                                            active.set_video_pressure(runtime.video_pressure.clone());
                                            slot_guard.active_video = Some(active);
                                        }
                                        Err(reason) => {
                                            tracing::warn!(
                                                stream_id = req.stream_id,
                                                "failed to start video stream: {reason}"
                                            );
                                            outbound.push(WireMessage::v1(
                                                MessageBody::VideoStreamStatus(VideoStreamStatus {
                                                    stream_id: req.stream_id,
                                                    state: VideoStreamState::Error,
                                                    codec: None,
                                                    encoder_name: None,
                                                    width: None,
                                                    height: None,
                                                    fps: None,
                                                    reason: None,
                                                    chroma: None,
                                                    chroma_reason: None,
                                                    encoder_diagnostics: None,
                                                }),
                                            ));
                                        }
                                    }
                                } else {
                                    let reason = if iroh_conn.is_none() {
                                        "deskpane:network_video_required"
                                    } else if cfg!(target_os = "linux") {
                                        "deskpane:portal_video"
                                    } else {
                                        "deskpane:video_unavailable_host"
                                    };
                                    outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                        VideoStreamStatus {
                                            stream_id: req.stream_id,
                                            state: VideoStreamState::Unsupported,
                                            codec: None,
                                            encoder_name: None,
                                            width: None,
                                            height: None,
                                            fps: None,
                                            reason: Some(diagnostic(reason)),
                                            chroma: None,
                                            chroma_reason: None,
                                            encoder_diagnostics: None,
                                        },
                                    )));
                                }
                            }
                            MessageBody::StopStream(stop) => {
                                if stop.stream_id == 0 {
                                    network_selected = false;
                                    scene_read = None;
                                    detector.reset();
                                    if let Some(prefs)=preferences.as_mut() {prefs.focus(Default::default());}
                                    last_app=None;
                                    slot_guard.release_input();
                                }
                                if let Some(active) = slot_guard.active_video.take() {
                                    if active.stream_id == stop.stream_id {
                                        active.stop();
                                        slot_guard.release_input();
                                    } else {
                                        slot_guard.active_video = Some(active);
                                    }
                                }
                                outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                    VideoStreamStatus {
                                        stream_id: stop.stream_id,
                                        state: VideoStreamState::Stopped,
                                        codec: None,
                                        encoder_name: None,
                                        width: None,
                                        height: None,
                                        fps: None,
                                        reason: Some("stopped_by_client".into()),
                                        chroma: None,
                                        chroma_reason: None,
                                        encoder_diagnostics: None,
                                    },
                                )));
                            }
                            MessageBody::RequestIdr(idr) => {
                                if let Some(active) = slot_guard.active_video.as_ref() {
                                    if active.stream_id == idr.stream_id {
                                        tracing::debug!(
                                            stream_id = idr.stream_id,
                                            reason = %idr.reason,
                                            "forcing immediate IDR frame"
                                        );
                                        if visibility {
                                            if active.resync(&idr) && !independent { slot_guard.release_input(); }
                                        } else { active.request_idr(); }
                                    }
                                }
                            }
                            MessageBody::AudioCaptureMode(mode) => {
                                if !matches!(mode, AudioCaptureMode::SystemAll) {
                                    tracing::debug!(?mode, "received M4 AudioCaptureMode reservation");
                                    outbound.push(WireMessage::v1(MessageBody::Error(ErrorMessage {
                                        code: ErrorCode::Unsupported,
                                        message: diagnostic("deskpane:app_audio_unsupported"),
                                        fatal: false,
                                    })));
                                }
                            }
                            MessageBody::StartAudioStream(mut req) => {
                                if req.codec == deskpane_protocol::AudioCodec::PcmS16le {
                                    if pcm_address.is_none() || *route_rx.borrow() != pcm_address || iroh_conn.as_ref().and_then(deskpane_iroh::pcm::candidate) != pcm_address {
                                        req.codec = deskpane_protocol::AudioCodec::Opus;
                                        if pcm { outbound.push(WireMessage::v1(MessageBody::PcmAvailable(false))); }
                                        pcm_address = None;
                                    }
                                    req.sample_rate = 48_000;
                                    req.channels = 2;
                                    req.frame_duration_ms = 5;
                                    req.bitrate_bps = if req.codec == deskpane_protocol::AudioCodec::Opus { 128_000 } else { 1_536_000 };
                                }
                                if !matches!(req.capture_mode, AudioCaptureMode::SystemAll) {
                                    outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                        AudioStreamStatus {
                                            stream_id: req.stream_id,
                                            state: AudioStreamState::Unsupported,
                                            codec: None,
                                            sample_rate: None,
                                            channels: None,
                                            frame_duration_ms: None,
                                            bitrate_bps: None,
                                            device_name: None,
                                            reason: Some(
                                                diagnostic("deskpane:app_audio_unsupported"),
                                            ),
                                        },
                                    )));
                                } else if let (Some(conn), Some(provider)) =
                                    (iroh_conn.as_ref(), audio_provider.as_deref())
                                {
                                    if let Some(prev) = slot_guard.active_audio.take() {
                                        prev.stop();
                                    }
                                    outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                        AudioStreamStatus {
                                            stream_id: req.stream_id,
                                            state: AudioStreamState::Starting,
                                            codec: Some(req.codec),
                                            sample_rate: Some(req.sample_rate),
                                            channels: Some(req.channels),
                                            frame_duration_ms: Some(req.frame_duration_ms),
                                            bitrate_bps: Some(req.bitrate_bps),
                                            device_name: None,
                                            reason: None,
                                        },
                                    )));
                                    match ActiveAudioStream::start(
                                        provider,
                                        &req,
                                        conn.clone(),
                                        audio_status_tx.clone(),
                                        pcm_address,
                                        route_rx.clone(),
                                    ) {
                                        Ok(active) => {
                                            if let Some(video) = &slot_guard.active_video {
                                                video.set_pcm(active.pcm);
                                            }
                                            slot_guard.active_audio = Some(active);
                                        }
                                        Err(reason) => {
                                            if let Some(video) = &slot_guard.active_video {
                                                video.set_pcm(false);
                                            }
                                            tracing::warn!(
                                                stream_id = req.stream_id,
                                                "failed to start audio stream: {reason}"
                                            );
                                            outbound.push(WireMessage::v1(
                                                MessageBody::AudioStreamStatus(AudioStreamStatus {
                                                    stream_id: req.stream_id,
                                                    state: AudioStreamState::Error,
                                                    codec: None,
                                                    sample_rate: None,
                                                    channels: None,
                                                    frame_duration_ms: None,
                                                    bitrate_bps: None,
                                                    device_name: None,
                                                    reason: None,
                                                }),
                                            ));
                                        }
                                    }
                                } else {
                                    let reason = if iroh_conn.is_none() {
                                        "deskpane:network_audio_required"
                                    } else if cfg!(target_os = "linux") {
                                        "deskpane:portal_audio"
                                    } else {
                                        "deskpane:network_audio_unsupported"
                                    };
                                    outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                        AudioStreamStatus {
                                            stream_id: req.stream_id,
                                            state: AudioStreamState::Unsupported,
                                            codec: None,
                                            sample_rate: None,
                                            channels: None,
                                            frame_duration_ms: None,
                                            bitrate_bps: None,
                                            device_name: None,
                                            reason: Some(diagnostic(reason)),
                                        },
                                    )));
                                }
                            }
                            MessageBody::StopAudioStream(stop) => {
                                if let Some(active) = slot_guard.active_audio.take() {
                                    if active.stream_id == stop.stream_id {
                                        active.stop();
                                        if let Some(video) = &slot_guard.active_video {
                                            video.set_pcm(false);
                                        }
                                    } else {
                                        slot_guard.active_audio = Some(active);
                                    }
                                }
                                outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                    AudioStreamStatus {
                                        stream_id: stop.stream_id,
                                        state: AudioStreamState::Stopped,
                                        codec: None,
                                        sample_rate: None,
                                        channels: None,
                                        frame_duration_ms: None,
                                        bitrate_bps: None,
                                        device_name: None,
                                        reason: Some("stopped_by_client".into()),
                                    },
                                )));
                            }
                            other => {
                                tracing::debug!("ignoring unexpected session message: {:?}", other);
                            }
                        }
                    }
                    Ok(None) => {
                        tracing::info!(session_id = %session_id, "client disconnected cleanly");
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(session_id = %session_id, "read error: {e}");
                        break;
                    }
                }
            }
            Some((token, mut status)) = video_status_rx.recv() => {
                let Some(video) = &slot_guard.active_video else {continue};
                if video.token != token {continue;}
                if let Some(reason) = status.chroma_reason.take() {
                    status.chroma_reason = Some(
                        deskpane_i18n::session_diagnostic(&reason, diagnostic_ids).to_owned(),
                    );
                }
                let health = video.health(independent);
                if (independent && health.input_epoch.is_none()) || (!independent && status.state != VideoStreamState::Running) {
                    slot_guard.release_input();
                }
                if visibility {
                    outbound.push(WireMessage::v1(MessageBody::VideoHealth(health)));
                }
                outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(status)));
            }
            Some(status) = audio_status_rx.recv() => {
                if slot_guard.active_audio.as_ref().is_some_and(|a| a.stream_id == status.stream_id) {
                    outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(status)));
                }
            }
            local_clip = async {
                if let (Some(rx), Some(bridge)) = (managed_rx.as_mut(), bridge) {
                    loop {
                        match rx.recv().await {
                            Ok((generation, text)) => {
                                if generation != 0 && generation == bridge.generation() {
                                    break Some((Some(generation), text));
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break None,
                        }
                    }
                } else if let Some(rx) = clipboard_rx.as_mut() {
                    loop {
                        match rx.recv().await {
                            Ok(text) => break Some((None, text)),
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break None,
                        }
                    }
                } else {
                    std::future::pending().await
                }
            } => {
                if let Some((relayed, text)) = local_clip {
                    let current = effective_clipboard_active
                        && text_epoch != 0
                        && runtime.text_clipboard_epoch(&hello).await == text_epoch
                        && relayed.is_none_or(|g| bridge.is_some_and(|b| b.generation() == g));
                    if !current {
                        check_text = true;
                    } else if let Some(update) = clipboard.handle_local_change(&host_id, text, true) {
                        // A genuine local plain-text copy supersedes any prior file clipboard offer.
                        file_clipboard.clear();
                        runtime.file_clipboard_offers.clear_client(&hello.client_id);
                        queued_text = Some((text_epoch, relayed));
                        outbound.push(WireMessage::v1(MessageBody::ClipboardUpdate(update)));
                    }
                } else {
                    managed_rx = None;
                    clipboard_rx = None;
                }
            }
            local_file_clip = async {
                match clipboard_files_rx.as_mut() {
                    Some(rx) => loop {
                        match rx.recv().await {
                            Ok(paths) => break Some(paths),
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break None,
                        }
                    },
                    None => std::future::pending().await,
                }
            } => {
                if let Some(paths) = local_file_clip {
                    clipboard.note_local_non_text_change();
                    check_files = true;
                    let authorized = effective_clipboard_active
                        && file_generation != 0
                        && runtime.file_clipboard_generation(&hello).await == file_generation;
                    if let Some(update) = file_clipboard.handle_local_change(&host_id, paths, authorized) {
                        if let Some(resolved) = file_clipboard.resolve_local_offer(&update.update_id, authorized) {
                            runtime.file_clipboard_offers.set_offer(
                                &hello.client_id,
                                update.update_id.clone(),
                                file_generation,
                                resolved,
                            );
                        }
                        outbound.push(WireMessage::v1(MessageBody::FileClipboardUpdate(update)));
                    }
                } else {
                    clipboard_files_rx = None;
                }
            }
            cmd = control_rx.recv() => {
                // If commands were lost we cannot rule out revocation.
                if let Ok(cmd) = cmd {
                    check_text = true;
                    check_files = true;
                    match cmd {
                        HostControlCommand::SetControlEnabled(enabled) => {
                            host_control_enabled = enabled;
                            publish_control(enabled && client_control_active && control_confirmed && !control_paused_for_display_change);
                            publish_display_control(enabled && display_control);
                            let next_clipboard_active = supports_clipboard
                                && host_control_enabled
                                && display_control
                                && host_clipboard_allowed
                                && clipboard_enabled;
                            if next_clipboard_active != effective_clipboard_active {
                                effective_clipboard_active = next_clipboard_active;
                                drain_clipboard_buffers!();
                                if !effective_clipboard_active {
                                    outbound.clear_clipboard_updates();
                                    clipboard.reset_for_new_session();
                                    file_clipboard.clear();
                                    runtime.file_clipboard_offers.clear_client(&hello.client_id);
                                }
                                if let Some(bridge) = bridge {
                                    bridge.requested(effective_clipboard_active);
                                }
                            }
                            if !enabled {
                                slot_guard.release_input();
                            }
                            outbound.push(WireMessage::v1(MessageBody::ControlState(ControlState {
                                active: enabled,
                                reason: if enabled { "ready".to_string() } else { "host_paused".to_string() },
                            })));
                        }
                        HostControlCommand::SelectDisplay(disp_id) => {
                            selected_display_id = Some(disp_id);
                            layout_revision += 1;
                            slot_guard.retire_input();
                            outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                                displays: displays.clone(),
                                selected_display_id: selected_display_id.clone(),
                                layout_revision,
                            })));
                        }
                        HostControlCommand::RevokeClient(revoked_id) if revoked_id == hello.client_id => {
                            drain_clipboard_buffers!();
                            outbound.clear_clipboard_updates();
                            clipboard.reset_for_new_session();
                            file_clipboard.clear();
                            runtime.file_clipboard_offers.clear_client(&hello.client_id);
                            let _ = write_message(
                                &mut writer,
                                &WireMessage::v1(MessageBody::Error(ErrorMessage {
                                    code: ErrorCode::Unauthorized,
                                    message: diagnostic("deskpane:revoked"),
                                    fatal: true,
                                })),
                            ).await;
                            break;
                        }
                        HostControlCommand::ClipboardPolicyChanged => confirmed_revision = None,
                        HostControlCommand::SetClipboardEnabled { client_id, enabled: requested } if client_id == hello.client_id => {
                            if !requested { confirmed_revision = None; }
                            // The message may be older than a toggle of this session.
                            let enabled = paired(&mut *runtime.state.lock().await, &hello)
                                .is_some_and(|c| c.clipboard_enabled);
                            clipboard_enabled = enabled && supports_clipboard;
                            let next_clipboard_active = supports_clipboard
                                && host_control_enabled
                                && display_control
                                && host_clipboard_allowed
                                && clipboard_enabled;
                            if next_clipboard_active != effective_clipboard_active {
                                effective_clipboard_active = next_clipboard_active;
                                drain_clipboard_buffers!();
                                if !effective_clipboard_active {
                                    outbound.clear_clipboard_updates();
                                    clipboard.reset_for_new_session();
                                    file_clipboard.clear();
                                    runtime.file_clipboard_offers.clear_client(&hello.client_id);
                                }
                                if let Some(bridge) = bridge {
                                    bridge.requested(effective_clipboard_active);
                                }
                            }
                        }
                        HostControlCommand::SetClipboardAllowed(allowed) => {
                            host_clipboard_allowed = allowed;
                            confirmed_revision = None;
                            let next_clipboard_active = supports_clipboard
                                && host_control_enabled
                                && display_control
                                && host_clipboard_allowed
                                && clipboard_enabled;
                            if next_clipboard_active != effective_clipboard_active {
                                effective_clipboard_active = next_clipboard_active;
                                drain_clipboard_buffers!();
                                if !effective_clipboard_active {
                                    outbound.clear_clipboard_updates();
                                    clipboard.reset_for_new_session();
                                    file_clipboard.clear();
                                    runtime.file_clipboard_offers.clear_client(&hello.client_id);
                                }
                                if let Some(bridge) = bridge {
                                    bridge.requested(effective_clipboard_active);
                                }
                            }
                        }
                        // Honor a withdrawal even if a new grant raced ahead of this command.
                        HostControlCommand::FileTransferAccessChanged { client_id, enabled: false }
                            if client_id == hello.client_id => {
                            file_transfer_enabled = false;
                            outbound.clear_file_clipboard_updates();
                            if let Some(rx) = clipboard_files_rx.as_mut() {
                                while !matches!(
                                    rx.try_recv(),
                                    Err(broadcast::error::TryRecvError::Empty
                                        | broadcast::error::TryRecvError::Closed)
                                ) {}
                            }
                            file_clipboard.clear();
                            runtime.file_clipboard_offers.clear_client(&hello.client_id);
                        }
                        HostControlCommand::RefreshDisplays => {
                            if let Ok(latest) = desktop.list_displays() {
                                if latest != displays {
                                    displays = latest;
                                    selected_display_id = resolve_selected_display_id(&displays, selected_display_id.as_deref());
                                    layout_revision += 1;
                                    control_paused_for_display_change = true;
                                    pause_input_for_display_change();
                                    slot_guard.retire_input();
                                    outbound.push(WireMessage::v1(MessageBody::ControlState(ControlState {
                                        active: false,
                                        reason: "display_changed".to_string(),
                                    })));
                                    outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                                        displays: displays.clone(),
                                        selected_display_id: selected_display_id.clone(),
                                        layout_revision,
                                    })));
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    break;
                }
            }
            Some(update) = async {
                match virtual_updates.as_mut() {
                    Some(rx) => rx.changed().await.ok().map(|()| rx.borrow_and_update().clone()),
                    None => std::future::pending().await,
                }
            } => {
                if !update.concerns(&hello.client_id) { continue; }
                let mut status = update.status;
                let mine = update.owner.as_deref() == Some(hello.client_id.as_str());
                if mine && status.state == deskpane_protocol::VirtualDisplayState::Active {
                    if let Some(id) = status.display_id.clone() {
                        // A new mode changes the list although the display keeps
                        // its name. Whoever takes in a list also reports it: the
                        // poll below only sees what changed since.
                        let mut changed = false;
                        if let Ok(latest) = desktop.list_displays() {
                            changed = latest != displays;
                            displays = latest;
                        }
                        if displays.iter().any(|d| d.id == id) && selected_display_id.as_deref() != Some(&id) {
                            // Follow the display, also after Windows renamed it.
                            selected_display_id = Some(id.clone());
                            changed = true;
                        }
                        if changed {
                            selected_display_id = resolve_selected_display_id(&displays, selected_display_id.as_deref());
                            layout_revision += 1;
                            slot_guard.retire_input();
                            outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                                displays: displays.clone(),
                                selected_display_id: selected_display_id.clone(),
                                layout_revision,
                            })));
                        }
                        virtual_id = Some(id);
                    }
                } else if mine || update.owner.is_none() {
                    virtual_id = None;
                }
                if let Some(reason) = status.reason.take() {
                    status.reason = Some(session_diagnostic(reason.as_str(), diagnostic_ids).to_owned());
                }
                outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(status)));
            }
            none = async {
                match looking.as_mut() {
                    Some(look) => look.await,
                    None => std::future::pending().await,
                }
            } => {
                look_for_display = false;
                if let Some(mut status) = none {
                    if let Some(reason) = status.reason.take() {
                        status.reason = Some(session_diagnostic(reason.as_str(), diagnostic_ids).to_owned());
                    }
                    outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(status)));
                }
            }
            _ = display_poll.tick() => {
                if let Ok(latest) = desktop.list_displays() {
                    if latest != displays {
                        displays = latest;
                        let preferred = selected_display_id
                            .clone()
                            .filter(|id| displays.iter().any(|d| &d.id == id))
                            .or_else(|| virtual_id.clone());
                        selected_display_id = resolve_selected_display_id(&displays, preferred.as_deref());
                        layout_revision += 1;
                        control_paused_for_display_change = true;
                        check_files = true;
                        pause_input_for_display_change();
                        slot_guard.retire_input();
                        outbound.push(WireMessage::v1(MessageBody::ControlState(ControlState {
                            active: false,
                            reason: "display_changed".to_string(),
                        })));
                        outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                            displays: displays.clone(),
                            selected_display_id: selected_display_id.clone(),
                            layout_revision,
                        })));
                    }
                }
            }
            _ = scene_tick.tick(), if host_scene && slot_guard.active_video.is_some() => {
                if let Some(video) = slot_guard.active_video.as_ref() {
                    let now = Instant::now();
                    if scene_read.is_none() && now >= scene_retry {
                        scene_retry = now + Duration::from_secs(1);
                        scene_read = open_scene_source(&runtime);
                    }
                    let sample = scene_read.as_ref().map(|read|read()).unwrap_or_default();
                    let display = displays.iter().find(|d| d.id == video.display_id);
                    let sample = crate::scene::visible(sample, display);
                    let motion = cadence.observe_for(sample, now, video.scene_frames());
                    video.set_foreground(sample.window(), sample.dpi());
                    if let Some(prefs)=preferences.as_mut() {
                        let app=prefs.focus(sample);
                        if last_app!=Some(app) {
                            detector.remembered=app.mode;
                            outbound.push(WireMessage::v1(MessageBody::AppScene(app)));
                            last_app=Some(app);
                        }
                    }
                    detector.held_keys(slot_guard.held.pressed_keys());
                    let next = detector.tick(now, sample, motion);
                    if reported != Some(next) {
                        video.set_scene(next);
                        outbound.push(WireMessage::v1(MessageBody::SceneChanged(next)));
                        reported = Some(next);
                    }
                }
            }
            Ok(()) = route_rx.changed(), if pcm => {
                let next = *route_rx.borrow_and_update();
                if pcm_address == next { continue; }
                if pcm_address.is_some() {
                    outbound.push(WireMessage::v1(MessageBody::PcmAvailable(false)));
                }
                pcm_address = next;
                if next.is_some() {
                    outbound.push(WireMessage::v1(MessageBody::PcmAvailable(true)));
                }
            }
            _ = tick.tick() => {
                check_files = true;
                #[cfg(target_os = "linux")]
                if linux_share.as_ref().is_some_and(|share| !share.live()) {
                    break;
                }
                if slot_guard.held.release_pending() { slot_guard.held.release_all(desktop.as_ref()); }
                let mut expired = false;
                if let Some(video) = &slot_guard.active_video {
                    let health = video.health(independent);
                    let token = if independent { slot_guard.input_epoch.or(health.input_epoch) } else { Some(health.epoch) };
                    expired = !video.permits(token, independent);
                    if visibility { outbound.push(WireMessage::v1(MessageBody::VideoHealth(health))); }
                    if independent && supports_hevc_recovery {
                        if let Some(trace)=video.take_trace() {outbound.push(WireMessage::v1(MessageBody::VideoTrace(trace)));}
                    }
                }
                if expired { slot_guard.release_input(); }
                if last_activity.elapsed() > runtime.heartbeat_timeout {
                    tracing::warn!(session_id = %session_id, "heartbeat timeout; releasing inputs and closing session");
                    break;
                }
            }
        }
    }

    if let Some(video) = slot_guard.active_video.take() {
        video.stop();
    }
    let released = slot_guard.release_input();
    if released > 0 {
        tracing::info!(session_id = %session_id, released, "released all held inputs on session end");
    }
    // Only the authenticated final message bypasses reconnect grace.
    if let Some(requests) = virtual_requests.filter(|_| explicit_exit) {
        requests.exit();
    }
}

/// The user session may not be ready yet, so the caller tries again later.
fn open_scene_source(runtime: &HostRuntime) -> Option<crate::scene::Source> {
    runtime.scene_source?()
        .inspect_err(|e| tracing::warn!("scene detection is not ready: {e}"))
        .ok()
}

fn resolve_selected_display_id(
    displays: &[DisplayInfo],
    preferred: Option<&str>,
) -> Option<String> {
    if let Some(pref) = preferred {
        if displays.iter().any(|d| d.id == pref) {
            return Some(pref.to_string());
        }
    }
    displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
        .map(|d| d.id.clone())
}

#[test]
fn approval_rate_is_global_across_names_and_clients() {
    let mut attempts = std::collections::VecDeque::new();
    let now = Instant::now();
    for (t, expected) in [
        (0, true),
        (1, false),
        (7, false),
        (8, true),
        (17, true),
        (59, false),
        (60, true),
    ] {
        assert_eq!(
            allow_prompt(&mut attempts, now + Duration::from_secs(t)),
            expected
        );
    }
}
