//! One authenticated desktop connection with mock boards and synthetic input.
//! Observe the actual control frames and the separate QUIC upload for each PNG.
use super::*;
use crate::model::clipboard::ImageSharing;
use crate::transport::ImageAccess;
use core::prelude::v1::test;
use deskpane_host::clipboard_image::{ClipboardImage, EncodedImage};
use deskpane_protocol::{
    ClipboardImageDirection, ClipboardImageStage, MouseButton, SessionRequest, VirtualPoint,
};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use tokio::sync::broadcast;

#[path = "image_quic_download.rs"]
mod downloads;

#[derive(Default)]
struct Local {
    count: i64,
    text: Option<&'static str>,
    image: Option<ClipboardImage>,
    access: ClipboardAccess,
    baseline: Option<i64>,
    reads: Vec<i64>,
    writes: Vec<ClipboardImage>,
}

#[derive(Default, Clone)]
struct Source(Arc<Mutex<Local>>);

impl Source {
    // A user's copy changes only the fake board, even when sync is off.
    fn copy_image(&self, shade: u8) -> ClipboardImage {
        let rgba = (0..=255u8).flat_map(|a| [shade, 255 - a, a / 2, a]).collect();
        let image = ClipboardImage::new(32, 8, rgba).unwrap();
        let mut board = self.0.lock();
        board.count += 1;
        (board.text, board.image) = (None, Some(image.clone()));
        image
    }

    fn copy_text(&self, text: &'static str) {
        let mut board = self.0.lock();
        board.count += 1;
        (board.text, board.image) = (Some(text), None);
    }
}

impl LocalClipboard for Source {
    fn pending(&mut self) -> Option<i64> {
        None
    }
    fn set_access(&mut self, access: ClipboardAccess) {
        let mut board = self.0.lock();
        if access == ClipboardAccess::Off {
            board.baseline = None;
        }
        board.access = access;
    }
    fn change_count(&mut self) -> i64 {
        let mut board = self.0.lock();
        let count = board.count;
        if board.access != ClipboardAccess::Off {
            board.baseline.get_or_insert(count);
        }
        count
    }
    fn read_text(&mut self) -> ClipboardText {
        ClipboardText::from_read(self.0.lock().text.map(Into::into))
    }
    fn read_image(&mut self) -> Result<Option<PendingImage>, Unreadable> {
        let mut board = self.0.lock();
        assert_ne!(board.access, ClipboardAccess::Off);
        let count = board.count;
        board.reads.push(count);
        Ok(board
            .image
            .clone()
            .map(|image| Box::new(move || Ok(image)) as PendingImage))
    }
    fn write_image(&mut self, image: PreparedImage, expected: i64) -> Option<i64> {
        let image = image.decode().unwrap();
        let mut board = self.0.lock();
        assert_ne!(board.access, ClipboardAccess::Off);
        if board.count != expected {
            return None;
        }
        board.writes.push(image.clone());
        board.image = Some(image);
        board.count += 1;
        Some(board.count)
    }
}

// Count successful writes at the receiver, independently of the ACK.
#[derive(Default)]
struct Destination {
    mock: MockDesktopBackend,
    writes: AtomicUsize,
}

impl DesktopBackend for Destination {
    fn simulated(&self) -> bool {
        self.mock.simulated()
    }
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        self.mock.list_displays()
    }
    fn inject_key(&self, key: KeyCode, pressed: bool, repeat: bool) -> Result<(), String> {
        self.mock.inject_key(key, pressed, repeat)
    }
    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String> {
        self.mock.inject_mouse_move(point)
    }
    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
        self.mock.inject_mouse_button(button, pressed)
    }
    fn inject_mouse_wheel(&self, x: i32, y: i32) -> Result<(), String> {
        self.mock.inject_mouse_wheel(x, y)
    }
    fn set_clipboard_text(&self, text: &str) -> Result<(), String> {
        self.mock.set_clipboard_text(text)
    }
    fn get_clipboard_text(&self) -> Result<Option<String>, String> {
        self.mock.get_clipboard_text()
    }
    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String> {
        self.mock.subscribe_clipboard_changes()
    }
    fn clipboard_image_supported(&self) -> bool {
        self.mock.clipboard_image_supported()
    }
    fn subscribe_clipboard_image_changes(&self) -> Option<broadcast::Receiver<()>> {
        self.mock.subscribe_clipboard_image_changes()
    }
    fn read_clipboard_image(&self) -> Result<Option<ClipboardImage>, String> {
        self.mock.read_clipboard_image()
    }
    fn set_clipboard_image(
        &self,
        image: &EncodedImage,
        current: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), String> {
        self.mock.set_clipboard_image(image, current)?;
        self.writes.fetch_add(1, SeqCst);
        Ok(())
    }
}

