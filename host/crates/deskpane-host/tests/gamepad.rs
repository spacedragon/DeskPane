//! Gamepad lifecycle over a real control session with synthetic video.
// Windows reads the real input desktop, which a test cannot switch.
#![cfg(not(windows))]
use std::{
    fs,
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

use deskpane_host::{
    config::{HostStore, PairedClient},
    desktop::mock::{MockDesktopBackend, RecordedInput},
    iroh_server::IrohServer,
    server::{start_tls_server, RunningHostServer},
    session::HostRuntime,
    video_stream::{VideoSink, VideoStreamProducerHandle, VideoStreamProvider},
    virtual_display::{mock::MockBackend, Manager, MemoryLedger, VirtualDisplays},
};
use deskpane_iroh::{
    device_id, iroh::endpoint::presets, parse_ticket, read_media_uni_frame, Connection, Endpoint,
    RelayMode, ALPN_V2,
};
use deskpane_media_win::{
    EncodedVideoFrame, EncoderTier, StreamPipelineConfig, StreamPipelineEvent,
};
use deskpane_protocol::{
    read_message, write_message, Capabilities, CaptureTarget, GamepadMessage, GamepadState, Hello,
    InputEvent, InputEventMessage, KeyCode, MessageBody, ReleaseAllInput, SelectDisplay,
    StartStream, StreamCursorMode, VideoCodec, VideoPresented, VirtualDisplayLayout,
    VirtualDisplayRequest, WireMessage,
};
use tokio::time::{sleep, timeout};

const SOON: Duration = Duration::from_secs(5);
/// Well before an unrefreshed snapshot expires by itself.
const AT_ONCE: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    Plugged,
    Sent(u16),
    Unplugged,
}

struct Device(mpsc::Sender<Event>);
impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.0.send(Event::Unplugged);
    }
}

struct Producer {
    stop: Arc<AtomicBool>,
    key: Arc<AtomicBool>,
}
impl VideoStreamProducerHandle for Producer {
    fn request_idr(&self) {
        self.key.store(true, Ordering::Release);
    }
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Captures whichever input desktop the test selects. Zero is a protected one.
struct Screen(Arc<AtomicU16>);
impl VideoStreamProvider for Screen {
    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        let producer = Producer {
            stop: Default::default(),
            key: Arc::new(AtomicBool::new(true)),
        };
        let (stop, key, desktop) = (producer.stop.clone(), producer.key.clone(), self.0.clone());
        tokio::spawn(async move {
            let stream_id = config.stream_id;
            let mut shown = 0;
            let mut index = 0;
            while !stop.load(Ordering::Acquire) {
                sleep(Duration::from_millis(15)).await;
                let current = desktop.load(Ordering::Acquire);
                if current != shown {
                    if current == 0 {
                        sink.push(StreamPipelineEvent::SecureDesktopProtected {
                            stream_id,
                            reason: "test".into(),
                        });
                    } else {
                        sink.push(StreamPipelineEvent::Started {
                            stream_id,
                            codec: VideoCodec::Hevc,
                            tier: EncoderTier::Nvenc,
                            width: 1920,
                            height: 1080,
                            fps: 60,
                            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
                        });
                        key.store(true, Ordering::Release);
                    }
                    shown = current;
                }
                if current == 0 {
                    continue;
                }
                sink.push(StreamPipelineEvent::Capture {
                    acquire: Default::default(),
                    polled_at: Instant::now(),
                    desktop_id: current.into(),
                    idle: false,
                    reused: false,
                    wait_us: 0,
                    convert_us: 0,
                    encode_us: 0,
                    target_bps: 45_000_000,
                    rate: (true, Some(0)),
                });
                index += 1;
                sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                    recovery: Default::default(),
                    codec: VideoCodec::Hevc,
                    is_idr: key.swap(false, Ordering::AcqRel),
                    capture_ts_us: index * 16_667,
                    width: 1920,
                    height: 1080,
                    annex_b: vec![0, 0, 0, 1, 0x26, 0x01],
                }));
            }
        });
        Ok(Box::new(producer))
    }
}

