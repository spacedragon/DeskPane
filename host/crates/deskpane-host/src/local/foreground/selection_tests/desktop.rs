//! Drive the relay and session on a single thread with independent samples.
use super::*;
use crate::{
    config::{HostState, PairedClient}, service_clipboard::ImageGrant, session_images::SessionImages,
};
use deskpane_protocol::{Capabilities, Hello, MessageBody};
use std::sync::atomic::{AtomicU32, Ordering};

thread_local! {
    static ORDINARY: Cell<bool> = const { Cell::new(true) };
}

async fn session(board: &Board, samples: Arc<AtomicU32>) -> (Arc<HostRuntime>, SessionImages) {
    ORDINARY.set(true);
    session_on(board, samples, || ORDINARY.get()).await
}

mod cross_loss;

async fn session_on(
    board: &Board, samples: Arc<AtomicU32>, ordinary: fn() -> bool,
) -> (Arc<HostRuntime>, SessionImages) {
    let mut relay = ServiceClipboard::new(true, ordinary).with_foreground(board.desktop.clone());
    let current = board.current.clone();
    relay.test_image_sequence = Some(Box::new(move || {
        samples.fetch_add(1, Ordering::SeqCst);
        current.get()
    }));
    let busy = board.busy.clone();
    relay.test_busy = Some(Box::new(move || BusyCursor::new(busy.subscribe(), 1)));
    relay.requested(true);
    let mut state = HostState::default();
    state.paired_clients.push(PairedClient {
        client_id: "peer".into(), client_name: "peer".into(), auth_token: "token".into(),
        clipboard_enabled: true, gamepad_enabled: false, gamepad_revision: 0,
        desktop_share: Default::default(), terminal_enabled: false, file_transfer_enabled: false, paired_at_unix: 1,
    });
    let mut runtime = HostRuntime::new(HostStore::new("").unwrap(), state, board.desktop.clone(), false, None);
    runtime.service_clipboard = Some(relay);
    let runtime = Arc::new(runtime);
    let hello = Hello {
        client_id: "peer".into(), client_name: "peer".into(), auth_token: "token".into(),
        capabilities: Capabilities { clipboard_image: true, ..Default::default() }, session: None,
    };
    let mut images = SessionImages::new(runtime.clone(), board.desktop.clone(), hello, "host".into());
    assert!(matches!(images.refresh(true, 1).await,
        Some(MessageBody::ClipboardImageState { enabled: true, .. })));
    (runtime, images)
}

fn pixels() -> EncodedImage { EncodedImage::encode(&picture()).unwrap() }