// Keep synthetic bytes in memory only. Short writes and split reads are
// reassembled before decoding, without changing the stream's behavior.
#[derive(Default)]
struct Bytes {
    sent: Vec<u8>,
    received: Vec<u8>,
    /// Whatever the Host sends stays on its way for now.
    held: bool,
    reader: Option<Waker>,
}

fn release(control: &Mutex<Bytes>) {
    let reader = {
        let mut bytes = control.lock();
        bytes.held = false;
        bytes.reader.take()
    };
    if let Some(reader) = reader {
        reader.wake();
    }
}

struct Tap(BoxedHostStream, Arc<Mutex<Bytes>>);

impl AsyncRead for Tap {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let Tap(inner, bytes) = self.get_mut();
        // Under one lock, so that nothing slips past a hold that just began.
        let mut bytes = bytes.lock();
        if bytes.held {
            bytes.reader = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let before = buf.filled().len();
        let result = Pin::new(inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = result {
            bytes.received.extend_from_slice(&buf.filled()[before..]);
        }
        result
    }
}

impl AsyncWrite for Tap {
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let Tap(inner, bytes) = self.get_mut();
        let result = Pin::new(inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = result {
            bytes.lock().sent.extend_from_slice(&buf[..n]);
        }
        result
    }
}

struct Observed {
    transport: IrohTransport,
    streams: Mutex<Vec<Arc<Mutex<Bytes>>>>,
}

impl HostTransport for Observed {
    fn name(&self) -> &'static str {
        self.transport.name()
    }
    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            check_loopback(target);
            let bytes = Arc::new(Mutex::new(Bytes::default()));
            {
                let mut streams = self.streams.lock();
                let priority = (!streams.is_empty()).then_some(deskpane_iroh::FILE_STREAM_PRIORITY);
                assert_eq!(target.stream_priority, priority);
                streams.push(bytes.clone());
            }
            let mut c = self.transport.connect(target).await?;
            assert!(c.iroh_connection.is_some() && c.endpoint.is_some());
            c.stream = Box::new(Tap(c.stream, bytes));
            Ok(c)
        })
    }
}

fn frame(bytes: &mut &[u8]) -> MessageBody {
    let len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    let (frame, rest) = bytes.split_at(4 + len);
    *bytes = rest;
    decode_frame(frame).unwrap().body
}

fn frames(mut bytes: &[u8]) -> Vec<MessageBody> {
    let mut messages = Vec::new();
    while !bytes.is_empty() {
        messages.push(frame(&mut bytes));
    }
    messages
}

struct Visit {
    host: Arc<HostRuntime>,
    source: Source,
    destination: Arc<Destination>,
    network: Arc<Observed>,
    delivered: Vec<(String, ClipboardImage)>,
}

