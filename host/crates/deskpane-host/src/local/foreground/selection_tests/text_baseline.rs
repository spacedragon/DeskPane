use super::*;
use broadcast::error::TryRecvError::Empty;

// Each current-thread test drives the real relay through the ordinary check.
thread_local! {
    static ORDINARY: Cell<bool> = const { Cell::new(true) };
}

async fn exercise(boundary: &str, busy_first: bool, known_at_refresh: bool) {
    ORDINARY.set(true);
    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    if boundary == "initial" { board.current.set(0); }
    let relay = board.relay_on(|| ORDINARY.get());
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    let old = relay.generation();
    if boundary != "initial" {
        poll(forward.as_mut()).await;
        match boundary {
            "desktop" => {
                ORDINARY.set(false);
                board.notify(1, "wake active");
                poll(forward.as_mut()).await;
                assert_eq!(relay.generation(), 0);
                assert_eq!(board.busy.receiver_count(), 0);
                ORDINARY.set(true);
            }
            "allow" => relay.allow(false),
            "request" => relay.requested(false),
            _ => unreachable!(),
        }
        // Wake the previous select. No poll between revoke and reopen.
        board.notify(1, "wake previous");
        board.current.set(0);
        if boundary == "allow" { relay.allow(true); }
        if boundary == "request" { relay.requested(true); }
        assert_eq!(old == relay.generation(), boundary == "desktop");
    }
    let grant = relay.generation();
    assert_ne!(grant, 0);
    if known_at_refresh { board.current.set(7); }
    poll(forward.as_mut()).await;
    assert_eq!(board.busy.receiver_count(), 1);
    let wakes = match boundary { "initial" => 0, "desktop" => 2, _ => 1 };
    assert_eq!(*board.received.borrow(), vec![Selection::new(1).unwrap(); wakes]);
    board.received.borrow_mut().clear();

    let private = Selection::new(7).unwrap();
    if !known_at_refresh {
        // Neither a stale number nor a listener-owned one can establish trust.
        board.current.set(5);
        board.notify(4, "stale");
        poll(forward.as_mut()).await;
        board.owner.set(LISTENER);
        assert_eq!(board.busy.send(Selection::new(5).unwrap()).unwrap(), 1);
        poll(forward.as_mut()).await;
        assert!(board.busy.is_empty());
        board.owner.set(EXTERNAL);
        assert_eq!(*board.received.borrow(), [Selection::new(4).unwrap()]);
        board.received.borrow_mut().clear();
        board.current.set(7);
        // The window only now sends the private selection. Keep it current
        // until both paths have consumed it, including repeat deliveries.
        for busy in [busy_first, !busy_first, busy_first, !busy_first] {
            if busy {
                assert_eq!(board.busy.send(private).unwrap(), 1);
            } else {
                board.notify(7, "same");
            }
            poll(forward.as_mut()).await;
            assert_eq!(board.busy.receiver_count(), 1);
            assert!(board.busy.is_empty());
            assert!(board.reads.borrow().is_empty());
            assert_eq!(copies.try_recv(), Err(Empty));
        }
        assert_eq!(*board.received.borrow(), [private, private]);
        board.received.borrow_mut().clear();
    }
    // With a usable refresh sample, no notice at all for 7 should be needed.
    assert_eq!(copies.try_recv(), Err(Empty));
    assert!(board.reads.borrow().is_empty());
    board.current.set(8);
    let fresh = Selection::new(8).unwrap();
    let image = relay.image_generation();
    relay.want_images(false);
    relay.want_images(true);
    assert_ne!(image, relay.image_generation());
    assert_eq!(grant, relay.generation());
    if busy_first {
        assert_eq!(board.busy.send(fresh).unwrap(), 1);
        poll(forward.as_mut()).await;
        board.texts.borrow_mut().pop_front().unwrap().send(Some("same".into())).unwrap();
        poll(forward.as_mut()).await;
        assert!(*board.reads.borrow() == [(Kind::Text, grant, fresh)]);
    }
    board.notify(8, "same");
    poll(forward.as_mut()).await;
    assert_eq!(board.busy.send(fresh).unwrap(), 1);
    poll(forward.as_mut()).await;
    assert!(board.busy.is_empty());
    assert_eq!(*board.received.borrow(), [fresh]);
    assert_eq!(board.reads.borrow().len(), usize::from(busy_first));
    assert_eq!(copies.try_recv().unwrap(), (grant, LocalCopy::Text("same".into())));
    assert_eq!(copies.try_recv(), Err(Empty));
}

#[tokio::test]
async fn an_unknown_text_boundary_consumes_the_first_trusted_number_in_either_order() {
    for boundary in ["initial", "allow", "request", "desktop"] {
        for busy_first in [false, true] {
            exercise(boundary, busy_first, false).await;
        }
    }
}

#[tokio::test]
async fn a_recovered_boundary_preserves_the_first_provably_new_text() {
    for boundary in ["initial", "allow", "request", "desktop"] {
        for busy_first in [false, true] {
            exercise(boundary, busy_first, true).await;
        }
    }
}

