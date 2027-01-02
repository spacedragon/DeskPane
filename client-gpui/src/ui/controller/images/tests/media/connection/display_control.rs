//! A desktop and an application share a simulated Host. Keep the desktop
//! controller in the loop so a notification and a request are counted separately.
use super::*;
use deskpane_host::remote_app::MockRemoteAppBackend;
use deskpane_host::virtual_display::{Manager, MemoryLedger, VirtualDisplays, mock::MockBackend};
use deskpane_protocol::{DisplayMode, RemoteAppTarget, SessionRequest, VirtualDisplayLayout, VirtualDisplayState};

async fn send(stream: &mut DuplexStream, body: MessageBody) {
    write_message(stream, &WireMessage::v1(body)).await.unwrap();
}

async fn receive(stream: &mut DuplexStream) -> MessageBody {
    read_message(stream).await.unwrap().unwrap().body
}

async fn connect(rt: &Arc<HostRuntime>, id: &str, app: bool) -> DuplexStream {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(handle_connection(server, rt.clone()));
    send(&mut client, MessageBody::Hello(Hello {
        client_id: id.into(), client_name: id.into(), auth_token: "token".into(),
        capabilities: Capabilities {
            keyboard: true, mouse_absolute: true, control_state: true, diagnostic_ids: true,
            virtual_display: !app, remote_apps: app, video_stream: app, ..Default::default()
        },
        session: app.then(|| SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach { window_id: "win:00001000:4100:1".into() },
            stream_id: Some(29),
        }),
    })).await;
    let MessageBody::Welcome(w) = receive(&mut client).await else { panic!("missing welcome") };
    if app {
        assert_eq!(w.remote_app.unwrap().read_only, id != "client");
    } else {
        assert!(w.control_enabled && w.capabilities.virtual_display);
    }
    client
}

async fn display_host() -> (Host, MockBackend, Arc<VirtualDisplays>) {
    let mut host = Host::new();
    let mock = MockBackend::default();
    let mut manager = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    manager.settle = Duration::ZERO;
    let vd = VirtualDisplays::new(manager);
    let rt = Arc::get_mut(&mut host.runtime).unwrap();
    rt.remote_app_backend = Arc::new(MockRemoteAppBackend::with_sample_apps());
    rt.virtual_display = Some(vd.clone());
    rt.display_poll_interval = Duration::from_millis(50);
    {
        let mut state = rt.state.lock().await;
        let mut other = state.paired_clients[0].clone();
        other.client_id = "other".into();
        state.paired_clients.push(other);
        rt.store.save_state(&state).unwrap();
    }
    (host, mock, vd)
}

async fn take_over(app: &mut DuplexStream) {
    send(app, MessageBody::RemoteAppTakeover).await;
    let MessageBody::RemoteAppState(s) = receive(app).await else { panic!("missing grant") };
    assert!(!s.read_only);
}

#[derive(Default)]
struct Traffic {
    alone: usize,
    waiting: usize,
    takeovers: usize,
    starts: usize,
    refusals: usize,
    requests: Vec<deskpane_protocol::VirtualDisplayRequest>,
}

