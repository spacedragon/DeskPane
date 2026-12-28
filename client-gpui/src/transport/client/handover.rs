//! Another session takes the clipboard while a copy waits to leave. The user
//! interface of this one does not know yet.
use super::*;
use super::shutdown::{connect_with_epoch, text_grant};
use crate::transport::{BoxFuture, ConnectedTransport, TransportError};
use crate::model::{clipboard_owner::{ClipboardOwner, Turn}, input::InputSessionController};
use deskpane_host::{file_transfer::VideoQueuePressure, image_transfer::{receive_image, send_image}};
use deskpane_protocol::{ClipboardImageOffer, FileClipboardUpdate, framing::encode_frame};
use std::{pin::Pin, task::{Context, Poll, Waker}};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

pub(super) mod registration;
mod cleanup;

pub(super) type CleanupPause = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);

struct Sessions {
    a: ClipboardOwner,
    b: ClipboardOwner,
    _dir: tempfile::TempDir,
}

#[track_caller]
fn turn_to(owner: &mut ClipboardOwner) -> Arc<Claim> {
    assert!(!matches!(owner.check(|| true, None, false), Turn::Taken { .. }));
    focused_turn(owner)
}

/// Far more than a request lasts. It also ends the wait for a lock that is
/// never free, where no request begins and nothing can expire.
const FOCUS_POLLS: usize = 200;

#[track_caller]
fn focused_turn(owner: &mut ClipboardOwner) -> Arc<Claim> {
    focused_turn_within(owner, FOCUS_POLLS).unwrap_or_else(|why| panic!("{why}"))
}

fn focused_turn_within(owner: &mut ClipboardOwner, polls: usize) -> Result<Arc<Claim>, String> {
    // Narrow can report a blocked write before Permit::submit drops its
    // claim. Poll the original focus like the UI, without creating a new
    // ticket or treating an existing lease as a successful takeover. The
    // clock of the owner only moves with these polls, so slow file access
    // cannot expire the request.
    let mut turn = owner.check(|| true, None, true);
    if matches!(turn, Turn::Theirs) {
        let ticket = owner.pending_focus_ticket()
            .ok_or_else(|| format!("takeover denied: {}", owner.diagnostics()))?;
        let mut left = polls;
        while matches!(turn, Turn::Theirs) {
            if left == 0 {
                return Err(format!("no takeover after {polls} polls: {}", owner.diagnostics()));
            }
            left -= 1;
            std::thread::sleep(Duration::from_millis(25));
            owner.advance_to_next_poll();
            if owner.pending_focus_ticket() != Some(ticket) {
                return Err(format!("takeover denied: {}", owner.diagnostics()));
            }
            turn = owner.check(|| true, None, true);
        }
    }
    if !matches!(turn, Turn::Taken { .. }) {
        return Err(format!("expected a new turn, got {turn:?}"));
    }
    Ok(owner.claim().unwrap().clone())
}

#[test]
fn a_takeover_that_cannot_register_gives_up() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let mut sessions = Sessions::new();
    let claim = turn_to(&mut sessions.a);
    let Attempt::Held(held) = claim.try_hold() else { panic!("a new claim is not free") };
    assert!(!matches!(sessions.b.check(|| true, None, false), Turn::Taken { .. }));
    let why = focused_turn_within(&mut sessions.b, 5).err().unwrap();
    assert_eq!(why, "no takeover after 5 polls: waiting for intent retries=0");
    drop(held);
    focused_turn(&mut sessions.b);
}

impl Sessions {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let owner = || ClipboardOwner::new(Some(dir.path().join("clipboard-owner"))).with_stopped_clock();
        Self { a: owner(), b: owner(), _dir: dir }
    }
}

/// A session in control, whose Host allows all three kinds.
fn allowed(claim: Arc<Claim>) -> DesktopOutbound {
    let control = WireControlState { text_control_epoch: None, active: true, reason: "test".into() };
    let mut out = DesktopOutbound { clipboard_policy: Some(1), claim: Some(claim), ..Default::default() };
    out.images = Images::Unconfirmed;
    out.push(WireMessage::v1(MessageBody::ControlState(control.clone())));
    out.host_control(&control);
    out.confirm_images(out.revision, true);
    out
}

fn text_copy(id: &str) -> WireMessage {
    WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: id.into(), source_device_id: "client".into(), host_seq: None, text: id.into(),
    }))
}

fn image_offer(id: &str) -> MessageBody {
    MessageBody::ClipboardImageOffer(ClipboardImageOffer {
        update_id: id.into(), source_device_id: "client".into(), host_seq: None,
        width: 1, height: 1, size_bytes: 100, sha256: "0".repeat(64),
    })
}

/// Text and an image, as the user interface sends them.
fn copy(out: &mut DesktopOutbound, text: &TextGrant, image: &images::ImageGrant, id: &str) -> [bool; 2] {
    [out.push_text(text, text_copy(id)), out.push_image(image, image_offer(id))]
}

fn file_offer(id: &str) -> WireMessage {
    WireMessage::v1(MessageBody::FileClipboardUpdate(FileClipboardUpdate {
        update_id: id.into(), source_device_id: "client".into(), host_seq: None, items: vec![], total_bytes: 0,
    }))
}

fn offer_files(out: &mut DesktopOutbound, id: &str) {
    out.queue.push(file_offer(id));
}

fn image_grant(out: &DesktopOutbound) -> images::ImageGrant {
    let ImageAccess::Granted(grant) = out.image_access() else { panic!("no images") };
    grant
}

/// The copies that leave now, with their kind.
fn leaving(out: &mut DesktopOutbound) -> Vec<(&'static str, String)> {
    let mut copies: Vec<_> = std::iter::from_fn(|| out.pop())
        .filter_map(|msg| match msg.body {
            MessageBody::ClipboardUpdate(copy) => Some(("text", copy.update_id)),
            MessageBody::ClipboardImageOffer(copy) => Some(("image", copy.update_id)),
            MessageBody::FileClipboardUpdate(copy) => Some(("files", copy.update_id)),
            _ => None,
        })
        .collect();
    copies.sort();
    copies
}

fn each(id: &str) -> Vec<(&'static str, String)> {
    ["files", "image", "text"].map(|kind| (kind, id.to_string())).into()
}

