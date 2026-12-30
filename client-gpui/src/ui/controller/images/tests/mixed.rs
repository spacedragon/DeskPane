//! Only the remote peer is scripted. The client negotiates for real, hears
//! every notice in order on its own stream, and polls a counting stand-in
//! clipboard through the window controller. No window, socket or native board.
use super::*;
use crate::bridge::{BridgeEvent, NativeBridge, RawKeyEvent};
use crate::model::state::HostLink;
use crate::transport::client::{shared_runtime, shutdown::Pipe};
use crate::ui::controller::{AppController, TextEvents};
use deskpane_i18n as tr;
use deskpane_protocol::{
    Capabilities, ClipboardAck, ClipboardUpdate, FileClipboardAck, InputEvent, KeyCode, Welcome, read_message,
    write_message,
};
use gpui_kit::{AppContext, TestAppContext};
use tokio::io::DuplexStream;

/// What the Welcome says. Without `epoch` it is from an older Host.
#[derive(Debug, Clone, Copy)]
struct Terms {
    enabled: bool,
    policy: Option<u64>,
    epoch: Option<u64>,
    files: bool,
}

struct Desk {
    local: Fake,
    dir: tempfile::TempDir,
    events: async_channel::Receiver<HostClientEvent>,
    peers: async_channel::Receiver<DuplexStream>,
}

struct Peer {
    stream: DuplexStream,
    events: async_channel::Receiver<HostClientEvent>,
    /// Changes of control and sync that reached this peer.
    revision: u64,
}

fn ack(id: &str) -> MessageBody {
    MessageBody::ClipboardAck(ClipboardAck {
        update_id: id.into(), host_seq: 0, applied: true, reason: None,
    })
}

fn from_host(seq: u64) -> MessageBody {
    MessageBody::ClipboardUpdate(ClipboardUpdate {
        text: format!("host {seq}"), host_seq: Some(seq), update_id: format!("down {seq}"),
        source_device_id: "host".into(),
    })
}

pub(super) fn reads(local: &Fake) -> usize {
    local.board().reads
}

/// The modifier and the key of each shortcut that pastes.
pub(super) const SHORTCUTS: [(KeyCode, KeyCode); 3] = [
    (KeyCode::ControlLeft, KeyCode::KeyV),
    (KeyCode::MetaLeft, KeyCode::KeyV),
    (KeyCode::ShiftLeft, KeyCode::Insert),
];

/// Pressed, held for a moment and let go, as the platform reports it.
pub(super) fn press(c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>, (modifier, key): (KeyCode, KeyCode)) {
    for (key, pressed, is_repeat) in [
        (modifier, true, false), (key, true, false), (key, true, true), (key, false, false), (modifier, false, false),
    ] {
        c.handle_bridge_event(BridgeEvent::RawKey(RawKeyEvent {
            captured: Instant::now(), key, pressed, is_repeat, modifier_bits: 0,
        }), cx);
    }
}

fn shortcut(c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>) {
    press(c, cx, SHORTCUTS[0]);
}

/// How often V or Insert was pressed. Nothing but keys may have left, and all
/// of them were let go again.
#[track_caller]
pub(super) fn pastes(frames: &[MessageBody]) -> usize {
    let (mut down, mut count) = (Vec::new(), 0);
    for frame in frames {
        let MessageBody::InputEvent(e) = frame else { panic!("{frames:?}") };
        let InputEvent::Key { key, pressed, repeat, .. } = e.event else { panic!("{frames:?}") };
        if !pressed {
            assert!(down.contains(&key), "{key:?} was not down: {frames:?}");
            down.retain(|k| *k != key);
        } else if !repeat {
            assert!(!down.contains(&key), "{key:?} was down: {frames:?}");
            down.push(key);
            count += usize::from(matches!(key, KeyCode::KeyV | KeyCode::Insert));
        }
    }
    assert!(down.is_empty(), "{down:?} stayed down: {frames:?}");
    count
}

