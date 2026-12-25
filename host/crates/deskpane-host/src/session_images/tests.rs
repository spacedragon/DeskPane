//! Drive the two desktop broadcasts and the real blocking read separately.
//! No timer, runtime scheduling choice or native clipboard decides who wins.
use super::*;
use crate::{
    clipboard_image::ClipboardImage,
    config::{HostState, HostStore, PairedClient},
    desktop::mock::MockDesktopBackend,
    session::queue_local_text,
};
use deskpane_protocol::{Capabilities, PrioritizedOutboundQueue};

mod stall;
mod withdrawal;
mod epochs;
mod queued;

fn pixel(value: u8) -> ClipboardImage {
    ClipboardImage::new(1, 1, vec![value, 2, 3, 255]).unwrap()
}

struct Reader {
    board: Arc<MockDesktopBackend>,
    changes: broadcast::Receiver<String>,
    images: SessionImages,
    text: ClipboardCoordinator,
}

impl Reader {
    async fn new() -> Self {
        Self::with_relay(false).await
    }

    async fn with_relay(managed: bool) -> Self {
        let board = Arc::new(MockDesktopBackend::default());
        let changes = board.subscribe_clipboard_changes();
        let mut state = HostState::default();
        state.paired_clients.push(PairedClient {
            client_id: "peer".into(),
            client_name: "peer".into(),
            auth_token: "token".into(),
            clipboard_enabled: true,
            gamepad_enabled: false,
            gamepad_revision: 0,
            desktop_share: Default::default(),
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
        // create_dir_all("") is a no-op. Never load or save the store.
        let store = HostStore::new("").unwrap();
        let mut runtime = HostRuntime::new(store, state, board.clone(), false, None);
        if managed {
            let relay = crate::service_clipboard::ServiceClipboard::new(true, || true)
                .with_foreground(board.clone());
            relay.requested(true);
            runtime.service_clipboard = Some(relay);
        }
        let runtime = Arc::new(runtime);
        let hello = Hello {
            client_id: "peer".into(),
            client_name: "peer".into(),
            auth_token: "token".into(),
            capabilities: Capabilities { clipboard_image: true, ..Default::default() },
            session: None,
        };
        let mut images = SessionImages::new(runtime, board.clone(), hello, "host".into());
        images.refresh(true, 1, #[cfg(target_os = "linux")] None).await;
        assert_ne!(images.generation, 0);
        Self { board, changes, images, text: ClipboardCoordinator::default() }
    }

    async fn handle(&mut self, event: Event) -> Vec<MessageBody> {
        self.images.handle(event, &mut self.text, Some(&self.changes)).await
    }

    async fn notice(&mut self) {
        assert!(!self.images.copies.as_ref().unwrap().is_empty());
        let event = self.images.next().await;
        assert!(matches!(event, Event::Copied));
        assert!(self.handle(event).await.is_empty());
    }

    // Choose the job branch even when another notification is ready. A
    // blocking task can finish before the very first poll of its JoinHandle.
    async fn finish(&mut self) -> Event {
        let Some(Job::Reading(read)) = self.images.job.take() else { panic!("missing read") };
        Event::Read(read.await)
    }

    async fn download(&mut self, value: u8) -> ClipboardImageOffer {
        let event = self.finish().await;
        let out = self.handle(event).await;
        let [MessageBody::ClipboardImageOffer(offer)] = &out[..] else { panic!("expected one offer") };
        assert_eq!(offer.host_seq, Some(self.text.current_seq()));
        assert_eq!(self.claim(offer).unwrap().0.decode().unwrap(), pixel(value));
        offer.clone()
    }

    fn claim(&self, offer: &ClipboardImageOffer) -> Option<(EncodedImage, tokio::sync::watch::Receiver<()>)> {
        self.images.runtime.image_transfers.claim_download("peer", &offer.update_id, self.images.generation)
    }

    async fn text(&mut self) -> u64 {
        let text = self.changes.try_recv().unwrap();
        let mut out = PrioritizedOutboundQueue::default();
        queue_local_text(&mut self.text, &mut self.images, &mut out, "host", text, true).await;
        let MessageBody::ClipboardUpdate(update) = out.pop().unwrap().body else { panic!("missing text") };
        assert_eq!(update.text, "T");
        update.host_seq.unwrap()
    }
}

#[tokio::test]
async fn one_read_covers_the_retained_notices_after_lag() {
    let mut r = Reader::new().await;
    // The mock retains four image notices. Lagged itself consumes none of them.
    for value in 1..=9 {
        r.board.simulate_local_clipboard_image_copy(pixel(value));
    }
    r.notice().await;
    assert!(r.images.copies.as_ref().unwrap().is_empty());
    let offer = r.download(9).await;
    assert!(r.claim(&offer).is_some());
}

#[tokio::test]
async fn a_change_during_the_read_requires_a_fresh_snapshot() {
    for read_latest in [false, true] {
        let mut r = Reader::new().await;
        r.board.simulate_local_clipboard_image_copy(pixel(1));
        r.notice().await;
        if read_latest {
            r.board.simulate_local_clipboard_image_copy(pixel(2));
        }
        let ready = r.finish().await;
        if !read_latest {
            r.board.simulate_local_clipboard_image_copy(pixel(2));
        }
        assert!(r.handle(ready).await.is_empty());
        assert_eq!(r.text.current_seq(), 0);
        r.notice().await;
        r.download(2).await;
    }
}

#[tokio::test]
async fn equal_pixels_on_another_copy_still_have_a_download() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    let first = r.download(1).await;
    let (_, running) = r.claim(&first).unwrap();
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    assert!(running.has_changed().is_err());
    assert!(r.claim(&first).is_none());
    let second = r.download(1).await;
    assert_ne!(first.update_id, second.update_id);
    assert!(second.host_seq > first.host_seq);
    r.images.acknowledged(&ClipboardImageAck {
        update_id: first.update_id,
        host_seq: first.host_seq.unwrap(),
        stage: ClipboardImageStage::Applied,
        reason: None,
    });
    assert!(r.claim(&second).is_some());
}

#[tokio::test]
async fn queued_text_cannot_overtake_the_latest_image() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_copy("T");
    r.board.simulate_local_clipboard_image_copy(pixel(2));
    r.notice().await;
    assert!(r.images.waiting_for_text(&r.changes));
    // Also exercise the completion check independently of the pre-poll gate.
    let ready = r.finish().await;
    assert!(r.handle(ready).await.is_empty());
    let seq = r.text().await;
    assert!(!r.images.waiting_for_text(&r.changes));
    let offer = r.download(2).await;
    assert!(offer.host_seq.unwrap() > seq);
    r.board.simulate_local_clipboard_copy("T");
    assert!(r.text().await > offer.host_seq.unwrap());
    assert!(r.claim(&offer).is_none());
}

#[tokio::test]
async fn text_and_image_arriving_after_the_queue_check_still_follow_the_board() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    assert!(!r.images.waiting_for_text(&r.changes));
    r.board.simulate_local_clipboard_copy("T");
    r.board.simulate_local_clipboard_image_copy(pixel(2));
    let ready = r.finish().await;
    assert!(r.handle(ready).await.is_empty());
    r.notice().await;
    assert_eq!(r.text().await, 1);
    assert_eq!(r.download(2).await.host_seq, Some(2));
}