#[tokio::test]
async fn queued_and_late_private_text_never_reach_order_or_displace_pending_work() {
    let board = Board::new();
    board.current.set(0);
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    // The text grant has no number. A later first image grant can sample
    // 6 before the queued text arrives, without advancing the text epoch.
    let relay = board.text_relay_on(|| true);
    let grant = relay.generation();
    assert_ne!(grant, 0);
    assert_eq!(relay.image_generation(), 0);
    board.current.set(6);
    relay.want_images(true);
    assert_eq!(relay.image_generation(), grant);
    assert_eq!(relay.generation(), grant);
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    board.current.set(7);
    board.notify(7, "same"); // Captured ordinary cursor, missing grant number.
    poll(forward.as_mut()).await;
    let private = Selection::new(7).unwrap();
    assert_eq!(*board.received.borrow(), [private]);
    assert_eq!(copies.try_recv(), Err(Empty));

    // An independent in-flight receiver witnesses any premature cancellation.
    board.hint(7);
    poll(forward.as_mut()).await;
    assert_eq!(board.hints.take(), [Some(private)]);
    assert!(*board.reads.borrow() == [(Kind::Image, grant, private)]);
    assert_eq!(board.pictures.borrow().len(), 1);
    board.notify(7, "same");
    assert_eq!(board.busy.send(private).unwrap(), 1);
    poll(forward.as_mut()).await;
    assert_eq!(*board.received.borrow(), [private, private]);
    assert!(board.busy.is_empty());
    assert_eq!(board.busy.receiver_count(), 1);
    assert_eq!(board.reads.borrow().len(), 1);
    assert!(!board.pictures.borrow()[0].is_closed());
    assert_eq!(copies.try_recv(), Err(Empty));
    // Same grant + number must still be unused in the shared Order.
    assert_eq!(relay.generation(), relay.image_generation());
    board.finish(true);
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv().unwrap(),
        (grant, LocalCopy::Image(EncodedImage::encode(&picture()).unwrap())));
    assert_eq!(copies.try_recv(), Err(Empty));
}

#[tokio::test]
async fn recovering_text_twice_cannot_repair_a_missing_image_grant_or_reuse_old_work() {
    let board = Board::new();
    board.current.set(0);
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    let relay = board.relay();
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    let first = relay.generation();
    let old_image = relay.image_generation();
    assert_ne!(first, 0);
    assert_ne!(old_image, 0);
    poll(forward.as_mut()).await;
    board.current.set(7);
    board.notify(7, "stock");
    poll(forward.as_mut()).await;
    assert_eq!(board.received.take(), [Selection::new(7).unwrap()]);
    assert_eq!(copies.try_recv(), Err(Empty));

    board.current.set(8);
    let stamp = Selection::new(8).unwrap();
    assert_eq!(board.busy.send(stamp).unwrap(), 1);
    poll(forward.as_mut()).await;
    assert!(*board.reads.borrow() == [(Kind::Text, first, stamp)]);
    let done = board.texts.borrow_mut().pop_front().unwrap();
    done.send(Some("old".into())).unwrap(); // Ready, still unharvested.
    relay.allow(false);
    board.hint(8); // Only the old image cursor can receive this.
    board.current.set(0);
    relay.allow(true);
    let next = relay.generation();
    assert_ne!(next, 0);
    assert_ne!(next, first);
    assert_ne!(relay.image_generation(), old_image);
    assert_ne!(relay.image_generation(), 0);
    // The old select takes the queued image first. Require the new text
    // cursor to drain this stale value while the refresh sample is still zero.
    board.notify(7, "stale");
    poll(forward.as_mut()).await;
    assert_eq!(board.received.take(), [Selection::new(7).unwrap()]);
    assert!(board.hints.take().is_empty());
    assert_eq!(copies.try_recv(), Err(Empty));

    // Neither a delayed notice nor a recovered text boundary can grant pixels.
    board.current.set(8);
    assert_eq!(board.busy.send(stamp).unwrap(), 1);
    poll(forward.as_mut()).await;
    assert!(board.busy.is_empty());
    assert_eq!(board.busy.receiver_count(), 1);
    board.notify(8, "old");
    board.hint(8);
    poll(forward.as_mut()).await;
    assert_eq!(board.hints.take(), [Some(stamp)]);
    assert_eq!(board.received.take(), [stamp]);
    assert_eq!(copies.try_recv(), Err(Empty));
    assert_eq!(board.reads.borrow().len(), 1);

    board.current.set(9);
    board.hint(9);
    board.notify(9, "fresh");
    poll(forward.as_mut()).await;
    assert_eq!(board.hints.take(), [Selection::new(9)]);
    assert_eq!(board.received.take(), [Selection::new(9).unwrap()]);
    assert_eq!(copies.try_recv().unwrap(), (next, LocalCopy::Text("fresh".into())));
    assert_eq!(copies.try_recv(), Err(Empty));
    assert!(*board.reads.borrow() == [(Kind::Text, first, stamp)]);
    assert_eq!(board.desktop.image_reads.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn text_read_for_images_stays_private_once_text_is_confirmed() {
    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    let relay = board.relay();
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    poll(forward.as_mut()).await;
    let images = relay.image_generation();
    // The window has read selection 7 and is still sending it.
    board.current.set(7);
    relay.renew_text();
    assert_eq!(relay.image_generation(), images);
    poll(forward.as_mut()).await;
    board.notify(7, "same");
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv(), Err(Empty));
    board.current.set(8);
    board.notify(8, "same");
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("same".into())));
    assert_eq!(copies.try_recv(), Err(Empty));
}
