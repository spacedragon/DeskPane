//! The window controller dials with the real client. This test stands between
//! that client and a real Host session and passes on one frame at a time, so
//! each check knows exactly what the Host has heard. No window or socket.
use super::*;
use crate::model::store::ClientStoreData;
use crate::transport::client::shutdown::{Pipe, block_write};
use crate::ui::controller::NoticeLevel;
use deskpane_host::desktop::mock::RecordedInput;
use deskpane_host::service_clipboard::ServiceClipboard;
use deskpane_i18n as tr;
use deskpane_protocol::{ErrorCode, ErrorMessage, KeyCode, MAX_OUTBOUND_QUEUE_LEN, MouseButton, ReleaseAllInput};
use gpui_kit::Context as Cx;
use std::sync::atomic::AtomicBool;

fn wait<T>(what: impl Future<Output = T>) -> T {
    shared_runtime()
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), what).await })
        .expect("nothing happened")
}

struct Net {
    peers: async_channel::Receiver<DuplexStream>,
    events: async_channel::Receiver<HostClientEvent>,
}

/// `peer` is the network end of the client. `wire` belongs to the Host.
struct Link {
    peer: DuplexStream,
    wire: Wire,
}

impl Net {
    /// Joins the dialing client to `host`. The Host writes the Welcome itself.
    /// Only its times change, so that no heartbeat gets in between.
    fn accept(
        &self, c: &mut AppController, cx: &mut Cx<AppController>, host: Host, timeout_ms: u32,
    ) -> (Link, deskpane_protocol::Welcome) {
        let mut peer = wait(self.peers.recv()).unwrap();
        let hello = wait(read_message(&mut peer)).unwrap().unwrap().body;
        assert!(matches!(&hello, MessageBody::Hello(h) if h.client_id == "client"));
        let (end, server) = tokio::io::duplex(64 * 1024);
        let session = Box::pin(tokio::task::unconstrained(handle_connection(server, host.runtime.clone())));
        let mut wire =
            Wire { host, peer: end, session, marker: 0, epoch: 1, local: Fake::default(), events: self.events.clone() };
        let mut seen = wire.exchange([hello]).into_iter();
        let Some(MessageBody::Welcome(mut welcome)) = seen.next() else { panic!() };
        // Forward an initial Host pause in wire order, before processing any
        // later policy changes. A different controller gets no such notice.
        let pause = seen.next();
        assert!(seen.next().is_none());
        welcome.heartbeat_interval_ms = 60_000;
        welcome.heartbeat_timeout_ms = timeout_ms;
        wait(write_message(&mut peer, &WireMessage::v1(MessageBody::Welcome(welcome.clone())))).unwrap();
        if let Some(frame) = &pause {
            assert!(!welcome.control_enabled && !wait(wire.host.runtime.state.lock()).control_enabled);
            assert!(matches!(frame, MessageBody::ControlState(s)
                if !s.active && s.reason == "host_paused" && s.text_control_epoch.is_none()));
            wait(write_message(&mut peer, &WireMessage::v1(frame.clone()))).unwrap();
        }
        // The only heartbeat. The controller has not sent anything before it.
        assert!(matches!(wait(read_message(&mut peer)).unwrap().unwrap().body, MessageBody::Ping(_)));
        loop {
            let event = wait(self.events.recv()).unwrap();
            let connected = matches!(event, HostClientEvent::Connected { .. });
            c.handle_host_event(event, cx);
            if connected {
                break;
            }
        }
        assert!(c.host_link().is_connected());
        while pause.is_some() && !c.host_control_paused {
            c.handle_host_event(wait(self.events.recv()).unwrap(), cx);
        }
        (Link { peer, wire }, welcome)
    }
}

impl Link {
    /// The next frame from the client. The Host has not seen it yet.
    fn next(&mut self) -> MessageBody {
        wait(read_message(&mut self.peer)).unwrap().unwrap().body
    }

    /// Copies something new on the Host. Returns the texts that it sent.
    fn copy_on_host(&mut self, text: &str) -> Vec<String> {
        match &self.wire.host.runtime.service_clipboard {
            Some(relay) => { relay.publish(relay.generation(), text.into()); }
            None => self.wire.host.desktop.simulate_local_clipboard_copy(text),
        }
        self.wire.exchange([]).into_iter().filter_map(|frame| match frame {
            MessageBody::ClipboardUpdate(update) => Some(update.text),
            _ => None,
        }).collect()
    }

    /// Passes on everything up to the frame that takes control.
    fn take_control(&mut self) -> ControlState {
        loop {
            let frame = self.next();
            self.wire.exchange([frame.clone()]);
            if let MessageBody::ControlState(state) = frame && state.active {
                return state;
            }
        }
    }

    fn saved_on_host(&self) -> bool {
        self.wire.host.runtime.store.load_state().unwrap().paired_clients[0].clipboard_enabled
    }

    /// Passes on everything up to the frame that takes control, and copies on
    /// the Host before the first and after each of them.
    fn take_control_in_silence(&mut self, what: &str) -> Vec<MessageBody> {
        let mut frames = Vec::new();
        assert!(self.copy_on_host("at first").is_empty(), "{what}: sent before any control");
        loop {
            let frame = self.next();
            let control = matches!(&frame, MessageBody::ControlState(s) if s.active);
            frames.push(frame.clone());
            self.wire.exchange([frame]);
            let sent = self.copy_on_host("private");
            assert!(sent.is_empty(), "{what}: the Host sent {sent:?} after {frames:?}");
            if control {
                return frames;
            }
        }
    }
}

/// An open session window in control, with a live picture from a capture card
/// and no connection yet.
fn offline(run: impl FnOnce(&mut AppController, &mut Cx<AppController>, &Net)) {
    offline_app(|app, controller, net| controller.update(app, |c, cx| run(c, cx, net)));
}

fn offline_app(run: impl FnOnce(&mut TestAppContext, &gpui_kit::Entity<AppController>, &Net)) {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
    let _runtime = shared_runtime().enter();
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let controller = app.new(|cx| AppController::new(None, None, cx));
    let dir = tempfile::tempdir().unwrap();
    let net = controller.update(&mut app, |c, _| {
        assert!(c.video_devices.is_empty() && c.current_frame.is_none());
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        std::fs::create_dir(dir.path().join("pairs")).unwrap();
        let hosts = dir.path().join("pairs").join("hosts");
        std::fs::write(&hosts, serde_json::to_vec(&ClientStoreData {
            client_id: "client".into(),
            client_name: "client".into(),
            hosts: vec![PairedHostRecord {
                host_id: "host".into(), host_name: "host".into(), address: "memory".into(), port: 1,
                cert_fingerprint: "test".into(), auth_token: "token".into(),
                clipboard_enabled: true, selected_display_id: None, client_id: None,
            }],
        }).unwrap()).unwrap();
        c.use_files(dir.path().join("prefs"), hosts);
        c.prefs.initialize_profiles(&c.store_data.hosts, Default::default());
        // The test pipe accepts only desktop handshakes. A background
        // snapshot connection would consume the next reconnect slot.
        c.prefs.skip_last_picture = true;
        c.host_client = Arc::new(client);
        c.local_clipboard = Box::new(Fake::default());
        c.clipboard_owner = ClipboardOwner::new(Some(dir.path().join("owner")));
        c.clipboard_controller = ClipboardSyncController::new("client".into(), 0);
        c.selected_host_id = Some("host".into());
        c.media_host_id = c.selected_host_id.clone();
        c.lifecycle.session_open = true;
        c.lifecycle.desired_control_state = Mode::Controlling;
        c.set_session_window_focused(true);
        c.input_controller.set_video_signal_active(true);
        Net { peers, events }
    });
    run(&mut app, &controller, &net);
    controller.update(&mut app, |c, _| c.host_client.disconnect());
}

fn off() -> MessageBody {
    MessageBody::ClipboardToggle(ClipboardToggle { enabled: false })
}