impl Visit {
    // Recheck the full history even during the quiet intervals. Neither an
    // extra offer nor a second attempt at opening an upload is acceptable.
    fn check(&self) -> (Vec<u64>, Vec<bool>, usize, usize) {
        let streams = self.network.streams.lock();
        let count = self.delivered.len();
        assert_eq!(streams.len(), 1 + count);
        let control = streams[0].lock();
        let mut offers = Vec::new();
        let mut echoes = Vec::new();
        let mut toggles = Vec::new();
        for msg in frames(&control.sent) {
            match msg {
                MessageBody::ClipboardImageOffer(offer) => offers.push(offer),
                MessageBody::ClipboardPolicy { generation } => echoes.push(generation),
                MessageBody::ClipboardToggle(toggle) => toggles.push(toggle.enabled),
                MessageBody::ClipboardImageAck(_) | MessageBody::ClipboardUpdate(_) => {
                    panic!("unexpected reply or text")
                }
                _ => {}
            }
        }
        let mut policies = Vec::new();
        let mut acks = Vec::new();
        let mut states = Vec::new();
        for msg in frames(&control.received) {
            match msg {
                MessageBody::Welcome(w) => {
                    assert!(w.clipboard_enabled && w.capabilities.clipboard_image);
                    assert!(w.capabilities.clipboard_policy.is_some_and(|g| g != 0));
                    policies.push(w.capabilities.clipboard_policy.unwrap());
                }
                MessageBody::ClipboardPolicy { generation } => policies.push(generation),
                MessageBody::ClipboardImageState { enabled, .. } => states.push(enabled),
                MessageBody::ClipboardImageAck(ack) => acks.push(ack),
                MessageBody::ClipboardImageOffer(_) | MessageBody::ClipboardUpdate(_) => panic!("echo"),
                _ => {}
            }
        }
        assert_eq!(states.last(), Some(&true));
        assert_eq!(echoes.as_slice(), &policies[1..]);
        assert_eq!(offers.len(), count);
        assert_eq!(acks.len(), count * 2);
        assert_eq!(self.destination.writes.load(SeqCst), count);
        assert_eq!(
            self.destination.mock.clipboard_image().as_ref(),
            self.delivered.last().map(|(_, image)| image)
        );
        let mut size = 0;
        for (index, (id, image)) in self.delivered.iter().enumerate() {
            let offer = &offers[index];
            assert!(&offer.update_id == id && offer.host_seq.is_none());
            let upload = streams[index + 1].lock();
            let mut data = upload.sent.as_slice();
            let MessageBody::Hello(hello) = frame(&mut data) else {
                panic!("missing upload hello")
            };
            assert!(matches!(hello.session, Some(SessionRequest::ClipboardImage {
                update_id, direction: ClipboardImageDirection::Upload
            }) if update_id == *id));
            assert!(matches!(decode_frame(&upload.received).unwrap().body,
                MessageBody::Welcome(w) if w.capabilities.clipboard_image));
            let png = EncodedImage::from_offer(offer, data.to_vec()).unwrap();
            assert_eq!(&png.decode().unwrap(), image);
            size = data.len();
            let pair = &acks[2 * index..2 * index + 2];
            assert!(
                pair.iter()
                    .all(|ack| &ack.update_id == id && ack.reason.is_none())
            );
            assert_eq!(pair[0].host_seq, pair[1].host_seq);
            assert_eq!(pair[0].stage, ClipboardImageStage::Accepted);
            assert_eq!(pair[1].stage, ClipboardImageStage::Applied);
        }
        let reads: Vec<_> = (1..=count as i64).map(|i| i * 2).collect();
        assert_eq!(self.source.0.lock().reads, reads);
        (policies, toggles, states.len(), size)
    }
}

