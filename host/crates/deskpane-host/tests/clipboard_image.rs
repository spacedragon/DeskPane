//! The image clipboard between a real Host session and a scripted client.
//! All images are synthetic, and the clipboard is the one of the mock desktop.
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use deskpane_host::{
    clipboard_image::{ClipboardImage, EncodedImage},
    config::{HostStore, PairedClient},
    desktop::{
        mock::{MockDesktopBackend, RecordedInput},
        DesktopBackend,
    },
    image_transfer::{receive_image, send_image},
    service_clipboard::ServiceClipboard,
    session::{handle_connection, HostRuntime},
};
use deskpane_protocol::{
    read_message, write_message, Capabilities, ClipboardAck, ClipboardImageAck,
    ClipboardImageDirection::{self, Download, Upload},
    ClipboardImageOffer, ClipboardImageStage::{self, Accepted, Applied, Rejected},
    ClipboardToggle, ClipboardUpdate, ControlState, Hello, InputEvent, InputEventMessage, KeyCode,
    MessageBody, SessionRequest, WireMessage,
};
use tempfile::TempDir;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};

struct Fixture {
    runtime: Arc<HostRuntime>,
    desktop: Arc<MockDesktopBackend>,
    _dir: TempDir,
}

fn fixture(relay: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients = ["mac", "other"]
        .map(|id| PairedClient {
            kind: Default::default(),
            client_id: id.into(),
            client_name: id.into(),
            auth_token: format!("{id}-token"),
            clipboard_enabled: true,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            // Images must not need this.
            file_transfer_enabled: false,
            paired_at_unix: 1,
        })
        .into();
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut runtime = HostRuntime::new(store, state, desktop.clone(), false, None);
    if relay {
        runtime.service_clipboard = Some(ServiceClipboard::new(true, || true));
    }
    Fixture { runtime: Arc::new(runtime), desktop, _dir: dir }
}

/// Model a busy session that observes both commits together. The current
/// thread owns that session, so drive the two saves on another thread.
fn reopen_before_session_runs(fx: &Fixture) {
    std::thread::scope(|scope| {
        scope.spawn(|| {
            tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
                .block_on(within(async {
                    fx.runtime.set_clipboard_allowed(false).await.unwrap();
                    fx.runtime.set_clipboard_allowed(true).await.unwrap();
                }));
        }).join().unwrap();
    });
}

async fn within<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), work).await.expect("timed out")
}

/// Connects and returns the first answer.
async fn open(
    fx: &Fixture,
    client: &str,
    capabilities: Capabilities,
    session: SessionRequest,
) -> (DuplexStream, MessageBody) {
    let (mut stream, server) = duplex(64 * 1024);
    tokio::spawn(handle_connection(server, fx.runtime.clone()));
    let hello = WireMessage::v1(MessageBody::Hello(Hello {
        client_id: client.into(),
        client_name: client.into(),
        auth_token: format!("{client}-token"),
        capabilities,
        session: Some(session),
    }));
    write_message(&mut stream, &hello).await.unwrap();
    let answer = within(read_message(&mut stream)).await.unwrap().unwrap().body;
    (stream, answer)
}

fn modern() -> Capabilities {
    Capabilities {
        clipboard_text: true,
        clipboard_image: true,
        clipboard_policy: Some(0),
        control_state: true,
        desktop_input: true,
        keyboard: true,
        mouse_absolute: true,
        ..Default::default()
    }
}

/// Confirms every change of policy like a real client, unless a test does so.
struct Desktop {
    stream: DuplexStream,
    policies: Vec<u64>,
    confirms: bool,
}

impl Desktop {
    /// Connects, takes control and waits until images are allowed.
    async fn connect(fx: &Fixture) -> Self {
        let mut session = Self::watch(fx, modern()).await;
        session.control(true).await;
        session.enabled(true).await;
        session
    }

    async fn watch(fx: &Fixture, capabilities: Capabilities) -> Self {
        let images = capabilities.clipboard_image && capabilities.clipboard_policy.is_some();
        let (stream, answer) = open(fx, "mac", capabilities, SessionRequest::Desktop).await;
        let MessageBody::Welcome(welcome) = answer else { panic!("{answer:?}") };
        assert_eq!(welcome.capabilities.clipboard_image, images);
        Self { stream, policies: Vec::from_iter(welcome.capabilities.clipboard_policy), confirms: true }
    }