#[test]
fn immediate_reentry_waits_for_the_same_host_slot() {
    offline(|c, cx, net| {
        c.retry_host_connection();
        let (mut old, _) = net.accept(c, cx, Host::new(), 120_000);
        old.take_control();
        let host = old.wire.host.runtime.clone();
        c.host_client.disconnect();
        c.retry_host_connection();
        // Hold the old Host session until the network delivers its EOF.
        // An early Hello reaches the real Host while its slot is still busy.
        let accept = async {
            let peer = net.peers.recv().await.unwrap();
            shared_runtime().spawn(handle_connection(peer, host.clone()));
            loop {
                match net.events.recv().await.unwrap() {
                    HostClientEvent::Connected { .. } => break,
                    HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                    _ => {}
                }
            }
        };
        wait(async {
            tokio::pin!(accept);
            tokio::select! {
                _ = &mut accept => panic!("reentered before release"),
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            drop(old.wire.session);
            while host.active_session_client_id.lock().await.is_some() {
                tokio::task::yield_now().await;
            }
            drop(old.peer);
            accept.await;
        });
    });
}

#[test]
fn decoder_pressure_across_same_stream_repairs_changes_the_wire_policy() {
    use deskpane_protocol::VideoHealth;
    // Running every second, every third second, epoch only, or both.
    for (running_period, new_epoch) in [(1, false), (3, false), (0, true), (1, true)] {
        offline(|c, cx, _| {
            let (client, _events) = HostSessionClient::memory_text_session(None);
            c.host_client = Arc::new(client);
            c.lifecycle.active_host_id = Some("host".into());
            c.lifecycle.host_link = HostLink::Connected { quality: Default::default(), transport: TransportKind::Iroh };
            c.host_video_policy = true;
            c.host_limits.max_fps = Some(90);
            c.display_hz = 90;
            c.video_router.network_video_active = true;
            c.stream.legacy = false;
            c.stream.hevc_recovery = false;
            c.stream.decoder_limit.target(90);
            assert_eq!(c.video_policy().max_fps, Some(90));
            let mut metrics = crate::bridge::DecoderMetrics::default();
            c.stream.advance_test_window();
            c.sample_video(metrics);
            let mut changes = Vec::new();
            for second in 1..=32 {
                c.stream.advance_test_window();
                // Six seconds of network-only gaps, six of queue pressure,
                // then twenty healthy windows for two recovery steps.
                let fps = c.video_policy().max_fps.unwrap();
                let refusals = match second {
                    7..=12 if fps == 90 => 6,
                    7..=12 => 2,
                    _ => 0,
                };
                metrics.queue_full += refusals;
                metrics.drops += refusals;
                let epoch = if new_epoch && second <= 12 { second } else { 1 };
                let h = VideoHealth {
                    epoch, repair: false, input_epoch: None, ordinary: Some(true),
                    preview: None, latest: Some(42), window: None,
                };
                if second <= 12 {
                    c.handle_host_event(HostClientEvent::VideoHealth(Box::new(h), Instant::now(), 0, 1), cx);
                    let gaps = if second <= 6 { 6 } else { refusals };
                    for _ in 0..gaps {
                        c.handle_host_event(HostClientEvent::VideoGap(epoch), cx);
                    }
                    if running_period > 0 && second % running_period == 0 {
                        let status = serde_json::from_value(serde_json::json!({"state":"running","fps":fps})).unwrap();
                        c.handle_host_event(HostClientEvent::VideoStreamStatus(status), cx);
                    }
                }
                let count = if refusals == 2 { 42 } else { 45 };
                {
                    let slot = c.shared_video.primary_slot();
                    let mut slot = slot.lock();
                    slot.submitted_frames += count;
                    slot.received_frames += count;
                }
                c.sample_video(metrics);
                let sent = c.host_client.memory_sent();
                assert_eq!(sent.iter().filter(|m| matches!(m, MessageBody::RequestIdr(_))).count(),
                    usize::from(second <= 12), "{second}: {sent:?}");
                for message in sent {
                    if let MessageBody::SetVideoPolicy(policy) = message {
                        changes.push((second, policy.max_fps.unwrap()));
                    }
                }
            }
            assert_eq!(changes, [(9, 60), (12, 45), (22, 60), (32, 90)]);
        });
    }
}

fn display_client(c: &mut AppController) -> (
    crate::model::store::VirtualDisplayPreference,
    async_channel::Receiver<HostClientEvent>,
) {
    let (client, events) = HostSessionClient::memory_text_session(None);
    c.host_client = Arc::new(client);
    c.lifecycle.active_host_id = Some("host".into());
    c.lifecycle.host_link = HostLink::Connected { quality: Default::default(), transport: TransportKind::Iroh };
    c.desktop_access.input = true;
    c.host_control_enabled = true;
    c.host_virtual_display = true;
    let mut pref = c.virtual_display_pref("host");
    pref.enabled = true;
    pref.layout = deskpane_protocol::VirtualDisplayLayout::Extend;
    c.save_virtual_display_pref("host", pref);
    (pref, events)
}

fn display_edit_session(c: &mut AppController, cx: &mut Cx<AppController>) -> (
    deskpane_host::virtual_display::Manager,
    deskpane_host::virtual_display::mock::MockBackend,
) {
    use deskpane_host::virtual_display::{Manager, MemoryLedger, mock::MockBackend};
    let (pref, _events) = display_client(c);
    let mock = MockBackend::default();
    let mut vd = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    vd.appear_timeout = Duration::ZERO;
    let active = vd.request_in("client", 1, Some(pref.mode), pref.layout, Instant::now());
    c.handle_host_event(HostClientEvent::VirtualDisplayStatus(1, active), cx);
    assert!(c.virtual_display.as_ref().unwrap().display_id.is_some());
    (vd, mock)
}

fn one_display_request(c: &AppController) -> deskpane_protocol::VirtualDisplayRequest {
    let sent = c.host_client.memory_sent();
    let [MessageBody::VirtualDisplay(req)] = &sent[..] else { panic!("{sent:?}") };
    req.clone()
}

#[test]
fn display_edits_long_errors_keep_the_switch_clickable() {
    use crate::ui::session_window::SessionWindowView;
    use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, VisualTestContext, point, px, size};
    offline_app(|app, controller, _| {
        controller.update(app, |c, cx| {
            let (mut vd, _mock) = display_edit_session(c, cx);
            let mode = deskpane_protocol::DisplayMode::new(3440, 1440, 100);
            let failed = vd.request("client", Some(mode), Instant::now());
            assert_eq!(failed.reason.as_deref(), Some("deskpane:vd_mode_unsupported"));
            assert!(!failed.modes.is_empty());
            c.handle_host_event(HostClientEvent::VirtualDisplayStatus(1, failed), cx);
            c.hud_visible = true;
        });
        let (_view, cx) = app.add_window_view(|w, cx| SessionWindowView::new(controller.clone(), w, cx));
        cx.simulate_resize(size(px(720.), px(480.)));
        let draw = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        let row = cx.debug_bounds("virtual-display-row").unwrap();
        let position = point(row.left() + px(60.), px(260.));
        cx.simulate_mouse_move(position, None, Modifiers::none());
        cx.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.), px(-52.))),
            ..Default::default()
        });
        draw(cx);
        // A long status once pushed the switch past the right edge of the row.
        let row = cx.debug_bounds("virtual-display-row").unwrap();
        let at = point(row.right() - px(18.), row.center().y);
        cx.simulate_mouse_move(at, None, Modifiers::none());
        cx.simulate_click(at, Modifiers::none());
        draw(cx);
        controller.read_with(cx, |c, _| {
            assert!(!c.virtual_display_pref("host").enabled);
            let sent = c.host_client.memory_sent();
            assert_eq!(sent.iter().filter(|m| matches!(m, MessageBody::VirtualDisplay(r) if r.mode.is_none())).count(), 1);
        });
    });
}

#[test]
fn display_edits_retry_first_replace_after_a_failed_rollback() {
    use deskpane_host::virtual_display::{Manager, MemoryLedger, mock::MockBackend};
    use deskpane_protocol::{DisplayMode, VirtualDisplayLayout::Replace, VirtualDisplayState::*};
    for legacy in [true, false] {
        offline(|c, cx, _| {
            let (mut pref, _events) = display_client(c);
            pref.layout = Replace;
            pref.mode = DisplayMode::new(1920, 1080, 60);
            c.save_virtual_display_pref("host", pref);
            // Windows accepts the clone at a different size, then refuses
            // both the rollback and the immediate teardown.
            let mock = MockBackend::with(|s| {
                s.mirror_shrinks = true;
                (s.fail_restore, s.fail_database) = (4, 2);
            });
            let mut vd = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
            let event = |status| HostClientEvent::VirtualDisplayStatus(1, status);
            let off = vd.current();
            assert_eq!(off.state, Off);
            c.handle_host_event(event(off), cx);
            let first = one_display_request(c);
            assert_eq!((first.mode, first.layout), (Some(pref.mode), Replace));
            let mut failed = vd.request_in("client", 1, first.mode, first.layout, Instant::now());
            assert_eq!((failed.state, failed.reason.as_deref()), (Failed, Some("deskpane:vd_restore_failed")));
            assert_eq!(failed.requested, first.mode);
            if legacy { failed.requested = None; }
            c.handle_host_event(event(failed.clone()), cx);
            c.handle_host_event(event(failed.clone()), cx);
            mock.state().mirror_shrinks = false;
            let off = vd.tick(Instant::now() + Duration::from_secs(60)).unwrap();
            assert_eq!(off.state, Off);
            c.handle_host_event(event(off.clone()), cx);
            c.handle_host_event(event(off.clone()), cx);
            assert!(!mock.state().enabled && c.host_client.memory_sent().is_empty());

            // No Active follows cleanup. Only an explicit Apply may retry.
            c.request_virtual_display_in(Some(pref.mode), pref.layout);
            let retry = one_display_request(c);
            assert_eq!(retry, first);
            c.handle_host_event(HostClientEvent::VirtualDisplayStatus(2, failed), cx);
            c.handle_host_event(event(off), cx);
            c.request_virtual_display_in(Some(pref.mode), pref.layout);
            assert!(c.host_client.memory_sent().is_empty());
            let active = vd.request_in("client", 1, retry.mode, retry.layout, Instant::now());
            assert_eq!(active.state, Active);
            c.handle_host_event(event(active), cx);
            c.set_virtual_display_enabled("host", false);
            let remove = one_display_request(c);
            assert!(remove.mode.is_none());
            let off = vd.request_in("client", 1, remove.mode, remove.layout, Instant::now());
            assert_eq!(off.state, Off);
            c.handle_host_event(event(off), cx);
            assert_eq!(mock.state().toggles, [true, false, true, false]);
            assert!(!c.virtual_display_pref("host").enabled && c.host_client.memory_sent().is_empty());
        });
    }
}