impl Traffic {
    // Bound each read by a Pong. Only the mock display poll and driver
    // worker run asynchronously with respect to these rounds.
    async fn exchange(
        &mut self, desk: &mut DuplexStream, c: &mut AppController, cx: &mut Cx<'_, AppController>,
        events: &async_channel::Receiver<HostClientEvent>,
    ) {
        for seq in 1..=12 {
            for msg in c.host_client.memory_sent() {
                if matches!(&msg, MessageBody::ControlState(cs) if cs.active && cs.reason == "user_toggle") {
                    self.takeovers += 1;
                }
                if matches!(&msg, MessageBody::ControlState(cs) if !cs.active && cs.reason == "awaiting_picture") {
                    self.waiting += 1;
                }
                if let MessageBody::VirtualDisplay(req) = &msg {
                    self.requests.push(req.clone());
                }
                send(desk, msg).await;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            send(desk, MessageBody::Ping(Ping { seq, sent_at_ms: 0 })).await;
            loop {
                match receive(desk).await {
                    MessageBody::Pong(p) if p.seq == seq => break,
                    MessageBody::VirtualDisplayStatus(s) => {
                        self.starts += usize::from(s.state == VirtualDisplayState::Starting);
                        self.refusals += usize::from(s.reason.as_deref() == Some("deskpane:vd_controller_only"));
                        self.alone += usize::from(s.alone && s.state == VirtualDisplayState::Off);
                        c.handle_host_event(HostClientEvent::VirtualDisplayStatus(1, s), cx);
                    }
                    msg @ MessageBody::ControlState(_) => {
                        c.host_client.memory_receive(msg);
                        c.handle_host_event(events.try_recv().unwrap(), cx);
                    }
                    _ => {}
                }
            }
        }
    }
}

#[test]
fn queued_health_cannot_renew_an_old_picture_after_wrap() {
    use deskpane_protocol::VideoHealth;

    offline(|c, cx, _| {
        let _client = display_client(c);
        c.lifecycle.session_open = true;
        c.video_router.network_video_active = true;
        c.stream.legacy = false;
        c.stream.desktop_input = true;
        c.stream.hevc_recovery = true;
        let report = |c: &mut AppController, cx: &mut Cx<AppController>, epoch, seq, at| {
            let h = VideoHealth {
                epoch, latest: Some(seq), input_epoch: Some(55), ordinary: Some(true),
                repair: false, preview: None, window: None,
            };
            c.handle_host_event(HostClientEvent::VideoHealth(Box::new(h), at, 0, 1), cx);
        };
        let tick = |c: &mut AppController| {
            c.on_periodic_tick(1);
            c.host_client.memory_sent().into_iter().find_map(|msg| match msg {
                MessageBody::VideoPresented(ack) => Some((ack.epoch, ack.seq)),
                _ => None,
            })
        };
        report(c, cx, 7, 1, Instant::now());
        c.stream.picked(1);
        c.stream.draw_without_window((7 << 16) | 1);
        assert_eq!(tick(c), Some((7, 1)));

        // Transport timestamps the events before the UI drains its queue.
        // No tick ever sees a fresh successor in the first half cycle.
        let queued = Instant::now();
        std::thread::sleep(Duration::from_millis(900));
        report(c, cx, 7, 1, queued);
        assert_eq!(tick(c), None);
        for (ms, seq) in [(1, 2), (2, 13), (3, 32_768)] {
            report(c, cx, 7, seq, queued + Duration::from_millis(ms));
        }
        for n in [32_769_u32, 32_770, 65_536, 65_537] {
            report(c, cx, 7, n as u16, Instant::now());
            assert_eq!(tick(c), None, "health {n}");
        }
        c.stream.draw_without_window((7 << 16) | 1);
        assert_eq!(tick(c), None);
        report(c, cx, 7, 2, Instant::now());
        c.stream.picked(2);
        assert_eq!(tick(c), None);
        c.stream.draw_without_window((7 << 16) | 2);
        assert_eq!(tick(c), Some((7, 2)));

        // A delayed report received before this presentation cannot expire it.
        report(c, cx, 7, 3, queued);
        for _ in 0..3 {
            report(c, cx, 7, 2, Instant::now());
            assert_eq!(tick(c), Some((7, 2)));
        }
        report(c, cx, 8, 1, Instant::now());
        assert_eq!(tick(c), None);
        c.stream.picked(1);
        c.stream.draw_without_window((8 << 16) | 1);
        assert_eq!(tick(c), Some((8, 1)));
    });
}

#[test]
fn a_full_decode_cycle_without_a_draw_cannot_renew_an_expired_receipt() {
    use crate::bridge::display::SurfaceEvent::{Committed, Presented};
    use crate::transport::media::EMBEDDED_CURSOR_TAG;
    use deskpane_protocol::VideoHealth;

    offline(|c, _, _| {
        let _client = display_client(c);
        c.video_router.network_video_active = true;
        c.stream.legacy = false;
        let health = |seq| VideoHealth {
            epoch: 7, latest: Some(seq), input_epoch: Some(55), ordinary: Some(true),
            repair: false, preview: None, window: None,
        };
        let tick = |c: &mut AppController, seq| {
            c.stream.update(health(seq), Instant::now(), 0);
            c.on_periodic_tick(1);
            c.host_client.memory_sent().into_iter().find_map(|msg| match msg {
                MessageBody::VideoPresented(ack) => Some(ack.seq),
                _ => None,
            })
        };
        let submit = |c: &AppController, tag| {
            let trace = c.stream.surface_trace(
                (7 << 16) | tag, 0, 0., &c.host_client, &c.av_sync, &c.bridge,
                c.shared_video.frame_wakeup_tx.clone(),
            ).unwrap();
            trace(Committed);
            trace
        };
        c.stream.update(health(1), Instant::now(), 0);
        c.stream.picked(1);
        let first = submit(c, 1);
        first(Presented(1.));
        assert_eq!(tick(c, 1), Some(1));
        c.stream.picked(2);
        assert_eq!(tick(c, 2), Some(1));
        c.stream.expire_pending_receipt();
        for n in 3..=65_537_u32 {
            let seq = n as u16;
            c.stream.picked(seq);
            if matches!(n, 32_768 | 32_769 | 65_536 | 65_537) {
                assert_eq!(tick(c, seq), None, "decode {n}");
            }
        }
        // A fresh frame with the old sequence is a distinct submission.
        // Its exact match can legitimately lag the producer's latest frame.
        let next = submit(c, EMBEDDED_CURSOR_TAG | 1);
        for seq in 2..=256 {
            c.stream.picked(seq);
            if matches!(seq, 2 | 13 | 256) {
                assert_eq!(tick(c, seq), None, "latest {seq}");
            }
        }
        next(Presented(2.));
        assert_eq!(tick(c, 256), Some(1));
        first(Presented(3.));
        assert!(c.stream.presented_cursor());
        submit(c, 256)(Presented(4.));
        for _ in 0..3 {
            assert_eq!(tick(c, 256), Some(256));
        }
    });
}

#[test]
fn desktop_cursor_follows_presented_pixels_across_auto_scene_changes() {
    use crate::bridge::display::SurfaceEvent;
    use crate::transport::media::{EMBEDDED_CURSOR_TAG, decoder_tag};
    use deskpane_protocol::{MediaDatagramHeader, Scene, StreamCursorMode, VideoCodec, VideoHealth};
    use StreamCursorMode::{LocalSynced, RemoteOnly};
    offline(|c, cx, _| {
        let _client = display_client(c);
        c.input_controller.set_host_state(true, true);
        c.set_control_state(Mode::Controlling);
        c.host_local_synced_cursor = true;
        c.video_router.network_video_active = true;
        c.stream.legacy = false;
        c.stream_cursor_mode = Some(LocalSynced);
        c.mode_classifier.set_policy(crate::sync::SyncModePolicy::Auto);
        c.mode_classifier.use_host(true);
        c.hud_visible = false;
        c.update_pointer_state(true, false);
        c.host_client.memory_sent();

        let health = |epoch, latest| VideoHealth {
            epoch, latest: Some(latest), input_epoch: Some(1), ordinary: Some(true),
            repair: false, preview: None, window: None,
        };
        let tag = |epoch, seq, embedded| {
            let mut header = MediaDatagramHeader::video_uni_frame(0, seq, 1, VideoCodec::Hevc, 1, false, true);
            header.set_video_epoch(epoch);
            if embedded { header.set_embedded_cursor(); }
            let tag = decoder_tag(MediaDatagramHeader::decode(&header.encode()).unwrap());
            assert_eq!(tag & EMBEDDED_CURSOR_TAG != 0, embedded);
            tag
        };
        let running = |mode: StreamCursorMode| {
            HostClientEvent::VideoStreamStatus(serde_json::from_value(serde_json::json!({
                "state":"running", "cursor_mode":mode, "fps":60
            })).unwrap())
        };
        let check = |c: &mut AppController, requested, hidden| {
            c.sync_cursor_visibility();
            assert_eq!(c.stream_cursor_mode, Some(requested));
            assert!(c.cursor_state.control_active && c.cursor_state.pointer_in_video_rect);
            assert_eq!(c.should_hide_cursor(), hidden);
            #[cfg(deskpane_isolated_tests)]
            assert_eq!(c.bridge.test_cursor_hidden(), hidden);
        };
        c.stream.update(health(7, 1), Instant::now(), 0);
        c.stream.draw_without_window(tag(7, 1, false));
        check(c, LocalSynced, false);
        // Static desktop. The request is queued but no new pixels have arrived.
        c.handle_host_event(HostClientEvent::SceneChanged(Scene::Game), cx);
        check(c, RemoteOnly, false);
        c.handle_host_event(HostClientEvent::SceneChanged(Scene::Office), cx);
        c.handle_host_event(running(RemoteOnly), cx);
        check(c, LocalSynced, false);
        c.handle_host_event(HostClientEvent::SceneChanged(Scene::Game), cx);
        c.handle_host_event(running(RemoteOnly), cx);
        // Backpressure drains a previous Office picture and the first Game
        // picture is submitted but its callback is delayed.
        c.stream.update(health(7, 4), Instant::now(), 0);
        c.stream.draw_without_window(tag(7, 2, false));
        c.stream.picked(3);
        let late = c.stream.surface_trace(
            tag(7, 3, true), 0, 0., &c.host_client, &c.av_sync, &c.bridge,
            c.shared_video.frame_wakeup_tx.clone(),
        ).unwrap();
        late(SurfaceEvent::Committed);
        // Changing the release policy must not promote a submission to a
        // presentation or retire the cursor on the picture still on screen.
        assert!(c.vsync_enabled());
        c.edit_profile(Surface::Session, |p| p.vsync = false);
        assert!(!c.vsync_enabled());
        check(c, RemoteOnly, false);
        c.stream.draw_without_window(tag(7, 4, true));
        c.handle_host_event(running(LocalSynced), cx);
        check(c, RemoteOnly, true);
        c.handle_host_event(HostClientEvent::SceneChanged(Scene::Office), cx);
        c.edit_profile(Surface::Session, |p| p.vsync = true);
        assert!(c.vsync_enabled());
        check(c, LocalSynced, true);
        c.stream.draw_without_window(tag(7, 5, false));
        let now = crate::bridge::NativeBridge::mach_now_ns() as f64 / 1e9;
        late(SurfaceEvent::Presented(now + 1.)); // Even a later timestamp must not restore frame 3.
        c.handle_host_event(running(RemoteOnly), cx);
        check(c, LocalSynced, false);
        c.stream.invalidate();
        c.stream.update(health(8, 1), Instant::now(), 0);
        c.stream.draw_without_window(tag(7, 6, true));
        check(c, LocalSynced, false);
        c.stream.draw_without_window(tag(8, 1, true));
        check(c, LocalSynced, true);
        c.stream.invalidate();
        check(c, LocalSynced, false);
    });
}

#[test]
fn live_cursor_transitions_leave_held_keys_and_the_picture_alone() {
    use deskpane_protocol::StreamCursorMode::{LocalSynced, RemoteOnly};
    offline(|c, cx, _| {
        let _client = display_client(c);
        c.input_controller.set_host_state(true, true);
        c.set_control_state(Mode::Controlling);
        c.host_local_synced_cursor = true;
        c.video_router.network_video_active = true;
        c.stream_cursor_mode = Some(LocalSynced);
        c.host_client.memory_sent();
        assert!(!c.input_controller.handle_key(KeyCode::KeyA, true, false).0.is_empty());
        for (relative, mode) in [(true, RemoteOnly), (false, LocalSynced)] {
            c.set_relative_mouse_mode(relative, cx);
            let wire = c.host_client.memory_sent();
            assert!(wire.iter().any(|m| matches!(m,
                MessageBody::SetCursorMode { stream_id: 0, cursor_mode } if *cursor_mode == mode
            )), "{wire:?}");
            assert!(!wire.iter().any(|m| matches!(m, MessageBody::StartStream(_)
                | MessageBody::StopStream(_) | MessageBody::ReleaseAllInput(_) | MessageBody::ControlState(_))));
            assert!(c.input_controller.video_signal_active);
            assert!(!c.input_controller.handle_key(KeyCode::KeyA, true, true).0.is_empty());
        }
    });
}

#[test]
fn display_edits_apply_saved_replace_only_to_a_resumed_extension_once() {
    use VirtualDisplayLayout::{Extend, ReplaceOnly};
    offline(|c, cx, _| wait(async {
        let (mut pref, events) = display_client(c);
        pref.mode = DisplayMode::new(3840, 2160, 60);
        pref.layout = ReplaceOnly;
        c.save_virtual_display_pref("host", pref);
        c.prefs = c.prefs_store.load();
        assert_eq!(c.virtual_display_pref("host"), pref);

        let (host, mock, vd) = display_host().await;
        let previous = vd.request("client".into(), Some(pref.mode)).await;
        assert_eq!(previous.layout, Some(Extend));
        vd.release("client".into()).await;

        let mut desk = connect(&host.runtime, "client", false).await;
        c.input_controller.set_host_state(true, true);
        c.set_control_state(Mode::Controlling);
        let mut traffic = Traffic::default();
        traffic.exchange(&mut desk, c, cx, &events).await;
        assert_eq!(traffic.requests.len(), 1);
        assert_eq!((traffic.requests[0].mode, traffic.requests[0].layout), (Some(pref.mode), ReplaceOnly));
        assert_eq!(traffic.refusals, 0);
        let current = vd.current().await;
        assert_eq!(current.layout, Some(ReplaceOnly));
        assert_eq!(current.display_id, previous.display_id);
        assert!(current.actual.unwrap().matches(&pref.mode));
        assert!(mock.state().physical.is_empty());
        assert_eq!(mock.state().toggles, [true]);
    }));
}

#[test]
fn a_viewer_needs_a_presented_picture_and_a_new_click_to_take_over() {
    let open = |c: &mut AppController, cx: &mut Cx<'_, AppController>| {
        c.open_or_focus_session_window(Mode::Controlling, cx);
    };
    check_viewer_takeover(|c, _| c.set_control_state(Mode::Controlling), None);
    check_viewer_takeover(open, None);
    check_viewer_takeover(open, Some("newer warning"));
}