impl Peer {
    async fn open(c: &mut AppController, desk: &Desk, terms: Terms) -> Self {
        let Terms { enabled, policy, epoch, files } = terms;
        c.host_client.connect(PairedHostRecord {
            host_id: "host".into(), host_name: "host".into(), address: "pipe".into(), port: 1,
            cert_fingerprint: "test".into(), auth_token: "test".into(),
            clipboard_enabled: true, selected_display_id: None, client_id: None,
        }, "client".into(), "client".into());
        let mut p = Self { stream: desk.peers.recv().await.unwrap(), events: desk.events.clone(), revision: 0 };
        let MessageBody::Hello(hello) = p.next().await else { panic!("no Hello") };
        let caps = hello.capabilities;
        assert!(caps.clipboard_text && caps.clipboard_image && caps.file_clipboard_state && caps.control_state);
        assert_eq!((caps.clipboard_policy, caps.text_control_epoch), (Some(0), Some(0)));
        p.send(MessageBody::Welcome(Welcome {
            session_id: "stream".into(), host_id: "host".into(), host_name: "host".into(),
            capabilities: Capabilities {
                file_clipboard: files, file_clipboard_state: files, clipboard_image: policy.is_some(),
                clipboard_policy: policy, text_control_epoch: epoch, ..Default::default()
            },
            control_enabled: enabled, clipboard_enabled: true, selected_display: None, displays: vec![],
            route_ticket: None, heartbeat_interval_ms: 60000, heartbeat_timeout_ms: 120000,
            file_transfer: None, terminal: None, app_catalog: None, remote_app: None,
        })).await;
        assert!(matches!(p.next().await, MessageBody::Ping(_)));
        assert!(matches!(p.event().await, HostClientEvent::Connecting { .. }));
        let HostClientEvent::Connected { session_id, welcome, .. } = p.event().await else { panic!("not connected") };
        assert!(c.host_client.is_current_session(session_id));

        // As the controller applies a Welcome, with a picture already shown.
        c.host_control_enabled = welcome.control_enabled;
        c.clipboard_controller.set_session_connected(true, true, desk.local.count());
        c.file_clipboard_controller.reset();
        c.input_controller.set_window_focused(true);
        c.input_controller.set_video_signal_active(true);
        c.input_controller.set_host_state(true, welcome.control_enabled);
        c.access.observed_control = welcome.capabilities.text_control_epoch
            .filter(|&n| welcome.control_enabled && n != 0).map(|n| (session_id, n));
        let msgs = c.input_controller.set_user_control_enabled(true);
        c.send_control(msgs);
        let confirmed = epoch.filter(|&n| n != 0 && policy.is_some());
        let frames = p.drain(c).await;
        assert!(matches!(&frames[..], [MessageBody::ControlState(s)]
            if s.active && s.text_control_epoch == confirmed), "{frames:?}");
        p
    }

    async fn send(&mut self, body: MessageBody) {
        write_message(&mut self.stream, &WireMessage::v1(body)).await.unwrap();
    }

    async fn next(&mut self) -> MessageBody {
        let body = read_message(&mut self.stream).await.unwrap().expect("the client closed the stream").body;
        self.revision += u64::from(matches!(body, MessageBody::ControlState(_) | MessageBody::ClipboardToggle(_)));
        body
    }

    /// The reader has processed everything up to this. The controller has not
    /// seen it before the test hands it over.
    async fn event(&self) -> HostClientEvent {
        loop {
            match self.events.recv().await.unwrap() {
                HostClientEvent::RttUpdated { .. } => {}
                HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                event => return event,
            }
        }
    }

    /// Everything that was queued before. The marker shares the FIFO of texts
    /// and offers, where a Ping would overtake them.
    async fn drain(&mut self, c: &AppController) -> Vec<MessageBody> {
        c.host_client.send(WireMessage::v1(ack("end")));
        let mut frames = Vec::new();
        loop {
            let frame = self.next().await;
            if frame == ack("end") { return frames; }
            frames.push(frame);
        }
    }

    async fn notice(&mut self, active: bool, epoch: Option<u64>) -> HostClientEvent {
        self.send(MessageBody::ControlState(ControlState {
            active, text_control_epoch: epoch, reason: if active { "ready" } else { "host_paused" }.into(),
        })).await;
        self.event().await
    }