#[test]
fn display_edits_reopen_after_pending_physical_restoration() {
    use deskpane_protocol::{DisplayMode, VirtualDisplayLayout::Replace, VirtualDisplayState::*};
    let starting = |mode: Option<DisplayMode>| serde_json::from_value(serde_json::json!({
        "state": "starting", "requested": mode
    })).unwrap();
    for legacy in [true, false] {
        offline(|c, cx, _| {
            let (mut vd, mock) = display_edit_session(c, cx);
            let event = |status| HostClientEvent::VirtualDisplayStatus(1, status);
            let mut pref = c.virtual_display_pref("host");
            pref.layout = Replace;
            pref.mode = DisplayMode::new(2560, 1440, 120);
            c.save_virtual_display_pref("host", pref);
            c.request_virtual_display_in(Some(pref.mode), pref.layout);
            let req = one_display_request(c);
            let active = vd.request_in("client", 1, req.mode, req.layout, Instant::now());
            assert_eq!(active.layout, Some(Replace));
            c.handle_host_event(event(active), cx);

            mock.state().fail_restore = 20;
            mock.state().fail_database = 10;
            c.set_virtual_display_enabled("host", false);
            let remove = one_display_request(c);
            assert!(remove.mode.is_none());
            c.handle_host_event(event(starting(remove.mode)), cx);
            let failed = vd.request_in("client", 1, remove.mode, remove.layout, Instant::now());
            assert_eq!(failed.reason.as_deref(), Some("deskpane:vd_restore_failed"));
            assert!(failed.requested.is_none() && failed.display_id.is_some());
            c.handle_host_event(event(failed), cx);
            // Apply while the failed removal still leaves the switch visible.
            c.request_virtual_display_in(Some(pref.mode), pref.layout);
            let retry = one_display_request(c);
            assert_eq!(retry, req);
            c.handle_host_event(event(starting(retry.mode)), cx);
            let mut refusal = vd.request_in("client", 1, retry.mode, retry.layout, Instant::now());
            assert_eq!((refusal.state, refusal.reason.as_deref()), (Failed, Some("deskpane:vd_restore_failed")));
            if legacy {
                refusal.requested = None;
            } else {
                assert_eq!(refusal.requested, retry.mode);
            }
            c.handle_host_event(event(refusal.clone()), cx);
            c.handle_host_event(event(refusal.clone()), cx);
            mock.state().fail_restore = 0;
            mock.state().fail_database = 0;
            let off = vd.tick(Instant::now() + Duration::from_secs(60)).unwrap();
            assert_eq!(off.state, Off);
            c.handle_host_event(event(off.clone()), cx);
            c.handle_host_event(event(off.clone()), cx);
            assert!(c.host_client.memory_sent().is_empty());
            assert!(!c.virtual_display_pref("host").enabled && !mock.state().enabled);

            c.set_virtual_display_enabled("host", true);
            let reopen = one_display_request(c);
            assert_eq!(reopen, retry);
            c.handle_host_event(HostClientEvent::VirtualDisplayStatus(2, refusal), cx);
            c.handle_host_event(event(off), cx);
            assert!(c.host_client.memory_sent().is_empty());
            let active = vd.request_in("client", 1, reopen.mode, reopen.layout, Instant::now());
            assert_eq!(active.state, Active);
            c.handle_host_event(event(active.clone()), cx);
            c.handle_host_event(event(active), cx);
            assert!(c.virtual_display_pref("host").enabled && mock.state().enabled);
            c.set_virtual_display_enabled("host", false);
            let remove = one_display_request(c);
            assert!(remove.mode.is_none());
            let off = vd.request_in("client", 1, remove.mode, remove.layout, Instant::now());
            assert_eq!(off.state, Off);
            c.handle_host_event(event(off), cx);
            assert!(!mock.state().enabled);
            assert!(!mock.state().went_dark);
            assert!(c.host_client.memory_sent().is_empty());
        });
    }
}

#[test]
fn display_edits_keep_only_the_latest_mode_and_layout() {
    use deskpane_protocol::{DisplayMode, VirtualDisplayLayout::{Extend, ReplaceOnly}};
    for layout in [Extend, ReplaceOnly] {
        offline(|c, cx, _| {
            let (mut vd, mock) = display_edit_session(c, cx);
            let event = |status| HostClientEvent::VirtualDisplayStatus(1, status);
            let first = DisplayMode::new(2560, 1440, 60);
            let latest = DisplayMode::new(2560, 1440, 120);
            c.set_virtual_display_mode("host", first);
            c.set_virtual_display_mode("host", latest);
            if layout != Extend {
                c.set_virtual_display_layout_for("host", layout);
            }
            let req = one_display_request(c);
            assert_eq!((req.mode, req.layout), (Some(first), Extend));
            let ack = vd.request_in("client", 1, req.mode, req.layout, Instant::now());
            c.handle_host_event(HostClientEvent::VirtualDisplayStatus(2, ack.clone()), cx);
            assert!(c.host_client.memory_sent().is_empty());
            c.handle_host_event(event(ack.clone()), cx);
            c.handle_host_event(event(ack), cx);
            let req = one_display_request(c);
            assert_eq!((req.mode, req.layout), (Some(latest), layout));
            let ack = vd.request_in("client", 1, req.mode, req.layout, Instant::now());
            assert_eq!(ack.layout, Some(layout));
            assert!(ack.actual.unwrap().matches(&latest));
            c.handle_host_event(event(ack.clone()), cx);
            c.handle_host_event(event(ack), cx);
            assert!(c.host_client.memory_sent().is_empty());
            let pref = c.virtual_display_pref("host");
            assert_eq!((pref.mode, pref.layout), (latest, layout));
            assert!(pref.enabled && mock.state().enabled);
            assert_eq!(mock.state().toggles, [true]);
        });
    }
}

#[test]
fn display_edits_cannot_swallow_a_close_even_when_a_change_fails() {
    use deskpane_protocol::{DisplayMode, VirtualDisplayState as State};
    let supported = DisplayMode::new(2560, 1440, 60);
    let unsupported = DisplayMode::new(3440, 1440, 100);
    for (mode, stale, lose_control) in [
        (supported, false, false), (supported, true, false),
        (unsupported, false, false), (unsupported, true, true),
    ] {
        offline(|c, cx, _| {
            let (mut vd, mock) = display_edit_session(c, cx);
            let event = |status| HostClientEvent::VirtualDisplayStatus(1, status);
            let old = c.virtual_display.clone().unwrap();
            c.set_virtual_display_mode("host", mode);
            c.set_virtual_display_mode("host", DisplayMode::new(1920, 1080, 120));
            c.set_virtual_display_enabled("host", false);
            let req = one_display_request(c);
            assert_eq!(req.mode, Some(mode));
            if stale {
                c.handle_host_event(event(old.clone()), cx);
                assert!(c.host_client.memory_sent().is_empty());
            }
            let ack = vd.request_in("client", 1, req.mode, req.layout, Instant::now());
            assert_eq!(ack.state, if mode == supported { State::Active } else { State::Failed });
            assert_eq!(ack.display_id, old.display_id);
            assert!(mock.state().enabled);
            c.host_control_enabled = !lose_control;
            c.handle_host_event(event(ack.clone()), cx);
            if lose_control {
                assert!(c.host_client.memory_sent().is_empty());
                c.host_control_enabled = true;
                c.maybe_auto_apply_virtual_display();
            }
            c.handle_host_event(event(ack), cx);
            let req = one_display_request(c);
            assert!(req.mode.is_none() && !req.exit);
            let removed = vd.request_in("client", 1, req.mode, req.layout, Instant::now());
            assert_eq!(removed.state, State::Off);
            c.handle_host_event(event(removed), cx);
            assert!(c.host_client.memory_sent().is_empty());
            assert!(!c.virtual_display_pref("host").enabled && !mock.state().enabled);
            assert_eq!(mock.state().toggles, [true, false]);
        });
    }
}