impl Session<'_, Visit> {
    fn observe(&mut self, ms: u64) -> u128 {
        let start = Instant::now();
        self.until("connected observation window", |ctrl| {
            assert!(ctrl.host_link().is_connected());
            start.elapsed() >= Duration::from_millis(ms)
        });
        start.elapsed().as_millis()
    }

    fn switch(&mut self, host: bool, on: bool) {
        if host {
            shared_runtime()
                .block_on(self.host.host.set_clipboard_allowed(on))
                .unwrap();
            assert_eq!(self.host.host.store.load_state().unwrap().clipboard_blocked, !on);
        } else {
            self.ctrl.update(self.app, |ctrl, _| {
                let id = ctrl.media_host_id.clone().unwrap();
                ctrl.set_clipboard_sync(&id, on);
                assert_eq!(ctrl.clipboard_controller.enabled, on);
                if !on {
                    assert!(!ctrl.access.lease.permitted());
                }
            });
        }
    }

    /// The network side of the client has heard that the Host closed and
    /// reopened, and answered on the same stream. The controller has not. A
    /// poll before that still has a good grant and rightly reads the copy.
    fn policy_answered(&self, before: u64) {
        let control = self.host.network.streams.lock()[0].clone();
        let start = Instant::now();
        loop {
            let last = downloads::complete(&control.lock().sent).filter_map(|msg| match msg {
                MessageBody::ClipboardPolicy { generation } => Some(generation),
                _ => None,
            }).last();
            if last.is_some_and(|generation| generation != 0 && generation != before) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(15), "no answer to the new policy, last={last:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn round_trip(&mut self, host: bool, rapid: bool) -> String {
        let (before, toggles, states_before, _) = self.host.check();
        let (old, grant) = self.ctrl.read_with(self.app, |ctrl, _| {
            assert!(ctrl.access.lease.permitted());
            let ImageAccess::Granted(grant) = ctrl.host_client.image_access() else {
                panic!("no image grant")
            };
            assert!(grant.is_live());
            (ctrl.access.lease.generation(), grant)
        });
        let index = self.host.delivered.len() + 1;
        println!("round {index}: closing");
        // In the rapid case there is no controller tick or event pump between
        // switches. The Host and the transport still run independently.
        let closed_ms = if rapid && !host {
            let source = self.host.source.clone();
            self.ctrl.update(self.app, |ctrl, _| {
                let id = ctrl.media_host_id.clone().unwrap();
                ctrl.set_clipboard_sync(&id, false);
                assert!(!ctrl.access.lease.permitted() && !grant.is_live());
                source.copy_image(index as u8);
                ctrl.set_clipboard_sync(&id, true);
            });
            0
        } else {
            self.switch(host, false);
            if !rapid {
                self.until("access off", |ctrl| {
                    !ctrl.access.lease.permitted() && ctrl.clipboard_controller.images == ImageSharing::No
                });
                assert!(!grant.is_live());
            }
            self.host.source.copy_image(index as u8);
            let elapsed = if rapid { 0 } else { self.observe(250) };
            self.switch(host, true);
            if rapid {
                self.policy_answered(*before.last().unwrap());
            }
            elapsed
        };
        self.until("new lease and negotiated image permission", |ctrl| {
            ctrl.access.lease.permitted()
                && ctrl.access.lease.generation() != old
                && ctrl.clipboard_controller.images == ImageSharing::Yes
        });
        assert!(!grant.is_live());
        let quiet_ms = self.observe(400);
        let baseline = self.host.source.0.lock().baseline.unwrap();
        assert_eq!(baseline, 2 * index as i64 - 1);
        let (policies, after, states, _) = self.host.check();
        assert!(states > states_before);
        let changes = &policies[before.len()..];
        if host {
            assert_ne!(policies.last(), before.last());
            assert_ne!(policies.last(), Some(&0));
            if !rapid {
                assert!(changes.contains(&0));
            }
        } else {
            assert_eq!(&after[toggles.len()..], &[false, true]);
        }
        println!("round {index}: new baseline, no replay");
        let fresh = self.host.source.copy_image(100 + index as u8);
        self.shortcut();
        assert!(self.waiting());
        let id = self.ctrl.read_with(self.app, |ctrl, _| {
            ctrl.clipboard_controller.pending_update_id().unwrap().to_owned()
        });
        assert!(self.host.delivered.iter().all(|(prev, _)| prev != &id));
        let destination = self.host.destination.clone();
        self.until("host application and confirmed paste", |ctrl| {
            !ctrl.clipboard_controller.unconfirmed()
                && ctrl.input_controller.paste_waiting_since().is_none()
                && destination.writes.load(SeqCst) == index
        });
        self.host.delivered.push((id, fresh));
        let echo_ms = self.observe(400);
        let (_, _, _, size) = self.host.check();
        let keys: Vec<_> = destination
            .mock
            .recorded_inputs()
            .into_iter()
            .filter_map(|key| match key {
                RecordedInput::Key {
                    key: KeyCode::KeyV,
                    pressed,
                    repeat: false,
                } => Some(pressed),
                _ => None,
            })
            .collect();
        assert_eq!(keys, [true, false].repeat(index));
        let new = self
            .ctrl
            .read_with(self.app, |ctrl, _| ctrl.access.lease.generation());
        let notices = changes.len();
        let confirmations = states - states_before;
        format!("{old} {new} {baseline} {notices} {confirmations} {closed_ms} {quiet_ms} {size} {echo_ms}")
    }
}

