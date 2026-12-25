//! An upload has arrived while a copy of the Host's user is still queued. That
//! copy is newer, as it is for `Event::Read`.
use super::*;

impl Reader {
    /// The upload is complete, and the session takes it before anything else.
    async fn receive(&mut self, value: u8) -> Vec<MessageBody> {
        let image = EncodedImage::encode(&pixel(value)).unwrap();
        let incoming = Incoming { update_id: "late".into(), host_seq: 1 };
        let out = self.handle(Event::Received(incoming, Some(image))).await;
        if matches!(self.images.job, Some(Job::Writing(_))) {
            // The write ends before the session gets to the queue.
            self.images.writer.finished().await.unwrap();
        }
        out
    }

    /// The session turns to the text that is queued.
    async fn queued_text(&mut self) -> Vec<MessageBody> {
        let text = self.changes.try_recv().unwrap();
        let mut out = PrioritizedOutboundQueue::default();
        queue_local_text(&mut self.text, &mut self.images, &mut out, "host", text, true).await;
        std::iter::from_fn(|| out.pop().map(|msg| msg.body)).collect()
    }
}

/// What the client hears of the upload.
fn answers(bodies: &[MessageBody]) -> Vec<(&str, ClipboardImageStage, Option<&str>)> {
    bodies
        .iter()
        .filter_map(|body| match body {
            MessageBody::ClipboardImageAck(ack) => Some((&*ack.update_id, ack.stage, ack.reason.as_deref())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_queued_text_wins_over_an_upload_that_just_arrived() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_copy("T");
    let mut out = r.receive(7).await;
    out.extend(r.queued_text().await);
    assert_eq!(r.board.get_clipboard_text().unwrap().as_deref(), Some("T"), "the older image replaced the text");
    assert!(r.board.clipboard_image().is_none());
    assert_eq!(answers(&out), [("late", ClipboardImageStage::Rejected, Some("superseded"))]);
    assert!(matches!(out.last(), Some(MessageBody::ClipboardUpdate(update)) if update.text == "T"));
    assert!(r.images.job.is_none());
}

#[tokio::test]
async fn a_queued_image_wins_over_an_upload_that_just_arrived() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_image_copy(pixel(5));
    let mut out = r.receive(7).await;
    r.images.copies.as_mut().unwrap().try_recv().unwrap();
    out.extend(r.handle(Event::Copied).await);
    assert!(r.board.clipboard_image() == Some(pixel(5)), "the older image replaced the newer one");
    assert_eq!(answers(&out), [("late", ClipboardImageStage::Rejected, Some("superseded"))]);
    r.download(5).await;
}

/// The Host's own write is announced like a copy. It is not news, so the image
/// only waits for its turn.
#[tokio::test]
async fn a_queued_echo_does_not_cost_the_upload() {
    let mut r = Reader::new().await;
    let update = deskpane_protocol::ClipboardUpdate {
        update_id: "text".into(),
        source_device_id: "peer".into(),
        host_seq: None,
        text: "ours".into(),
    };
    assert!(r.text.handle_remote_update(&update, true).1);
    r.board.set_clipboard_text("ours").unwrap();
    assert!(r.receive(7).await.is_empty());
    assert!(r.images.waiting_for_text(&r.changes));
    assert_eq!(r.board.get_clipboard_text().unwrap().as_deref(), Some("ours"), "too early");
    assert!(r.queued_text().await.is_empty());

    assert!(!r.images.waiting_for_text(&r.changes));
    let event = r.images.next().await;
    assert!(matches!(&event, Event::Received(incoming, Some(_)) if incoming.update_id == "late"));
    assert!(r.handle(event).await.is_empty());
    let event = r.images.next().await;
    assert_eq!(answers(&r.handle(event).await), [("late", ClipboardImageStage::Applied, None)]);
    assert!(r.board.clipboard_image() == Some(pixel(7)));
}

/// The upload is held back without losing its permission check.
#[tokio::test]
async fn an_upload_that_waited_still_needs_permission() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_copy("T");
    assert!(r.receive(7).await.is_empty());
    assert!(matches!(r.images.job, Some(Job::Receiving(..))));
    r.images.runtime.state.lock().await.clipboard_blocked = true;
    r.changes.try_recv().unwrap();
    let event = r.images.next().await;
    assert_eq!(answers(&r.handle(event).await), [("late", ClipboardImageStage::Rejected, Some("not_allowed"))]);
    assert_eq!(r.board.get_clipboard_text().unwrap().as_deref(), Some("T"));
    assert!(r.images.job.is_none());
}

/// Text of the desktop never moves on behind a relay, so nothing waits for it.
#[tokio::test]
async fn text_that_nobody_takes_does_not_hold_up_the_relay() {
    let mut r = Reader::with_relay(true).await;
    r.board.simulate_local_clipboard_copy("T");
    assert!(!r.changes.is_empty());
    assert!(r.receive(7).await.is_empty());
    assert!(matches!(r.images.job, Some(Job::Relaying(..))));
    let incoming = Incoming { update_id: "late".into(), host_seq: 1 };
    r.images.job = Some(Job::Receiving(incoming, Box::pin(std::future::pending())));
    assert!(!r.images.waiting_for_text(&r.changes));
}

/// A whole session of a client that may exchange text, images and files.
struct Visit {
    dir: tempfile::TempDir,
    board: Arc<MockDesktopBackend>,
    runtime: Arc<HostRuntime>,
    hello: Hello,
    stream: tokio::io::DuplexStream,
}

impl Visit {
    async fn open(relay: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // A session compares the pairing with the saved one.
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        let r = Reader::new().await;
        state.paired_clients = r.images.runtime.state.lock().await.paired_clients.clone();
        state.paired_clients[0].file_transfer_enabled = true;
        store.save_state(&state).unwrap();
        let board = r.board.clone();
        let mut runtime = HostRuntime::new(store, state, board.clone(), false, None);
        if relay {
            runtime.service_clipboard = Some(crate::service_clipboard::ServiceClipboard::new(true, || true));
        }
        let runtime = Arc::new(runtime);
        let (stream, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(crate::session::handle_connection(server, runtime.clone()));
        let hello = Hello {
            client_id: "peer".into(),
            client_name: "peer".into(),
            auth_token: "token".into(),
            capabilities: Capabilities {
                clipboard_text: true,
                clipboard_image: true,
                clipboard_policy: Some(0),
                control_state: true,
                desktop_input: true,
                keyboard: true,
                mouse_absolute: true,
                file_clipboard: true,
                file_clipboard_state: true,
                ..Default::default()
            },
            session: Some(deskpane_protocol::SessionRequest::Desktop),
        };
        let mut visit = Self { dir, board, runtime, hello, stream };
        visit.send(MessageBody::Hello(visit.hello.clone())).await;
        let control = deskpane_protocol::ControlState { active: true, reason: "test".into(), text_control_epoch: None };
        visit.send(MessageBody::ControlState(control)).await;
        let (mut images, mut files) = (false, false);
        while !(images && files) {
            match visit.next().await {
                MessageBody::ClipboardImageState { enabled, .. } => images = enabled,
                MessageBody::FileClipboardState { enabled, .. } => files = enabled,
                _ => {}
            }
        }
        visit
    }

    async fn send(&mut self, body: MessageBody) {
        let message = deskpane_protocol::WireMessage::v1(body);
        deskpane_protocol::write_message(&mut self.stream, &message).await.unwrap();
    }

    async fn next(&mut self) -> MessageBody {
        loop {
            let read = deskpane_protocol::read_message(&mut self.stream);
            let read = tokio::time::timeout(Duration::from_secs(5), read).await;
            match read.expect("the session is stuck").unwrap().unwrap().body {
                body @ MessageBody::ClipboardPolicy { .. } => self.send(body).await,
                body => return body,
            }
        }
    }

    /// The session waits for the bytes of this image. Sending them completes it.
    async fn upload(&mut self, id: &str) -> (EncodedImage, tokio::sync::oneshot::Sender<EncodedImage>) {
        let image = EncodedImage::encode(&pixel(7)).unwrap();
        self.send(MessageBody::ClipboardImageOffer(image.offer(id.into(), "peer".into(), None))).await;
        assert_eq!(self.answer(id).await.0, ClipboardImageStage::Accepted);
        let generation = self.runtime.image_clipboard_generation(&self.hello).await;
        (image, self.runtime.image_transfers.claim_upload("peer", id, generation).unwrap())
    }

    async fn answer(&mut self, id: &str) -> (ClipboardImageStage, Option<String>) {
        loop {
            match self.next().await {
                MessageBody::ClipboardImageAck(ack) if ack.update_id == id => return (ack.stage, ack.reason),
                _ => {}
            }
        }
    }

    fn file(&self, name: &str) -> std::path::PathBuf {
        let file = self.dir.path().join(name);
        std::fs::write(&file, name).unwrap();
        file
    }
}

/// A whole session, whose upload and whose next local copy are ready at once.
/// It picks one at random, and a write that started can still be cancelled for
/// a moment, hence the rounds. The cases above cover images.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_never_writes_an_upload_over_a_queued_copy() {
    let mut visit = Visit::open(false).await;
    let file = visit.file("T.txt");
    let (board, runtime) = (visit.board.clone(), visit.runtime.clone());

    // The session needs this lock before it handles text. Someone else has it
    // now and then, which gives a write that started the time to finish.
    let busy = runtime.clone();
    let busy = tokio::spawn(async move {
        loop {
            let state = busy.state.lock().await;
            tokio::time::sleep(Duration::from_micros(300)).await;
            drop(state);
            tokio::time::sleep(Duration::from_micros(300)).await;
        }
    });
    let mut lost = Vec::new();
    for round in 0..600 {
        let newer = ["text", "files"][round % 2];
        let (id, text) = (format!("up-{round}"), format!("T-{round}"));
        let (image, done) = visit.upload(&id).await;
        // More to choose from, so that the copy is not always the next.
        for seq in 0..8 {
            let ping = deskpane_protocol::Ping { seq, sent_at_ms: 0 };
            visit.send(MessageBody::Ping(ping)).await;
        }
        match newer {
            "text" => board.simulate_local_clipboard_copy(&text),
            _ => board.simulate_local_clipboard_files_copy(vec![file.clone()]),
        }
        let _ = done.send(image);
        let stage = visit.answer(&id).await;
        let kept = match newer {
            "text" => board.get_clipboard_text().unwrap() == Some(text),
            // The mock keeps the last image next to the files.
            _ => board.clipboard_image() != Some(pixel(7)),
        };
        if !kept || stage != (ClipboardImageStage::Rejected, Some("superseded".into())) {
            lost.push((newer, kept, stage));
        }
    }
    busy.abort();
    let of = |kind| lost.iter().filter(|(newer, ..)| *newer == kind).count();
    assert!(lost.is_empty(), "the older image won over {} texts and {} times over files", of("text"), of("files"));
}

/// The user's desktop behind a relay. It writes an image as soon as there is
/// one, on a thread of its own.
struct Desk {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Desk {
    fn new(runtime: Arc<HostRuntime>, board: Arc<MockDesktopBackend>) -> Self {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = stop.clone();
        let thread = std::thread::spawn(move || {
            let relay = runtime.service_clipboard.as_ref().unwrap();
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(write) = relay.take_image_write() {
                    // The point of no return comes at once, as for a small
                    // image. Converting it first would only hide the race.
                    let applied = !write.result.is_closed() && write.grant.holds()
                        && board.set_clipboard_image(&write.image, &|| true).is_ok();
                    let _ = write.result.send(applied);
                }
                std::hint::spin_loop();
            }
        });
        Self { stop, thread: Some(thread) }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = self.thread.take().unwrap().join();
    }
}

/// The upload is complete and the session waits for its last permission check,
/// on a lock that this test holds, when the user copies something. The session
/// may look at either first afterwards. It rarely starts with the image when
/// text is ready as well, hence the rounds.
async fn copied_during_the_last_check(files: bool) {
    let mut visit = Visit::open(true).await;
    let _desk = Desk::new(visit.runtime.clone(), visit.board.clone());
    let runtime = visit.runtime.clone();
    let relay = runtime.service_clipboard.as_ref().unwrap();
    let mut lost = 0;
    let rounds = if files { 60 } else { 500 };
    for round in 0..rounds {
        let id = format!("up-{round}");
        let (image, done) = visit.upload(&id).await;
        visit.board.simulate_local_clipboard_copy("before");
        let busy = runtime.state.lock().await;
        done.send(image).unwrap();
        // The session is on this thread too, and gets as far as the lock.
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        if files {
            let file = visit.file(&format!("{round}.txt"));
            visit.board.simulate_local_clipboard_files_copy(vec![file]);
        } else {
            let text = format!("T-{round}");
            visit.board.simulate_local_clipboard_copy(&text);
            relay.publish(relay.generation(), text);
        }
        // Next in line after the session, which needs the lock again for text.
        // That gives the relay time for whatever the session handed over.
        let mut again = Box::pin(runtime.state.lock());
        tokio::select! {
            biased;
            _ = &mut again => unreachable!(),
            () = std::future::ready(()) => {}
        }
        drop(busy);
        let again = again.await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        drop(again);
        let answer = visit.answer(&id).await;
        let kept = visit.board.clipboard_image().is_none();
        if !kept || answer != (ClipboardImageStage::Rejected, Some("superseded".into())) {
            lost += 1;
        }
    }
    assert_eq!(lost, 0, "the older image won in some of {rounds} rounds");
}

#[tokio::test]
async fn text_copied_during_the_last_check_wins_behind_a_relay() {
    copied_during_the_last_check(false).await;
}

#[tokio::test]
async fn files_copied_during_the_last_check_win_behind_a_relay() {
    copied_during_the_last_check(true).await;
}

/// Everyday use behind a relay. The second notice of files that the client
/// already knows, or the echo of its own text, is no reason to drop its image.
#[tokio::test]
async fn an_upload_arrives_despite_repeated_files_and_an_echo() {
    let mut visit = Visit::open(true).await;
    let _desk = Desk::new(visit.runtime.clone(), visit.board.clone());
    let runtime = visit.runtime.clone();
    let relay = runtime.service_clipboard.as_ref().unwrap();
    let applied = (ClipboardImageStage::Applied, None);

    let (image, done) = visit.upload("plain").await;
    done.send(image).unwrap();
    assert_eq!(visit.answer("plain").await, applied);
    assert!(visit.board.clipboard_image() == Some(pixel(7)));

    let file = visit.file("F.txt");
    visit.board.simulate_local_clipboard_files_copy(vec![file.clone()]);
    while !matches!(visit.next().await, MessageBody::FileClipboardUpdate(_)) {}
    let (image, done) = visit.upload("files").await;
    visit.board.simulate_local_clipboard_files_copy(vec![file]);
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    done.send(image).unwrap();
    assert_eq!(visit.answer("files").await, applied, "a repeated notice");

    let update = deskpane_protocol::ClipboardUpdate {
        update_id: "text".into(),
        source_device_id: "peer".into(),
        host_seq: None,
        text: "ours".into(),
    };
    visit.send(MessageBody::ClipboardUpdate(update)).await;
    let write = loop {
        tokio::task::yield_now().await;
        if let Some(write) = relay.take_write() {
            break write;
        }
    };
    write.result.send(true).unwrap();
    while !matches!(visit.next().await, MessageBody::ClipboardAck(ack) if ack.applied) {}
    let (image, done) = visit.upload("echo").await;
    relay.publish(relay.generation(), "ours".into());
    done.send(image).unwrap();
    assert_eq!(visit.answer("echo").await, applied, "an echo");
}

/// The same files again after something else was copied are a new copy.
#[tokio::test]
async fn files_copied_again_after_text_still_win() {
    let mut visit = Visit::open(true).await;
    let _desk = Desk::new(visit.runtime.clone(), visit.board.clone());
    let runtime = visit.runtime.clone();
    let relay = runtime.service_clipboard.as_ref().unwrap();
    let file = visit.file("F.txt");
    visit.board.simulate_local_clipboard_files_copy(vec![file.clone()]);
    while !matches!(visit.next().await, MessageBody::FileClipboardUpdate(_)) {}
    visit.board.simulate_local_clipboard_copy("between");
    relay.publish(relay.generation(), "between".into());
    while !matches!(visit.next().await, MessageBody::ClipboardUpdate(_)) {}
    let (image, done) = visit.upload("late").await;
    visit.board.simulate_local_clipboard_files_copy(vec![file]);
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let _ = done.send(image);
    assert_eq!(visit.answer("late").await, (ClipboardImageStage::Rejected, Some("superseded".into())));
    assert!(visit.board.clipboard_image().is_none());
}