    async fn send(&mut self, body: MessageBody) {
        write_message(&mut self.stream, &WireMessage::v1(body)).await.unwrap();
    }

    async fn control(&mut self, active: bool) {
        let reason = "user_toggle".into();
        self.send(MessageBody::ControlState(ControlState { text_control_epoch: None, active, reason })).await;
    }

    /// The next message about the clipboard.
    async fn next(&mut self) -> MessageBody {
        loop {
            let body = within(read_message(&mut self.stream)).await.unwrap().unwrap().body;
            if let MessageBody::ClipboardPolicy { generation } = body {
                self.policies.push(generation);
                if self.confirms {
                    self.send(body).await;
                }
                continue;
            }
            if matches!(
                body,
                MessageBody::ClipboardUpdate(_)
                    | MessageBody::ClipboardAck(_)
                    | MessageBody::ClipboardImageState { .. }
                    | MessageBody::ClipboardImageOffer(_)
                    | MessageBody::ClipboardImageAck(_)
            ) {
                return body;
            }
        }
    }

    /// Passes confirmations on the way to the wanted one.
    async fn enabled(&mut self, wanted: bool) {
        loop {
            match self.next().await {
                MessageBody::ClipboardImageState { enabled, .. } if enabled == wanted => return,
                MessageBody::ClipboardImageState { .. } => (),
                // A transfer that ends with its permission says so as well.
                MessageBody::ClipboardImageAck(ack) if ack.stage == Rejected => (),
                other => panic!("{other:?}"),
            }
        }
    }

    async fn offered(&mut self) -> ClipboardImageOffer {
        match self.next().await {
            MessageBody::ClipboardImageOffer(offer) => offer,
            other => panic!("{other:?}"),
        }
    }

    async fn offer(&mut self, id: &str, image: &EncodedImage) {
        let offer = image.offer(id.into(), "mac".into(), None);
        self.send(MessageBody::ClipboardImageOffer(offer)).await;
    }

    async fn answer(&mut self, id: &str) -> (ClipboardImageStage, Option<String>) {
        match self.next().await {
            MessageBody::ClipboardImageAck(ack) => {
                assert_eq!(ack.update_id, id);
                (ack.stage, ack.reason)
            }
            other => panic!("{other:?}"),
        }
    }

    async fn text(&mut self, text: &str) {
        self.send(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: text.into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: text.into(),
        }))
        .await;
    }

    /// Nothing about the clipboard is waiting. A text in the other direction
    /// proves that everything before it was handled.
    async fn silent(&mut self) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.text("marker").await;
        match self.next().await {
            MessageBody::ClipboardAck(ClipboardAck { update_id, .. }) => assert_eq!(update_id, "marker"),
            other => panic!("{other:?}"),
        }
    }
}

fn rejected(reason: &str) -> (ClipboardImageStage, Option<String>) {
    (Rejected, Some(reason.into()))
}

fn picture(shade: u8) -> ClipboardImage {
    // Every alpha value, and colours that premultiplication would destroy.
    let rgba = (0..=255u8).flat_map(|a| [shade, 255 - a, a / 2, a]).collect();
    ClipboardImage::new(32, 8, rgba).unwrap()
}

fn encoded(shade: u8) -> EncodedImage {
    EncodedImage::encode(&picture(shade)).unwrap()
}

async fn pixels(
    fx: &Fixture,
    client: &str,
    update_id: &str,
    direction: ClipboardImageDirection,
) -> Option<DuplexStream> {
    let session = SessionRequest::ClipboardImage { update_id: update_id.into(), direction };
    match open(fx, client, modern(), session).await {
        (stream, MessageBody::Welcome(_)) => Some(stream),
        (_, MessageBody::Error(error)) => {
            assert!(error.fatal);
            None
        }
        (_, other) => panic!("{other:?}"),
    }
}

