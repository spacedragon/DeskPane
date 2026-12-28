//! Give the peer the earliest possible reply, including between the two
//! refreshes in send_control. Use real grants, a private claim and fake boards.
use super::*;
use crate::bridge::NativeBridge;
use crate::model::input::InputSessionController;
use crate::transport::client::{shared_runtime, shutdown::{Pipe, block_write}};
use crate::ui::controller::clipboard_access::TextEvents;
use deskpane_protocol::{ClipboardAck, ClipboardUpdate, MAX_OUTBOUND_QUEUE_LEN, Ping, read_message, write_message};
use tokio::io::DuplexStream;

fn wait<T>(future: impl Future<Output = T>) -> T {
    shared_runtime().block_on(async { tokio::time::timeout(Duration::from_secs(10), future).await.unwrap() })
}

struct Link(Pipe, Arc<Joined>);

impl HostTransport for Link {
    fn name(&self) -> &'static str { "memory" }

    fn connect<'a>(&'a self, target: &'a TransportTarget) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        if target.stream_priority.is_some() { self.1.connect(target) } else { self.0.connect(target) }
    }
}

struct Visit {
    rig: Rig,
    input: InputSessionController,
    host: Host,
    to_host: DuplexStream,
    to_client: DuplexStream,
    revision: u64,
    race: bool,
    first: Option<(bool, HostClientEvent)>,
}

impl TextEvents for Visit {
    type Hold = Held;
    fn access(&mut self) -> Access<'_> { self.rig.access() }
    fn control_sender(&self) -> (&HostSessionClient, &InputSessionController) {
        (&self.rig.client, &self.input)
    }
    fn control_inputs(&mut self) -> Option<(&mut InputSessionController, &mut bool)> { unreachable!() }
    fn refresh(&mut self) {
        if self.race { self.respond(); }
        self.rig.sync();
    }
    fn hold_for_text(&mut self, _: &ClipboardUpdate) -> Option<Held> { self.rig.hold() }
    fn text_written(&mut self) { self.rig.images.host_text_written(); }
    fn text_answered(&mut self) { self.refresh(); }
}