    /// The Host ends or returns control, and the controller hears of it.
    async fn control(&mut self, c: &mut AppController, active: bool, epoch: Option<u64>) {
        let event = self.notice(active, epoch).await;
        assert_eq!(c.text_event(event).unwrap().active, active);
        let frames = self.drain(c).await;
        if active {
            assert!(matches!(&frames[..], [MessageBody::ControlState(s)]
                if s.active && s.text_control_epoch == epoch), "{frames:?}");
        } else {
            assert!(frames.iter().all(|f| matches!(f, MessageBody::ReleaseAllInput(_))), "{frames:?}");
            assert!(!c.access.lease.permitted());
        }
    }

    /// Nothing from before is sent. Then one new copy in each direction, and
    /// each is read or written exactly once.
    async fn text_works(
        &mut self, c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>, local: &Fake, seq: u64,
    ) {
        assert!(c.access.lease.permitted());
        let before = reads(local);
        c.on_periodic_tick(1);
        let frames = self.drain(c).await;
        assert!(frames.is_empty(), "replayed an earlier copy: {frames:?}");
        assert_eq!(reads(local), before, "read an earlier copy");
        local.copy(Some("fresh"), None);
        c.on_periodic_tick(1);
        let frames = self.drain(c).await;
        let [MessageBody::ClipboardUpdate(copy)] = &frames[..] else { panic!("{frames:?}") };
        assert_eq!((copy.text.as_str(), reads(local)), ("fresh", before + 1));
        self.send(ack(&copy.update_id)).await;
        c.text_event(self.event().await);
        assert!(!c.clipboard_controller.unconfirmed());
        self.send(from_host(seq)).await;
        c.text_event(self.event().await);
        assert_eq!(local.text(), Some(format!("host {seq}")));
        let frames = self.drain(c).await;
        assert!(matches!(&frames[..], [MessageBody::ClipboardAck(a)]
            if a.applied && a.update_id == format!("down {seq}") && a.host_seq == seq), "{frames:?}");
        shortcut(c, cx);
        assert_eq!(pastes(&self.drain(c).await), 1);
        assert_eq!(reads(local), before + 1);
    }

    /// The first paste after a new copy only explains itself. The next one of
    /// the same copy takes what the Host has.
    async fn holds_up_one_paste(
        &mut self, c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>, keys: (KeyCode, KeyCode),
    ) {
        c.session_toast = None;
        press(c, cx, keys);
        assert_eq!(pastes(&self.drain(c).await), 0, "{keys:?} pasted something older");
        let toast = c.session_toast.take().expect("a paste was held up without a word");
        assert_eq!(toast.message, tr::paste_text_stopped());
        self.pastes_at_once(c, cx, keys).await;
    }

    async fn pastes_at_once(
        &mut self, c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>, keys: (KeyCode, KeyCode),
    ) {
        for _ in 0..2 {
            press(c, cx, keys);
            assert_eq!(pastes(&self.drain(c).await), 1, "{keys:?} did not paste");
            assert!(c.session_toast.is_none());
        }
    }

    /// The Host takes copied files, if it said that it knows them.
    async fn takes_files(&mut self, c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>) {
        self.send(MessageBody::FileClipboardState { revision: self.revision, enabled: true }).await;
        let event = self.event().await;
        assert!(matches!(&event, HostClientEvent::FileClipboardState(_, Some(_))));
        c.handle_host_event(event, cx);
    }

    /// The Host answers the offer of files with this id.
    async fn answers_files(
        &mut self, c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>, id: &str, applied: bool,
    ) {
        self.send(MessageBody::FileClipboardAck(FileClipboardAck {
            update_id: id.into(), host_seq: 0, applied, reason: None,
        })).await;
        let event = self.event().await;
        assert!(matches!(event, HostClientEvent::FileClipboardAck(..)));
        c.handle_host_event(event, cx);
    }