#[test]
fn display_edits_hold_a_close_through_an_idless_failure() {
    use deskpane_host::virtual_display::{Manager, MemoryLedger, SessionRequests, VirtualDisplays, mock::MockBackend};
    use deskpane_protocol::{DisplayMode, VirtualDisplayState as State};
    // A single failure must suffice. Replaying it must not enqueue another removal.
    for (existing, refused, ready_first, replies) in [
        (false, false, false, 1), (false, true, true, 2), (true, false, false, 2),
        (true, true, false, 1), (true, true, false, 2), (true, true, true, 1), (true, true, true, 2),
    ] {
        offline(|c, cx, _| {
            let (pref, events) = display_client(c);
            let control = |c: &mut AppController, cx: &mut Cx<AppController>, active| {
                c.host_client.memory_receive(MessageBody::ControlState(deskpane_protocol::ControlState {
                    active, text_control_epoch: None, reason: if active { "ready" } else { "host_paused" }.into(),
                }));
                c.handle_host_event(events.try_recv().unwrap(), cx);
                assert_eq!(c.host_control_enabled, active);
            };
            let event = |status| HostClientEvent::VirtualDisplayStatus(1, status);
            let mock = MockBackend::default();
            let vd = VirtualDisplays::new(Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default())));
            // Submit and revoke on one thread before the worker can run.
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            rt.block_on(async {
                let session = SessionRequests::new(vd.clone(), "client".into());
                session.control(true);
                if existing {
                    let active = vd.request("client".into(), Some(pref.mode)).await;
                    c.handle_host_event(event(active), cx);
                    assert!(session.resume().await.is_some());
                }
                c.set_virtual_display_mode("host", DisplayMode::new(2560, 1440, 120));
                if !existing {
                    c.handle_host_event(event(vd.current().await), cx);
                }
                let req = one_display_request(c);
                c.set_virtual_display_enabled("host", false);
                mock.state().vanishes_after_mode = !refused;
                let mut updates = vd.subscribe();
                assert!(session.submit(req.mode, req.layout));
                let starting = updates.borrow_and_update().status.clone();
                assert_eq!(starting.state, State::Starting);
                c.handle_host_event(event(starting), cx);
                if refused {
                    session.control(false);
                    control(c, cx, false);
                    assert!(c.host_client.memory_sent().iter().all(|m| matches!(m, MessageBody::ReleaseAllInput(_))));
                }
                tokio::time::timeout(Duration::from_secs(5), updates.changed()).await.unwrap().unwrap();
                let failed = updates.borrow_and_update().status.clone();
                assert_eq!(failed.state, State::Failed);
                assert_eq!(failed.display_id, None);
                assert_eq!(failed.reason.as_deref(), Some(if refused {
                    "deskpane:vd_controller_only"
                } else {
                    "deskpane:vd_mode_failed"
                }));
                if ready_first {
                    session.control(true);
                    control(c, cx, true);
                    assert!(!c.host_client.memory_sent().iter().any(|m| matches!(m, MessageBody::VirtualDisplay(_))));
                }
                for _ in 0..replies {
                    c.handle_host_event(event(failed.clone()), cx);
                }
                if !ready_first || !existing {
                    assert!(c.host_client.memory_sent().is_empty());
                }
                assert_eq!(mock.state().enabled, existing);
                assert!(!c.virtual_display_pref("host").enabled);
                if !existing {
                    return;
                }
                if refused {
                    // Resuming control may not announce the display again.
                    if !ready_first {
                        session.control(true);
                        control(c, cx, true);
                    }
                    assert!(!updates.has_changed().unwrap());
                } else {
                    mock.state().vanishes_after_mode = false;
                    mock.state().appear();
                    vd.tick().await;
                    let back = updates.borrow_and_update().status.clone();
                    c.handle_host_event(HostClientEvent::VirtualDisplayStatus(2, back.clone()), cx);
                    assert!(c.host_client.memory_sent().is_empty());
                    assert_eq!(back.state, State::Active);
                    assert!(back.display_id.is_some());
                    c.handle_host_event(event(back.clone()), cx);
                    c.handle_host_event(event(back), cx);
                }
                let sent = c.host_client.memory_sent();
                let mut requests = sent.iter().filter_map(|m| match m {
                    MessageBody::VirtualDisplay(req) => Some(req),
                    _ => None,
                });
                let remove = requests.next().unwrap_or_else(|| panic!("{sent:?}"));
                assert!(requests.next().is_none() && remove.mode.is_none() && !remove.exit);
                if refused {
                    control(c, cx, true);
                }
                c.handle_host_event(event(vd.current().await), cx);
                assert!(!c.host_client.memory_sent().iter().any(|m| matches!(m, MessageBody::VirtualDisplay(_))));
                let off = vd.request("client".into(), remove.mode).await;
                assert_eq!(off.state, State::Off);
                c.handle_host_event(event(off), cx);
                assert!(!mock.state().enabled && !c.virtual_display_pref("host").enabled);
                assert!(c.host_client.memory_sent().is_empty());
            });
        });
    }
}

#[test]
fn display_edits_accept_headless_extend_when_a_monitor_returns_during_setup() {
    use deskpane_protocol::VirtualDisplayLayout::{Extend, Mirror, ReplaceOnly};
    for (layout, legacy) in [(Mirror, false), (Mirror, true), (ReplaceOnly, false), (ReplaceOnly, true)] {
        offline(|c, cx, _| {
            let (mut vd, mock) = display_edit_session(c, cx);
            let event = |status| HostClientEvent::VirtualDisplayStatus(1, status);
            let mut old = vd.current();
            if legacy { old.requested_layout = None; }
            c.set_virtual_display_layout_for("host", layout);
            c.set_virtual_display_enabled("host", false);
            let req = one_display_request(c);
            c.handle_host_event(event(old.clone()), cx);
            assert!(c.host_client.memory_sent().is_empty());
            {
                let mut state = mock.state();
                // Losing the only physical monitor makes our output primary.
                // The returning monitor joins it as a secondary display.
                let ours = state.ours.as_mut().unwrap();
                (ours.primary, ours.x) = (true, 0);
                let mut monitor = state.physical.pop().unwrap();
                (monitor.primary, monitor.x) = (false, -(monitor.width as i32));
                state.monitor_after_mode = Some(monitor);
            }
            assert_eq!(req.layout, layout);
            // Current Hosts can still extend a headless mirror. Older Hosts
            // also extended an explicit replacement and echoed the request.
            let mut ack = if layout == ReplaceOnly {
                let mut status = vd.request_in("client", 1, req.mode, Extend, Instant::now());
                status.requested_layout = Some(layout);
                status
            } else {
                vd.request_in("client", 1, req.mode, req.layout, Instant::now())
            };
            assert_eq!(ack.state, deskpane_protocol::VirtualDisplayState::Active, "{ack:?}");
            // The old and new reports have identical modes and final layouts.
            assert_eq!(ack.requested, old.requested);
            assert_eq!(ack.layout, Some(Extend));
            assert_eq!(old.requested_layout, (!legacy).then_some(Extend));
            assert_eq!(ack.requested_layout, Some(layout));
            assert!(!ack.alone);
            if legacy { ack.requested_layout = None; }
            c.handle_host_event(event(ack.clone()), cx);
            c.handle_host_event(event(ack.clone()), cx);
            if legacy {
                // Repeated indistinguishable Active reports cannot advance
                // the queue. An explicit second close can still supersede it.
                assert!(c.host_client.memory_sent().is_empty());
                c.set_virtual_display_enabled("host", false);
            }
            c.handle_host_event(event(ack), cx);
            let remove = one_display_request(c);
            assert!(remove.mode.is_none());
            let off = vd.request_in("client", 1, remove.mode, remove.layout, Instant::now());
            c.handle_host_event(event(off), cx);
            assert!(c.host_client.memory_sent().is_empty());
            assert!(!mock.state().enabled);
        });
    }
}

#[test]
fn display_edits_wait_for_the_requested_layout_or_a_real_fallback() {
    use deskpane_protocol::{DisplayMode, VirtualDisplayLayout::{Extend, Mirror, ReplaceOnly}};
    for (layout, legacy) in [(ReplaceOnly, false), (Mirror, false), (Mirror, true)] {
        offline(|c, cx, _| {
            let (mut vd, mock) = display_edit_session(c, cx);
            let event = |status| HostClientEvent::VirtualDisplayStatus(1, status);
            let mut old = vd.current();
            if legacy { old.requested_layout = None; }
            c.set_virtual_display_layout_for("host", layout);
            let latest = DisplayMode::new(2560, 1440, 120);
            if layout == Mirror {
                c.set_virtual_display_enabled("host", false);
            } else {
                c.set_virtual_display_mode("host", latest);
            }
            let req = one_display_request(c);
            assert_eq!(req.mode, old.requested);
            c.handle_host_event(event(old), cx);
            assert!(c.host_client.memory_sent().is_empty());
            mock.state().refuses_mirror = true;
            let mut ack = vd.request_in("client", 1, req.mode, req.layout, Instant::now());
            if legacy { ack.requested_layout = None; }
            if layout == Mirror {
                assert_eq!(ack.layout, Some(Extend));
                assert_eq!(ack.reason.as_deref(), Some("deskpane:vd_mirror_unavailable"));
            } else {
                assert_eq!(ack.layout, Some(layout));
            }
            c.handle_host_event(event(ack.clone()), cx);
            c.handle_host_event(event(ack), cx);
            let change = one_display_request(c);
            if layout == Mirror {
                assert_eq!(c.virtual_display_pref("host").layout, Mirror);
                assert!(change.mode.is_none());
                let off = vd.request_in("client", 1, change.mode, change.layout, Instant::now());
                c.handle_host_event(event(off), cx);
                assert!(!mock.state().enabled && c.host_client.memory_sent().is_empty());
            } else {
                assert_eq!((change.mode, change.layout), (Some(latest), layout));
            }
        });
    }
}