async fn upload(fx: &Fixture, id: &str, image: &EncodedImage) {
    let mut stream = pixels(fx, "mac", id, Upload).await.expect("accepted");
    within(send_image(&mut stream, image.png(), &Default::default())).await.unwrap();
}

async fn download(fx: &Fixture, offer: &ClipboardImageOffer) -> EncodedImage {
    let mut stream = pixels(fx, "mac", &offer.update_id, Download).await.expect("offered");
    let png = within(receive_image(&mut stream, offer.size_bytes)).await.unwrap();
    EncodedImage::from_offer(offer, png).unwrap()
}

#[tokio::test]
async fn images_keep_every_pixel_in_both_directions() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;

    let image = encoded(1);
    session.offer("up", &image).await;
    assert_eq!(session.answer("up").await, (Accepted, None));
    assert!(fx.desktop.clipboard_image().is_none(), "nothing arrived yet");
    upload(&fx, "up", &image).await;
    assert_eq!(session.answer("up").await, (Applied, None));
    assert!(fx.desktop.clipboard_image().unwrap() == picture(1));

    // The platform reports the write as if the user had copied it.
    fx.desktop.simulate_local_clipboard_image_copy(picture(1));
    session.silent().await;

    fx.desktop.simulate_local_clipboard_image_copy(picture(2));
    let offer = session.offered().await;
    assert!(offer.host_seq.unwrap() > 1);
    let got = download(&fx, &offer).await;
    assert!(got.decode().unwrap() == picture(2));
    // It can be fetched again until the client is done with it.
    download(&fx, &offer).await;
    session
        .send(MessageBody::ClipboardImageAck(ClipboardImageAck {
            update_id: offer.update_id.clone(),
            host_seq: offer.host_seq.unwrap(),
            stage: Applied,
            reason: None,
        }))
        .await;
    session.silent().await;
    assert!(pixels(&fx, "mac", &offer.update_id, Download).await.is_none());
}

#[tokio::test]
async fn an_older_client_sees_text_only() {
    for old in [
        Capabilities { clipboard_image: false, ..modern() },
        // Without the policy it could not tell when images are allowed.
        Capabilities { clipboard_policy: None, ..modern() },
    ] {
        let fx = fixture(false);
        let mut session = Desktop::watch(&fx, old).await;
        session.control(true).await;
        session.offer("up", &encoded(1)).await;
        fx.desktop.simulate_local_clipboard_image_copy(picture(2));
        session.silent().await;
        fx.desktop.simulate_local_clipboard_copy("text");
        assert!(matches!(session.next().await, MessageBody::ClipboardUpdate(u) if u.text == "text"));
        assert!(fx.desktop.clipboard_image().is_none());
    }
}

#[tokio::test]
async fn a_client_that_only_watches_gets_and_changes_nothing() {
    let fx = fixture(false);
    let mut session = Desktop::watch(&fx, modern()).await;
    session.enabled(false).await;
    fx.desktop.simulate_local_clipboard_image_copy(picture(1));
    session.offer("up", &encoded(2)).await;
    assert_eq!(session.answer("up").await, rejected("not_allowed"));
    assert!(pixels(&fx, "mac", "up", Upload).await.is_none());
    // Taking control does not hand out what was copied before.
    session.control(true).await;
    session.enabled(true).await;
    session.silent().await;
    fx.desktop.simulate_local_clipboard_image_copy(picture(3));
    session.offered().await;
}

#[tokio::test]
async fn permission_that_was_withdrawn_does_not_revive_a_transfer() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;
    for by_host in [true, false] {
        let image = encoded(1);
        session.offer("up", &image).await;
        assert_eq!(session.answer("up").await, (Accepted, None));
        let mut uploading = pixels(&fx, "mac", "up", Upload).await.unwrap();
        uploading.write_all(&image.png()[..20]).await.unwrap();
        if by_host {
            for enabled in [false, true] {
                fx.runtime.set_clipboard_enabled("mac", "mac-token", enabled).await.unwrap();
            }
        } else {
            for enabled in [false, true] {
                session.send(MessageBody::ClipboardToggle(ClipboardToggle { enabled })).await;
            }
        }
        // The Host closes the transfer although permission is back.
        assert_eq!(within(uploading.read(&mut [0])).await.unwrap_or(0), 0);
        assert!(pixels(&fx, "mac", "up", Upload).await.is_none());
        session.enabled(true).await;
        while let Ok(Ok(Some(_))) =
            tokio::time::timeout(Duration::from_millis(200), read_message(&mut session.stream)).await
        {}
        assert!(fx.desktop.clipboard_image().is_none());
    }

    fx.desktop.simulate_local_clipboard_image_copy(picture(2));
    let offer = session.offered().await;
    fx.runtime.set_control_enabled(false).await.unwrap();
    assert!(pixels(&fx, "mac", &offer.update_id, Download).await.is_none());
}