#[test]
fn a_waiting_copy_does_not_outlive_the_turn() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    for (taken, back) in [(false, false), (true, false), (true, true)] {
        let mut sessions = Sessions::new();
        let mut out = allowed(turn_to(&mut sessions.a));
        let files = out.confirm(out.revision, true).unwrap();
        let (text, image) = (out.grant_text().unwrap(), image_grant(&out));
        assert_eq!(copy(&mut out, &text, &image, "old"), [true; 2]);
        offer_files(&mut out, "old");
        if !taken {
            assert_eq!(leaving(&mut out), each("old"));
            assert_eq!(leaving(&mut out), []);
            assert!(text.is_live() && image.is_live() && files.has_changed().is_ok());
            continue;
        }
        turn_to(&mut sessions.b);
        let claim = back.then(|| turn_to(&mut sessions.a));
        assert_eq!(leaving(&mut out), [], "back={back}");
        assert!(!text.is_live() && !image.is_live() && files.has_changed().is_err());

        // The user interface hears of it. The old grants bring nothing back.
        assert!(out.end_turn().is_some_and(|files| files.has_changed().is_ok()));
        assert_eq!(copy(&mut out, &text, &image, "late"), [false; 2]);
        let (text, image) = (out.grant_text().unwrap(), image_grant(&out));
        assert_eq!(copy(&mut out, &text, &image, "new"), [true; 2]);
        offer_files(&mut out, "new");
        if let Some(claim) = claim {
            out.claim = Some(claim);
            assert_eq!(leaving(&mut out), each("new"));
        }
        assert_eq!(leaving(&mut out), []);
    }
}

#[test]
fn the_user_interface_can_end_a_turn_before_the_queue_moves() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let mut sessions = Sessions::new();
    let mut out = allowed(turn_to(&mut sessions.a));
    let (text, image) = (out.grant_text().unwrap(), image_grant(&out));
    copy(&mut out, &text, &image, "old");
    offer_files(&mut out, "old");
    turn_to(&mut sessions.b);
    let claim = turn_to(&mut sessions.a);
    out.end_turn();
    out.claim = Some(claim);
    assert!(out.text_withdrawn);
    assert_eq!(leaving(&mut out), []);
}

/// The Host has accepted the image long ago.
#[tokio::test]
async fn no_more_pixels_leave_after_the_turn() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    registration::pending_pixels().await;
    let pixels = vec![7; 1 << 20];
    for (before, back) in [(None, false), (Some(0), false), (Some(0), true), (Some(4096), false), (Some(4096), true)] {
        let mut sessions = Sessions::new();
        let out = allowed(turn_to(&mut sessions.a));
        let permit = out.permit(&image_offer("image")).unwrap();
        let out = Mutex::new(out);
        // Holds little, so that most of the image has yet to be submitted.
        let (mut ours, mut host) = tokio::io::duplex(1024);
        let data = pixels.clone();
        let mut take = || {
            turn_to(&mut sessions.b);
            if back {
                turn_to(&mut sessions.a);
            }
        };
        if before == Some(0) {
            take();
        }
        let sent = tokio::spawn(async move {
            let mut stream = WhilePermitted::new(&mut ours, permit, &out);
            send_image(&mut stream, &data, &VideoQueuePressure::default()).await
        });
        let mut arrived = 0;
        if let Some(some @ 1..) = before {
            host.read_exact(&mut vec![0; some]).await.unwrap();
            arrived += some;
            take();
        }
        if before.is_none() {
            assert_eq!(receive_image(&mut host, pixels.len() as u32).await.unwrap(), pixels);
            drop(host);
            sent.await.unwrap().unwrap();
            continue;
        }
        let mut rest = Vec::new();
        host.read_to_end(&mut rest).await.unwrap();
        arrived += rest.len();
        // Only what was submitted before may still arrive.
        assert!(arrived <= before.unwrap() + 2 * 1024, "{arrived} bytes, back={back}");
        assert!(before != Some(0) || arrived == 0);
        assert_eq!(sent.await.unwrap().unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
    }
}

/// A connection that takes as many bytes as the test lets it, and records
/// them. What it took cannot be taken back.
#[derive(Default)]
struct Valve {
    room: usize,
    taken: Vec<u8>,
    read: usize,
    ready: Option<ReadyFrames>,
    blocked: Option<Waker>,
    /// Runs in the middle of handing over bytes.
    meanwhile: Option<Box<dyn FnMut() + Send>>,
}

struct Narrow(DuplexStream, Arc<Mutex<Valve>>);

impl AsyncWrite for Narrow {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<std::io::Result<usize>> {
        let valve = self.1.clone();
        let mut valve = valve.lock();
        let room = valve.room.min(bytes.len());
        if room == 0 {
            valve.blocked = Some(cx.waker().clone());
            return Poll::Pending;
        }
        if let Some(meanwhile) = &mut valve.meanwhile {
            meanwhile();
        }
        let Poll::Ready(sent) = Pin::new(&mut self.0).poll_write(cx, &bytes[..room])? else { panic!("too small") };
        valve.room -= sent;
        valve.taken.extend(&bytes[..sent]);
        Poll::Ready(Ok(sent))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for Narrow {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, into: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        if let Some(frames) = self.1.lock().ready.as_mut() {
            if frames.feed(into) {
                return Poll::Ready(Ok(()));
            }
        }
        let before = into.filled().len();
        let result = Pin::new(&mut self.0).poll_read(cx, into);
        self.1.lock().read += into.filled().len() - before;
        result
    }
}

struct Through(Sender<DuplexStream>, Arc<Mutex<Valve>>);

impl HostTransport for Through {
    fn name(&self) -> &'static str {
        "narrow"
    }
    fn connect<'a>(&'a self, _: &'a TransportTarget) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let (client, peer) = tokio::io::duplex(1 << 20);
            self.0.send(peer).await.unwrap();
            Ok(ConnectedTransport {
                stream: Box::new(Narrow(client, self.1.clone())),
                transport_kind: TransportKind::Lan,
                peer_fingerprint: "test".into(),
                endpoint: None,
                iroh_connection: None,
            })
        })
    }
}