#[test]
fn closing_an_unconfirmed_virtual_display_removes_only_that_request() {
    use deskpane_host::virtual_display::{Manager, MemoryLedger, VirtualDisplays, mock::MockBackend};
    use deskpane_protocol::VirtualDisplayState as State;
    offline(|c, cx, _| {
        let (pref, _events) = display_client(c);
        let mock = MockBackend::with(|s| s.owned_config = true);
        let vd = VirtualDisplays::new(Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default())));
        let event = |status| HostClientEvent::VirtualDisplayStatus(1, status);
        let off = wait(vd.current());
        c.handle_host_event(event(off.clone()), cx);
        let sent = c.host_client.memory_sent();
        let [MessageBody::VirtualDisplay(start)] = &sent[..] else { panic!("{sent:?}") };
        assert_eq!(start.mode, Some(pref.mode));

        // Keep both Host replies in transit while the switch still shows
        // the saved intent and the last observed status is Off.
        vd.starting("client", start.mode);
        let starting = vd.subscribe().borrow().status.clone();
        let active = wait(vd.request("client".into(), start.mode));
        assert_eq!(active.state, State::Active);
        c.set_virtual_display_enabled("host", false);
        assert!(!c.virtual_display_pref("host").enabled);
        c.handle_host_event(HostClientEvent::VirtualDisplayStatus(2, active.clone()), cx);
        assert!(c.host_client.memory_sent().is_empty());
        c.handle_host_event(event(off.clone()), cx);
        c.handle_host_event(event(starting), cx);
        c.handle_host_event(event(active.clone()), cx);
        c.handle_host_event(event(active.clone()), cx);
        let sent = c.host_client.memory_sent();
        let [MessageBody::VirtualDisplay(remove)] = &sent[..] else { panic!("{sent:?}") };
        assert!(remove.mode.is_none() && !remove.exit);
        let removed = wait(vd.request("client".into(), remove.mode));
        assert_eq!(removed.state, State::Off);
        assert_eq!(mock.state().toggles, [true, false]);

        // Reopening before the result arrives supersedes the cancellation.
        c.handle_host_event(event(removed), cx);
        c.set_virtual_display_enabled("host", true);
        c.set_virtual_display_enabled("host", false);
        c.set_virtual_display_enabled("host", true);
        c.handle_host_event(event(active), cx);
        assert!(c.virtual_display_pref("host").enabled);
        assert!(matches!(&c.host_client.memory_sent()[..],
            [MessageBody::VirtualDisplay(req)] if req.mode == Some(pref.mode)));
    });
}