    /// The Host says that it takes images. A shortcut waits until it is known.
    async fn takes_images(&mut self, c: &mut AppController) {
        self.send(MessageBody::ClipboardImageState { revision: self.revision, enabled: true }).await;
        // The reader tells nobody, so follow it with something that it queues.
        self.send(from_host(100)).await;
        let event = self.event().await;
        assert!(matches!(event, HostClientEvent::ClipboardUpdate(..)));
        assert!(c.text_event(event).is_none());
    }

    /// Control returns, and with it whatever the Host shares besides text.
    async fn resumes(&mut self, c: &mut AppController, terms: Terms) {
        self.control(c, true, None).await;
        if terms.policy.is_some() { self.takes_images(c).await; }
    }

    /// The connection ends, and another one starts over.
    async fn reopen(self, c: &mut AppController, desk: &Desk, terms: Terms) -> Self {
        c.host_client.disconnect();
        c.clipboard_controller.set_session_connected(false, false, 0);
        c.input_controller.set_host_state(false, false);
        c.sync_clipboard_access();
        c.session_toast = None;
        Self::open(c, desk, Terms { enabled: true, epoch: None, ..terms }).await
    }

    /// A new copy stays unread here, and one of the Host changes nothing.
    async fn text_is_locked(&mut self, c: &mut AppController, local: &Fake) {
        let before = reads(local);
        local.copy(Some("private"), None);
        for _ in 0..3 { c.on_periodic_tick(1); }
        assert_eq!(reads(local), before, "the poll read text that cannot leave");
        let frames = self.drain(c).await;
        assert!(frames.is_empty(), "{frames:?}");
        assert!(!c.clipboard_controller.unconfirmed());

        // An old Host may still send its own. The reader queues it without a
        // text permission, and the controller drops it without an answer.
        let count = local.count();
        self.send(from_host(100)).await;
        let event = self.event().await;
        assert!(matches!(&event, HostClientEvent::ClipboardUpdate(_, stamp, _) if stamp.text_generation.is_none()));
        assert!(c.text_event(event).is_none());
        assert_eq!((local.count(), local.text().as_deref()), (count, Some("private")));
        let frames = self.drain(c).await;
        assert!(frames.is_empty(), "{frames:?}");
        assert_eq!(reads(local), before);
    }

    async fn toggle(&mut self, c: &mut AppController, local: &Fake, enabled: bool) {
        let msg = c.clipboard_controller.set_enabled(enabled, local.count());
        c.send_control(msg.into_iter().collect());
        c.file_clipboard_controller.reset();
        assert_eq!(self.drain(c).await, [MessageBody::ClipboardToggle(ClipboardToggle { enabled })]);
        assert_eq!(c.access.lease.permitted(), enabled);
    }

    async fn host_policy(
        &mut self, c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>, generation: u64,
    ) {
        self.send(MessageBody::ClipboardPolicy { generation }).await;
        let event = self.event().await;
        assert!(matches!(&event, HostClientEvent::ClipboardPolicyChanged(_)));
        c.handle_host_event(event, cx);
        assert_eq!(self.drain(c).await, [MessageBody::ClipboardPolicy { generation }]);
        assert_eq!(c.access.lease.permitted(), generation != 0);
    }
}