/// The local switch of the Host for every device, with a session and with a
/// connection of its own in the middle of each direction.
#[tokio::test]
async fn closing_the_clipboard_of_the_host_ends_images_for_good() {
    for (relay, quickly) in [(false, false), (false, true), (true, false), (true, true)] {
        let fx = fixture(relay);
        let copy = |shade| match &fx.runtime.service_clipboard {
            Some(relay) => relay.publish_image(relay.image_generation(), encoded(shade)),
            None => fx.desktop.simulate_local_clipboard_image_copy(picture(shade)),
        };
        let mut session = Desktop::connect(&fx).await;
        for upload in [true, false] {
            let image = encoded(1);
            let (id, mut moving, direction) = if upload {
                session.offer("up", &image).await;
                assert_eq!(session.answer("up").await, (Accepted, None));
                let mut moving = pixels(&fx, "mac", "up", Upload).await.unwrap();
                moving.write_all(&image.png()[..20]).await.unwrap();
                ("up".to_owned(), moving, Upload)
            } else {
                copy(2);
                let offer = session.offered().await;
                let moving = pixels(&fx, "mac", &offer.update_id, Download).await.unwrap();
                (offer.update_id, moving, Download)
            };
            let before = session.policies.len();
            if quickly {
                reopen_before_session_runs(&fx);
            } else {
                fx.runtime.set_clipboard_allowed(false).await.unwrap();
                session.enabled(false).await;
                assert_eq!(session.policies.last(), Some(&0));
                assert!(pixels(&fx, "mac", &id, direction).await.is_none());
                copy(3);
                session.offer("closed", &image).await;
                assert_eq!(session.answer("closed").await, rejected("not_allowed"));
                fx.runtime.set_clipboard_allowed(true).await.unwrap();
            }
            // What was already in the pipe may still arrive, but no more.
            let _ = within(moving.read_to_end(&mut Vec::new())).await;
            assert!(pixels(&fx, "mac", &id, direction).await.is_none());

            // The first copy after reopening is the first one to be shared.
            session.enabled(true).await;
            copy(4);
            let offer = session.offered().await;
            assert!(download(&fx, &offer).await.decode().unwrap() == picture(4));
            assert_eq!(session.policies.len() - before, if quickly { 1 } else { 2 });
            assert!(fx.desktop.clipboard_image().is_none_or(|i| !relay && i == picture(4)));
        }
        let mut unique = session.policies.clone();
        unique.retain(|p| *p != 0);
        let count = unique.len();
        unique.dedup();
        assert_eq!(unique.len(), count, "a policy came back");
    }
}

/// The Host has read the image, but not offered it when permission ends.
#[tokio::test]
async fn an_image_read_before_closing_is_not_offered_after_reopening() {
    // The session picks either of two waiting events first.
    for _ in 0..8 {
        let fx = fixture(false);
        let mut session = Desktop::connect(&fx).await;
        let (read, pixels) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        *fx.desktop.after_image_read.lock().unwrap() = Some(Box::new(move || {
            read.send(()).unwrap();
            let _ = wait.recv();
        }));
        fx.desktop.simulate_local_clipboard_image_copy(ClipboardImage::new(1, 1, vec![7; 4]).unwrap());
        within(pixels).await.unwrap();
        // Let the encoder run, but do not poll the session until both commits.
        resume.send(()).unwrap();
        reopen_before_session_runs(&fx);
        session.enabled(true).await;
        session.silent().await;
    }
}