/// A connected session that has the clipboard and may send all three kinds.
struct Line {
    client: HostSessionClient,
    peer: DuplexStream,
    valve: Arc<Mutex<Valve>>,
    sessions: Sessions,
    events: Receiver<HostClientEvent>,
    peers: Receiver<DuplexStream>,
}

impl Line {
    async fn new() -> Self {
        Self::open(true).await
    }

    async fn open(modern: bool) -> Self {
        Self::with_heartbeat(modern, 60000).await
    }

    async fn with_heartbeat(modern: bool, heartbeat: u32) -> Self {
        Self::negotiated(modern, heartbeat, None).await
    }

    /// With `epoch`, the Host also numbers its permissions for text.
    async fn negotiated(modern: bool, heartbeat: u32, epoch: Option<u64>) -> Self {
        let valve = Arc::new(Mutex::new(Valve { room: usize::MAX, ..Default::default() }));
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Through(tx, valve.clone())));
        let peer = connect_with_epoch(&client, &peers, "host", modern.then_some(1), heartbeat, epoch).await;
        let mut line = Self { client, peer, valve, sessions: Sessions::new(), events, peers };
        line.begins();
        line.confirms(Vec::new(), epoch);
        line
    }

    async fn reconnect(&mut self, modern: bool) {
        self.reconnect_with(modern, None).await;
    }

    async fn reconnect_with(&mut self, modern: bool, epoch: Option<u64>) {
        self.opens();
        self.peer = connect_with_epoch(&self.client, &self.peers, "host", modern.then_some(1), 60000, epoch).await;
        self.client.begin_clipboard_turn(self.sessions.a.claim().cloned());
        self.confirms(Vec::new(), epoch);
    }

    /// The user interface catches up with these events. With `epoch`, its
    /// visible controller then confirms that permission, as after a Welcome.
    fn confirms(&self, events: Vec<HostClientEvent>, epoch: Option<u64>) {
        for event in events {
            if let HostClientEvent::ControlStateChanged(id, generation, state) = event {
                assert!(self.client.consume_control(id, generation, state.active));
            }
        }
        let Some(epoch) = epoch else { return };
        let mut input = InputSessionController::default();
        input.set_host_state(true, true);
        input.set_user_control_enabled(true);
        let ready = input.set_video_signal_active(true);
        let session = self.client.active_session_id.load(Ordering::SeqCst);
        drop(self.client.queue_control(ready, &input, Some((session, epoch))));
    }

    /// Every notice that the Host wrote before this has passed the reader, in
    /// order. Returns the events, which the user interface has yet to see.
    async fn heard(&mut self) -> Vec<HostClientEvent> {
        write_message(&mut self.peer, &WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
            update_id: "heard".into(), host_seq: 0, applied: true, reason: None,
        }))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut events = Vec::new();
            loop {
                match self.events.recv().await.unwrap() {
                    HostClientEvent::ClipboardAck(_, ack) if ack.update_id == "heard" => return events,
                    HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                    event => events.push(event),
                }
            }
        }).await.expect("the reader did not get that far")
    }

    /// Whether a copy of this kind still has the grant it leaves under.
    fn allows(&self, kind: &str) -> bool {
        let outbound = self.outbound();
        let out = outbound.lock();
        match kind {
            "text" => out.text_grant.is_some(),
            "image" => out.image_grant().is_some(),
            _ => out.grant.is_some(),
        }
    }

    /// The user turned to this session, and the user interface knows it.
    fn begins(&mut self) {
        let claim = turn_to(&mut self.sessions.a);
        self.client.end_clipboard_turn();
        self.client.begin_clipboard_turn(Some(claim));
    }

    fn outbound(&self) -> Arc<Mutex<DesktopOutbound>> {
        self.client.active.lock().as_ref().unwrap().outbound.clone()
    }

    async fn copies(&mut self, kind: &str, id: &str) {
        // Images and files have grants of their own, also where text has none.
        let text = if kind == "text" { Some(text_grant(&self.client).await) } else { None };
        let outbound = self.outbound();
        let mut out = outbound.lock();
        match kind {
            "files" => {
                let revision = out.revision;
                out.controlling = true;
                out.confirm(revision, true).unwrap();
                offer_files(&mut out, id);
            }
            "text" => assert!(out.push_text(text.as_ref().unwrap(), text_copy(id))),
            _ => {
                out.images = Images::Unconfirmed;
                out.controlling = true;
                let revision = out.revision;
                out.confirm_images(revision, true);
                let image = image_grant(&out);
                assert!(out.push_image(&image, image_offer(id)));
            }
        }
        drop(out);
        self.client.active.lock().as_ref().unwrap().outbound_notify.notify_one();
    }

    fn room(&self, bytes: usize) {
        let mut valve = self.valve.lock();
        (valve.room, valve.blocked) = (bytes, None);
    }

    /// Stops the network between two frames, wherever the heartbeat is. The
    /// Host reads what left before that. Returns how much that was in total.
    async fn stops(&mut self) -> usize {
        let before = {
            let mut valve = self.valve.lock();
            (valve.room, valve.blocked) = (0, None);
            valve.taken.len()
        };
        let mut read = [0; 1024];
        loop {
            tokio::select! {
                biased;
                n = tokio::task::unconstrained(self.peer.read(&mut read)) => assert_ne!(n.unwrap(), 0),
                _ = std::future::ready(()) => return before,
            }
        }
    }

    /// The network took this many bytes since `room` and wants to give more.
    async fn blocked_after(&self, before: usize) -> usize {
        for _ in 0..1500 {
            let valve = self.valve.lock();
            if valve.blocked.is_some() {
                return valve.taken.len() - before;
            }
            drop(valve);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let outbound = self.outbound();
        let out = outbound.lock();
        panic!("nothing is sent, turn={}, queue empty={}", out.has_turn(), out.queue.is_empty());
    }

    fn opens(&self) {
        let mut valve = self.valve.lock();
        valve.room = usize::MAX;
        if let Some(waker) = valve.blocked.take() {
            waker.wake();
        }
    }

    /// The copies that the Host reads, up to now. Fails if a frame is broken.
    async fn arrives(&mut self) -> Vec<String> {
        self.client.send(WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
            update_id: "marker".into(), host_seq: 0, applied: true, reason: None,
        })));
        let mut copies = Vec::new();
        loop {
            let read = tokio::time::timeout(Duration::from_secs(5), read_message(&mut self.peer));
            match read.await.unwrap().unwrap().unwrap().body {
                MessageBody::ClipboardUpdate(copy) => copies.push(copy.update_id),
                MessageBody::ClipboardImageOffer(copy) => copies.push(copy.update_id),
                MessageBody::FileClipboardUpdate(copy) => copies.push(copy.update_id),
                MessageBody::ClipboardAck(ack) if ack.update_id == "marker" => return copies,
                _ => {}
            }
        }
    }
}

