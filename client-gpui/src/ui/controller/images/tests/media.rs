//! The window controller and the Host share text through an in-memory wire.
//! No window, capture, socket, or native clipboard. Only this test polls the Host.
use super::*;
use crate::bridge::{NativeBridge, VideoDeviceInfo, VideoSignalSnapshot};
use crate::model::{
    state::{ControlState as Mode, HostLink, VideoSignal, VideoSourcePreference, VideoSourceRouter},
    store::PairingStore,
};
use crate::transport::client::shared_runtime;
use crate::ui::{controller::{AppController, TextEvents}, preferences::Surface};
use deskpane_protocol::{Capabilities, ClipboardUpdate, Hello, Ping, read_message, write_message};
use gpui_kit::{AppContext, TestAppContext};
use std::{pin::Pin, task::{Context, Waker}};
use tokio::io::DuplexStream;

struct Wire {
    host: Host,
    peer: DuplexStream,
    session: Pin<Box<dyn Future<Output = ()>>>,
    marker: u64,
    epoch: u64,
    local: Fake,
    events: async_channel::Receiver<HostClientEvent>,
}

impl Wire {
    // With no other readers, spare duplex capacity and no cooperative yield,
    // poll through all ready notifications BEFORE inserting the FIFO marker.
    // A Ping alone can win select! against a ready clipboard notification.
    fn pump(&mut self) {
        assert!(self.session.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    }

    fn exchange(&mut self, frames: impl IntoIterator<Item = MessageBody>) -> Vec<MessageBody> {
        shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                for frame in frames {
                    write_message(&mut self.peer, &WireMessage::v1(frame)).await.unwrap();
                }
                self.pump();
                self.marker += 1;
                let ping = Ping { seq: self.marker, sent_at_ms: 0 };
                write_message(&mut self.peer, &WireMessage::v1(MessageBody::Ping(ping))).await.unwrap();
                self.pump();
                let mut seen = Vec::new();
                loop {
                    // A Host operation can finish asynchronously (including
                    // opening the desktop). Keep polling it until the barrier.
                    let message = tokio::select! {
                        result = read_message(&mut self.peer) => result.unwrap().unwrap(),
                        _ = &mut self.session => panic!("Host closed before the barrier"),
                    };
                    match message.body {
                        MessageBody::Pong(p) if p.seq == self.marker => return seen,
                        other => seen.push(other),
                    }
                }
            }).await.unwrap()
        })
    }

    fn flush(&mut self, c: &AppController) -> Vec<MessageBody> {
        let frames = c.host_client.memory_sent();
        let seen = self.exchange(frames.clone());
        assert!(seen.iter().all(|f| matches!(f, MessageBody::VideoStreamStatus(s)
            if s.reason.as_deref() == Some("stopped_by_client"))), "{seen:?}");
        frames
    }

    fn hide(&mut self, c: &mut AppController) {
        c.set_session_window_focused(false);
        c.set_session_visible(false);
        let frames = self.flush(c);
        assert!(frames.iter().any(|f| matches!(f, MessageBody::ControlState(s)
            if !s.active && s.reason == "awaiting_picture")));
        assert!(frames.iter().any(|f| matches!(f, MessageBody::StopStream(_))));
        assert!(c.input_controller.has_control() && !c.input_controller.is_forwarding_active());
    }

    fn toggle(&mut self, c: &mut AppController, enabled: bool) {
        c.set_clipboard_sync("host", enabled);
        assert_eq!(self.flush(c), [MessageBody::ClipboardToggle(ClipboardToggle { enabled })]);
        if enabled {
            self.wait_for_grant();
        }
    }

    fn wait_for_grant(&mut self) {
        shared_runtime().block_on(crate::ui::controller::tests::wait_for_clipboard_grant(
            &self.host.runtime, &mut self.session,
        ));
        assert!(self.exchange([]).is_empty(), "reopening replayed an old copy");
    }

    fn saved_on_host(&self) -> bool {
        let state = self.host.runtime.store.load_state().unwrap();
        assert!(state.control_enabled && !state.clipboard_blocked);
        state.paired_clients[0].clipboard_enabled
    }

    #[track_caller]
    fn assert_withdrawn(&self) {
        // The FIFO barrier proves delivery. Revocation must already be effective,
        // but the Host saves it on a separate task, even after the session closes.
        shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                assert!(!self.host.runtime.state.lock().await.paired_clients[0].clipboard_enabled);
                let mut poll = tokio::time::interval(Duration::from_millis(5));
                loop {
                    poll.tick().await;
                    if !self.saved_on_host() { break; }
                }
            }).await.expect("Host did not persist the device withdrawal");
        });
    }

    fn event(&self, c: &AppController, frame: MessageBody) -> HostClientEvent {
        c.host_client.memory_receive(frame);
        self.events.try_recv().unwrap()
    }

    fn download(&mut self, text: &str) -> ClipboardUpdate {
        self.host.desktop.simulate_local_clipboard_copy(text);
        let seen = self.exchange([]);
        let [MessageBody::ClipboardUpdate(update)] = &seen[..] else { panic!("{seen:?}") };
        assert_eq!(update.text, text);
        update.clone()
    }

    fn works(&mut self, c: &mut AppController, down: &str, up: &str) {
        c.on_periodic_tick(1);
        assert!(c.host_client.memory_sent().is_empty(), "replayed an earlier local copy");
        let update = self.download(down);
        c.text_event(self.event(c, MessageBody::ClipboardUpdate(update.clone())));
        let replies = self.flush(c);
        assert!(matches!(&replies[..], [MessageBody::ClipboardAck(a)] if a.applied
            && a.update_id == update.update_id && Some(a.host_seq) == update.host_seq), "{replies:?}");
        assert_eq!(self.local.text().as_deref(), Some(down));

        self.local.copy(Some(up), None);
        c.on_periodic_tick(1);
        let sent = c.host_client.memory_sent();
        let [MessageBody::ClipboardUpdate(copy)] = &sent[..] else { panic!("{sent:?}") };
        assert_eq!(copy.text, up);
        let replies = self.exchange(sent.clone());
        assert!(matches!(&replies[..], [MessageBody::ClipboardAck(a)]
            if a.applied && a.update_id == copy.update_id), "{replies:?}");
        assert_eq!(self.host.text().as_deref(), Some(up));
        c.text_event(self.event(c, replies.into_iter().next().unwrap()));
        assert!(!c.clipboard_controller.unconfirmed());
    }

    fn denied(&mut self, c: &mut AppController) -> HostClientEvent {
        self.host.desktop.simulate_local_clipboard_copy("private on host");
        let down = self.exchange([]);
        self.local.copy(Some("private on client"), None);
        c.on_periodic_tick(1);
        let up = c.host_client.memory_sent();
        // Probe both endpoints independently even if the other sender is silent.
        let probe = |source: &str, seq| MessageBody::ClipboardUpdate(ClipboardUpdate {
            source_device_id: source.into(), text: "blocked".into(),
            update_id: "probe".into(), host_seq: seq,
        });
        let replies = self.exchange([probe("client", None)]);
        let event = self.event(c, probe("host", Some(100)));
        c.text_event(event.clone());
        assert!(down.is_empty() && up.is_empty(), "down={down:?} up={up:?}");
        assert!(matches!(&replies[..], [MessageBody::ClipboardAck(a)] if !a.applied
            && a.update_id == "probe" && a.reason.as_deref() == Some("clipboard_sync_disabled")));
        assert!(matches!(&event, HostClientEvent::ClipboardUpdate(_, stamp, _) if stamp.text_generation.is_none()));
        assert!(c.host_client.memory_sent().is_empty());
        assert_eq!(self.local.text().as_deref(), Some("private on client"));
        assert_eq!(self.host.text().as_deref(), Some("private on host"));
        assert!(!c.access.lease.permitted());
        event
    }
}