impl Visit {
    fn watching() -> Self {
        NativeBridge::isolate_test_process();
        assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
        let mut host = Host::new();
        let runtime = Arc::get_mut(&mut host.runtime).unwrap();
        runtime.video_stream_provider = None;
        runtime.audio_stream_provider = None;
        runtime.scene_source = None;
        runtime.gamepad_source = None;
        let joined = Arc::new(Joined {
            host: Mutex::new(host.runtime.clone()), open: watch::channel(true).0,
            pixels: AtomicUsize::new(0), cut: Mutex::default(),
        });
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Link(Pipe(tx), joined.clone())));
        client.set_local_images(true);
        client.connect(PairedHostRecord {
            host_id: "host".into(), host_name: "host".into(), address: "joined".into(), port: 1,
            cert_fingerprint: "test".into(), auth_token: "token".into(),
            clipboard_enabled: true, selected_display_id: None, client_id: None,
        }, "client".into(), "client".into());
        let (mut to_host, server) = tokio::io::duplex(64 * 1024);
        let (to_client, session, epoch) = wait(async {
            crate::transport::client::host_runtime().spawn(handle_connection(server, host.runtime.clone()));
            let mut peer = peers.recv().await.unwrap();
            let hello = read_message(&mut peer).await.unwrap().unwrap();
            write_message(&mut to_host, &hello).await.unwrap();
            let welcome = read_message(&mut to_host).await.unwrap().unwrap();
            assert!(matches!(&welcome.body, MessageBody::Welcome(w) if w.capabilities.clipboard_image));
            write_message(&mut peer, &welcome).await.unwrap();
            assert!(matches!(events.recv().await.unwrap(), HostClientEvent::Connecting { .. }));
            let HostClientEvent::Connected { session_id, welcome, .. } = events.recv().await.unwrap() else { panic!() };
            assert!(matches!(read_message(&mut peer).await.unwrap().unwrap().body, MessageBody::Ping(_)));
            // No second writer can race memory_sent's real DesktopOutbound::pop.
            // Leave the pipe full for the entire visit. The reader stays live.
            block_write(&client, &mut peer).await;
            (peer, session_id, welcome.capabilities.text_control_epoch.unwrap())
        });
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        let dir = tempfile::tempdir().unwrap();
        let rig = Rig {
            client, events, session, joined, clip, local: Fake::default(), images: Default::default(),
            files: FileClipboardController::new("client".into(), 0), access: Default::default(),
            owner: ClipboardOwner::new(Some(dir.path().join("clipboard-owner"))),
            context: String::new(),
            wanted: false, focused: true, host: "host".into(), too_large: 0, _dir: Some(dir),
        };
        let mut input = InputSessionController::default();
        input.set_host_state(true, true);
        input.set_window_focused(true);
        input.set_video_signal_active(true);
        let mut v = Self { rig, host, input, to_host, to_client, revision: 0, race: false, first: None };
        v.rig.access.observed_control = Some((session, epoch));
        v.state(false);
        v.mode(false);
        v.flush(false);
        assert!(v.rig.owner.claim().is_none() && !v.rig.access.lease.permitted());
        assert!(v.rig.client.grant_clipboard_text().is_none());
        v
    }

    fn change(&mut self, messages: Vec<WireMessage>) {
        self.rig.wanted = self.input.has_control();
        self.rig.focused = self.input.window_focused;
        self.send_control(messages);
    }

    fn mode(&mut self, enabled: bool) {
        let messages = self.input.set_user_control_enabled(enabled);
        self.change(messages);
    }

    fn signal(&mut self, active: bool) {
        let messages = self.input.set_video_signal_active(active);
        self.change(messages);
    }

    fn queued(&self) -> Vec<MessageBody> {
        self.rig.client.memory_sent().into_iter().filter(|m| !matches!(m, MessageBody::Ping(_))).collect()
    }

    fn send(&mut self, body: MessageBody) {
        wait(write_message(&mut self.to_host, &WireMessage::v1(body))).unwrap();
    }

    fn read(&mut self) -> MessageBody { wait(read_message(&mut self.to_host)).unwrap().unwrap().body }

    fn forward(&mut self, body: MessageBody) {
        wait(write_message(&mut self.to_client, &WireMessage::v1(body))).unwrap();
    }

    fn state(&mut self, allowed: bool) {
        let state = self.read();
        assert_eq!(state, MessageBody::ClipboardImageState { revision: self.revision, enabled: allowed });
        self.forward(state);
    }

    fn flush(&mut self, active: bool) {
        let frames = self.queued();
        assert!(matches!(frames.first(), Some(MessageBody::ControlState(c)) if c.active == active), "{frames:?}");
        for frame in frames { self.send(frame); }
        self.revision += 1;
        self.state(active);
    }

    fn event(&self) -> HostClientEvent {
        loop {
            let event = wait(self.rig.events.recv()).unwrap();
            if !matches!(event, HostClientEvent::RttUpdated { .. }) { return event; }
        }
    }

    fn offer(&mut self, shade: u8) -> HostClientEvent {
        self.host.desktop.simulate_local_clipboard_image_copy(picture(shade));
        let frame = self.read();
        assert!(matches!(frame, MessageBody::ClipboardImageOffer(_)));
        self.forward(frame);
        let event = self.event();
        assert!(matches!(&event, HostClientEvent::ClipboardImageOffer(_, grant, _) if grant.is_live()));
        event
    }

    // Called before EACH ownership check, and once on return. Never wait
    // for a lease to copy: only the peer's actual State is the barrier.
    fn respond(&mut self) {
        let frames = self.queued();
        if frames.is_empty() { return; }
        assert!(matches!(&frames[..], [MessageBody::ControlState(c)] if c.active));
        let owned = self.rig.owner.claim().is_some_and(|c| c.holds()) && self.rig.access.lease.permitted();
        self.send(frames.into_iter().next().unwrap());
        self.revision += 1;
        self.state(true);
        let event = self.offer(17);
        assert!(self.first.replace((owned, event)).is_none());
    }
}

#[test]
fn first_control_reply_keeps_the_first_image() {
    let mut v = Visit::watching();
    v.rig.copy_text("private");
    v.rig.tick();
    assert!(v.queued().is_empty());
    v.race = true;
    v.mode(true);
    v.respond();
    v.race = false;
    let (owned, event) = v.first.take().unwrap();
    let HostClientEvent::ClipboardImageOffer(_, grant, offer) = &event else { panic!() };
    assert!(grant.is_live(), "the first ownership check retired the peer's current offer");
    assert!(owned, "the writer saw active before the focused session owned the board");
    let id = offer.update_id.clone();
    v.rig.handle(event);
    let ready = v.event();
    assert!(matches!(&ready, HostClientEvent::ClipboardImageReady(_, key, _) if key == &id));
    v.rig.handle(ready.clone());
    v.rig.handle(ready);
    v.rig.tick();
    assert_eq!((v.rig.local.images_written(), v.rig.joined.pixels.load(SeqCst)), (1, 1));
    v.rig.shows(17);
    let replies = v.queued();
    assert!(matches!(&replies[..], [MessageBody::ClipboardImageAck(a)]
        if a.update_id == id && a.stage == ClipboardImageStage::Applied));
    v.send(replies.into_iter().next().unwrap());

    let stale = v.offer(18);
    let HostClientEvent::ClipboardImageOffer(_, old, _) = &stale else { panic!() };
    let text = v.rig.access.grant.clone().unwrap();
    v.mode(false);
    assert!(!old.is_live() && !text.is_live());
    v.flush(false);
    v.mode(true);
    v.flush(true);
    let current = v.offer(19);
    v.rig.handle(stale);
    assert!(v.rig.images.incoming.is_none());
    v.rig.handle(current);
    v.rig.handle(v.event());
    v.rig.shows(19);
    assert_eq!((v.rig.local.images_written(), v.rig.joined.pixels.load(SeqCst)), (2, 2));
}