/// A partially committed frame must be the last thing on that stream.
/// Read the actual bytes as well as the writer's record of them.
async fn truncated(line: &mut Line, before: usize, prefix: &[u8]) {
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), line.peer.read_to_end(&mut raw))
        .await.expect("truncated stream still open").unwrap();
    assert_eq!(raw, prefix);
    assert_eq!(&line.valve.lock().taken[before..], prefix);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !matches!(line.events.recv().await.unwrap(), HostClientEvent::Disconnected { .. }) {}
    }).await.unwrap();
    let outbound = line.outbound();
    let out = outbound.lock();
    assert!(out.text_grant.is_none() && out.grant.is_none() && out.image_grant().is_none());
    assert!(out.image_answers.is_none());
}

fn cuts(frame: &[u8]) -> [usize; 6] {
    // Split inside the synthetic value, not just the JSON envelope.
    let marker = frame.windows(OLD.len()).rposition(|w| w == OLD.as_bytes()).unwrap();
    [0, 1, 4, 10, marker + OLD.len() / 2, frame.len()]
}

const OLD: &str = "old-synthetic-marker";

fn copy_frame(kind: &str) -> Vec<u8> {
    let msg = match kind {
        "text" => text_copy(OLD),
        "image" => WireMessage::v1(image_offer(OLD)),
        _ => file_offer(OLD),
    };
    encode_frame(&msg).unwrap()
}

// A marker queued after the copy would corrupt a truncated frame.
async fn stopped_at(line: &mut Line, kind: &str, frame: &[u8], cut: usize) -> usize {
    assert!(line.arrives().await.is_empty());
    line.room(cut);
    let before = line.valve.lock().taken.len();
    line.copies(kind, OLD).await;
    if cut == frame.len() {
        let msg = read_message(&mut line.peer).await.unwrap().unwrap();
        assert_eq!(encode_frame(&msg).unwrap(), frame);
    } else {
        assert_eq!(line.blocked_after(before).await, cut);
    }
    assert_eq!(&line.valve.lock().taken[before..], &frame[..cut]);
    line.client.send(WireMessage::v1(MessageBody::Ping(Ping { seq: 88, sent_at_ms: 0 })));
    before
}

/// The copy is out of the queue, but the network is slow.
#[tokio::test]
async fn a_copy_that_waits_for_the_network_does_not_outlive_the_turn() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    for (kind, modern) in [("text", false), ("text", true), ("image", true), ("files", true)] {
        let frame = copy_frame(kind);
        for cut in cuts(&frame) {
            for handover in ["none", "away", "there and back"] {
                let mut line = Line::open(modern).await;
                let before = stopped_at(&mut line, kind, &frame, cut).await;
                if handover != "none" {
                    turn_to(&mut line.sessions.b);
                }
                if handover == "there and back" {
                    line.begins();
                }
                line.opens();
                if handover != "none" && cut > 0 && cut < frame.len() {
                    truncated(&mut line, before, &frame[..cut]).await;
                    line.reconnect(modern).await;
                } else {
                    let expected = if handover == "none" && cut < frame.len() { vec![OLD] } else { vec![] };
                    assert_eq!(line.arrives().await, expected, "{kind}, {cut}, {handover}");
                }
                if handover == "away" {
                    line.begins();
                }
                line.copies(kind, "new").await;
                assert_eq!(line.arrives().await, ["new"]);
            }
        }
    }
    registration::pending_frames().await;
    wire_withdrawal().await;
    fragmented_notice().await;
    interrupted_paste().await;
    exit_during_copy().await;
}

#[tokio::test]
async fn exit_keeps_only_started_input_and_cleanup() {
    use deskpane_protocol::{InputEvent, InputEventMessage, KeyCode, ReleaseAllInput};
    let key = WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        7, InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false },
    )));
    let release = WireMessage::v1(MessageBody::ReleaseAllInput(ReleaseAllInput { reason: "exit".into() }));
    for (first, cut) in [(&key, encode_frame(&key).unwrap().len() / 2), (&release, 0), (&key, 0)] {
        let mut line = Line::new().await;
        let before = line.valve.lock().taken.len();
        line.room(cut);
        line.client.send(first.clone());
        assert_eq!(line.blocked_after(before).await, cut);
        if first == &key {
            line.client.send(release.clone());
        }
        let exit = super::shutdown::remove();
        line.client.disconnect_after_sending(exit.clone());
        line.opens();
        if cut != 0 {
            assert_eq!(read_message(&mut line.peer).await.unwrap(), Some(key.clone()));
        }
        assert_eq!(read_message(&mut line.peer).await.unwrap(), Some(release.clone()));
        assert_eq!(read_message(&mut line.peer).await.unwrap(), Some(exit));
        assert_eq!(read_message(&mut line.peer).await.unwrap(), None);
    }
}

async fn exit_during_copy() {
    let mut line = Line::new().await;
    let frame = copy_frame("text");
    let before = stopped_at(&mut line, "text", &frame, 10).await;
    line.client.disconnect_after_sending(WireMessage::v1(MessageBody::VirtualDisplay(
        deskpane_protocol::VirtualDisplayRequest { mode: None, layout: Default::default(), exit: true },
    )));
    line.opens();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), line.peer.read_to_end(&mut raw)).await.unwrap().unwrap();
    assert_eq!(raw, &frame[..10]);
    assert_eq!(&line.valve.lock().taken[before..], &frame[..10]);
}