fn controlled(run: impl FnOnce(&mut AppController, &mut Wire)) {
    controlled_in(|c, w, _| run(c, w));
}

fn controlled_in(run: impl FnOnce(&mut AppController, &mut Wire, &mut gpui_kit::Context<'_, AppController>)) {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
    assert!(std::env::var_os(crate::platform::PROFILE_VAR).is_some_and(|p| !p.is_empty()));
    // Dropping the Host session schedules slot cleanup, including on panic.
    let _runtime = shared_runtime().enter();
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let controller = app.new(|cx| AppController::new(None, None, cx));
    controller.update(&mut app, |c, cx| {
        assert!(c.video_devices.is_empty() && c.current_frame.is_none());
        let mut host = Host::new();
        let rt = Arc::get_mut(&mut host.runtime).unwrap();
        rt.video_stream_provider = None;
        rt.audio_stream_provider = None;
        rt.scene_source = None;
        rt.gamepad_source = None;
        let (peer, server) = tokio::io::duplex(64 * 1024);
        let session = Box::pin(tokio::task::unconstrained(handle_connection(server, host.runtime.clone())));
        let (client, events) = HostSessionClient::memory_text_session(Some(1));
        let mut w = Wire { host, peer, session, marker: 0, epoch: 1, local: Fake::default(), events };
        let hello = Hello {
            client_id: "client".into(), client_name: "client".into(), auth_token: "token".into(),
            capabilities: Capabilities { control_state: true, text_control_epoch: Some(0), clipboard_policy: Some(0), ..Default::default() },
            session: None,
        };
        assert!(matches!(&w.exchange([MessageBody::Hello(hello)])[..], [MessageBody::Welcome(s)]
            if s.clipboard_enabled && s.control_enabled && s.capabilities.clipboard_policy == Some(1)
                && s.capabilities.text_control_epoch == Some(w.epoch)));
        client.memory_welcome(true, Some(w.epoch));
        c.access.observed_control = Some((1, w.epoch));

        let dir = tempfile::tempdir().unwrap();
        c.use_files(dir.path().join("prefs"), dir.path().join("hosts"));
        c.pair_now(PairedHostRecord {
            host_id: "host".into(), host_name: "host".into(), address: "memory".into(), port: 1,
            cert_fingerprint: "test".into(), auth_token: "token".into(),
            clipboard_enabled: true, selected_display_id: None, client_id: None,
        });
        c.prefs.initialize_profiles(&c.store_data.hosts, Default::default());
        c.host_client = Arc::new(client);
        c.local_clipboard = Box::new(w.local.clone());
        c.clipboard_owner = ClipboardOwner::new(Some(dir.path().join("owner")));
        c.clipboard_controller = ClipboardSyncController::new("client".into(), 0);
        c.clipboard_controller.set_session_connected(true, true, 0);
        c.selected_host_id = Some("host".into());
        c.media_host_id = c.selected_host_id.clone();
        c.lifecycle.active_host_id = c.selected_host_id.clone();
        c.lifecycle.session_open = true;
        c.lifecycle.host_link = HostLink::Connected { quality: Default::default(), transport: TransportKind::Iroh };
        c.desktop_access.input = true;
        c.desktop_access.clipboard = true;
        c.host_control_enabled = true;
        c.input_controller.set_host_state(true, true);
        c.video_router = VideoSourceRouter::new(VideoSourcePreference::NetworkIroh, None, true, &[]);
        c.video_router.on_host_connected(TransportKind::Iroh, true, false, 0);
        assert!(c.network_video_active());
        c.set_session_window_focused(true);
        c.set_control_state(Mode::ViewOnly);
        w.flush(c);
        c.input_controller.set_video_signal_active(true);
        c.set_control_state(Mode::Controlling);
        assert!(matches!(&w.flush(c)[..], [MessageBody::ControlState(s)] if s.active));
        assert!(c.access.lease.permitted());
        run(c, &mut w, cx);
    });
}

#[test]
fn hidden_network_control_ends_before_a_failed_card_start() {
    controlled(|c, w| {
        w.hide(c);
        w.works(c, "covered host", "covered client");
        let old = c.access.grant.clone().unwrap();
        c.video_devices.push(VideoDeviceInfo { id: "card".into(), is_external: true, ..Default::default() });
        c.choose_source(Surface::Settings, Some("card"));
        let frames = w.flush(c);
        // Device selection is disabled in this build. Model an accepted start
        // with no frames, followed by the matching asynchronous failure.
        assert!(!c.network_video_active() && c.video_signal == VideoSignal::NoDevice);
        c.video_router.active_video_device_id = Some("card".into());
        let snapshot = |kind: &str| VideoSignalSnapshot {
            kind: kind.into(), device_id: Some("card".into()), ..Default::default()
        };
        c.apply_video_signal_snapshot(snapshot("searching"));
        assert!(matches!(c.video_signal, VideoSignal::NoSignal { .. }));
        let waiting = c.input_controller.has_control();
        c.apply_video_signal_snapshot(snapshot("error"));
        assert!(matches!(c.video_signal, VideoSignal::Error(_)));
        let blocked = w.denied(c);
        assert!(!waiting && !c.input_controller.has_control() && !old.is_live());
        assert!(frames.iter().any(|f| matches!(f, MessageBody::ControlState(s)
            if !s.active && s.reason == "signal_lost")));
        c.apply_video_signal_snapshot(snapshot("active"));
        assert!(matches!(&w.flush(c)[..], [MessageBody::ControlState(s)] if s.active && s.reason == "ready"));
        c.text_event(blocked);
        w.works(c, "recovered host", "recovered client");
    });
}

#[test]
fn sync_reopens_while_controlled_picture_is_hidden() {
    controlled(|c, w| {
        let old = c.access.grant.clone().unwrap();
        let stale = w.download("before disabling");
        let stale = w.event(c, MessageBody::ClipboardUpdate(stale));
        w.toggle(c, false);
        assert!(!old.is_live());
        w.hide(c);
        let blocked = w.denied(c);
        w.toggle(c, true);
        assert!(!c.input_controller.video_signal_active && !c.input_controller.window_focused);
        c.text_event(stale);
        c.text_event(blocked);
        assert_eq!(w.local.text().as_deref(), Some("private on client"));
        w.works(c, "reopened host", "reopened client");
        assert!(c.access.lease.permitted() && !old.is_live());
        c.set_control_state(Mode::ViewOnly);
        w.flush(c);
        c.set_control_state(Mode::Controlling);
        w.flush(c);
        w.denied(c);
    });
}

impl Wire {
    fn host_switch(&mut self, c: &mut AppController, enabled: bool) {
        shared_runtime().block_on(self.host.runtime.set_control_enabled(enabled)).unwrap();
        // Each switch must reach this very session before the next step.
        let seen = self.exchange([]);
        let reason = if enabled { "ready" } else { "host_paused" };
        if !enabled { self.epoch += 1; }
        assert_eq!(seen, [MessageBody::ControlState(ControlState {
            text_control_epoch: Some(if enabled { self.epoch } else { 0 }), active: enabled, reason: reason.into(),
        })]);
        let event = self.event(c, seen.into_iter().next().unwrap());
        assert_eq!(c.text_event(event).unwrap().active, enabled);
        assert_eq!(c.host_control_enabled, enabled);
    }

    fn deliver_hide(&mut self, frames: Vec<MessageBody>) {
        assert!(frames.iter().any(|m| matches!(m, MessageBody::ControlState(s)
            if !s.active && s.reason == "awaiting_picture")));
        assert!(!frames.iter().any(|m| matches!(m, MessageBody::ControlState(s) if s.active)));
        assert!(frames.iter().any(|m| matches!(m, MessageBody::StopStream(_))));
        let seen = self.exchange(frames);
        assert!(matches!(&seen[..], [MessageBody::VideoStreamStatus(s)]
            if s.reason.as_deref() == Some("stopped_by_client")), "{seen:?}");
    }
}

#[test]
fn late_hidden_picture_cannot_revive_revoked_text() {
    controlled(|c, w| {
        w.toggle(c, false);
        c.set_session_window_focused(false);
        c.set_session_visible(false);
        let delayed = c.host_client.memory_sent();
        assert!(c.input_controller.has_control());
        w.host_switch(c, false);
        w.host_switch(c, true);
        assert!(!c.input_controller.has_control());
        assert!(c.host_client.memory_sent().is_empty());
        w.deliver_hide(delayed);
        w.toggle(c, true);
        let saved = w.host.runtime.store.load_state().unwrap();
        assert!(saved.control_enabled && !saved.clipboard_blocked && saved.paired_clients[0].clipboard_enabled);
        // A brand new copy after all four barriers must not leave the Host.
        w.denied(c);
    });
}

#[test]
fn retaking_control_requires_a_new_picture_after_revocation() {
    controlled(|c, w| {
        let old = c.access.grant.clone().unwrap();
        let handed_off = w.download("before revocation");
        let stale = w.event(c, MessageBody::ClipboardUpdate(handed_off));
        w.hide(c);
        w.host_switch(c, false);
        w.host_switch(c, true);
        assert!(!old.is_live() && !c.input_controller.has_control());
        assert!(w.flush(c).is_empty());
        w.denied(c);
        c.set_control_state(Mode::ViewOnly);
        w.flush(c);
        c.set_control_state(Mode::Controlling);
        assert!(matches!(&w.flush(c)[..], [MessageBody::ControlState(s)]
            if !s.active && s.reason == "awaiting_picture"));
        let blocked = w.denied(c);

        // Simulate the first presented picture at the network input boundary.
        // The in-memory Host has no capture provider or media stream.
        c.set_session_window_focused(true);
        let ready = c.input_controller.set_video_signal_active(true);
        c.send_control(ready);
        assert!(matches!(&w.flush(c)[..], [MessageBody::ControlState(s)]
            if s.active && s.reason == "ready"));
        assert!(c.access.lease.permitted());
        c.text_event(stale);
        c.text_event(blocked);
        assert_eq!(w.local.text().as_deref(), Some("private on client"));
        w.works(c, "after new picture", "after new picture upload");
        assert!(w.exchange([]).is_empty() && c.host_client.memory_sent().is_empty());
    });
}

#[test]
fn a_visible_controller_confirms_again_before_text_resumes() {
    controlled(|c, w| {
        w.host_switch(c, false);
        assert!(w.flush(c).iter().all(|f| matches!(f, MessageBody::ReleaseAllInput(_))));
        w.local.copy(Some("during pause"), None);
        w.host_switch(c, true);
        assert!(c.input_controller.has_control());
        // Hold the client's new confirmation. Host permission by itself is
        // insufficient, even before a delayed inactive message can arrive.
        w.host.desktop.simulate_local_clipboard_copy("after permission only");
        let seen = w.exchange([]);
        assert!(seen.is_empty(), "{seen:?}");
        assert!(matches!(&w.flush(c)[..], [MessageBody::ControlState(s)] if s.active));
        w.works(c, "after confirmation", "fresh upload");
    });
}

fn delayed_takeover(first_resume: bool) {
    controlled(|c, w| {
        let reason = if first_resume {
            w.host_switch(c, false);
            assert!(w.flush(c).iter().all(|f| matches!(f, MessageBody::ReleaseAllInput(_))));
            w.host_switch(c, true);
            "ready"
        } else {
            c.set_control_state(Mode::ViewOnly);
            assert!(w.flush(c).iter().any(|f| matches!(f, MessageBody::ControlState(s) if !s.active)));
            c.set_control_state(Mode::Controlling);
            "user_toggle"
        };
        c.set_session_window_focused(false);
        c.set_session_visible(false);
        // The writer has taken the whole FIFO. Nothing here can be retracted
        // by clearing a local queue or cancelling a clipboard permit.
        let delayed = c.host_client.memory_sent();
        let declarations: Vec<_> = delayed.iter().filter_map(|f| match f {
            MessageBody::ControlState(s) => Some((s.active, s.reason.as_str())),
            _ => None,
        }).collect();
        assert_eq!(declarations, [(true, reason), (false, "awaiting_picture")]);
        assert!(matches!(delayed.last(), Some(MessageBody::StopStream(_))));
        w.host_switch(c, false);
        w.host_switch(c, true);
        assert!(!c.input_controller.has_control());
        assert!(c.host_client.memory_sent().is_empty());
        assert!(matches!(&w.exchange(delayed)[..], [MessageBody::VideoStreamStatus(s)]
            if s.reason.as_deref() == Some("stopped_by_client")));
        let saved = w.host.runtime.store.load_state().unwrap();
        assert!(saved.control_enabled && !saved.clipboard_blocked && saved.paired_clients[0].clipboard_enabled);
        w.denied(c);
        w.host.desktop.simulate_local_clipboard_copy("another private host copy");
        w.local.copy(Some("another private client copy"), None);
        c.on_periodic_tick(1);
        assert!(c.host_client.memory_sent().is_empty());
        assert!(w.exchange([]).is_empty());

        let ready = c.input_controller.set_video_signal_active(true);
        c.send_control(ready);
        assert!(matches!(&w.flush(c)[..], [MessageBody::ControlState(s)] if s.active && s.reason == "ready"));
        w.works(c, "new visible host", "new visible client");
        assert!(w.exchange([]).is_empty() && c.host_client.memory_sent().is_empty());
    });
}

#[test]
fn delayed_user_toggle_then_hide_cannot_confirm_a_new_permission() {
    delayed_takeover(false);
}

#[test]
fn delayed_ready_then_hide_cannot_confirm_a_second_resume() {
    delayed_takeover(true);
}

#[test]
fn a_backlogged_resume_cannot_borrow_the_readers_newer_epoch() {
    controlled(|c, w| {
        let old = c.access.grant.clone().unwrap();
        // Do not poll the session until both complete cycles have committed.
        for enabled in [false, true, false, true] {
            shared_runtime().block_on(w.host.runtime.set_control_enabled(enabled)).unwrap();
        }
        let frames = w.exchange([]);
        let mut events = Vec::new();
        assert_eq!(frames.len(), 4);
        for (frame, n) in frames.into_iter().zip([0, 2, 0, 3]) {
            assert!(matches!(&frame, MessageBody::ControlState(s)
                if s.active == (n != 0) && s.text_control_epoch == Some(n)));
            events.push(w.event(c, frame));
        }
        assert!(!old.is_live());
        let mut events = events.into_iter();
        assert!(!c.text_event(events.next().unwrap()).unwrap().active);
        assert!(w.flush(c).iter().all(|f| matches!(f, MessageBody::ReleaseAllInput(_))));
        assert!(c.text_event(events.next().unwrap()).unwrap().active);
        let stale = w.flush(c);
        assert!(matches!(&stale[..], [MessageBody::ControlState(s)]
            if s.active && s.reason == "ready" && s.text_control_epoch.is_none()));
        w.denied(c);
        assert!(!c.text_event(events.next().unwrap()).unwrap().active);
        w.flush(c);
        // The UI has consumed the last pause, but NOT the last permission.
        let user = c.input_controller.set_user_control_enabled(true);
        c.send_control(user);
        assert!(matches!(&w.flush(c)[..], [MessageBody::ControlState(s)]
            if s.active && s.text_control_epoch.is_none()));
        w.denied(c);
        assert!(c.text_event(events.next().unwrap()).unwrap().active);
        let confirmed = c.host_client.memory_sent();
        assert!(matches!(&confirmed[..], [MessageBody::ControlState(s)]
            if s.active && s.text_control_epoch == Some(3)));
        w.host.desktop.simulate_local_clipboard_copy("before confirmation");
        assert!(w.exchange([]).is_empty());
        assert!(w.exchange(confirmed).is_empty());
        w.works(c, "after the second permission", "after the second confirmation");
    });
}

#[test]
fn a_dropped_resume_needs_a_successfully_queued_visible_retry() {
    controlled(|c, w| {
        w.host_switch(c, false);
        w.flush(c);
        let ping = WireMessage::v1(MessageBody::Ping(Ping { seq: 11, sent_at_ms: 0 }));
        c.host_client.send_batch(vec![ping; deskpane_protocol::MAX_OUTBOUND_QUEUE_LEN]);
        w.host_switch(c, true);
        // The window confirms by itself only once. Without a place for that,
        // the connection ends instead of going on in silence.
        assert!(c.host_client.memory_sent().is_empty(), "went on without control");
        w.denied(c);
        // A click can no longer repair this connection.
        let user = c.input_controller.set_user_control_enabled(true);
        assert!(!user.is_empty());
        c.send_control(user);
        assert!(c.host_client.memory_sent().is_empty());
        w.denied(c);
    });
    // The retry belongs to a new connection, with the real client.
    connection::a_retry_after_a_refused_resume_restores_control();
}

mod queue;
mod connection;