/// Through the relay a copy is tagged, so it can overtake the notice.
#[tokio::test]
async fn an_image_copied_right_after_reopening_follows_the_new_policy() {
    let fx = fixture(true);
    let relay = fx.runtime.service_clipboard.as_ref().unwrap();
    let mut session = Desktop::connect(&fx).await;
    let old = relay.image_generation();
    reopen_before_session_runs(&fx);
    relay.publish_image(old, encoded(1));
    relay.publish_image(relay.image_generation(), encoded(2));
    relay.publish(relay.generation(), "then text".into());
    let before = session.policies.len();
    session.enabled(true).await;
    assert_eq!(session.policies.len(), before + 1, "the policy comes first");
    let offer = session.offered().await;
    assert_eq!(offer.sha256, encoded(2).sha256());
    assert!(matches!(session.next().await, MessageBody::ClipboardUpdate(u) if u.text == "then text"));
}

#[tokio::test]
async fn a_late_or_old_confirmation_does_not_let_an_image_in() {
    for relay in [false, true] {
        let fx = fixture(relay);
        let mut session = Desktop::connect(&fx).await;
        session.confirms = false;
        fx.runtime.set_clipboard_allowed(false).await.unwrap();
        fx.runtime.set_clipboard_allowed(true).await.unwrap();
        // The Host allows images again, but this offer may be older.
        session.offer("in flight", &encoded(1)).await;
        session.enabled(true).await;
        let (old, new) = (session.policies[0], *session.policies.last().unwrap());
        assert_ne!(old, new);
        for (id, confirmed) in [("late", old), ("fresh", new)] {
            session.send(MessageBody::ClipboardPolicy { generation: confirmed }).await;
            session.offer(id, &encoded(1)).await;
            let answer = loop {
                match session.next().await {
                    MessageBody::ClipboardImageAck(ack) if ack.update_id == "in flight" => {
                        assert_eq!((ack.stage, ack.reason.as_deref()), (Rejected, Some("not_allowed")));
                    }
                    MessageBody::ClipboardImageAck(ack) => break ack,
                    other => panic!("{other:?}"),
                }
            };
            assert_eq!(answer.update_id, id);
            assert_eq!(answer.stage, if id == "fresh" { Accepted } else { Rejected });
        }
    }
}