async fn wire_withdrawal() {
    for (modern, epoch, pause) in [
        (true, None, false),
        // Hosts without numbered permissions, with and without a policy.
        (true, None, true),
        (false, None, true),
        (true, Some(1), true),
    ] {
        for kind in if modern { &["text", "image", "files"][..] } else { &["text"][..] } {
            for cut in cuts(&copy_frame(kind)) {
                let case = format!("{kind}, {cut}, modern={modern}, epoch={epoch:?}, pause={pause}");
                tokio::time::timeout(Duration::from_secs(10), withdrawn_at(kind, cut, modern, epoch, pause))
                    .await.unwrap_or_else(|_| panic!("stalled: {case}"));
            }
        }
    }
}

async fn withdrawn_at(kind: &str, cut: usize, modern: bool, epoch: Option<u64>, pause: bool) {
    let frame = copy_frame(kind);
    let mut line = Line::negotiated(modern, 60000, epoch).await;
    let before = stopped_at(&mut line, kind, &frame, cut).await;
    let policy = |active| WireMessage::v1(if pause {
        MessageBody::ControlState(WireControlState {
            text_control_epoch: epoch.map(|n| if active { n + 1 } else { 0 }), active, reason: "fixture".into(),
        })
    } else {
        MessageBody::ClipboardPolicy { generation: if active { 2 } else { 0 } }
    });
    assert!(line.allows(kind));
    write_message(&mut line.peer, &policy(false)).await.unwrap();
    // Do not drain any UI events or unblock the writer.
    tokio::time::timeout(Duration::from_secs(3), async {
        while line.allows(kind) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("reader stalled behind writer");
    if cut > 0 && cut < frame.len() {
        truncated(&mut line, before, &frame[..cut]).await;
        line.reconnect_with(modern, epoch).await;
    } else {
        write_message(&mut line.peer, &policy(true)).await.unwrap();
        line.opens();
        assert!(line.arrives().await.is_empty());
        let events = line.heard().await;
        if pause {
            // Permission has returned, but nobody here has acted on it.
            assert!(line.client.grant_clipboard_text().is_none());
            assert!(line.client.grant_ui_clipboard_text().is_none());
            line.confirms(events, epoch.map(|n| n + 1));
        }
        if pause && epoch.is_none() {
            // Without a number this stream never carries text again. The
            // lease that remains is for images and files.
            assert!(line.client.grant_clipboard_text().is_none());
            let shared = line.client.grant_ui_clipboard_text();
            assert_eq!(shared.is_some(), modern);
            assert!(shared.is_none_or(|grant| !line.client.send_clipboard_text(&grant, text_copy("late"))));
            assert!(line.arrives().await.is_empty());
            if kind == "text" {
                line.reconnect(modern).await;
            }
        }
    }
    line.copies(kind, "new").await;
    assert_eq!(line.arrives().await, ["new"]);
}

/// Force the reader to consume only part of the notice, then let a
/// normal short write finish. Its completion must not reset the reader.
async fn fragmented_notice() {
    let mut line = Line::new().await;
    let frame = copy_frame("text");
    stopped_at(&mut line, "text", &frame, 4).await;
    let notice = WireMessage::v1(MessageBody::ClipboardPolicy { generation: 0 });
    let bytes = encode_frame(&notice).unwrap();
    let before = line.valve.lock().read;
    line.peer.write_all(&bytes[..3]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while line.valve.lock().read != before + 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.unwrap();
    // Waiting for network capacity is not time spent waiting for the lock.
    tokio::time::sleep(Duration::from_millis(100)).await;
    line.opens();
    assert_eq!(line.arrives().await, [OLD]);
    line.peer.write_all(&bytes[3..]).await.unwrap();
    assert_eq!(read_message(&mut line.peer).await.unwrap(), Some(notice));
}

async fn interrupted_paste() {
    use crate::bridge::ClipboardText;
    use crate::model::clipboard::{ClipboardSyncController, LocalClipboard, News};
    use crate::model::paste::{Paste, Undelivered};

    struct Board(i64, &'static str);
    impl LocalClipboard for Board {
        fn pending(&mut self) -> Option<i64> { None }
        fn change_count(&mut self) -> i64 { self.0 }
        fn read_text(&mut self) -> ClipboardText { ClipboardText::Text(self.1.into()) }
    }
    for (cut, remote) in [(0, false), (10, false), (0, true), (10, true)] {
        let mut line = Line::new().await;
        line.arrives().await;
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        let mut board = Board(1, OLD);
        let Some(News::Text(Ok(msg))) = clip.poll(&mut board) else { panic!() };
        let frame = encode_frame(&msg).unwrap();
        let MessageBody::ClipboardUpdate(old) = &msg.body else { panic!() };
        let ack = ClipboardAck { update_id: old.update_id.clone(), host_seq: 1, applied: true, reason: None };
        let before = line.valve.lock().taken.len();
        line.room(cut);
        let grant = text_grant(&line.client).await;
        assert!(line.client.send_clipboard_text(&grant, msg));
        assert_eq!(clip.paste.paste(1), Paste::Wait);
        assert_eq!(line.blocked_after(before).await, cut);
        if remote {
            let off = WireMessage::v1(MessageBody::ClipboardPolicy { generation: 0 });
            write_message(&mut line.peer, &off).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while grant.is_live() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }).await.unwrap();
        } else {
            turn_to(&mut line.sessions.b);
        }
        // Follow the UI's withdrawal path while the socket is still full.
        assert!(line.client.withdraw_clipboard_text());
        clip.withdrawn();
        assert!(!clip.unconfirmed());
        clip.handle_host_ack(&ack);
        assert_eq!(clip.paste.outcome(), Some(Paste::Refuse(Undelivered::Failed)));
        line.opens();
        if cut != 0 {
            truncated(&mut line, before, &frame[..cut]).await;
            clip.set_session_connected(false, false, 0);
            assert!(clip.paste.outcome().is_none());
            line.reconnect(true).await;
            clip.set_session_connected(true, true, board.0);
        } else {
            if remote {
                let on = WireMessage::v1(MessageBody::ClipboardPolicy { generation: 2 });
                write_message(&mut line.peer, &on).await.unwrap();
            }
            assert!(line.arrives().await.is_empty());
        }
        if !remote {
            line.begins();
        }
        clip.access_started(board.0, true);
        assert!(clip.poll(&mut board).is_none());
        board = Board(2, "fresh");
        let Some(News::Text(Ok(msg))) = clip.poll(&mut board) else { panic!() };
        let grant = text_grant(&line.client).await;
        assert!(line.client.send_clipboard_text(&grant, msg));
        assert_eq!(clip.paste.paste(2), Paste::Wait);
        let MessageBody::ClipboardUpdate(update) = read_message(&mut line.peer).await.unwrap().unwrap().body
            else { panic!() };
        assert_eq!(update.text, "fresh");
        clip.handle_host_ack(&ack);
        assert_eq!(clip.paste.outcome(), Some(Paste::Wait));
        let reply = ClipboardAck { update_id: update.update_id, host_seq: 2, ..ack };
        write_message(&mut line.peer, &WireMessage::v1(MessageBody::ClipboardAck(reply))).await.unwrap();
        loop {
            if let HostClientEvent::ClipboardAck(session_id, ack) = line.events.recv().await.unwrap() {
                assert!(line.client.is_current_session(session_id));
                clip.handle_host_ack(&ack);
                break;
            }
        }
        assert_eq!(clip.paste.outcome(), Some(Paste::Now));
        assert!(!clip.unconfirmed());
        assert!(line.arrives().await.is_empty());
    }
}

/// Nobody can take the clipboard between the last look and the bytes.
#[tokio::test]
async fn a_takeover_is_before_or_after_the_bytes_never_between() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    registration::before_submission().await;
    for kind in ["text", "image", "files"] {
        let mut line = Line::new().await;
        line.arrives().await;
        let mut other = ClipboardOwner::new(Some(line.sessions._dir.path().join("clipboard-owner")));
        let took = Arc::new(Mutex::new(Vec::new()));
        let log = took.clone();
        line.room(0);
        line.copies(kind, "copy").await;
        line.blocked_after(0).await;
        line.valve.lock().meanwhile = Some(Box::new(move || {
            if log.lock().is_empty() {
                log.lock().push(registration::attempt(&mut other));
            }
        }));
        line.opens();
        assert_eq!(line.arrives().await, ["copy"]);
        assert_eq!(*took.lock(), [false], "{kind}");
    }

    // The same for the pixels, which have a connection of their own.
    let mut sessions = Sessions::new();
    let out = allowed(turn_to(&mut sessions.a));
    let permit = out.permit(&image_offer("image")).unwrap();
    let out = Mutex::new(out);
    let took = Arc::new(Mutex::new(Vec::new()));
    let (log, mut other) = (took.clone(), sessions.b);
    let valve = Valve {
        room: usize::MAX,
        meanwhile: Some(Box::new(move || {
            log.lock().push(registration::attempt(&mut other));
        })),
        ..Default::default()
    };
    let (ours, host) = tokio::io::duplex(1 << 20);
    let mut ours = Narrow(ours, Arc::new(Mutex::new(valve)));
    WhilePermitted::new(&mut ours, permit, &out).write_all(&[7; 100]).await.unwrap();
    drop((ours, host));
    assert_eq!(*took.lock(), [false]);
}

/// Inject complete framed replies independent of the duplex buffer and Tokio's
/// cooperative budget. The deadline bounds even a broken client's read loop.
struct ReadyFrames {
    bytes: Vec<u8>,
    at: usize,
    repeat: Vec<u8>,
    count: usize,
    until: Instant,
}

impl ReadyFrames {
    fn feed(&mut self, into: &mut ReadBuf<'_>) -> bool {
        if self.at == 0 && Instant::now() >= self.until {
            return false;
        }
        let n = into.remaining().min(self.bytes.len() - self.at);
        into.put_slice(&self.bytes[self.at..self.at + n]);
        self.at += n;
        if self.at == self.bytes.len() {
            self.count += 1;
            self.at = 0;
            if self.count == 1 {
                self.bytes.clone_from(&self.repeat);
            }
        }
        true
    }
}

impl Line {
    // The reader and the blocked writer become ready together.
    fn continuous(&self, withdraw_after: Option<usize>, writable: bool) {
        let mut valve = self.valve.lock();
        let repeat = encode_frame(&WireMessage::v1(MessageBody::Pong(deskpane_protocol::Pong {
            seq: 0, sent_at_ms: 0,
        }))).unwrap();
        let bytes = if let Some(count) = withdraw_after {
            let mut prefix = repeat.repeat(count);
            prefix.extend(encode_frame(&WireMessage::v1(MessageBody::ClipboardPolicy { generation: 0 })).unwrap());
            prefix
        } else {
            repeat.clone()
        };
        let until = Instant::now() + Duration::from_secs(3);
        valve.ready = Some(ReadyFrames { bytes, repeat, count: 0, at: 0, until });
        if writable {
            valve.room = usize::MAX;
        }
        valve.blocked.take().unwrap().wake();
    }

    /// The replies go on until then, instead of what `continuous` said.
    fn replies_until(&self, until: Instant) {
        self.valve.lock().ready.as_mut().unwrap().until = until;
    }

    /// What `look` finds, if the replies have not ended yet. They only end
    /// under the same lock, so nothing counts that had to wait for the end.
    fn while_busy<T>(&self, look: impl FnOnce(&Valve) -> T) -> Option<T> {
        let valve = self.valve.lock();
        let found = look(&valve);
        (Instant::now() < valve.ready.as_ref().unwrap().until).then_some(found)
    }
}

#[tokio::test]
async fn what_waits_for_a_busy_reader_to_finish_does_not_count() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let mut line = Line::with_heartbeat(true, 500).await;
    let before = line.stops().await;
    line.client.send(WireMessage::v1(MessageBody::ReleaseAllInput(
        deskpane_protocol::ReleaseAllInput { reason: "test".into() },
    )));
    line.blocked_after(before).await;
    line.continuous(None, true);
    assert!(line.while_busy(|_| ()).is_some());
    line.replies_until(Instant::now());
    let limit = Duration::from_secs(5);
    tokio::time::timeout(limit, async {
        while line.valve.lock().taken.len() == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("nothing left");
    assert!(line.while_busy(|_| ()).is_none(), "a late write counts");
    line.client.disconnect();
    tokio::time::timeout(limit, line.peer.read_to_end(&mut Vec::new())).await.expect("no close").unwrap();
    assert!(line.while_busy(|_| ()).is_none(), "a late close counts");
}

#[tokio::test]
async fn a_busy_reader_allows_input_heartbeats_and_close() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    use deskpane_protocol::{InputEvent, InputEventMessage, KeyCode};
    let mut observations = Vec::new();
    for writable in [true, false] {
        let mut line = Line::with_heartbeat(true, 500).await;
        let before = line.stops().await;
        line.client.send(WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            7, InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false },
        ))));
        assert_eq!(line.blocked_after(before).await, 0);
        let began = Instant::now();
        line.continuous(None, writable);
        let (mut input, mut heartbeat, mut count) = (false, false, 0);
        // The next heartbeat is due after 500 ms at most. A client that only
        // reads sends nothing before the replies end.
        while !(input && heartbeat) && (writable || began.elapsed() < Duration::from_millis(600)) || count <= 100 {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let seen = line.while_busy(|valve| (valve.taken[before..].to_vec(), valve.ready.as_ref().unwrap().count));
            let Some((sent, replies)) = seen else { panic!("starved: input={input}, heartbeat={heartbeat}") };
            count = replies;
            let mut bytes = &sent[..];
            while !bytes.is_empty() {
                let message = deskpane_protocol::framing::decode_frame(bytes).unwrap();
                match message.body {
                    MessageBody::InputEvent(ev) if ev.seq == 7 => input = true,
                    MessageBody::Ping(ping) if ping.seq >= 2 => heartbeat = true,
                    _ => panic!("unexpected outbound message"),
                }
                bytes = &bytes[4 + u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize..];
            }
        }
        // It also has to close while the replies go on.
        let started = Instant::now();
        let busy_until = started + Duration::from_secs(3);
        line.replies_until(busy_until);
        line.client.disconnect();
        let mut bytes = Vec::new();
        let closed = tokio::time::timeout_at(busy_until.into(), line.peer.read_to_end(&mut bytes)).await;
        if !writable && closed.is_ok() {
            assert!(started.elapsed() >= Duration::from_millis(240));
            assert!(bytes.is_empty());
        }
        let closed = line.while_busy(|_| matches!(closed, Ok(Ok(_)))).unwrap_or(false);
        observations.push((input, heartbeat, closed));
    }
    assert_eq!(observations, [(true, true, true), (false, false, true)],
        "(ordinary input, periodic ping, EOF despite the reader) for writable and blocked streams");
}