#[test]
fn desktop_exit_stops_media_and_releases_input_before_display_removal() {
    for direct in [false, true] {
        offline(|c, cx, net| {
            c.retry_host_connection();
            let (mut link, _) = net.accept(c, cx, Host::new(), 120_000);
            link.take_control();
            c.video_router.network_video_active = true;
            c.video_router.network_audio_active = true;
            c.host_gamepad = true;
            c.host_virtual_display = true;
            c.virtual_display = Some(serde_json::from_str(r#"{"state":"active","alone":true}"#).unwrap());
            if !direct {
                c.exit_desktop_session("exit", cx);
            }
            let finished = c.shutdown();
            let mut frames = Vec::new();
            while let Some(msg) = wait(read_message(&mut link.peer)).unwrap() {
                frames.push(msg.body);
            }
            assert!(frames.iter().any(|m| matches!(m, MessageBody::StopAudioStream(_))), "{frames:?}");
            assert!(frames.iter().any(|m| matches!(m, MessageBody::StopStream(_))), "{frames:?}");
            assert!(frames.iter().any(|m| matches!(m, MessageBody::ReleaseAllInput(_))), "{frames:?}");
            assert!(frames.iter().any(|m| matches!(m, MessageBody::Gamepad(p) if p.state.is_none())), "{frames:?}");
            assert!(matches!(frames.last(), Some(MessageBody::VirtualDisplay(r)) if r.exit && r.mode.is_none()), "{frames:?}");
            wait(async {
                tokio::pin!(finished);
                tokio::select! {
                    _ = &mut finished => panic!("exited before the Host finished"),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                drop(link);
                finished.await;
            });
        });
    }
}

#[test]
fn reconnecting_repeats_a_local_close_before_control() {
    // Whether the bridge reaches an ordinary desktop, for example not UAC.
    static ORDINARY: AtomicBool = AtomicBool::new(true);
    offline(|c, cx, net| {
        // The Host never heard of this. Its saved preference stays on.
        c.set_clipboard_sync("host", false);
        c.settle(cx);
        assert!(!c.pairings.store().load().hosts[0].clipboard_enabled);
        for automatic in [false, true] {
            for (ordinary, blocked) in [(true, false), (true, true), (false, false)] {
                let what = format!("automatic={automatic} ordinary={ordinary} blocked={blocked}");
                let mut host = Host::new();
                Arc::get_mut(&mut host.runtime).unwrap().service_clipboard =
                    Some(ServiceClipboard::new(true, || ORDINARY.load(SeqCst)));
                if blocked {
                    wait(host.runtime.set_clipboard_allowed(false)).unwrap();
                }
                ORDINARY.store(ordinary, SeqCst);

                c.lifecycle.host_link = HostLink::Error("lost".into());
                if automatic {
                    c.manual_disconnect = false;
                    c.auto_reconnect = true;
                    c.last_disconnect_at = Some(Instant::now() - Duration::from_secs(5));
                    c.on_periodic_tick(1);
                    c.auto_reconnect = false;
                } else {
                    c.retry_host_connection();
                }
                let (mut link, welcome) = net.accept(c, cx, host, 120_000);
                // Only the switch of the whole Host shows in its policy.
                let policy = welcome.capabilities.clipboard_policy.unwrap();
                assert_eq!((welcome.clipboard_enabled, policy != 0), (ordinary && !blocked, !blocked), "{what}");
                assert!(link.saved_on_host() && welcome.control_enabled);

                // Everything but the preference of this device allows text by now.
                ORDINARY.store(true, SeqCst);
                if blocked {
                    wait(link.wire.host.runtime.set_clipboard_allowed(true)).unwrap();
                }
                let frames = link.take_control_in_silence(&what);
                assert_eq!(frames[0], off(), "{what}");
                assert_eq!(frames.iter().filter(|f| matches!(f, MessageBody::ClipboardToggle(_))).count(), 1);
                assert!(!c.access.lease.permitted(), "{what}");
                link.wire.assert_withdrawn();

                // Turning it on here is what brings text back. The open one
                // needs no further policy exchange.
                if !blocked {
                    c.set_clipboard_sync("host", true);
                    let on = link.next();
                    assert_eq!(on, MessageBody::ClipboardToggle(ClipboardToggle { enabled: true }));
                    assert!(link.wire.exchange([on]).is_empty());
                    link.wire.wait_for_grant();
                    assert!(link.saved_on_host() && c.access.lease.permitted(), "{what}");
                    assert_eq!(link.copy_on_host("wanted"), ["wanted"], "{what}");
                    c.set_clipboard_sync("host", false);
                }
                c.disconnect_host();
            }
        }
    });
}

#[test]
fn a_close_that_could_not_be_saved_survives_a_reconnect() {
    use std::os::unix::fs::PermissionsExt;
    offline(|c, cx, net| {
        let folder = c.pairings.store().path().parent().unwrap().to_owned();
        let writable = |yes| {
            let mode = std::fs::Permissions::from_mode(if yes { 0o700 } else { 0o500 });
            std::fs::set_permissions(&folder, mode).unwrap();
        };
        c.retry_host_connection();
        let (link, _) = net.accept(c, cx, Host::new(), 120_000);
        // The file can still be read but not replaced, and the link goes down
        // before the Host hears anything.
        writable(false);
        assert!(c.pairings.store().rename_host("host", "renamed", &c.store_data).is_err());
        drop(link);
        c.set_clipboard_sync("host", false);
        c.settle(cx);
        c.disconnect_host();
        assert!(!c.store_data.hosts[0].clipboard_enabled, "forgot the close");
        assert_eq!(c.notices[0].message, tr::clipboard_off_unsaved());
        assert_eq!(c.session_toast.as_ref().unwrap().message, tr::clipboard_off_unsaved());
        writable(true);

        // Saving anything else reads the old file again.
        let mut other = c.store_data.hosts[0].clone();
        other.host_id = "other".into();
        c.pair_now(other);
        assert!(!c.store_data.hosts[0].clipboard_enabled, "the old file won");

        c.retry_host_connection();
        let (mut link, welcome) = net.accept(c, cx, Host::new(), 120_000);
        assert!(welcome.clipboard_enabled && link.saved_on_host());
        assert_eq!(link.take_control_in_silence("unsaved close")[0], off());
        link.wire.assert_withdrawn();

        // Only the unsaved close is remembered, not a later choice.
        let saved = || PairingStore::new(folder.join("hosts")).load().hosts[0].clipboard_enabled;
        assert!(!saved(), "the later save left it out");
        c.set_clipboard_sync("host", true);
        c.settle(cx);
        assert!(saved() && c.pairings.store().load().hosts[0].clipboard_enabled);
    });
}

#[test]
fn a_close_that_met_a_busy_file_survives_a_reconnect() {
    offline(|c, cx, net| {
        let path = c.pairings.store().path().to_owned();
        let saved = || PairingStore::new(path.clone()).load();
        let other = PairingStore::new(path.clone());
        c.retry_host_connection();
        let (mut link, _) = net.accept(c, cx, Host::new(), 120_000);
        link.take_control();

        // Another client is saving at this moment.
        let busy = other.lock().unwrap();
        c.set_clipboard_sync("host", false);
        c.settle(cx);
        assert_eq!(link.next(), off());
        assert!(!c.clipboard_state.is_on() && !c.access.lease.permitted());
        assert_eq!(c.session_toast.as_ref().unwrap().message, tr::clipboard_off_unsaved());
        c.disconnect_host();

        // It is still at it when the connection comes back.
        c.retry_host_connection();
        let (mut link, welcome) = net.accept(c, cx, Host::new(), 120_000);
        assert!(welcome.clipboard_enabled && saved().hosts[0].clipboard_enabled);
        assert_eq!(link.take_control_in_silence("busy file")[0], off());
        assert!(!c.clipboard_state.is_on() && c.pairings.store().has_unsaved_off("host"));
        c.disconnect_host();
        c.settle(cx);
        drop(busy);

        // The next connection saves it, next to what the other client did.
        let mut extra = c.store_data.hosts[0].clone();
        extra.host_id = "other".into();
        extra.clipboard_enabled = true;
        other.upsert_host(extra, &other.load()).unwrap();
        c.retry_host_connection();
        let (mut link, _) = net.accept(c, cx, Host::new(), 120_000);
        assert_eq!(link.take_control_in_silence("saved late")[0], off());
        c.settle(cx);
        let on: Vec<_> = saved().hosts.iter().map(|h| h.clipboard_enabled).collect();
        assert!(on == [false, true] && !c.pairings.store().has_unsaved_off("host"));

        // The list here is older than the file, which no longer matters.
        c.set_clipboard_sync("host", true);
        c.settle(cx);
        assert!(saved().hosts[0].clipboard_enabled && c.store_data == saved());

        // A replaced pairing is not changed. It stays off here all the same.
        let mut replacement = c.store_data.hosts[0].clone();
        replacement.auth_token = "replacement".into();
        other.upsert_host(replacement.clone(), &other.load()).unwrap();
        c.set_clipboard_sync("host", false);
        c.settle(cx);
        assert_eq!(c.notices[0].message, tr::clipboard_off_unsaved());
        assert!(saved().hosts[0] == replacement);
        assert_eq!(c.store_data.hosts[0].auth_token, "replacement");
        assert!(!c.clipboard_state.is_on() && !c.store_data.hosts[0].clipboard_enabled);
    });
}

#[test]
fn a_failed_unpair_reads_the_list_again() {
    offline(|c, cx, _| {
        let other = PairingStore::new(c.pairings.store().path().to_owned());
        let mut extra = c.store_data.hosts[0].clone();
        extra.host_id = "other".into();
        other.upsert_host(extra, &other.load()).unwrap();
        c.remove_host("host", cx);
        c.settle(cx);
        // Nothing but the list changed. The user may now confirm once more.
        assert!(c.store_data == other.load() && c.is_session_open());
        assert_eq!(c.selected_host_id.as_deref(), Some("host"));
        assert!(c.prefs.host_profiles.contains_key("host"));
        c.remove_host("host", cx);
        c.settle(cx);
        assert!(c.store_data == other.load());
        assert!(!c.prefs_store.load().host_profiles.contains_key("host"));
        assert_eq!(other.load().hosts.len(), 1);
        assert_eq!(c.selected_host_id.as_deref(), Some("other"));
        // The settings of a device that another client added have to exist.
        c.profile(crate::ui::preferences::Surface::Settings);
    });
}

#[test]
fn a_save_settles_only_the_closes_that_it_wrote() {
    use std::os::unix::fs::PermissionsExt;
    NativeBridge::isolate_test_process();
    let dir = tempfile::tempdir().unwrap();
    let store = PairingStore::new(dir.path().join("hosts"));
    let host = |id: &str, clipboard_enabled| PairedHostRecord {
        host_id: id.into(), host_name: id.into(), address: "memory".into(), port: 1,
        cert_fingerprint: "abcd".into(), auth_token: "token".into(),
        clipboard_enabled, selected_display_id: None, client_id: None,
    };
    let write = |hosts: Vec<_>| {
        let data = ClientStoreData { client_id: "client".into(), client_name: "client".into(), hosts };
        std::fs::write(store.path(), serde_json::to_vec(&data).unwrap()).unwrap();
    };
    let on = |store: &PairingStore| -> Vec<_> {
        store.load().hosts.into_iter().map(|h| (h.host_id, h.clipboard_enabled)).collect()
    };
    let lock = |mode| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    write(vec![host("a", true), host("b", true)]);
    lock(0o500);
    for id in ["a", "b"] {
        assert!(store.set_clipboard(&host(id, true), false).is_err());
    }
    lock(0o700);
    assert_eq!(on(&store), [("a".into(), false), ("b".into(), false)]);

    // Any save writes both. An old file that comes back is a new choice.
    store.rename_host("b", "b", &store.load()).unwrap();
    assert_eq!(on(&PairingStore::new(store.path().into())), [("a".into(), false), ("b".into(), false)]);
    write(vec![host("a", true), host("b", true)]);
    assert_eq!(on(&store), [("a".into(), true), ("b".into(), true)]);

    // A save that could not reach `a` does not settle it.
    lock(0o500);
    assert!(store.set_clipboard(&host("a", true), false).is_err());
    lock(0o700);
    write(vec![host("b", true)]);
    store.set_clipboard(&host("b", true), false).unwrap();
    write(vec![host("a", true), host("b", true)]);
    assert_eq!(on(&store), [("a".into(), false), ("b".into(), true)]);

    // Turning it on again counts once that is saved.
    store.set_clipboard(&host("a", true), true).unwrap();
    assert_eq!(on(&store), [("a".into(), true), ("b".into(), true)]);

    // A removed device takes its unsaved close along, once it is really gone.
    lock(0o500);
    assert!(store.set_clipboard(&host("a", true), false).is_err());
    assert!(store.remove_host("a", &store.load()).is_err());
    lock(0o700);
    assert_eq!(on(&store), [("a".into(), false), ("b".into(), true)]);
    let left = store.remove_host("a", &store.load()).unwrap();
    assert_eq!(left.hosts.len(), 1);
    store.upsert_host(host("a", true), &left).unwrap();
    assert_eq!(on(&store), [("b".into(), true), ("a".into(), true)], "a new pairing starts afresh");
}

#[derive(Clone, Copy, Debug)]
enum Failure {
    /// A stalled writer and no place left for a release of all input.
    Overload,
    /// The Host said nothing for the negotiated time.
    Timeout,
    /// The Host reported a fatal error, which is an event of its own.
    Fatal,
}

impl Failure {
    /// Ends the current connection. Returns what it reported, up to the end.
    /// The controller has not seen any of it.
    fn strike(self, c: &AppController, link: &mut Link, net: &Net) -> Vec<HostClientEvent> {
        match self {
            Self::Overload => {
                wait(block_write(&c.host_client, &mut link.peer));
                let ping = WireMessage::v1(MessageBody::Ping(Ping { seq: 1, sent_at_ms: 0 }));
                c.host_client.send_batch(vec![ping; MAX_OUTBOUND_QUEUE_LEN]);
                c.host_client.send(WireMessage::v1(MessageBody::ReleaseAllInput(ReleaseAllInput {
                    reason: "window_blur".into(),
                })));
            }
            Self::Timeout => {}
            Self::Fatal => {
                let error = ErrorMessage {
                    code: ErrorCode::Unauthorized, message: "synthetic".into(), fatal: true,
                };
                wait(write_message(&mut link.peer, &WireMessage::v1(MessageBody::Error(error)))).unwrap();
            }
        }
        let mut events = Vec::new();
        loop {
            events.push(wait(net.events.recv()).unwrap());
            if matches!(events.last(), Some(HostClientEvent::Disconnected { .. })) {
                return events;
            }
        }
    }
}

fn disconnected(c: &mut AppController, cx: &mut Cx<AppController>, net: &Net) {
    loop {
        let event = wait(net.events.recv()).unwrap();
        let end = matches!(event, HostClientEvent::Disconnected { .. });
        c.handle_host_event(event, cx);
        if end {
            assert!(matches!(c.host_link(), HostLink::Error(_)));
            return;
        }
    }
}

fn advance_retry(c: &mut AppController, seconds: u64) {
    c.last_disconnect_at = Some(Instant::now() - Duration::from_secs(seconds));
    c.on_periodic_tick(1);
}

#[test]
fn remote_cursor_owner_survives_late_blur_desktop_exit_and_reactivation() {
    offline(|c, cx, _| {
        use crate::ui::controller::RemoteCursor;
        use std::rc::Rc;
        let (first, second) = (Rc::new(RemoteCursor::default()), Rc::new(RemoteCursor::default()));
        let check_cursor = |c: &AppController, hidden: bool| {
            assert_eq!(c.should_hide_cursor(), hidden);
            #[cfg(deskpane_isolated_tests)]
            assert_eq!(c.bridge.test_cursor_hidden(), hidden, "Swift cursor state");
        };
        first.moved_inside();
        first.hidden.set(true);
        c.set_remote_cursor_hidden(&first, "host", true);
        check_cursor(c, true);
        let old = c.cursor_visibility.generation();
        second.moved_inside();
        second.hidden.set(true);
        c.set_remote_cursor_hidden(&second, "host", true);
        let current = c.cursor_visibility.generation();
        assert!(current > old);
        assert!(!first.over_frame.get() && !first.hidden.get());
        c.native_cursor_restored_outside_window(old);
        c.set_remote_cursor_hidden(&first, "host", false);
        c.set_session_window_focused(false);
        check_cursor(c, true);
        c.bridge.set_window_active(false); // A late main-window blur.
        check_cursor(c, true);
        c.set_session_window_focused(true);
        check_cursor(c, true);
        c.exit_desktop_session("test", cx);
        check_cursor(c, true);
        assert_eq!(c.cursor_visibility.generation(), current);
        for event in [format!("cursor_restored_outside_window:{current}"), "resign_active".into()] {
            // Both notifications arrive after the native side restored the arrow.
            c.bridge.set_cursor_hidden(false, c.cursor_visibility.generation());
            c.handle_bridge_event(crate::bridge::BridgeEvent::WindowEvent(event.clone()), cx);
            check_cursor(c, false);
            assert!(!second.hidden.get());
            if event == "resign_active" {
                c.handle_bridge_event(crate::bridge::BridgeEvent::WindowEvent("become_active".into()), cx);
            }
            second.hover(true);
            assert!(!second.over_frame.get(), "a stale hover cannot reclaim the native cursor");
            assert!(second.moved_inside());
            second.hidden.set(true);
            c.set_remote_cursor_hidden(&second, "host", true);
            check_cursor(c, true);
        }
        c.set_remote_cursor_hidden(&second, "host", false);
        check_cursor(c, false);
    });
}

#[test]
fn cursor_handoffs_between_desktop_and_app_keep_the_displayed_mode() {
    use crate::transport::media::EMBEDDED_CURSOR_TAG;
    use crate::ui::controller::RemoteCursor;
    use std::rc::Rc;
    offline(|c, _, _| {
        let _client = display_client(c);
        c.input_controller.set_host_state(true, true);
        c.set_control_state(Mode::Controlling);
        c.host_local_synced_cursor = true;
        c.video_router.network_video_active = true;
        c.stream.legacy = false;
        c.hud_visible = false;
        c.set_session_window_focused(true);
        c.stream.update(deskpane_protocol::VideoHealth {
            epoch: 7, latest: Some(1), input_epoch: Some(55), ordinary: Some(true),
            repair: false, preview: None, window: None,
        }, Instant::now(), 0);
        c.stream.draw_without_window(EMBEDDED_CURSOR_TAG | (7 << 16) | 1);
        c.update_pointer_state(true, false);
        let desktop = c.cursor_visibility.generation();
        assert!(c.bridge.test_cursor_hidden());
        let app = Rc::new(RemoteCursor::default());
        app.moved_inside();
        app.hidden.set(true);
        c.set_remote_cursor_hidden(&app, "host", true);
        assert_eq!(c.cursor_visibility.generation(), desktop + 1);
        c.native_cursor_restored_outside_window(desktop);
        assert!(app.hidden.get() && c.bridge.test_cursor_hidden());
        c.set_pointer_in_video(true);
        assert_eq!(c.cursor_visibility.generation(), desktop + 2);
        assert!(!app.hidden.get() && !app.over_frame.get());
        c.set_remote_cursor_hidden(&app, "host", false);
        c.native_cursor_restored_outside_window(desktop + 1);
        c.force_cursor_visibility();
        assert!(c.bridge.test_cursor_hidden());
        c.stream.draw_without_window((7 << 16) | 2);
        c.force_cursor_visibility();
        assert!(!c.bridge.test_cursor_hidden());
    });
}

#[test]
fn cursor_handoff_rejects_an_outside_hide_and_consumes_restore_before_reentry() {
    use crate::ui::controller::RemoteCursor;
    use std::rc::Rc;
    offline(|c, cx, _| {
        let a = Rc::new(RemoteCursor::default());
        let b = Rc::new(RemoteCursor::default());
        let claim = |c: &mut AppController, cursor: &Rc<RemoteCursor>| {
            c.consume_pending_cursor_restore();
            if cursor.moved_inside() {
                assert!(!cursor.hidden.replace(true));
                c.set_remote_cursor_hidden(cursor, "host", true);
            }
        };
        claim(c, &a);
        let first = c.cursor_visibility.generation();
        assert_eq!(c.bridge.test_cursor_position(true), 2);
        claim(c, &b);
        let second = c.cursor_visibility.generation();
        assert_eq!(second, first + 1);
        assert!(c.bridge.test_cursor_hidden());
        c.native_cursor_restored_outside_window(first);
        assert!(b.hidden.get() && c.bridge.test_cursor_hidden());

        // Lose all exit events, then reassert a hide while outside. Even
        // though Swift was already hidden it must remove both monitors.
        assert_eq!(c.bridge.test_cursor_position(false), 2);
        c.force_cursor_visibility();
        assert!(!c.bridge.test_cursor_hidden());
        assert_eq!(c.bridge.test_cursor_position(true), 0);
        assert_eq!(*c.bridge.shared().cursor_restore_pending.lock(), Some(second));
        // Re-enter before the queued event. No extra motion is needed.
        claim(c, &b);
        let third = c.cursor_visibility.generation();
        assert_eq!(third, second + 1);
        assert_eq!(c.bridge.test_cursor_position(true), 2);
        c.handle_bridge_event(crate::bridge::BridgeEvent::WindowEvent(
            format!("cursor_restored_outside_window:{second}"),
        ), cx);
        claim(c, &b);
        assert_eq!(c.cursor_visibility.generation(), third);
        assert!(c.bridge.test_cursor_hidden());

        c.bridge.test_cursor_position(false);
        c.force_cursor_visibility();
        c.consume_pending_cursor_restore();
        assert!(!b.hidden.get() && !b.over_frame.get());
        // A cursor update over chrome or a stale hover is not a video hit.
        use crate::model::viewport::{PointF, SizeF, window_point_in_video_rect};
        use crate::model::state::ScaleMode;
        for y in [20., 94., 790.] {
            let hit = window_point_in_video_rect(
                PointF { x: 500., y }, 44., SizeF { width: 1000., height: 800. },
                1920, 1080, ScaleMode::FitWindow,
            );
            assert!(!hit);
            assert_eq!(c.bridge.test_cursor_position(true), 0);
            c.set_pointer_in_video(hit);
            b.hover(true);
            c.sync_cursor_visibility();
            assert!(!b.over_frame.get() && !c.bridge.test_cursor_hidden());
            assert_eq!(c.cursor_visibility.generation(), third);
            assert!(c.bridge.shared().take_pending_cursor_restore().is_none());
        }
        // Reject a fresh hide too. Its callback must not trigger another
        // hide while the window's old hover decision is cached.
        c.bridge.test_cursor_position(false);
        claim(c, &b);
        let rejected = c.cursor_visibility.generation();
        assert_eq!(rejected, third + 1);
        assert!(!c.bridge.test_cursor_hidden());
        c.native_cursor_restored_outside_window(rejected);
        for _ in 0..3 {
            c.sync_cursor_visibility();
            assert_eq!(c.cursor_visibility.generation(), rejected);
            assert!(c.bridge.shared().take_pending_cursor_restore().is_none());
        }
        assert_eq!(c.bridge.test_cursor_position(true), 0);
        claim(c, &b);
        assert_eq!(c.cursor_visibility.generation(), rejected + 1);
        assert!(c.bridge.test_cursor_hidden());
    });
}

#[test]
fn automatic_redial_keeps_a_hotplugged_card_cursor_independent_of_network_video() {
    use crate::model::state::{CursorMode, VideoSourcePreference};
    offline(|c, cx, net| {
        c.auto_reconnect = true;
        c.retry_host_connection();
        let (link, _) = net.accept(c, cx, Host::new(), 120_000);
        c.video_router.preference = VideoSourcePreference::Auto;
        c.video_router.network_video_active = true;
        c.host_local_synced_cursor = true;
        c.stream_cursor_mode = Some(deskpane_protocol::StreamCursorMode::LocalSynced);
        c.cursor_state.mode = CursorMode::LocalSynced;
        drop(link);
        disconnected(c, cx, net);
        assert_eq!(c.stream_cursor_mode, None);
        assert_eq!(c.cursor_state.mode, CursorMode::RemoteOnly);
        c.update_video_devices(vec![crate::bridge::VideoDeviceInfo {
            id: "card".into(), is_external: true, ..Default::default()
        }]);
        // The guarded bridge cannot open real devices. Supply the accepted
        // card selection and first frame that native capture would report.
        assert_eq!(c.external_capture_card_count(), 1);
        c.video_router.active_video_device_id = Some("card".into());
        c.apply_video_signal_snapshot(VideoSignalSnapshot {
            kind: "active".into(), device_id: Some("card".into()), ..Default::default()
        });
        assert!(matches!(c.video_router.on_host_connected(
            TransportKind::Iroh, true, false, c.external_capture_card_count(),
        ), crate::model::state::HostConnectedVideoAction::KeepLocal));
        assert!(net.peers.is_empty());
        advance_retry(c, 4);
        let (_link, _) = net.accept(c, cx, Host::new(), 120_000);
        assert_eq!(c.active_video_device_id(), Some("card"));
        assert!(!c.network_video_active());
        assert_eq!(c.stream_cursor_mode, None);
        assert_eq!(c.cursor_state.mode, CursorMode::RemoteOnly);
    });
}

#[test]
fn automatic_redial_stops_after_one_refusal_in_an_open_window() {
    offline(|c, cx, net| {
        c.auto_reconnect = true;
        c.retry_host_connection();
        let (link, _) = net.accept(c, cx, Host::new(), 120_000);
        drop(link);
        disconnected(c, cx, net);
        advance_retry(c, 4);
        let mut peer = wait(net.peers.recv()).unwrap();
        assert!(matches!(wait(read_message(&mut peer)).unwrap().unwrap().body, MessageBody::Hello(_)));
        let error = ErrorMessage {
            code: ErrorCode::Unauthorized, message: "local setup required".into(), fatal: true,
        };
        wait(write_message(&mut peer, &WireMessage::v1(MessageBody::Error(error)))).unwrap();
        disconnected(c, cx, net);
        for _ in 0..100 {
            advance_retry(c, 120);
            assert!(matches!(c.host_link(), HostLink::Error(_)));
            assert!(net.peers.is_empty());
        }
        assert!(c.lifecycle.session_open);
        assert!(c.last_connect_error.as_ref().unwrap().1.contains("local setup required"));
        c.retry_host_connection();
        let (_link, _) = net.accept(c, cx, Host::new(), 120_000);
    });
}

#[test]
fn automatic_redial_backs_off_and_stops_after_four_link_failures() {
    offline(|c, cx, net| {
        c.auto_reconnect = true;
        c.retry_host_connection();
        let (link, _) = net.accept(c, cx, Host::new(), 120_000);
        drop(link);
        for delay in [4, 8, 16, 32] {
            disconnected(c, cx, net);
            advance_retry(c, delay - 2);
            assert!(matches!(c.host_link(), HostLink::Error(_)));
            advance_retry(c, delay);
            assert!(c.host_link().is_connecting());
            drop(wait(net.peers.recv()).unwrap());
        }
        disconnected(c, cx, net);
        advance_retry(c, 120);
        assert!(matches!(c.host_link(), HostLink::Error(_)));
        c.retry_host_connection();
        let (link, _) = net.accept(c, cx, Host::new(), 120_000);
        drop(link);
        disconnected(c, cx, net);
        advance_retry(c, 4);
        let (_link, _) = net.accept(c, cx, Host::new(), 120_000);
    });
}

#[test]
fn a_late_failure_ends_only_the_connection_it_came_from() {
    offline(|c, cx, net| {
        for failure in [Failure::Overload, Failure::Timeout, Failure::Fatal] {
            let timeout = if matches!(failure, Failure::Timeout) { 3_000 } else { 120_000 };
            c.retry_host_connection();
            let (mut old, _) = net.accept(c, cx, Host::new(), timeout);
            while !matches!(old.next(), MessageBody::ControlState(s) if s.active) {}
            let late = failure.strike(c, &mut old, net);

            // The user leaves and opens the same device again before the
            // controller gets to what the old connection reported.
            c.disconnect_host();
            c.retry_host_connection();
            c.awaiting_desktop = true;
            for event in late.clone() {
                c.handle_host_event(event, cx);
            }
            assert!(c.awaiting_desktop && c.lifecycle.session_open, "{failure:?} closed the new session");
            assert!(c.host_link().is_connecting(), "{failure:?}: {:?}", c.host_link());
            assert!(c.last_connect_error.is_none());

            // The new dial is alive if it gets through the handshake.
            c.awaiting_desktop = false;
            let (mut new, _) = net.accept(c, cx, Host::new(), timeout);
            while !matches!(new.next(), MessageBody::ControlState(s) if s.active) {}
            c.input_controller.handle_mouse_button(MouseButton::Left, true, None);
            for event in late {
                c.handle_host_event(event, cx);
            }
            assert!(c.host_link().is_connected(), "{failure:?}: {:?}", c.host_link());
            assert!(c.input_controller.pointer_down() && c.input_controller.has_control());
            assert!(c.access.lease.permitted(), "{failure:?} took the clipboard away");

            // The same failure of the new connection counts, and nothing
            // stays pressed for a later one.
            for event in failure.strike(c, &mut new, net) {
                c.handle_host_event(event, cx);
            }
            assert!(matches!(c.host_link(), HostLink::Error(_)), "{failure:?}: {:?}", c.host_link());
            assert!(c.last_connect_error.is_some() && c.last_disconnect_at.is_some());
            assert!(!c.input_controller.pointer_down() && !c.input_controller.has_control());
            assert!(!c.access.lease.permitted());
        }
        a_refused_resume_needs_the_user(c, cx, net);
    });
}

pub(super) fn a_retry_after_a_refused_resume_restores_control() {
    offline(a_refused_resume_needs_the_user);
}

/// The Host allows control again, but the queue has no place for the answer.
/// The window says so and stays disconnected until the user tries again.
fn a_refused_resume_needs_the_user(c: &mut AppController, cx: &mut Cx<AppController>, net: &Net) {
    c.retry_host_connection();
    let (mut link, _) = net.accept(c, cx, Host::new(), 120_000);
    link.take_control();
    for allowed in [false, true] {
        if allowed {
            wait(block_write(&c.host_client, &mut link.peer));
            let ping = WireMessage::v1(MessageBody::Ping(Ping { seq: 1, sent_at_ms: 0 }));
            c.host_client.send_batch(vec![ping; MAX_OUTBOUND_QUEUE_LEN]);
        }
        wait(link.wire.host.runtime.set_control_enabled(allowed)).unwrap();
        for frame in link.wire.exchange([]) {
            wait(write_message(&mut link.peer, &WireMessage::v1(frame))).unwrap();
        }
        loop {
            let event = wait(net.events.recv()).unwrap();
            let heard = matches!(&event, HostClientEvent::ControlStateChanged(_, _, s) if s.active == allowed);
            c.handle_host_event(event, cx);
            if heard {
                break;
            }
        }
        assert_eq!(c.host_control_enabled, allowed);
        if !allowed {
            let released = link.next();
            assert!(matches!(released, MessageBody::ReleaseAllInput(_)), "{released:?}");
            link.wire.exchange([released]);
        }
    }
    while c.host_link().is_connected() {
        c.handle_host_event(wait(net.events.recv()).unwrap(), cx);
    }

    let reason = tr::send_failed("desktop control queue full");
    assert_eq!(c.host_link(), &HostLink::Error(reason.clone()));
    let toast = c.session_toast.clone().expect("disconnected without a word");
    assert_eq!((toast.level, toast.message), (NoticeLevel::Error, tr::connect_failed_to("host", &reason)));
    assert!(c.lifecycle.session_open && !c.input_controller.has_control());
    c.on_periodic_tick(1);
    assert!(net.peers.is_empty() && matches!(c.host_link(), HostLink::Error(_)), "dialed on its own");

    // The button next to that message.
    let local = Fake::default();
    c.local_clipboard = Box::new(local.clone());
    c.retry_host_connection();
    let (mut link, welcome) = net.accept(c, cx, Host::new(), 120_000);
    assert!(c.session_toast.is_none());
    let round = welcome.capabilities.text_control_epoch;
    assert!(round.is_some_and(|n| n != 0));
    assert_eq!(link.take_control().text_control_epoch, round, "control without its round");
    assert!(c.input_controller.has_control() && c.access.lease.permitted());
    for pressed in [true, false] {
        let (keys, _) = c.input_controller.handle_key(KeyCode::KeyA, pressed, false);
        c.host_client.send_batch(keys);
        let key = link.next();
        link.wire.exchange([key]);
    }
    let typed = link.wire.host.desktop.recorded_inputs().into_iter()
        .filter(|input| matches!(input, RecordedInput::Key { key: KeyCode::KeyA, .. })).count();
    assert_eq!(typed, 2, "control did not come back");

    // Text of both sides counts again.
    local.copy(Some("from this side"), None);
    c.on_periodic_tick(1);
    let copy = loop {
        match link.next() {
            MessageBody::ClipboardUpdate(copy) => break copy,
            other => drop(link.wire.exchange([other])),
        }
    };
    assert_eq!(copy.text, "from this side");
    let replies = link.wire.exchange([MessageBody::ClipboardUpdate(copy)]);
    assert!(matches!(&replies[..], [MessageBody::ClipboardAck(ack)] if ack.applied), "{replies:?}");
    assert_eq!(link.copy_on_host("from the Host"), ["from the Host"]);
}

mod display_control;