/// Runs `$steps` for one connection after another, with a limit for each.
fn exchange(
    terms: impl IntoIterator<Item = Terms>,
    steps: impl AsyncFn(&mut AppController, &mut gpui_kit::Context<'_, AppController>, &Desk, Terms),
) {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
    assert!(std::env::var_os(crate::platform::PROFILE_VAR).is_some_and(|p| !p.is_empty()));
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    for terms in terms {
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        client.set_local_images(true);
        let desk = Desk { local: Fake::default(), dir: tempfile::tempdir().unwrap(), events, peers };
        let controller = app.new(|cx| AppController::new(None, None, cx));
        controller.update(&mut app, |c, cx| {
            assert!(c.video_devices.is_empty() && c.current_frame.is_none());
            c.host_client = Arc::new(client);
            c.local_clipboard = Box::new(desk.local.clone());
            c.clipboard_owner = ClipboardOwner::new(Some(desk.dir.path().join("owner")));
            c.clipboard_controller = ClipboardSyncController::new("client".into(), 0);
            c.media_host_id = Some("host".into());
            c.lifecycle.host_link = HostLink::Connected { quality: Default::default(), transport: TransportKind::Lan };
            c.desktop_access.input = true;
            c.desktop_access.clipboard = true;
            shared_runtime().block_on(async {
                tokio::time::timeout(Duration::from_secs(10), steps(&mut *c, &mut *cx, &desk, terms))
                    .await.unwrap_or_else(|_| panic!("stalled under {terms:?}"));
            });
            c.host_client.disconnect();
        });
    }
}

const OLD_HOST: Terms = Terms { enabled: true, policy: Some(1), epoch: None, files: true };

#[test]
fn a_locked_old_host_gets_images_and_files_while_text_stays_unread() {
    exchange([
        OLD_HOST,
        // Control is not allowed yet.
        Terms { enabled: false, ..OLD_HOST },
        // Before Hosts reported their clipboard policy, and so without images.
        Terms { policy: None, ..OLD_HOST },
        // An epoch without the policy it needs is no negotiation.
        Terms { policy: None, epoch: Some(1), ..OLD_HOST },
    ], async |c, cx, desk, terms| {
        let local = &desk.local;
        let mut p = Peer::open(c, desk, terms).await;
        if terms.epoch.is_none() {
            if terms.enabled {
                p.text_works(c, cx, local, 1).await;
                let old = c.access.grant.clone().unwrap();
                p.control(c, false, None).await;
                assert!(!old.is_live());
            }
            let before = reads(local);
            local.copy(Some("while paused"), None);
            c.on_periodic_tick(1);
            p.control(c, true, None).await;
            c.on_periodic_tick(1);
            assert!(p.drain(c).await.is_empty());
            assert_eq!(reads(local), before);
        }
        // The lease is there for images and files.
        assert!(c.input_controller.has_control() && c.access.lease.permitted());
        p.text_is_locked(c, local).await;
        let before = reads(local);

        // An image copied and pasted before the Host has said that it takes any.
        if terms.policy.is_some() {
            local.copy(None, Some(Ok(picture(17))));
            shortcut(c, cx);
            assert!(c.input_controller.paste_waiting_since().is_some());
            assert_eq!(pastes(&p.drain(c).await), 0);
            p.send(MessageBody::ClipboardImageState { revision: p.revision, enabled: true }).await;
        }
        p.takes_files(c, cx).await;
        if terms.policy.is_some() {
            c.settle_paste();
            let MessageBody::ClipboardImageOffer(offer) = p.next().await else { panic!("no image") };
            assert_eq!((offer.width, offer.height), (32, 8));
            p.send(MessageBody::ClipboardImageAck(ClipboardImageAck {
                update_id: offer.update_id, host_seq: 2, stage: ClipboardImageStage::Applied, reason: None,
            })).await;
            c.handle_host_event(p.event().await, cx);
            assert_eq!(pastes(&p.drain(c).await), 1, "the image was pasted once");
        }
        let file = desk.dir.path().join("synthetic.txt");
        std::fs::write(&file, b"abc").unwrap();
        local.copy_files(&[file]);
        c.on_periodic_tick(1);
        let frames = p.drain(c).await;
        assert!(matches!(&frames[..], [MessageBody::FileClipboardUpdate(f)]
            if f.items.len() == 1 && f.items[0].name == "synthetic.txt" && f.total_bytes == 3), "{frames:?}");

        // The shortcut comes before the next poll.
        local.copy(Some("private before a shortcut"), None);
        p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;
        assert_eq!(reads(local), before, "the shortcut read text that cannot leave");

        // Neither switch unlocks text on this connection.
        p.toggle(c, local, false).await;
        local.copy(Some("while sync is off"), None);
        c.on_periodic_tick(1);
        p.toggle(c, local, true).await;
        p.text_is_locked(c, local).await;
        if terms.policy.is_some() {
            p.host_policy(c, cx, 0).await;
            local.copy(Some("while the Host shares nothing"), None);
            c.on_periodic_tick(1);
            p.host_policy(c, cx, 2).await;
            p.text_is_locked(c, local).await;
        }
        assert_eq!(reads(local), before);

        // A new connection starts over. It sends nothing from before, and a
        // paste does not insert what is older than the copy the Host missed.
        let mut again = p.reopen(c, desk, terms).await;
        shortcut(c, cx);
        assert_eq!(pastes(&again.drain(c).await), 0);
        assert_eq!(reads(local), before);
        again.text_works(c, cx, local, 1).await;
    });
}

/// A copy that cannot leave must not go unnoticed, or the shortcut inserts
/// something older. It must not take pasting away from the user either.
#[test]
fn new_text_behind_a_lock_holds_up_one_paste_for_each_shortcut() {
    exchange([
        OLD_HOST,
        Terms { enabled: false, ..OLD_HOST },
        Terms { policy: None, ..OLD_HOST },
        // Such a Host shares nothing but text. The session gives the
        // clipboard up with it, and only the change count is left.
        Terms { policy: None, files: false, ..OLD_HOST },
        Terms { enabled: false, policy: None, files: false, ..OLD_HOST },
    ], async |c, cx, desk, terms| {
        let local = &desk.local;
        // A stream that closes before the client hung up reports an outage.
        let mut ended = Vec::new();
        for (index, keys) in SHORTCUTS.into_iter().enumerate() {
            let mut p = if index == 0 { Peer::open(c, desk, terms).await } else {
                c.host_client.disconnect();
                c.clipboard_controller = ClipboardSyncController::new("client".into(), local.count());
                c.input_controller.set_host_state(false, false);
                c.sync_clipboard_access();
                Peer::open(c, desk, terms).await
            };
            c.session_toast = None;
            if terms.enabled {
                p.text_works(c, cx, local, 1).await;
                p.control(c, false, None).await;
            }
            p.resumes(c, terms).await;
            assert_eq!(c.access.lease.permitted(), terms.files);
            let before = reads(local);

            // Nothing was copied since. The Host has the newest there is.
            p.pastes_at_once(c, cx, keys).await;
            // Before and after the poll that notices the copy.
            for polled in [false, true, true] {
                local.copy(Some("private"), None);
                if polled { c.on_periodic_tick(1); }
                p.holds_up_one_paste(c, cx, keys).await;
                c.on_periodic_tick(1);
                p.pastes_at_once(c, cx, keys).await;
            }
            // Copied while the Host allowed no control at all.
            p.control(c, false, None).await;
            p.resumes(c, terms).await;
            p.pastes_at_once(c, cx, keys).await;
            p.control(c, false, None).await;
            local.copy(Some("while paused"), None);
            c.on_periodic_tick(1);
            p.resumes(c, terms).await;
            p.holds_up_one_paste(c, cx, keys).await;
            assert_eq!(reads(local), before, "read text that cannot leave");
            ended.push(p);
        }
    });
}

/// What does reach the Host holds up nothing, and is not asked about again on
/// the next connection.
#[test]
fn images_and_files_behind_a_text_lock_are_pasted_at_once() {
    exchange([OLD_HOST], async |c, cx, desk, terms| {
        let local = &desk.local;
        let mut p = Peer::open(c, desk, terms).await;
        p.text_works(c, cx, local, 1).await;
        p.control(c, false, None).await;
        p.resumes(c, terms).await;
        c.session_toast = None;
        let before = reads(local);
        let file = desk.dir.path().join("synthetic.txt");
        std::fs::write(&file, b"abc").unwrap();

        // The Host does not take files yet, so it does not have these.
        local.copy_files(std::slice::from_ref(&file));
        p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;
        p.takes_files(c, cx).await;

        for keys in SHORTCUTS {
            local.copy(Some("private"), None);
            p.holds_up_one_paste(c, cx, keys).await;

            // Before the poll. The shortcut itself offers them.
            local.copy_files(std::slice::from_ref(&file));
            press(c, cx, keys);
            let (offers, input): (Vec<_>, Vec<_>) = p.drain(c).await.into_iter()
                .partition(|f| matches!(f, MessageBody::FileClipboardUpdate(_)));
            assert_eq!((offers.len(), pastes(&input)), (1, 1));
            assert!(c.session_toast.is_none());

            // The image waits for its own answer, and is then pasted once.
            local.copy(Some("private"), None);
            c.on_periodic_tick(1);
            local.copy(None, Some(Ok(picture(17))));
            press(c, cx, keys);
            let mut frames = p.drain(c).await;
            assert!(c.input_controller.paste_waiting_since().is_some());
            let offer = loop {
                if let Some(at) = frames.iter().position(|f| matches!(f, MessageBody::ClipboardImageOffer(_))) {
                    let MessageBody::ClipboardImageOffer(offer) = frames.remove(at) else { unreachable!() };
                    break offer;
                }
                frames.push(p.next().await);
            };
            assert_eq!(pastes(&frames), 0);
            p.send(MessageBody::ClipboardImageAck(ClipboardImageAck {
                update_id: offer.update_id, host_seq: 0, stage: ClipboardImageStage::Applied, reason: None,
            })).await;
            c.handle_host_event(p.event().await, cx);
            assert_eq!(pastes(&p.drain(c).await), 1);
            assert!(c.session_toast.is_none());
            p.pastes_at_once(c, cx, keys).await;
        }
        assert_eq!(reads(local), before);

        // The last copy was files that the Host knows. Nothing was missed.
        local.copy_files(&[file]);
        c.on_periodic_tick(1);
        let frames = p.drain(c).await;
        let [MessageBody::FileClipboardUpdate(offer)] = &frames[..] else { panic!("{frames:?}") };
        p.answers_files(c, cx, &offer.update_id, true).await;
        let mut p = p.reopen(c, desk, terms).await;
        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
        assert_eq!(reads(local), before);
        p.text_works(c, cx, local, 1).await;
    });
}

/// The Host ends control after the controller looked at its permission and
/// before it gets to the text. Only the network has heard of it.
#[test]
fn a_pause_during_a_look_stops_the_read_on_old_and_new_hosts() {
    exchange([OLD_HOST, Terms { epoch: Some(1), ..OLD_HOST }], async |c, cx, desk, terms| {
        let local = &desk.local;
        let mut p = Peer::open(c, desk, terms).await;
        p.text_works(c, cx, local, 1).await;
        let held = c.hold_clipboard().unwrap();
        let before = reads(local);
        local.copy(Some("after the pause"), None);
        let notice = p.notice(false, terms.epoch.map(|_| 0)).await;
        assert!(!c.send_local_copy(&held));
        assert_eq!(reads(local), before, "read text after the grant ended");
        assert!(!c.clipboard_controller.unconfirmed());
        drop(held);
        assert!(!c.text_event(notice).unwrap().active);
        c.on_periodic_tick(1);
        let frames = p.drain(c).await;
        assert!(frames.iter().all(|f| matches!(f, MessageBody::ReleaseAllInput(_))), "{frames:?}");
        assert_eq!(reads(local), before);

        p.control(c, true, terms.epoch.map(|n| n + 1)).await;
        if terms.epoch.is_some() {
            p.text_works(c, cx, local, 2).await;
        } else {
            p.text_is_locked(c, local).await;
        }
    });
}

/// The same reads are allowed again as soon as both sides agreed on it.
#[test]
fn negotiated_text_resumes_on_the_same_stream_with_one_read_per_copy() {
    let new_host = Terms { epoch: Some(1), ..OLD_HOST };
    exchange([new_host, Terms { enabled: false, epoch: Some(0), ..new_host }], async |c, cx, desk, terms| {
        let local = &desk.local;
        let mut p = Peer::open(c, desk, terms).await;
        let mut epoch = 1;
        if terms.enabled {
            p.text_works(c, cx, local, 1).await;
            p.control(c, false, Some(0)).await;
            epoch += 1;
        }
        let before = reads(local);
        local.copy(Some("while paused"), None);
        c.on_periodic_tick(1);
        assert!(p.drain(c).await.is_empty());
        assert_eq!(reads(local), before);
        p.control(c, true, Some(epoch)).await;
        p.text_works(c, cx, local, 2).await;
    });
}

mod undelivered;