#[tokio::test]
async fn a_busy_reader_processes_withdrawal_before_a_copy() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    // Also put the ready revocation behind multiple full bursts of replies.
    for (cut, ahead) in [(0, 0), (10, 0), (0, 32), (10, 32)] {
        let mut line = Line::new().await;
        let frame = copy_frame("text");
        let before = stopped_at(&mut line, "text", &frame, cut).await;
        line.continuous(Some(ahead), true);
        tokio::time::timeout(Duration::from_secs(1), async {
            if cut > 0 {
                truncated(&mut line, before, &frame[..cut]).await;
            } else {
                loop {
                    let msg = read_message(&mut line.peer).await.unwrap().unwrap();
                    match msg.body {
                        MessageBody::ClipboardPolicy { generation: 0 } => break,
                        MessageBody::Ping(_) => {}
                        _ => panic!("copy escaped before withdrawal"),
                    }
                }
                line.client.disconnect();
                let mut rest = Vec::new();
                line.peer.read_to_end(&mut rest).await.unwrap();
                assert!(rest.is_empty());
            }
        }).await.expect("writer did not handle the withdrawal under sustained reads");
    }
}

#[tokio::test]
async fn a_slow_owner_can_finish_without_losing_the_stream() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    for end in ["continue", "withdraw", "cancel"] {
        let mut line = Line::new().await;
        let mut offer = file_offer(OLD);
        let MessageBody::FileClipboardUpdate(update) = &mut offer.body else { unreachable!() };
        update.items = (0..deskpane_protocol::FILE_CLIPBOARD_MAX_ITEMS as u32)
            .map(|item_id| deskpane_protocol::FileClipboardItem {
                item_id, name: format!("synthetic-{item_id}-{}", "x".repeat(96)), is_dir: false, size_bytes: 0,
            }).collect();
        let frame = encode_frame(&offer).unwrap();
        assert!(frame.len() > 32 * 1024);
        line.room(10);
        let before = line.valve.lock().taken.len();
        let outbound = line.outbound();
        {
            let mut out = outbound.lock();
            let revision = out.revision;
            out.controlling = true;
            let grant = out.confirm(revision, true).unwrap();
            drop(out);
            line.client.send_file_clipboard(&grant, offer);
        }
        assert_eq!(line.blocked_after(before).await, 10);
        let claim = line.sessions.a.claim().unwrap().clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (began, locked) = std::sync::mpsc::channel();
        let owner = std::thread::spawn(move || {
            let _held = claim.hold().unwrap();
            began.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(4));
        });
        locked.recv_timeout(Duration::from_secs(1)).unwrap();
        line.opens();
        tokio::time::sleep(Duration::from_millis(125)).await;
        assert_eq!(&line.valve.lock().taken[before..], &frame[..10]);
        assert!(line.outbound().lock().grant.is_some(), "a busy owner still held the original claim");
        if end == "withdraw" {
            write_message(&mut line.peer, &WireMessage::v1(MessageBody::ClipboardPolicy { generation: 0 })).await.unwrap();
            // The real policy must win while the owner still has the lock.
            // Waiting out the verification limit would also close the stream.
            tokio::time::timeout(Duration::from_millis(200), async {
                loop {
                    match line.events.recv().await.unwrap() {
                        HostClientEvent::ClipboardPolicyChanged(_) => break,
                        HostClientEvent::Disconnected { .. } => panic!("closed before processing withdrawal"),
                        _ => {}
                    }
                }
                assert_eq!(line.outbound().lock().clipboard_policy, Some(0));
                truncated(&mut line, before, &frame[..10]).await;
            }).await.expect("withdrawal stalled behind the lock");
        } else if end == "cancel" {
            line.client.disconnect();
            let mut raw = Vec::new();
            tokio::time::timeout(Duration::from_millis(500), line.peer.read_to_end(&mut raw)).await.unwrap().unwrap();
            assert_eq!(raw, frame[..10]);
        }
        release.send(()).unwrap();
        owner.join().unwrap();
        if end == "continue" {
            assert_eq!(line.arrives().await, [OLD]);
            line.copies("text", "fresh").await;
            assert_eq!(line.arrives().await, ["fresh"]);
        }
    }
}