fn check_viewer_takeover(
    start_control: impl Fn(&mut AppController, &mut Cx<'_, AppController>),
    replacement: Option<&str>,
) {
    use crate::bridge::display::SurfaceEvent::{Committed, Presented};
    offline(|c, cx, _| wait(async {
        let (_, events) = display_client(c);
        let (host, _, _) = display_host().await;
        let mut desk = connect(&host.runtime, "client", false).await;
        let mut app = connect(&host.runtime, "other", true).await;
        c.input_controller.set_host_state(true, true);
        c.set_control_state(Mode::ViewOnly);
        take_over(&mut app).await;
        let mut traffic = Traffic::default();
        traffic.exchange(&mut desk, c, cx, &events).await;
        assert!(!c.host_control_enabled);
        c.video_router.network_video_active = true;
        c.stream.legacy = false;
        c.stream.desktop_input = true;
        c.pause_network_input();
        let submit = |c: &mut AppController, seq| {
            c.stream.update(deskpane_protocol::VideoHealth {
                epoch: 7, latest: Some(seq), input_epoch: Some(55), ordinary: Some(true),
                repair: false, preview: None, window: None,
            }, Instant::now(), 0);
            c.stream.picked(seq);
            let trace = c.stream.surface_trace(
                (7 << 16) | u64::from(seq), 0, 0., &c.host_client, &c.av_sync, &c.bridge,
                c.shared_video.frame_wakeup_tx.clone(),
            ).unwrap();
            trace(Committed);
            trace
        };
        let late = submit(c, 1);
        c.on_periodic_tick(1);
        assert!(!c.input_controller.video_signal_active);
        assert!(c.start_control_waits_for_picture());
        // Even a click queued before the button was disabled cannot arm a takeover.
        start_control(c, cx);
        assert_eq!(c.desired_control_state(), Mode::ViewOnly);
        assert!(!c.input_controller.user_control_enabled);
        c.set_control_state(Mode::ViewOnly);
        c.set_session_window_focused(false);
        late(Presented(1.));
        c.on_periodic_tick(1);
        assert!(!c.input_controller.video_signal_active);
        if let Some(message) = replacement {
            assert_eq!(c.session_toast.as_ref().unwrap().message, tr::waiting_frame());
            c.push_session_toast(NoticeLevel::Warning, message);
        }
        c.set_session_window_focused(true);
        let registry = &host.runtime.remote_apps;
        let (_guard, grant, _cancel) = registry.register_app(
            "third-window".into(), "third".into(), "win:3".into(), Some(30),
        ).unwrap();
        registry.takeover("third").unwrap();
        submit(c, 2)(Presented(2.));
        c.on_periodic_tick(1);
        assert!(c.input_controller.video_signal_active);
        assert!(!c.start_control_waits_for_picture());
        assert!(c.session_toast.as_ref().is_none_or(|t| t.message != tr::waiting_frame()));
        if let Some(message) = replacement {
            assert_eq!(c.session_toast.as_ref().unwrap().message, message);
        }
        traffic.exchange(&mut desk, c, cx, &events).await;
        assert_eq!((traffic.waiting, traffic.takeovers), (0, 0));
        assert_eq!(registry.controller_client_id().as_deref(), Some("third"));
        assert!(!grant.borrow().read_only);

        start_control(c, cx);
        traffic.exchange(&mut desk, c, cx, &events).await;
        c.on_periodic_tick(1);
        traffic.exchange(&mut desk, c, cx, &events).await;
        assert_eq!(traffic.takeovers, 1);
        assert_eq!(registry.controller_client_id().as_deref(), Some("client"));
        assert!(grant.borrow().read_only && c.input_controller.is_forwarding_active());
        assert!(c.session_toast.as_ref().is_none_or(|t| t.message != tr::waiting_frame()));
    }));
}

#[test]
fn a_desktop_joining_a_paused_host_can_cancel_before_resume() {
    for redial in [false, true] {
        for picture in [false, true] {
            for cancel in [false, true] {
                check_paused_handshake(redial, picture, cancel);
            }
        }
    }
}

fn check_paused_handshake(redial: bool, picture: bool, cancel: bool) {
    use crate::ui::session_window::control_action;
    offline(|c, cx, net| {
        c.auto_reconnect = true;
        let host = Host::new();
        wait(host.runtime.set_control_enabled(false)).unwrap();
        let host = if redial {
            // Redial belongs to an already open session window.
            c.retry_host_connection();
            let old = {
                let (link, _) = net.accept(c, cx, host, 120_000);
                link.wire.host
            };
            disconnected(c, cx, net);
            wait(async {
                while old.runtime.active_session_client_id.lock().await.is_some() {
                    tokio::task::yield_now().await;
                }
            });
            advance_retry(c, 4);
            old
        } else {
            c.lifecycle.session_open = false;
            c.lifecycle.desired_control_state = Mode::ViewOnly;
            c.open_or_focus_session_window(Mode::Controlling, cx);
            host
        };
        c.input_controller.set_video_signal_active(picture);
        let (mut link, welcome) = net.accept(c, cx, host, 120_000);
        assert!(!welcome.control_enabled && !c.input_controller.is_forwarding_active());
        assert_eq!(c.input_controller.video_signal_active, picture);
        let action = control_action(c);
        assert_eq!(action, (tr::switch_view(), Some(Mode::ViewOnly)), "redial={redial} picture={picture}");
        if cancel {
            c.set_control_state(action.1.unwrap());
            let off = link.next();
            assert!(matches!(&off, MessageBody::ControlState(s) if !s.active && s.reason == "user_toggle"));
            link.wire.exchange([off]);
        }
        wait(link.wire.host.runtime.set_control_enabled(true)).unwrap();
        for frame in link.wire.exchange([]) {
            wait(write_message(&mut link.peer, &WireMessage::v1(frame))).unwrap();
        }
        while !c.host_control_enabled {
            c.handle_host_event(wait(net.events.recv()).unwrap(), cx);
        }
        assert_eq!(c.input_controller.is_forwarding_active(), picture && !cancel);
        if !picture {
            let ready = c.input_controller.set_video_signal_active(true);
            c.send_control(ready);
        }
        if !cancel {
            assert_eq!(link.take_control().reason, "ready");
        }
        for pressed in [true, false] {
            let (keys, _) = c.input_controller.handle_key(KeyCode::KeyA, pressed, false);
            assert_eq!(keys.is_empty(), cancel);
            c.host_client.send_batch(keys);
            if !cancel {
                let key = link.next();
                link.wire.exchange([key]);
            }
        }
        let typed = link.wire.host.desktop.recorded_inputs().into_iter()
            .filter(|input| matches!(input, RecordedInput::Key { key: KeyCode::KeyA, .. })).count();
        assert_eq!(typed, if cancel { 0 } else { 2 });
    });
}

#[test]
fn a_paused_controller_can_cancel_before_the_host_resumes() {
    use crate::ui::session_window::control_action;
    for (picture, cancel) in [(false, true), (true, true), (false, false), (true, false)] {
        offline(|c, cx, _| wait(async {
            let (_, events) = display_client(c);
            c.host_virtual_display = false;
            let (host, _, _) = display_host().await;
            let mut desk = connect(&host.runtime, "client", false).await;
            c.input_controller.set_host_state(true, true);
            c.set_control_state(Mode::Controlling);
            let mut traffic = Traffic::default();
            traffic.exchange(&mut desk, c, cx, &events).await;
            assert!(c.input_controller.is_forwarding_active());
            traffic.takeovers = 0;

            host.runtime.set_control_enabled(false).await.unwrap();
            traffic.exchange(&mut desk, c, cx, &events).await;
            assert!(!c.input_controller.is_forwarding_active());
            let signal = c.input_controller.set_video_signal_active(picture);
            c.send_control(signal);
            // The session toolbar and fullscreen HUD use the same action.
            let action = control_action(c);
            assert_eq!(action, (tr::switch_view(), Some(Mode::ViewOnly)));
            if cancel {
                c.set_control_state(action.1.unwrap());
            }
            c.set_session_window_focused(false);
            traffic.exchange(&mut desk, c, cx, &events).await;
            host.runtime.set_control_enabled(true).await.unwrap();
            traffic.exchange(&mut desk, c, cx, &events).await;
            assert!(c.host_control_enabled);
            assert_eq!(c.input_controller.user_control_enabled, !cancel);
            assert!(!c.input_controller.is_forwarding_active());
            c.set_session_window_focused(true);
            assert_eq!(c.input_controller.is_forwarding_active(), picture && !cancel);
            if !picture {
                let ready = c.input_controller.set_video_signal_active(true);
                c.send_control(ready);
                traffic.exchange(&mut desk, c, cx, &events).await;
            }
            assert_eq!(c.input_controller.is_forwarding_active(), !cancel);
            if !cancel {
                let mut app = connect(&host.runtime, "other", true).await;
                take_over(&mut app).await;
                traffic.exchange(&mut desk, c, cx, &events).await;
                assert!(!c.input_controller.is_forwarding_active());
                assert_eq!(control_action(c), (tr::remote_app_takeover(), Some(Mode::Controlling)));
            }
            assert_eq!(traffic.takeovers, 0);
        }));
    }
}

#[test]
fn first_connection_without_a_grant_offers_one_explicit_takeover() {
    use crate::ui::session_window::control_action;
    offline(|c, cx, net| {
        let host = Host::new();
        let (_app, grant, _cancel) = host.runtime.remote_apps.register_app(
            "window".into(), "other".into(), "win:2".into(), Some(29),
        ).unwrap();
        c.lifecycle.session_open = false;
        c.lifecycle.desired_control_state = Mode::ViewOnly;
        c.input_controller.set_video_signal_active(false);
        c.open_or_focus_session_window(Mode::Controlling, cx);
        let (mut link, welcome) = net.accept(c, cx, host, 120_000);
        assert!(!welcome.control_enabled && c.desktop_access.input);
        assert_eq!(c.desired_control_state(), Mode::Controlling);
        let before = control_action(c);
        let ready = c.input_controller.set_video_signal_active(true);
        c.send_control(ready);
        c.sync_native_control_hooks();
        let action = control_action(c);
        assert_eq!(action, (tr::remote_app_takeover(), Some(Mode::Controlling)));
        assert_eq!(before, (tr::waiting_frame(), None));

        // Bound each turn by a FIFO marker, forwarding the Host's replies.
        let mut active_reasons = |c: &AppController, seq| {
            c.host_client.send(WireMessage::v1(MessageBody::Ping(Ping { seq, sent_at_ms: 0 })));
            let mut reasons = Vec::new();
            loop {
                let frame = link.next();
                if matches!(&frame, MessageBody::Ping(p) if p.seq == seq) { break; }
                assert!(!matches!(frame, MessageBody::RemoteAppTakeover));
                if let MessageBody::ControlState(s) = &frame && s.active {
                    reasons.push(s.reason.clone());
                }
                for reply in link.wire.exchange([frame]) {
                    wait(write_message(&mut link.peer, &WireMessage::v1(reply))).unwrap();
                }
            }
            reasons
        };
        assert!(active_reasons(c, 1).is_empty());
        assert!(!grant.borrow().read_only && !c.input_controller.is_forwarding_active());

        c.set_control_state(action.1.unwrap());
        assert_eq!(active_reasons(c, 2), ["user_toggle"]);
        while !c.host_control_enabled {
            c.handle_host_event(wait(net.events.recv()).unwrap(), cx);
        }
        assert!(grant.borrow().read_only && c.input_controller.is_forwarding_active());
        assert_eq!(control_action(c), (tr::switch_view(), Some(Mode::ViewOnly)));
        // The text channel can confirm the new grant, never request it again.
        assert!(active_reasons(c, 3).iter().all(|reason| reason == "ready"));
    });
}

#[test]
fn automatic_redial_cannot_reclaim_control_from_an_application() {
    check_redial(false);
    check_redial(true);
}

fn check_redial(paused: bool) {
    use crate::ui::session_window::control_action;
    offline(|c, cx, net| {
        c.auto_reconnect = true;
        c.retry_host_connection();
        let (mut link, _) = net.accept(c, cx, Host::new(), 120_000);
        link.take_control();
        if paused {
            wait(link.wire.host.runtime.set_control_enabled(false)).unwrap();
            for frame in link.wire.exchange([]) {
                wait(write_message(&mut link.peer, &WireMessage::v1(frame))).unwrap();
            }
            while c.host_control_enabled {
                c.handle_host_event(wait(net.events.recv()).unwrap(), cx);
            }
            assert_eq!(control_action(c), (tr::switch_view(), Some(Mode::ViewOnly)));
        }
        drop(link);
        disconnected(c, cx, net);

        let host = Host::new();
        let (_app, grant, _cancel) = host.runtime.remote_apps.register_app(
            "window".into(), "other".into(), "win:2".into(), Some(29),
        ).unwrap();
        assert!(!grant.borrow().read_only);
        advance_retry(c, 4);
        let (mut link, welcome) = net.accept(c, cx, host, 120_000);
        assert!(!welcome.control_enabled);
        assert_eq!(c.desired_control_state(), Mode::Controlling);
        c.pause_network_input();
        assert_eq!(control_action(c), (tr::waiting_frame(), None));
        let ready = c.input_controller.set_video_signal_active(true);
        c.send_control(ready);
        assert_eq!(control_action(c), (tr::remote_app_takeover(), Some(Mode::Controlling)));
        c.host_client.send(WireMessage::v1(MessageBody::Ping(Ping { seq: 1234, sent_at_ms: 0 })));
        loop {
            let frame = link.next();
            if matches!(&frame, MessageBody::Ping(p) if p.seq == 1234) { break; }
            assert!(!matches!(&frame, MessageBody::ControlState(s) if s.active), "{frame:?}");
            link.wire.exchange([frame]);
        }
        assert!(!grant.borrow().read_only);
        assert!(!c.input_controller.is_forwarding_active());
    });
}

#[test]
fn display_edits_require_the_desktop_grant_during_application_handoff() {
    for case in ["same", "view", "other", "closed", "dark"] {
        offline(|c, cx, _| wait(async {
            let (mut pref, events) = display_client(c);
            pref.enabled = false;
            pref.mode = DisplayMode::new(2560, 1440, 120);
            pref.layout = VirtualDisplayLayout::ReplaceOnly;
            c.save_virtual_display_pref("host", pref);
            let (host, mock, vd) = display_host().await;
            let mut desk = connect(&host.runtime, "client", false).await;
            c.input_controller.set_host_state(true, true);
            c.set_control_state(Mode::Controlling);
            let mut traffic = Traffic::default();
            traffic.exchange(&mut desk, c, cx, &events).await;
            let mut app = connect(&host.runtime, if case == "same" { "client" } else { "other" }, true).await;
            if case == "closed" {
                c.set_virtual_display_enabled("host", true);
                traffic.exchange(&mut desk, c, cx, &events).await;
                c.set_virtual_display_enabled("host", false);
                traffic.exchange(&mut desk, c, cx, &events).await;
                assert_eq!(mock.state().toggles, [true, false]);
                traffic = Traffic::default();
            }
            if matches!(case, "other" | "closed" | "dark") {
                take_over(&mut app).await;
            } else if case == "view" {
                c.set_control_state(Mode::ViewOnly);
            }
            traffic.exchange(&mut desk, c, cx, &events).await;
            assert_eq!(c.can_manage_virtual_display(), case == "same");
            assert_eq!((host.desktop.wakes(), traffic.alone, traffic.requests.len()), (0, 0, 0));
            if case == "other" {
                // A new desktop frame and even a delayed pre-handoff ready
                // must leave the other client's application writable.
                let lost = c.input_controller.set_video_signal_active(false);
                c.send_control(lost);
                let ready = c.input_controller.set_video_signal_active(true);
                assert!(ready.is_empty());
                send(&mut desk, MessageBody::ControlState(deskpane_protocol::ControlState {
                    active: true, reason: "ready".into(), text_control_epoch: None,
                })).await;
                traffic.exchange(&mut desk, c, cx, &events).await;
                assert_eq!(host.runtime.remote_apps.controller_client_id().as_deref(), Some("other"));
                assert!(!c.input_controller.is_forwarding_active());
            }
            if case == "dark" {
                // Losing the picture is not a request to take control.
                let lost = c.input_controller.set_video_signal_active(false);
                c.send_control(lost);
            }
            mock.state().physical.clear();
            traffic.exchange(&mut desk, c, cx, &events).await;
            let during = (host.desktop.wakes(), traffic.alone, traffic.requests.len());
            let owner = vd.subscribe().borrow().owner.clone();
            let enabled = mock.state().enabled;
            println!("{case} loss: {during:?} owner={owner:?} enabled={enabled}");
            c.set_control_state(Mode::Controlling);
            traffic.exchange(&mut desk, c, cx, &events).await;
            if case == "dark" {
                // The UI can only ask to wait for a picture here. This is
                // distinct from an explicit protocol takeover.
                assert_eq!(traffic.waiting, 1);
                assert_eq!(host.runtime.remote_apps.controller_client_id().as_deref(), Some("other"));
                assert_eq!((host.desktop.wakes(), traffic.alone, traffic.requests.len()), (0, 0, 0));
                send(&mut desk, MessageBody::RemoteAppTakeover).await;
                traffic.exchange(&mut desk, c, cx, &events).await;
            }
            let after = (host.desktop.wakes(), traffic.alone, traffic.requests.len());
            println!("{case} reclaim: {after:?} owner={:?} enabled={}", vd.subscribe().borrow().owner, mock.state().enabled);
            assert_eq!(host.runtime.remote_apps.controller_client_id().as_deref(), Some("client"));
            if case == "closed" {
                assert_eq!((during, after), ((0, 0, 0), (0, 0, 0)));
                assert_eq!(mock.state().toggles, [true, false]);
                assert!(vd.subscribe().borrow().owner.is_none());
                return;
            }
            assert_eq!(after, (1, 1, 1));
            assert_eq!(vd.subscribe().borrow().owner.as_deref(), Some("client"));
            assert_eq!(mock.state().toggles, [true]);
            assert_eq!(traffic.requests[0].mode, Some(pref.mode));
            assert_eq!(traffic.requests[0].layout, VirtualDisplayLayout::Extend);
            assert!(!c.virtual_display_pref("host").enabled);
            let count = usize::from(case == "same");
            assert_eq!(during, (count, count, count));
            assert_eq!(owner.is_some(), case == "same");
            assert_eq!(enabled, case == "same");
        }));
    }
}

#[test]
fn display_edits_cancel_requests_on_both_sides_of_the_host_queue() {
    for queued in [false, true] {
        offline(|c, cx, _| wait(async {
            let (mut pref, events) = display_client(c);
            pref.enabled = false;
            c.save_virtual_display_pref("host", pref);
            let (host, mock, vd) = display_host().await;
            let mut desk = connect(&host.runtime, "client", false).await;
            c.input_controller.set_host_state(true, true);
            c.set_control_state(Mode::Controlling);
            let mut traffic = Traffic::default();
            traffic.exchange(&mut desk, c, cx, &events).await;
            let mut app = connect(&host.runtime, "other", true).await;
            c.request_virtual_display_in(Some(pref.mode), pref.layout);
            let pending = one_display_request(c);
            // Hold the manager, not the session loop. The application can
            // finish its takeover while a previously accepted start waits.
            let gate = if queued {
                let guard = mock.hold_manager(vd.clone()).await;
                send(&mut desk, MessageBody::VirtualDisplay(pending.clone())).await;
                traffic.exchange(&mut desk, c, cx, &events).await;
                Some(guard)
            } else {
                None
            };
            take_over(&mut app).await;
            traffic.exchange(&mut desk, c, cx, &events).await;
            drop(gate);
            if !queued {
                send(&mut desk, MessageBody::VirtualDisplay(pending)).await;
            }
            traffic.exchange(&mut desk, c, cx, &events).await;
            assert!(!c.can_manage_virtual_display());
            assert_eq!(host.runtime.remote_apps.controller_client_id().as_deref(), Some("other"));
            println!("queued={queued} starts={} refusals={} owner={:?} enabled={}", traffic.starts, traffic.refusals, vd.subscribe().borrow().owner, mock.state().enabled);
            assert!(mock.state().toggles.is_empty());
            assert!(vd.subscribe().borrow().owner.is_none());
            assert_eq!((traffic.starts, traffic.refusals), (usize::from(queued), 1));

            c.set_control_state(Mode::Controlling);
            traffic.exchange(&mut desk, c, cx, &events).await;
            assert!(c.can_manage_virtual_display());
            c.request_virtual_display_in(Some(pref.mode), pref.layout);
            traffic.exchange(&mut desk, c, cx, &events).await;
            assert_eq!(vd.subscribe().borrow().owner.as_deref(), Some("client"));
            assert_eq!(mock.state().toggles, [true]);
            c.set_virtual_display_enabled("host", false);
            traffic.exchange(&mut desk, c, cx, &events).await;
            assert_eq!(mock.state().toggles, [true, false]);
            assert!(vd.subscribe().borrow().owner.is_none());
        }));
    }
}