#[test]
fn fresh_images_after_reopening() {
    isolate();
    assert!(std::env::var_os("DESKPANE_PASTEBOARD").is_none());
    assert!(std::env::var_os("DESKPANE_TEST_ADDRESS").is_none());
    let destination = Arc::new(Destination::default());
    let (_dir, host, server, record, transport) = loopback_host(destination.clone());
    let network = Arc::new(Observed {
        transport,
        streams: Mutex::default(),
    });
    let (client, events) = HostSessionClient::new(network.clone());
    let (events, gate) = downloads::hold_second_ready(events);
    // Advertise the in-memory board's capabilities. Only the Host grants access.
    client.set_local_clipboard(true);
    client.set_local_images(true);
    let source = Source::default();
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    ctrl.update(&mut app, |ctrl, cx| {
        assert!(ctrl.video_devices.is_empty() && ctrl.current_frame.is_none());
        assert!(ctrl.audio_snapshot.inputs.is_empty() && ctrl.audio_snapshot.outputs.is_empty());
        ctrl.host_client = Arc::new(client);
        ctrl._host_task = AppController::spawn_host_events(events, cx);
        ctrl.local_clipboard = Box::new(source.clone());
    });
    let mut s = Session {
        app: &mut app,
        ctrl,
        host: Visit {
            host,
            source,
            destination,
            network,
            delivered: Vec::new(),
        },
    };
    s.save(&record);
    s.connect(&record.host_id);
    s.until("image capability confirmed", |ctrl| {
        ctrl.clipboard_controller.images == ImageSharing::Yes
    });
    let mut results = Vec::new();
    for (host, rapid) in [(true, false), (false, false), (true, true), (false, true)] {
        results.push(s.round_trip(host, rapid));
    }
    downloads::exercise(&mut s, gate);
    s.ctrl.update(s.app, |ctrl, _| ctrl.disconnect_host());
    shared_runtime().block_on(server.shutdown());
    std::fs::write(
        crate::platform::profile_dir().join("image-quic"),
        results.join("\n"),
    )
    .unwrap();
}

/// What the Host's clipboard holds, how often it was written, how many uploads
/// were opened, and how often V was pressed and let go there.
type Remote = (Option<String>, Option<ClipboardImage>, usize, usize, Vec<bool>);

impl Session<'_, Visit> {
    fn remote(&self) -> Remote {
        let Destination { mock, writes } = &*self.host.destination;
        let keys = mock.recorded_inputs().into_iter().filter_map(|input| match input {
            RecordedInput::Key { key: KeyCode::KeyV, pressed, repeat: false } => Some(pressed),
            _ => None,
        });
        (
            mock.get_clipboard_text().unwrap(), mock.clipboard_image(), writes.load(SeqCst),
            self.host.network.streams.lock().len(), keys.collect(),
        )
    }

    /// Copies and pastes at once. Returns the id under which the copy leaves.
    fn copy_and_paste(&mut self, image: Option<u8>, text: &'static str) -> String {
        match image {
            Some(shade) => drop(self.host.source.copy_image(shade)),
            None => self.host.source.copy_text(text),
        }
        self.shortcut();
        assert!(self.waiting());
        self.ctrl.read_with(self.app, |ctrl, _| {
            ctrl.clipboard_controller.pending_update_id().unwrap().to_owned()
        })
    }

    /// A copy that arrives, and is then pasted once.
    fn arrives(&mut self, image: Option<u8>, text: &'static str) {
        let keys = self.remote().4;
        self.copy_and_paste(image, text);
        self.until("confirmed paste", |ctrl| {
            !ctrl.clipboard_controller.unconfirmed() && ctrl.input_controller.paste_waiting_since().is_none()
        });
        let destination = self.host.destination.clone();
        self.until("V on the Host", |_| {
            destination.mock.recorded_inputs().iter()
                .filter(|i| matches!(i, RecordedInput::Key { key: KeyCode::KeyV, repeat: false, .. })).count()
                == keys.len() + 2
        });
        let now = self.remote();
        assert_eq!(now.4, [keys, vec![true, false]].concat());
        match image {
            Some(_) => assert_eq!(now.1, self.host.source.0.lock().image),
            None => assert_eq!(now.0.as_deref(), Some(text)),
        }
    }
}