#[tokio::test]
async fn a_new_reader_cannot_inherit_a_download_or_a_buffered_notice() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    let offer = r.download(1).await;
    let (_, running) = r.claim(&offer).unwrap();
    r.board.simulate_local_clipboard_image_copy(pixel(2));
    r.images.doubt();
    assert!(!r.images.still_allowed().await);
    r.images.refresh(true, 1, #[cfg(target_os = "linux")] None).await;
    assert!(running.has_changed().is_err());
    assert!(r.claim(&offer).is_none());
    assert!(r.images.copies.as_ref().unwrap().is_empty());
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    r.download(1).await;
}

#[tokio::test]
async fn text_after_the_snapshot_prevents_a_stale_offer() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_image_copy(pixel(2));
    r.notice().await;
    let ready = r.finish().await;
    r.board.simulate_local_clipboard_copy("T");
    assert!(r.handle(ready).await.is_empty());
    assert!(r.images.waiting_for_text(&r.changes));
    assert_eq!(r.text().await, 1);
    let fresh = r.finish().await;
    assert!(matches!(fresh, Event::Read(None)));
    assert!(r.handle(fresh).await.is_empty());
    assert_eq!(r.text.current_seq(), 1);
}

#[tokio::test]
async fn a_deferred_read_and_its_result_each_need_the_original_grant() {
    for revoked_before_poll in [true, false] {
        let mut r = Reader::new().await;
        r.board.simulate_local_clipboard_image_copy(pixel(1));
        r.notice().await;
        if revoked_before_poll {
            r.images.runtime.state.lock().await.clipboard_revision += 1;
        }
        let result = r.finish().await;
        assert_eq!(matches!(result, Event::Read(None)), revoked_before_poll);
        if !revoked_before_poll {
            r.images.runtime.state.lock().await.clipboard_revision += 1;
        }
        assert!(r.handle(result).await.is_empty());
        assert_eq!(r.text.current_seq(), 0);
        assert!(r.images.job.is_none());
    }
}

#[tokio::test]
async fn a_client_echo_stays_suppressed_and_a_stale_grant_cannot_read() {
    let mut r = Reader::new().await;
    let image = EncodedImage::encode(&pixel(1)).unwrap();
    r.images.remember(&image, &mut r.text);
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    let echo = r.finish().await;
    assert!(r.handle(echo).await.is_empty());
    assert_eq!(r.text.current_seq(), 0);
    r.images.runtime.state.lock().await.clipboard_blocked = true;
    r.board.simulate_local_clipboard_image_copy(pixel(2));
    r.notice().await;
    assert!(r.images.job.is_none());
    r.images.refresh(false, 2, #[cfg(target_os = "linux")] None).await;
    assert!(r.handle(Event::Copied).await.is_empty());
    assert!(r.images.job.is_none());
}