#[test]
fn full_control_queue_cannot_start_a_turn() {
    let mut v = Visit::watching();
    let ping = WireMessage::v1(MessageBody::Ping(Ping { seq: 99, sent_at_ms: 0 }));
    v.rig.client.send_batch(vec![ping; MAX_OUTBOUND_QUEUE_LEN]);
    v.mode(true);
    let full = v.rig.client.memory_sent();
    assert_eq!(full.len(), MAX_OUTBOUND_QUEUE_LEN);
    assert!(full.iter().all(|m| matches!(m, MessageBody::Ping(_))));
    assert!(v.rig.owner.claim().is_none() && !v.rig.access.lease.permitted());
    assert!(v.rig.client.grant_clipboard_text().is_none());
    // Even a spurious matching revision cannot make a dropped activation real.
    v.forward(MessageBody::ClipboardImageState { revision: v.revision + 1, enabled: true });
    v.forward(MessageBody::ClipboardUpdate(ClipboardUpdate {
        source_device_id: "host".into(), text: "early".into(), update_id: "early".into(), host_seq: Some(1),
    }));
    let early = v.event(); // Reader barrier after State.
    assert!(matches!(early, HostClientEvent::ClipboardUpdate(..)));
    assert!(!matches!(v.rig.client.image_access(), ImageAccess::Granted(_)));
    v.mode(true);
    assert!(v.rig.access.lease.permitted());
    v.text_event(early);
    assert!(v.rig.local.text().is_none());
    v.mode(false);
    v.rig.client.disconnect();
    v.mode(true);
    assert!(!v.rig.access.lease.permitted());
    assert!(v.rig.client.grant_clipboard_text().is_none());
}

fn denied(v: &mut Visit) {
    assert!(!v.rig.access.lease.permitted());
    assert!(v.rig.client.grant_clipboard_text().is_none());
    let before = v.host.text();
    v.send(MessageBody::ClipboardUpdate(ClipboardUpdate {
        source_device_id: "client".into(), update_id: "denied".into(), text: "private".into(), host_seq: None,
    }));
    assert!(matches!(v.read(), MessageBody::ClipboardAck(a) if !a.applied && a.update_id == "denied"
        && a.reason.as_deref() == Some("clipboard_sync_disabled")));
    assert_eq!(v.host.text(), before);
}

#[test]
fn hidden_picture_keeps_only_existing_text_control() {
    let mut v = Visit::watching();
    denied(&mut v);
    v.signal(false);
    v.flush(false);
    v.mode(true); // Still waiting for the first picture.
    v.flush(false);
    denied(&mut v);
    v.signal(true);
    v.flush(true);
    let stale = v.offer(42);
    let HostClientEvent::ClipboardImageOffer(_, image, _) = &stale else { panic!() };
    let grant = v.rig.access.grant.clone().unwrap();
    let generation = v.rig.access.lease.generation();
    let blur = v.input.set_window_focused(false);
    v.rig.client.send_batch(blur);
    for frame in v.queued() { v.send(frame); }
    v.input.hide_picture();
    for _ in 0..2 { // Stop, then request a new stream before its first picture.
        v.signal(false);
        v.flush(false);
        assert!(v.input.has_control() && !v.input.is_forwarding_active());
        assert!(grant.is_live() && v.rig.access.lease.holds(generation));
        assert!(!image.is_live());
    }
    v.rig.handle(stale);
    assert!(v.rig.images.incoming.is_none());
    v.rig.copy_text("window on top");
    v.rig.tick();
    let sent = v.queued();
    let [MessageBody::ClipboardUpdate(copy)] = &sent[..] else { panic!("{sent:?}") };
    v.send(MessageBody::ClipboardUpdate(copy.clone()));
    let ack = v.read();
    assert!(matches!(&ack, MessageBody::ClipboardAck(a) if a.applied && a.update_id == copy.update_id));
    assert_eq!(v.host.text().as_deref(), Some("window on top"));
    v.forward(ack);
    v.text_event(v.event());
    assert!(!v.rig.clip.unconfirmed());
    v.host.desktop.simulate_local_clipboard_copy("background");
    let MessageBody::ClipboardUpdate(update) = v.read() else { panic!() };
    assert_eq!(update.text, "background");
    v.forward(MessageBody::ClipboardUpdate(update.clone()));
    v.text_event(v.event());
    assert_eq!(v.rig.local.text().as_deref(), Some("background"));
    assert_eq!(v.queued(), [MessageBody::ClipboardAck(ClipboardAck {
        update_id: update.update_id, applied: true, reason: None, host_seq: update.host_seq.unwrap(),
    })]);

    v.input.picture_failed();
    v.signal(false);
    v.flush(false);
    assert!(!grant.is_live());
    denied(&mut v);
    v.signal(true);
    v.flush(true);
    v.input.hide_picture();
    v.signal(false);
    v.flush(false);
    v.mode(false);
    v.flush(false);
    denied(&mut v);
    v.signal(false);
    v.flush(false);
    denied(&mut v);
}