// Use exactly one Host confirmation. A fresh confirmation or a UI turn
// change would hide a file receiver silently replaced by the writer.
async fn files_after_contention() {
    for stage in ["queued", "dequeued", "queued text"] {
        let mut line = Line::new().await;
        let control = WireMessage::v1(MessageBody::ControlState(WireControlState {
            text_control_epoch: None,
            active: true, reason: "test".into(),
        }));
        line.client.send(control.clone());
        assert_eq!(read_message(&mut line.peer).await.unwrap(), Some(control));
        write_message(&mut line.peer, &WireMessage::v1(MessageBody::FileClipboardState {
            revision: 1, enabled: true,
        })).await.unwrap();
        let grant = loop {
            match line.events.recv().await.unwrap() {
                HostClientEvent::FileClipboardState(_, grant) => break grant.unwrap(),
                HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        };
        let turn = line.outbound().lock().turn;
        line.client.send_file_clipboard(&grant, file_offer("first"));
        assert_eq!(line.arrives().await, ["first"]);
        let before = line.valve.lock().taken.len();
        if stage == "dequeued" {
            line.room(0);
            line.client.send_file_clipboard(&grant, file_offer(OLD));
            assert_eq!(line.blocked_after(before).await, 0);
        }
        let path = line.sessions._dir.path().join("clipboard-owner.focus");
        let lock_focus = || {
            let focus = std::fs::File::options().read(true).write(true).open(&path).unwrap();
            crate::model::clipboard_owner::hold_record(focus)
        };
        let started = Instant::now();
        let focus = lock_focus();
        let claim = line.sessions.a.claim().unwrap();
        assert!(matches!(claim.try_hold(), Attempt::Busy));
        match stage {
            "dequeued" => line.opens(),
            "queued" => assert!(line.client.send_file_clipboard(&grant, file_offer(OLD))),
            _ => line.copies("text", OLD).await,
        }
        // The marker fences the copy even when it timed out without writing.
        assert!(line.arrives().await.is_empty());
        assert!(started.elapsed() >= Duration::from_millis(500), "{stage}");
        drop(focus);
        assert!(line.sessions.a.claim().unwrap().holds());
        assert!(grant.has_changed().is_ok(), "{stage}");
        let outbound = line.outbound();
        {
            let out = outbound.lock();
            assert_eq!((out.revision, out.clipboard_policy, out.turn), (1, Some(1), turn));
            assert_eq!(out.text_withdrawn, stage == "queued text");
            assert!(out.text_grant.is_none() && out.writing_text.is_none());
        }
        line.client.send_file_clipboard(&grant, file_offer("fresh"));
        assert_eq!(line.arrives().await, ["fresh"], "{stage}");
        if stage == "queued" {
            // A shorter wait can finish on the same grant. A real withdrawal
            // during the same wait must also reach the writer before unlock.
            for revoke in [false, true] {
                let focus = lock_focus();
                let before = line.valve.lock().taken.len();
                line.client.send_file_clipboard(&grant, file_offer("waiting"));
                while !outbound.lock().queue.is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(line.valve.lock().taken.len(), before);
                if revoke {
                    write_message(&mut line.peer, &WireMessage::v1(MessageBody::FileClipboardState {
                        revision: 1, enabled: false,
                    })).await.unwrap();
                    let mut ended = grant.clone();
                    assert!(tokio::time::timeout(Duration::from_millis(200), ended.signal.changed()).await.unwrap().is_err());
                    line.client.send_file_clipboard(&grant, file_offer("late"));
                }
                drop(focus);
                let expected = if revoke { vec![] } else { vec!["waiting"] };
                assert_eq!(line.arrives().await, expected);
            }
        }
    }
}

/// Another process is at work and may be about to take the clipboard.
#[tokio::test]
async fn a_copy_waits_for_the_lock_but_not_for_long() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(10), cleanup::after_timeout()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), files_after_contention()).await.unwrap();
    for kind in ["text", "image", "files"] {
        for (cut, stuck) in [(0, false), (0, true), (10, false), (10, true)] {
            let mut line = Line::new().await;
            line.arrives().await;
            let before = line.valve.lock().taken.len();
            if cut != 0 {
                line.room(cut);
                line.copies(kind, OLD).await;
                assert_eq!(line.blocked_after(before).await, cut);
            }
            let claim = line.sessions.a.claim().unwrap().clone();
            // On a thread of its own, since the lock stays where it was taken.
            let (let_go, wait) = std::sync::mpsc::channel::<()>();
            let (began, locked) = std::sync::mpsc::channel();
            let busy = std::thread::spawn(move || {
                let held = claim.hold().unwrap();
                began.send(()).unwrap();
                let _ = wait.recv();
                drop(held);
            });
            locked.recv().unwrap();
            let started = Instant::now();
            if cut == 0 {
                line.copies(kind, OLD).await;
            } else {
                line.opens();
            }
            if stuck && cut != 0 {
                truncated(&mut line, before, &copy_frame(kind)[..cut]).await;
                assert!(started.elapsed() >= Duration::from_millis(500));
                let_go.send(()).unwrap();
                line.reconnect(true).await;
            } else if stuck {
                assert!(line.arrives().await.is_empty(), "{kind}");
                assert!(started.elapsed() >= Duration::from_millis(500));
                let_go.send(()).unwrap();
                assert!(line.arrives().await.is_empty(), "{kind}");
                assert_eq!(line.client.withdraw_clipboard_text(), kind == "text");
            } else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                assert_eq!(line.valve.lock().taken.len(), before + cut);
                let_go.send(()).unwrap();
                assert_eq!(line.arrives().await, [OLD], "{kind}");
            }
            busy.join().unwrap();
            line.copies(kind, "new").await;
            assert_eq!(line.arrives().await, ["new"]);
        }
    }
}