#[tokio::test]
async fn one_new_reader_after_a_desktop_gap_even_if_the_session_missed_it() {
    for session_saw_gap in [false, true] {
        for early in [false, true] {
            let board = Board::new();
            let backend: Arc<dyn DesktopBackend> = board.desktop.clone();
            let samples = Arc::new(AtomicU32::new(0));
            let (runtime, mut images) = session(&board, samples.clone()).await;
            let relay = runtime.service_clipboard.as_ref().unwrap();
            let old = relay.image_generation();
            let text = relay.generation();
            let ready = images.relayed(Some(old), pixels());
            let mut clip = ClipboardCoordinator::default();
            let mut copies = relay.subscribe();
            let mut forward = Box::pin(relay_loop(relay, &backend, Some(&board)));
            board.current.set(2);
            board.hint(2);
            poll(forward.as_mut()).await;
            assert_eq!(board.hints.take(), [Selection::new(2)]);
            let pending = board.pictures.borrow_mut().pop_front().unwrap();

            ORDINARY.set(false);
            // Dropping the receiver proves the loop refreshed during the gap.
            board.notify(2, "wake");
            poll(forward.as_mut()).await;
            assert!(pending.is_closed());
            board.current.set(3);
            for _ in 0..3 {
                board.hint(3);
                poll(forward.as_mut()).await;
                if session_saw_gap { images.refresh(true, 1).await; }
                assert_eq!(relay.image_generation(), 0);
            }
            assert_eq!(samples.load(Ordering::SeqCst), 2);
            ORDINARY.set(true);
            assert_eq!(text, relay.generation());
            assert_eq!(relay.image_generation(), 0, "desktop return revived the old producer");
            assert!(images.handle(ready, &mut clip, None).await.is_empty());
            relay.publish_image(old, pixels());
            board.hint(3); // queued on the old cursor only
            images.refresh(true, 1).await;
            let fresh = relay.image_generation();
            assert_ne!(fresh, 0);
            assert_ne!(fresh, old);
            assert!(pending.send(Some(pixels())).is_err());
            relay.publish_image(old, pixels());
            assert_eq!(samples.load(Ordering::SeqCst), 4);
            if !early {
                poll(forward.as_mut()).await;
                assert!(board.hints.take().is_empty());
                board.hint(3); // late notice for the new baseline
                poll(forward.as_mut()).await;
                assert_eq!(board.hints.take(), [Selection::new(3)]);
                assert_eq!(board.reads.borrow().len(), 1);
            }
            board.current.set(4);
            for step in 0..3 {
                board.hint(4);
                poll(forward.as_mut()).await;
                assert_eq!(board.hints.take(), [Selection::new(4)]);
                if step == 1 {
                    board.finish(true);
                    poll(forward.as_mut()).await;
                }
                assert!(images.refresh(true, 1).await.is_none());
                assert_eq!(relay.image_generation(), fresh);
            }
            assert_eq!(samples.load(Ordering::SeqCst), 4);
            assert!(*board.reads.borrow() == [
                (Kind::Image, old, Selection::new(2).unwrap()),
                (Kind::Image, fresh, Selection::new(4).unwrap()),
            ]);
            let (source, LocalCopy::Image(image)) = copies.try_recv().unwrap() else { panic!() };
            assert_eq!(source, fresh);
            let event = images.relayed(Some(source), image);
            let out = images.handle(event, &mut clip, None).await;
            let [MessageBody::ClipboardImageOffer(offer)] = &out[..] else { panic!() };
            assert_eq!(offer.host_seq, Some(1));
            assert!(images.can_send(&offer.update_id).await);
            assert_eq!(runtime.image_transfers.claim_download("peer", &offer.update_id, text)
                .unwrap().0.decode().unwrap(), picture());
            assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));
            assert_eq!(board.desktop.image_reads.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn desktop_recovery_cannot_take_back_a_withdrawn_or_replaced_reader() {
    for action in ["request", "images", "other", "same_peer", "control", "permission", "pairing", "paused"] {
        let board = Board::new();
        let samples = Arc::new(AtomicU32::new(0));
        let (runtime, mut images) = session(&board, samples.clone()).await;
        let relay = runtime.service_clipboard.as_ref().unwrap();
        let old = relay.image_generation();
        let mut cursor = None;
        assert_eq!(relay.refresh_foreground_images(&mut cursor), old);
        ORDINARY.set(false);
        assert_eq!(relay.refresh_foreground_images(&mut cursor), 0);
        match action {
            "request" => relay.requested(false),
            "images" => relay.want_images(false),
            "control" => runtime.adopt_for_test(|s| s.control_enabled = false).await,
            "permission" => runtime.adopt_for_test(|s| s.paired_clients[0].clipboard_enabled = false).await,
            "pairing" => runtime.adopt_for_test(|s| s.paired_clients.clear()).await,
            "paused" => images.pause(),
            _ => (),
        }
        ORDINARY.set(true);
        let replacement = ImageGrant::default();
        let expected = if matches!(action, "other" | "same_peer") {
            let id = if action == "other" { "other" } else { "peer" };
            let new = relay.bind_images(id, relay.generation(), &replacement);
            assert_ne!(new, 0);
            assert_ne!(new, old);
            new
        } else { 0 };
        for _ in 0..2 {
            images.refresh(action != "paused", 1).await;
            assert_eq!(relay.refresh_foreground_images(&mut cursor), expected, "{action}");
            assert!(replacement.holds());
        }
        assert_eq!(samples.load(Ordering::SeqCst), if expected == 0 { 2 } else { 4 });
    }
}

#[tokio::test]
async fn a_single_failed_foreground_sample_retires_even_ready_results() {
    for first in ["text", "images", "worker"] {
        let board = Board::new();
        let samples = Arc::new(AtomicU32::new(0));
        let (runtime, mut images) = session(&board, samples.clone()).await;
        let relay = runtime.service_clipboard.as_ref().unwrap();
        let old = relay.image_generation();
        let mut generation = relay.generation();
        let mut changes = board.desktop.subscribe_clipboard_changes();
        let mut cursor = None;
        let ready = images.relayed(Some(old), pixels());
        ORDINARY.set(false);
        match first {
            "text" => { relay.refresh_foreground(&mut generation, &mut changes); assert_eq!(generation, 0); }
            "images" => assert_eq!(relay.refresh_foreground_images(&mut cursor), 0),
            _ => assert_eq!(relay.image_generation(), 0),
        }
        ORDINARY.set(true);
        let mut clip = ClipboardCoordinator::default();
        assert!(images.handle(ready, &mut clip, None).await.is_empty());
        assert_eq!(relay.image_generation(), 0);
        let policy = runtime.current_clipboard_policy("peer").await;
        images.refresh_after_controls(true, policy, 1, || false).await;
        assert_eq!(relay.image_generation(), 0);
        board.current.set(0);
        images.refresh(true, 1).await;
        let new = relay.refresh_foreground_images(&mut cursor);
        assert_ne!(new, 0);
        assert_ne!(new, old);
        for n in [3, 4] {
            board.current.set(n);
            board.hint(n);
            cursor.as_mut().unwrap().try_recv().unwrap();
            assert!(!relay.fresh_foreground_image(new, Selection::new(n).unwrap()));
            assert!(images.refresh(true, 1).await.is_none());
        }
        assert_eq!(samples.load(Ordering::SeqCst), 4);
    }
}