/// The Host closed its clipboard, and the news of it is still on the way. The
/// client has a good permission and sends a copy, which the Host must refuse.
/// The paste of that copy must not insert what the Host had before.
#[test]
fn a_copy_that_crosses_the_notice_is_refused_and_never_pastes_the_older_one() {
    isolate();
    let destination = Arc::new(Destination::default());
    let (_dir, host, server, record, transport) = loopback_host(destination.clone());
    let network = Arc::new(Observed { transport, streams: Mutex::default() });
    let (client, events) = HostSessionClient::new(network.clone());
    client.set_local_clipboard(true);
    client.set_local_images(true);
    let source = Source::default();
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    ctrl.update(&mut app, |ctrl, cx| {
        assert!(ctrl.video_devices.is_empty() && ctrl.current_frame.is_none());
        ctrl.host_client = Arc::new(client);
        ctrl._host_task = AppController::spawn_host_events(events, cx);
        ctrl.local_clipboard = Box::new(source.clone());
    });
    let visit = Visit { host, source, destination, network, delivered: Vec::new() };
    let mut s = Session { app: &mut app, ctrl, host: visit };
    s.save(&record);
    s.connect(&record.host_id);
    let open = |ctrl: &AppController| {
        ctrl.access.lease.permitted() && ctrl.clipboard_controller.images == ImageSharing::Yes
    };
    s.until("image capability confirmed", open);
    let control = s.host.network.streams.lock()[0].clone();
    let policies = |control: &Mutex<Bytes>| downloads::policies(&control.lock());

    // Text and images are refused in different places. The Host may also have
    // opened again before the copy gets there.
    for (image, reopened) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("image={image}, reopened={reopened}");
        println!("{case}");
        s.arrives(image.then_some(1), "older");
        s.ctrl.update(s.app, |ctrl, _| ctrl.session_toast = None);
        let (before, known) = (s.remote(), policies(&control));

        control.lock().held = true;
        s.switch(true, false);
        if reopened {
            s.switch(true, true);
        }
        let id = s.copy_and_paste(image.then_some(2), "crossing");
        s.until("the copy left", |_| {
            downloads::complete(&control.lock().sent).any(|msg| match msg {
                MessageBody::ClipboardUpdate(update) => !image && update.update_id == id && update.text == "crossing",
                MessageBody::ClipboardImageOffer(offer) => image && offer.update_id == id,
                _ => false,
            })
        });
        assert_eq!(policies(&control), known, "the notice got through: {case}");
        assert!(s.waiting(), "{case}");

        release(&control);
        let answer = |control: &Mutex<Bytes>| {
            downloads::complete(&control.lock().received).find_map(|msg| match msg {
                MessageBody::ClipboardAck(ack) if ack.update_id == id => Some((ack.applied, ack.reason)),
                MessageBody::ClipboardImageAck(ack) if ack.update_id == id => {
                    Some((ack.stage != ClipboardImageStage::Rejected, ack.reason))
                }
                _ => None,
            })
        };
        s.until("the Host answered", |_| answer(&control).is_some());
        let reason = if image { "not_allowed" } else { "clipboard_sync_disabled" };
        assert_eq!(answer(&control), Some((false, Some(reason.into()))), "{case}");
        assert!(policies(&control).len() > known.len(), "the answer overtook the notice: {case}");
        s.until("the paste is over", |ctrl| ctrl.input_controller.paste_waiting_since().is_none());
        assert!(s.ctrl.read_with(s.app, |ctrl, _| ctrl.session_toast.is_some()), "refused without a word: {case}");

        // The new permission follows the answer on the same stream, so the
        // controller has seen both when it is open again.
        if !reopened {
            s.switch(true, true);
        }
        let last = known.last().copied();
        s.until("the new permission", |ctrl| {
            open(ctrl) && policies(&control).last().is_some_and(|&policy| policy != 0 && Some(policy) != last)
        });
        s.app.run_until_parked();
        assert_eq!(s.remote(), before, "{case}");

        // The Host still has the older one, so pasting again does not help.
        s.shortcut();
        assert!(!s.waiting(), "{case}");
        s.ctrl.update(s.app, |ctrl, _| ctrl.on_periodic_tick(1));
        s.arrives(image.then_some(3), "newer");
        let after = s.remote();
        assert_eq!(after.4.len(), before.4.len() + 2, "pasted something older: {case}");
        assert_eq!(after.2, before.2 + usize::from(image), "{case}");
    }
    s.ctrl.update(s.app, |ctrl, _| ctrl.disconnect_host());
    shared_runtime().block_on(server.shutdown());
}