struct Visit {
    runtime: Arc<HostRuntime>,
    desktop: Arc<MockDesktopBackend>,
    screen: Arc<AtomicU16>,
    /// While set, plugging in a device does not finish.
    slow_setup: Arc<AtomicBool>,
    events: mpsc::Receiver<Event>,
    client: String,
    send: deskpane_iroh::iroh::endpoint::SendStream,
    tokens: tokio::sync::watch::Receiver<Option<u32>>,
    acks: tokio::sync::mpsc::UnboundedReceiver<VideoPresented>,
    seq: u64,
    endpoint: Endpoint,
    server: IrohServer,
    /// Also watches the saved state, as in every Host.
    tls: RunningHostServer,
    _conn: Connection,
    dir: tempfile::TempDir,
}

impl Visit {
    async fn start() -> Self {
        Self::start_with_pairing(false).await
    }

    async fn start_with_pairing(upgrade_rc5: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let endpoint =
            deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0)
                .unwrap()
                .bind()
                .await
                .unwrap();
        let client = device_id(endpoint.id());
        let state = if upgrade_rc5 {
            // Write a v0.2.3-rc.5 host_state.json where clipboard is blocked and every
            // per-device permission is false (and `pairing_is_trust` does not exist).
            let rc5_state = serde_json::json!({
                "clipboard_blocked": true,
                "clipboard_revision": 2,
                "host_id": "rc5-host-id",
                "host_name": "RC5-PC",
                "selected_display_id": null,
                "control_enabled": true,
                "paired_clients": [{
                    "client_id": client,
                    "client_name": "Player",
                    "auth_token": "token",
                    "clipboard_enabled": true,
                    "terminal_enabled": false,
                    "file_transfer_enabled": false,
                    "gamepad_enabled": false,
                    "gamepad_revision": 3,
                    "paired_at_unix": 1700000000
                }]
            });
            std::fs::write(dir.path().join("host_state.json"), rc5_state.to_string()).unwrap();

            store.load_state().unwrap()
        } else {
            let mut state = store.load_state().unwrap();
            state.control_enabled = true;
            state.paired_clients.push(PairedClient {
                kind: Default::default(),
                client_id: client.clone(),
                client_name: "Player".into(),
                auth_token: "token".into(),
                clipboard_enabled: false,
                gamepad_enabled: true,
                gamepad_revision: 0,
                terminal_enabled: false,
                file_transfer_enabled: false,
                paired_at_unix: 1,
            });
            store.save_state(&state).unwrap();
            state
        };
        let desktop = Arc::new(MockDesktopBackend::default());
        let identity = store.load_or_generate_tls("test").unwrap();
        let mut runtime = HostRuntime::new(store, state, desktop.clone(), None);
        if upgrade_rc5 {
            let root = dir.path().join("files");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("upgraded.txt"), "hello").unwrap();
            runtime.file_transfer_root = Some(root);
        }
        let screen = Arc::new(AtomicU16::new(7));
        runtime.video_stream_provider = Some(Arc::new(Screen(screen.clone())));
        // The virtual display appears as the second display of the desktop.
        runtime.virtual_display = Some(VirtualDisplays::new(Manager::new(
            Box::new(MockBackend::with(|s| s.next_gdi = 2)),
            Box::new(MemoryLedger::default()),
        )));
        let (tx, events) = mpsc::channel();
        let tx = Mutex::new(tx);
        let slow_setup = Arc::new(AtomicBool::new(false));
        let slow = slow_setup.clone();
        runtime.gamepad_source = Some(Arc::new(move || {
            let device = Device(tx.lock().unwrap().clone());
            device.0.send(Event::Plugged)?;
            while slow.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(Box::new(move |s: GamepadState| {
                device.0.send(Event::Sent(s.buttons))?;
                Ok(())
            }))
        }));
        let runtime = Arc::new(runtime);
        let server = IrohServer::start_with_default_port(runtime.clone(), 0)
            .await
            .unwrap()
            .unwrap();
        let tls = start_tls_server("127.0.0.1:0", &identity, runtime.clone())
            .await
            .unwrap();
        let ticket = timeout(SOON, async {
            loop {
                if let Some(ticket) = server.status().ticket {
                    break ticket;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let conn = endpoint
            .connect(parse_ticket(&ticket).unwrap(), ALPN_V2)
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let hello = Hello {
            client_id: client.clone(),
            client_name: "Player".into(),
            auth_token: "token".into(),
            capabilities: Capabilities {
                video_stream: true,
                video_visibility: true,
                desktop_input: true,
                virtual_display: true,
                gamepad: true,
                clipboard_text: upgrade_rc5,
                clipboard_policy: upgrade_rc5.then_some(0),
                ..Default::default()
            },
            session: None,
        };
        write_message(&mut send, &WireMessage::v1(MessageBody::Hello(hello)))
            .await
            .unwrap();
        match read_message(&mut recv).await.unwrap().unwrap().body {
            MessageBody::Welcome(w) => {
                assert!(w.capabilities.gamepad);
                if upgrade_rc5 {
                    assert!(w.clipboard_enabled);
                    assert!(w.capabilities.clipboard_policy.is_some_and(|g| g > 0));
                }
            }
            other => panic!("expected Welcome, got {other:?}"),
        }
        let (token_tx, tokens) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            while let Ok(Some(msg)) = read_message(&mut recv).await {
                if let MessageBody::VideoHealth(h) = msg.body {
                    token_tx.send_replace(h.input_epoch);
                }
            }
        });
        let (ack_tx, acks) = tokio::sync::mpsc::unbounded_channel();
        let media = conn.clone();
        tokio::spawn(async move {
            while let Ok(mut stream) = media.accept_uni().await {
                // A cancelled frame of a retired picture is never presented.
                if let Ok((h, _)) = read_media_uni_frame(&mut stream).await {
                    let _ = ack_tx.send(VideoPresented {
                        epoch: h.video_epoch().unwrap(),
                        seq: h.frame_seq,
                    });
                }
            }
        });
        let mut visit = Self {
            runtime,
            desktop,
            screen,
            slow_setup,
            events,
            client,
            send,
            tokens,
            acks,
            seq: 0,
            endpoint,
            server,
            tls,
            _conn: conn,
            dir,
        };
        visit
            .send(MessageBody::ControlState(deskpane_protocol::ControlState {
                text_control_epoch: None,
                active: true,
                reason: "test".into(),
            }))
            .await;
        visit
            .send(MessageBody::StartStream(StartStream {
                policy: None,
                stream_id: 0,
                target: CaptureTarget::Display {
                    display_id: "DISPLAY1".into(),
                },
                codec_prefs: vec![VideoCodec::Hevc],
                max_width: 1920,
                max_height: 1080,
                scale_factor: 1.0,
                max_fps: 60,
                cursor_mode: StreamCursorMode::RemoteOnly,
            }))
            .await;
        visit
    }

    async fn send(&mut self, body: MessageBody) {
        write_message(&mut self.send, &WireMessage::v1(body))
            .await
            .unwrap();
    }

    async fn pad(&mut self, token: Option<u32>, buttons: u16) {
        let state = Some(GamepadState {
            buttons,
            ..Default::default()
        });
        self.send(MessageBody::Gamepad(GamepadMessage {
            video_epoch: token,
            state,
        }))
        .await;
    }

    async fn key(&mut self, token: Option<u32>) {
        self.seq += 1;
        let key = InputEvent::Key {
            key: KeyCode::KeyA,
            pressed: true,
            repeat: false,
        };
        let mut event = InputEventMessage::display(self.seq, key);
        event.video_epoch = token;
        self.send(MessageBody::InputEvent(event)).await;
    }

    /// Presents new frames and waits for an input token other than `old`.
    async fn token(&mut self, old: Option<u32>) -> Option<u32> {
        timeout(SOON, async {
            loop {
                self.present().await;
                let token = *self.tokens.borrow();
                if token.is_some() && token != old {
                    break token;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("no new input token")
    }

    async fn present(&mut self) {
        while let Ok(ack) = self.acks.try_recv() {
            self.send(MessageBody::VideoPresented(ack)).await;
        }
    }

    /// Holds one button and one key with this token, and shows that both work.
    async fn hold(&mut self, token: Option<u32>, buttons: u16) {
        let before = self.desktop.recorded_inputs().len();
        timeout(SOON, async {
            loop {
                self.present().await;
                self.pad(token, buttons).await;
                sleep(Duration::from_millis(20)).await;
                if self.events.try_iter().any(|e| e == Event::Sent(buttons)) {
                    break;
                }
            }
            self.key(token).await;
            while self.desktop.recorded_inputs().len() == before {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("input was not accepted");
        assert_eq!(self.desktop.recorded_inputs().len(), before + 1);
    }

    /// Waits until the device is gone. Nothing but the snapshots that were
    /// already applied may come before that.
    async fn unplugged(&mut self, buttons: u16) {
        timeout(SOON, async {
            loop {
                match self.events.try_recv() {
                    Ok(Event::Unplugged) => break,
                    Ok(event) => assert_eq!(event, Event::Sent(buttons)),
                    Err(_) => sleep(Duration::from_millis(2)).await,
                }
            }
        })
        .await
        .expect("the gamepad is still plugged in");
    }

    /// The key is let go too, and input with the old token stays void.
    async fn released(&mut self, old: Option<u32>) {
        timeout(SOON, async {
            while !matches!(
                self.desktop.recorded_inputs().last(),
                Some(RecordedInput::Key { pressed: false, .. })
            ) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the key is still held");
        let before = self.desktop.recorded_inputs().len();
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            self.present().await;
            self.pad(old, 0x4000).await;
            self.key(old).await;
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(self.desktop.recorded_inputs().len(), before);
        assert_eq!(self.events.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    async fn end(self) {
        self.endpoint.close().await;
        self.server.shutdown().await;
        self.tls.shutdown().await;
    }
}

/// Reuse the rc.5 credential on all three QUIC connections. The shell is real,
/// while the screen, gamepad and clipboard stay inside the fixture.
#[tokio::test(flavor = "multi_thread")]
async fn upgraded_rc5_pairing_can_use_gamepad_clipboard_files_and_terminal() {
    use deskpane_host::desktop::DesktopBackend;
    use deskpane_protocol::{
        decode_terminal_bytes, encode_terminal_bytes, ClipboardUpdate, FileTransferListDirRequest,
        SessionRequest, TerminalInput,
    };

    let mut visit = Visit::start_with_pairing(true).await;
    let token = visit.token(None).await;
    visit.hold(token, 0x1000).await;
    visit
        .send(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "rc5".into(),
            source_device_id: visit.client.clone(),
            host_seq: None,
            text: "rc5-upgraded-clipboard".into(),
        }))
        .await;
    timeout(SOON, async {
        while visit.desktop.get_clipboard_text().unwrap().as_deref()
            != Some("rc5-upgraded-clipboard")
        {
            visit.present().await;
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("clipboard write was not applied");

    let ticket = visit.server.status().ticket.unwrap();
    let connect = |session| async {
        let conn = visit
            .endpoint
            .connect(parse_ticket(&ticket).unwrap(), ALPN_V2)
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let hello = Hello {
            client_id: visit.client.clone(),
            client_name: "Player".into(),
            auth_token: "token".into(),
            capabilities: Capabilities {
                terminal: true,
                file_transfer: true,
                ..Default::default()
            },
            session: Some(session),
        };
        write_message(&mut send, &WireMessage::v1(MessageBody::Hello(hello)))
            .await
            .unwrap();
        match read_message(&mut recv).await.unwrap().unwrap().body {
            MessageBody::Welcome(w) => (conn, send, recv, w),
            other => panic!("expected Welcome, got {other:?}"),
        }
    };
    timeout(SOON, async {
        let (_conn, mut send, mut recv, welcome) =
            connect(SessionRequest::FileTransfer { root_hint: None }).await;
        let list = FileTransferListDirRequest {
            request_id: "ls-rc5".into(),
            path: Some(welcome.file_transfer.unwrap().default_dir),
        };
        write_message(
            &mut send,
            &WireMessage::v1(MessageBody::FileTransferListDir(list)),
        )
        .await
        .unwrap();
        match read_message(&mut recv).await.unwrap().unwrap().body {
            MessageBody::FileTransferDirListing(listing) => {
                assert!(listing.entries.iter().any(|e| e.name == "upgraded.txt"));
            }
            other => panic!("expected directory listing, got {other:?}"),
        }
    })
    .await
    .expect("file session timed out");
    timeout(Duration::from_secs(30), async {
        let (_conn, mut send, mut recv, welcome) = connect(SessionRequest::Terminal {
            cols: 80,
            rows: 24,
            resume: None,
        })
        .await;
        assert!(welcome.terminal.is_some());
        // The echoed command does not contain the expected output.
        let input = TerminalInput {
            data: encode_terminal_bytes(b"printf 'RC5_%s\\n' OK\r"),
        };
        write_message(
            &mut send,
            &WireMessage::v1(MessageBody::TerminalInput(input)),
        )
        .await
        .unwrap();
        let mut output = String::new();
        while !output.contains("RC5_OK") {
            if let MessageBody::TerminalOutput(out) =
                read_message(&mut recv).await.unwrap().unwrap().body
            {
                let bytes = decode_terminal_bytes(&out.data).unwrap();
                output.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
    })
    .await
    .expect("shell did not produce output");
    visit.runtime.terminals.close_all();
    visit.end().await;
}

#[tokio::test]
async fn switching_displays_in_both_directions_releases_every_device() {
    let mut visit = Visit::start().await;
    let mut token = visit.token(None).await;
    for (round, display) in ["DISPLAY2", "DISPLAY1", "DISPLAY2", "DISPLAY1"]
        .into_iter()
        .enumerate()
    {
        visit.hold(token, 1 << round).await;
        let switched = Instant::now();
        // First chosen by the client, then on the Host.
        if round < 2 {
            let display_id = display.into();
            visit
                .send(MessageBody::SelectDisplay(SelectDisplay { display_id }))
                .await;
        } else {
            visit.runtime.select_display(display).await.unwrap();
        }
        visit.unplugged(1 << round).await;
        assert!(switched.elapsed() < AT_ONCE, "waited for expiry");
        visit.released(token).await;
        token = visit.token(token).await;
    }
    visit.hold(token, 0x1000).await;
    visit.end().await;
}

#[tokio::test]
async fn following_the_virtual_display_releases_every_device() {
    let mut visit = Visit::start().await;
    let token = visit.token(None).await;
    visit.hold(token, 1).await;
    let asked = Instant::now();
    visit
        .send(MessageBody::VirtualDisplay(VirtualDisplayRequest {
            exit: false,
            mode: Some(deskpane_protocol::DisplayMode::new(1920, 1080, 60)),
            layout: VirtualDisplayLayout::Extend,
        }))
        .await;
    visit.unplugged(1).await;
    assert!(asked.elapsed() < AT_ONCE, "waited for expiry");
    visit.released(token).await;
    let token = visit.token(token).await;
    visit.hold(token, 2).await;
    visit.end().await;
}

#[tokio::test]
async fn losing_the_video_desktop_releases_every_device_until_it_is_shown_again() {
    let mut visit = Visit::start().await;
    let mut token = visit.token(None).await;
    // To another desktop and back, then through a protected one.
    for (round, desktop) in [8, 7, 0].into_iter().enumerate() {
        visit.hold(token, 1 << round).await;
        let lost = Instant::now();
        visit.screen.store(desktop, Ordering::Release);
        if desktop == 0 {
            visit.unplugged(1 << round).await;
            assert!(lost.elapsed() < AT_ONCE, "waited for expiry");
            visit.released(token).await;
        } else {
            // Even if the new desktop is confirmed before the Host looks,
            // nothing held on the old one may carry over.
            let next = visit.token(token).await;
            assert_ne!(next, token);
            visit.unplugged(1 << round).await;
            visit.released(token).await;
            token = next;
            continue;
        }
        visit.screen.store(7, Ordering::Release);
        token = visit.token(token).await;
    }
    visit.hold(token, 0x1000).await;
    visit.end().await;
}

#[tokio::test]
async fn revocation_releases_the_gamepad_without_further_input() {
    let mut visit = Visit::start().await;
    let token = visit.token(None).await;
    visit.hold(token, 1).await;
    // Let the Host finish with everything sent, so that nothing follows.
    sleep(Duration::from_millis(50)).await;
    let revoked = Instant::now();
    let client = visit.client.clone();
    assert!(visit.runtime.set_gamepad_enabled(&client, false).await.unwrap());
    visit.unplugged(1).await;
    assert!(
        revoked.elapsed() < AT_ONCE,
        "waited for the snapshot to expire"
    );
    // Only the gamepad was withdrawn.
    visit.key(token).await;
    timeout(SOON, async {
        while visit.desktop.recorded_inputs().len() < 2 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    visit.end().await;
}

#[tokio::test]
async fn updates_racing_with_a_revocation_never_restore_the_gamepad() {
    let mut visit = Visit::start().await;
    let token = visit.token(None).await;
    visit.hold(token, 1).await;
    let (runtime, client) = (visit.runtime.clone(), visit.client.clone());
    let revoke = tokio::spawn(async move {
        sleep(Duration::from_millis(50)).await;
        runtime.set_gamepad_enabled(&client, false).await
    });
    // Long enough for every replug delay to pass.
    let until = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < until {
        visit.pad(token, 1).await;
        sleep(Duration::from_millis(1)).await;
    }
    assert!(revoke.await.unwrap().unwrap());
    let events: Vec<_> = visit.events.try_iter().collect();
    let end = events.iter().position(|e| *e == Event::Unplugged);
    assert_eq!(end, Some(events.len() - 1), "{events:?}");
    visit.end().await;
}

#[tokio::test]
async fn a_press_queued_during_setup_never_reaches_a_device_after_its_desktop_ended() {
    let mut visit = Visit::start().await;
    let mut token = visit.token(None).await;
    for end in ["desktop", "display", "stream"] {
        visit.slow_setup.store(true, Ordering::Release);
        timeout(SOON, async {
            while visit.events.try_recv() != Ok(Event::Plugged) {
                visit.present().await;
                visit.pad(token, 1).await;
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("no device was opened");
        // The last input before the end. It is still fresh afterwards.
        visit.pad(token, 2).await;
        match end {
            "desktop" => visit.screen.store(8, Ordering::Release),
            "display" => {
                let display_id = "DISPLAY2".into();
                visit
                    .send(MessageBody::SelectDisplay(SelectDisplay { display_id }))
                    .await;
            }
            _ => {
                let stop = deskpane_protocol::StopStream { stream_id: 0 };
                visit.send(MessageBody::StopStream(stop)).await;
            }
        }
        sleep(Duration::from_millis(100)).await;
        visit.slow_setup.store(false, Ordering::Release);
        let event = visit.events.recv_timeout(SOON).unwrap();
        assert_eq!(event, Event::Unplugged, "{end}");
        if end != "stream" {
            token = visit.token(token).await;
        }
    }
    visit.end().await;
}

/// What a separate Host process on the same saved state would do.
fn other_runtime(visit: &Visit) -> HostRuntime {
    let store = HostStore::new(visit.dir.path()).unwrap();
    let state = store.load_state().unwrap();
    HostRuntime::new(store, state, visit.desktop.clone(), None)
}

#[tokio::test]
async fn a_withdrawal_by_another_runtime_releases_the_gamepad_without_further_input() {
    let mut visit = Visit::start().await;
    let token = visit.token(None).await;
    let other = other_runtime(&visit);
    // The session has been watched closely since it claimed the gamepad.
    sleep(Duration::from_millis(1100)).await;
    visit.hold(token, 1).await;
    sleep(Duration::from_millis(20)).await;
    let revoked = Instant::now();
    assert!(other.set_gamepad_enabled(&visit.client, false).await.unwrap());
    visit.unplugged(1).await;
    assert!(revoked.elapsed() < AT_ONCE, "waited for expiry");
    visit.end().await;
}

#[tokio::test]
async fn a_new_grant_by_another_runtime_never_revives_a_withdrawn_claim() {
    let mut visit = Visit::start().await;
    let token = visit.token(None).await;
    visit.hold(token, 1).await;
    let (other, client) = (other_runtime(&visit), visit.client.clone());
    let commands = tokio::spawn(async move {
        for access in [false, true] {
            assert!(other.set_gamepad_enabled(&client, access).await.unwrap());
        }
    });
    // Long enough for every replug delay to pass after both changes.
    let mut until = None;
    while until.is_none_or(|until| Instant::now() < until) {
        visit.pad(token, 1).await;
        sleep(Duration::from_millis(2)).await;
        if until.is_none() && commands.is_finished() {
            until = Some(Instant::now() + Duration::from_millis(2500));
        }
    }
    commands.await.unwrap();
    let granted = visit.runtime.store.load_state().unwrap().paired_clients[0].gamepad_enabled;
    assert!(granted);
    let events: Vec<_> = visit.events.try_iter().collect();
    let end = events.iter().position(|e| *e == Event::Unplugged);
    assert_eq!(end, Some(events.len() - 1), "{events:?}");
    visit.end().await;
}

#[tokio::test]
async fn release_all_input_releases_keys_without_unplugging_the_gamepad() {
    let mut visit = Visit::start().await;
    let token = visit.token(None).await;
    visit.hold(token, 1).await;
    // Drain any prior snapshots before testing local overlay releases.
    while visit.events.try_recv().is_ok() {}

    for reason in ["control_center", "session_status", "fullscreen_transition"] {
        visit
            .send(MessageBody::ReleaseAllInput(ReleaseAllInput {
                reason: reason.into(),
            }))
            .await;
    }

    // Held keyboard input is still released immediately.
    timeout(SOON, async {
        while !matches!(
            visit.desktop.recorded_inputs().last(),
            Some(RecordedInput::Key { pressed: false, .. })
        ) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("held key was not released by ReleaseAllInput");

    // Keep refreshing gamepad state past the 500 ms snapshot lifetime and confirm
    // the same virtual device stays plugged in without an unplug/replug cycle.
    let until = Instant::now() + Duration::from_millis(650);
    let mut saw_update = false;
    while Instant::now() < until {
        visit.present().await;
        visit.pad(token, 2).await;
        while let Ok(event) = visit.events.try_recv() {
            assert_ne!(event, Event::Unplugged, "ReleaseAllInput unplugged the gamepad");
            assert_ne!(event, Event::Plugged, "gamepad was replugged unexpectedly");
            if event == Event::Sent(2) {
                saw_update = true;
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_update, "updated gamepad state did not reach the virtual device");

    // An explicit None snapshot still unplugs the virtual device at once.
    let unplugged = Instant::now();
    visit
        .send(MessageBody::Gamepad(GamepadMessage {
            video_epoch: token,
            state: None,
        }))
        .await;
    visit.unplugged(2).await;
    assert!(unplugged.elapsed() < AT_ONCE, "waited for expiry");
    visit.end().await;
}