/// All pixels are here and only the write is left.
#[tokio::test]
async fn closing_the_clipboard_stops_a_received_image() {
    let fx = fixture(true);
    let relay = fx.runtime.service_clipboard.as_ref().unwrap();
    let mut session = Desktop::connect(&fx).await;
    session.offer("up", &encoded(1)).await;
    session.answer("up").await;
    upload(&fx, "up", &encoded(1)).await;
    let write = within(async {
        loop {
            if let Some(write) = relay.take_image_write() {
                return write;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(write.grant.holds() && !write.result.is_closed());
    fx.runtime.set_clipboard_allowed(false).await.unwrap();
    fx.runtime.set_clipboard_allowed(true).await.unwrap();
    // Without waiting for the session, which only learns of it later.
    assert!(!write.grant.holds());
    session.enabled(true).await;
    assert!(write.result.is_closed());
}

#[tokio::test]
async fn only_the_offered_image_of_this_client_is_taken() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;
    let image = encoded(1);
    session.offer("up", &image).await;
    session.answer("up").await;
    assert!(pixels(&fx, "other", "up", Upload).await.is_none());
    assert!(pixels(&fx, "mac", "guess", Upload).await.is_none());
    assert!(pixels(&fx, "mac", "up", Download).await.is_none());
    // Another picture, and one that breaks off.
    upload(&fx, "up", &encoded(2)).await;
    assert_eq!(session.answer("up").await, rejected("transfer_failed"));
    session.offer("short", &image).await;
    session.answer("short").await;
    let mut stream = pixels(&fx, "mac", "short", Upload).await.unwrap();
    stream.write_all(&image.png()[..20]).await.unwrap();
    drop(stream);
    assert_eq!(session.answer("short").await, rejected("transfer_failed"));
    assert!(fx.desktop.clipboard_image().is_none());
}

#[tokio::test]
async fn a_failed_write_is_never_confirmed() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;
    fx.desktop.simulate_local_clipboard_copy("kept");
    session.next().await;
    fx.desktop.clipboard_busy.store(true, Ordering::SeqCst);
    let image = encoded(1);
    session.offer("up", &image).await;
    session.answer("up").await;
    upload(&fx, "up", &image).await;
    assert_eq!(session.answer("up").await, rejected("write_failed"));
    assert_eq!(fx.desktop.get_clipboard_text().unwrap().as_deref(), Some("kept"));
    fx.desktop.clipboard_busy.store(false, Ordering::SeqCst);
    session.offer("again", &image).await;
    session.answer("again").await;
    upload(&fx, "again", &image).await;
    assert_eq!(session.answer("again").await, (Applied, None));
}

#[tokio::test]
async fn anything_newer_replaces_an_image_on_its_way() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;
    let image = encoded(1);

    // Text of the client.
    session.offer("a", &image).await;
    session.answer("a").await;
    session.text("newer").await;
    assert_eq!(session.answer("a").await, rejected("superseded"));
    assert!(matches!(session.next().await, MessageBody::ClipboardAck(ack) if ack.applied));
    assert!(pixels(&fx, "mac", "a", Upload).await.is_none());

    // Another image of the client.
    session.offer("b", &image).await;
    session.answer("b").await;
    session.offer("c", &image).await;
    assert_eq!(session.answer("b").await, rejected("superseded"));
    assert_eq!(session.answer("c").await, (Accepted, None));

    // Text, then an image, copied on the Host.
    fx.desktop.simulate_local_clipboard_copy("host");
    assert_eq!(session.answer("c").await, rejected("superseded"));
    assert!(matches!(session.next().await, MessageBody::ClipboardUpdate(u) if u.text == "host"));
    session.offer("d", &image).await;
    session.answer("d").await;
    fx.desktop.simulate_local_clipboard_image_copy(picture(2));
    assert_eq!(session.answer("d").await, rejected("superseded"));
    let offer = session.offered().await;

    // Files are not shared with this client, but still replace the image.
    fx.desktop.simulate_local_clipboard_files_copy(vec!["synthetic".into()]);
    session.silent().await;
    assert!(pixels(&fx, "mac", &offer.update_id, Download).await.is_none());
}

/// Most clients may not use files. What the user of the Host copied last still
/// wins, and the client learns nothing about the files.
#[tokio::test]
async fn files_that_are_not_shared_replace_an_image_on_its_way() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;
    let image = encoded(1);
    let files = vec![std::path::PathBuf::from("synthetic")];

    session.offer("up", &image).await;
    assert_eq!(session.answer("up").await, (Accepted, None));
    fx.desktop.simulate_local_clipboard_files_copy(files.clone());
    assert_eq!(session.answer("up").await, rejected("superseded"));
    assert!(pixels(&fx, "mac", "up", Upload).await.is_none());
    assert_eq!(fx.desktop.get_clipboard_files().unwrap(), Some(files.clone()));

    // The older image of the Host can no longer be fetched either. Nothing else
    // is sent in between, since that would end it as well.
    fx.desktop.simulate_local_clipboard_image_copy(picture(2));
    let offer = session.offered().await;
    fx.desktop.simulate_local_clipboard_files_copy(files);
    within(async {
        while pixels(&fx, "mac", &offer.update_id, Download).await.is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    session.text("marker").await;
    loop {
        match within(read_message(&mut session.stream)).await.unwrap().unwrap().body {
            MessageBody::FileClipboardUpdate(update) => panic!("{update:?}"),
            MessageBody::ClipboardAck(ack) => break assert!(ack.applied),
            _ => (),
        }
    }

    // The next copy of the client counts again.
    session.offer("next", &image).await;
    assert_eq!(session.answer("next").await, (Accepted, None));
    upload(&fx, "next", &image).await;
    assert_eq!(session.answer("next").await, (Applied, None));
}

#[tokio::test]
async fn text_copied_again_after_an_image_is_news() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;
    for _ in 0..2 {
        fx.desktop.simulate_local_clipboard_copy("same");
        assert!(matches!(session.next().await, MessageBody::ClipboardUpdate(u) if u.text == "same"));
        fx.desktop.simulate_local_clipboard_image_copy(picture(1));
        session.offered().await;
    }
}

#[tokio::test]
async fn input_and_text_flow_during_an_upload() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;
    let image = encoded(1);
    session.offer("up", &image).await;
    session.answer("up").await;
    let mut stream = pixels(&fx, "mac", "up", Upload).await.unwrap();
    stream.write_all(&image.png()[..20]).await.unwrap();
    let event = InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false };
    session.send(MessageBody::InputEvent(InputEventMessage::display(1, event))).await;
    within(async {
        while !fx.desktop.recorded_inputs().iter().any(|i| matches!(i, RecordedInput::Key { key: KeyCode::KeyA, .. })) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    stream.write_all(&image.png()[20..]).await.unwrap();
    assert_eq!(session.answer("up").await, (Applied, None));
}

#[tokio::test]
async fn a_new_session_starts_without_the_images_of_the_last_one() {
    let fx = fixture(false);
    let mut session = Desktop::connect(&fx).await;
    session.offer("up", &encoded(1)).await;
    session.answer("up").await;
    let mut uploading = pixels(&fx, "mac", "up", Upload).await.unwrap();
    drop(session);
    assert_eq!(within(uploading.read(&mut [0])).await.unwrap_or(0), 0);
    fx.desktop.simulate_local_clipboard_image_copy(picture(2));
    let mut session = Desktop::connect(&fx).await;
    assert!(pixels(&fx, "mac", "up", Upload).await.is_none());
    session.silent().await;
}

/// The part of the helper process that the Windows service relies on.
#[tokio::test]
async fn a_relay_carries_images_and_their_order() {
    let fx = fixture(true);
    let relay = fx.runtime.service_clipboard.as_ref().unwrap();
    assert_eq!(relay.image_generation(), 0);
    let mut session = Desktop::connect(&fx).await;
    let generation = relay.image_generation();
    assert_ne!(generation, 0);

    let image = encoded(1);
    for (id, applied) in [("yes", true), ("no", false)] {
        session.offer(id, &image).await;
        session.answer(id).await;
        upload(&fx, id, &image).await;
        let write = within(async {
            loop {
                if let Some(write) = relay.take_image_write() {
                    return write;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert_eq!(write.image, image);
        write.result.send(applied).unwrap();
        let expected = if applied { (Applied, None) } else { rejected("write_failed") };
        assert_eq!(session.answer(id).await, expected);
    }

    // The last of several copies counts, whatever its kind.
    relay.publish(relay.generation(), "one".into());
    relay.publish_image(generation, encoded(2));
    relay.publish(relay.generation(), "two".into());
    relay.publish_image(generation, encoded(3));
    assert!(matches!(session.next().await, MessageBody::ClipboardUpdate(u) if u.text == "one"));
    session.offered().await;
    assert!(matches!(session.next().await, MessageBody::ClipboardUpdate(u) if u.text == "two"));
    let offer = session.offered().await;
    assert_eq!(download(&fx, &offer).await, encoded(3));

    fx.runtime.set_clipboard_enabled("mac", "mac-token", false).await.unwrap();
    session.enabled(false).await;
    assert_eq!(relay.image_generation(), 0);
    relay.publish_image(generation, encoded(4));
    fx.runtime.set_clipboard_enabled("mac", "mac-token", true).await.unwrap();
    session.enabled(true).await;
    relay.publish_image(generation, encoded(5));
    session.silent_relay().await;
}

impl Desktop {
    /// Nobody writes text for the relay here, so wait instead.
    async fn silent_relay(&mut self) {
        let quiet = tokio::time::timeout(Duration::from_millis(300), self.next_raw()).await;
        assert!(quiet.is_err(), "{quiet:?}");
    }

    async fn next_raw(&mut self) -> MessageBody {
        loop {
            let body = read_message(&mut self.stream).await.unwrap().unwrap().body;
            if matches!(body, MessageBody::ClipboardImageOffer(_) | MessageBody::ClipboardImageAck(_)) {
                return body;
            }
        }
    }
}
