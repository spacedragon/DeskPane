//! Keep the foreground loop parked while the session and workers probe independently.
use super::*;
use crate::session_images::Event;
use broadcast::error::TryRecvError::Empty;

thread_local! {
    static DENY: Cell<Option<(usize, Arc<Sequence>)>> = const { Cell::new(None) };
    static PROBES: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
}

fn ordinary() -> bool {
    let ok = match DENY.take() {
        Some((0, current)) => {
            current.set(9);
            false
        }
        Some((n, current)) => {
            DENY.set(Some((n - 1, current)));
            true
        }
        None => true,
    };
    PROBES.with_borrow_mut(|log| log.push(ok));
    ok
}

fn deny_once(board: &Board, skip: usize) {
    assert_eq!(PROBES.take().last(), Some(&true));
    assert!(DENY.replace(Some((skip, board.current.clone()))).is_none());
}

fn reader(images: &SessionImages, epoch: u64) -> ImageGrant {
    let Event::Read(Some((_, grant))) = images.relayed(Some(epoch), pixels()) else { panic!() };
    assert!(grant.holds());
    grant
}

// Leave both ends of the write alive. The relay no longer owns the request,
// so removing a queued write alone cannot satisfy the revocation assertion.
async fn held_write(
    relay: &ServiceClipboard, epoch: u64,
) -> (impl std::future::Future<Output = Result<(), String>> + '_, ImageWrite) {
    let mut pending = Box::pin(relay.write_image_at(epoch, relay.copies(), pixels()));
    tokio::select! {
        biased;
        _ = &mut pending => panic!("write should be waiting for the foreground"),
        () = std::future::ready(()) => (),
    }
    let write = relay.take_image_write().unwrap();
    assert!(write.grant.holds() && !write.result.is_closed());
    (pending, write)
}

fn busy(board: &Board, stamp: u32) {
    assert_eq!(board.busy.send(Selection::new(stamp).unwrap()).unwrap(), 1);
}

async fn cross_loss(point: &str, close: bool) {
    let board = Board::new();
    let backend: Arc<dyn DesktopBackend> = board.desktop.clone();
    let samples = Arc::new(AtomicU32::new(0));
    let (runtime, mut images) = session_on(&board, samples.clone(), ordinary).await;
    let relay = runtime.service_clipboard.as_ref().unwrap();
    let text = relay.generation();
    let old = relay.image_generation();
    let read = reader(&images, old);
    let ready = images.relayed(Some(old), pixels());
    let (_pending, write) = held_write(relay, old).await;
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(relay, &backend, Some(&board)));

    board.current.set(2);
    board.hint(2);
    poll(forward.as_mut()).await;
    assert_eq!(board.hints.take(), [Selection::new(2)]);
    let picture_tx = board.pictures.borrow_mut().pop_front().unwrap();
    board.current.set(8);
    busy(&board, 8);
    poll(forward.as_mut()).await;
    let mut text_tx = board.texts.borrow_mut().pop_front();
    assert!(!picture_tx.is_closed() && !text_tx.as_ref().unwrap().is_closed());
    assert!(board.busy.is_empty());
    let skip = usize::from(point == "publish");
    deny_once(&board, skip);
    match point {
        "busy" => busy(&board, 8),
        "publish" => board.notify(8, "old"),
        "harvest" => text_tx.take().unwrap().send(Some("old".into())).unwrap(),
        "worker" => {
            assert_eq!(relay.text_generation(), 0);
            // Queue a success behind the invalidation before the relay runs.
            text_tx.take().unwrap().send(Some("old".into())).unwrap();
        }
        "image" => assert_eq!(relay.image_generation(), 0),
        _ => unreachable!(),
    }
    poll(forward.as_mut()).await;
    let probes = PROBES.take();
    assert_eq!(probes.get(skip), Some(&false), "{point}: {probes:?}");
    assert_eq!(probes.iter().filter(|ok| !**ok).count(), 1);
    assert_eq!(probes.last(), Some(&true));
    assert_eq!(board.current.get(), 9);
    assert_eq!(board.received.take(), vec![Selection::new(8).unwrap(); skip]);
    assert!(board.busy.is_empty());
    assert!(read.lost_desktop() && write.grant.lost_desktop());
    assert!(!write.result.is_closed());
    assert!(picture_tx.is_closed() && picture_tx.send(Some(pixels())).is_err());
    if let Some(tx) = text_tx {
        assert!(tx.is_closed() && tx.send(Some("late".into())).is_err());
    }
    assert_eq!(relay.text_generation(), text);
    assert_eq!(relay.image_generation(), 0);
    let mut clip = ClipboardCoordinator::default();
    assert!(images.handle(ready, &mut clip, None).await.is_empty());
    assert_eq!(samples.load(Ordering::SeqCst), 2);
    if close { relay.want_images(false); }
    images.refresh(true, 1).await;
    let new = relay.image_generation();
    assert_ne!(new, old);
    assert_eq!(new == 0, close);
    relay.publish_image(old, pixels());

    // This delivery must reach the old select and drive the outer refresh.
    // A second delivery then reaches the new cursor at its actual boundary.
    board.notify(9, "private");
    poll(forward.as_mut()).await;
    assert_eq!(board.received.take(), [Selection::new(9).unwrap()]);
    busy(&board, 9);
    poll(forward.as_mut()).await;
    assert!(board.busy.is_empty());
    assert_eq!(board.busy.receiver_count(), 1);
    if !close {
        board.hint(9);
        poll(forward.as_mut()).await;
        assert_eq!(board.hints.take(), [Selection::new(9)]);
    }
    assert!(*board.reads.borrow() == [
        (Kind::Image, old, Selection::new(2).unwrap()),
        (Kind::Text, text, Selection::new(8).unwrap()),
    ]);
    assert_eq!(copies.try_recv(), Err(Empty));

    board.current.set(10);
    busy(&board, 10);
    poll(forward.as_mut()).await;
    assert!(board.reads.borrow()[2] == (Kind::Text, text, Selection::new(10).unwrap()));
    let tx = board.texts.borrow_mut().pop_front().unwrap();
    tx.send(Some("fresh".into())).unwrap();
    poll(forward.as_mut()).await;
    // Only the retry can have published 10 before the window delivers it.
    assert_eq!(copies.len(), 1);
    assert_eq!(copies.try_recv(), Ok((text, LocalCopy::Text("fresh".into()))));

    board.notify(10, "fresh");
    poll(forward.as_mut()).await;
    assert_eq!(board.received.take(), [Selection::new(10).unwrap()]);
    // Consuming the lower-priority hint requires re-entering TextRetry::next
    // after handling the ordinary notice, with 10 still current.
    busy(&board, 10);
    poll(forward.as_mut()).await;
    assert!(board.busy.is_empty());
    assert_eq!(board.busy.receiver_count(), 1);
    assert_eq!(board.reads.borrow().len(), 3);
    assert_eq!(copies.try_recv(), Err(Empty));
    assert!(images.refresh(true, 1).await.is_none());
    assert_eq!(relay.image_generation(), new);
    board.current.set(11);
    board.hint(11);
    // The biased image branch precedes this text barrier even when disabled.
    board.notify(9, "stale");
    poll(forward.as_mut()).await;
    assert_eq!(board.received.take(), [Selection::new(9).unwrap()]);
    if close {
        assert!(board.hints.take().is_empty());
        assert_eq!(board.reads.borrow().len(), 3);
    } else {
        assert_eq!(board.hints.take(), [Selection::new(11)]);
        assert!(board.reads.borrow()[3] == (Kind::Image, new, Selection::new(11).unwrap()));
        assert_eq!(board.reads.borrow().len(), 4);
        board.finish(true);
        poll(forward.as_mut()).await;
        assert_eq!(copies.try_recv(), Ok((new, LocalCopy::Image(pixels()))));
    }
    assert_eq!(copies.try_recv(), Err(Empty));
    assert_eq!(samples.load(Ordering::SeqCst), if close { 2 } else { 4 });
    assert_eq!(board.desktop.image_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn one_failed_sample_retires_both_channels_before_late_notices() {
    for point in ["busy", "publish", "harvest", "worker", "image"] {
        for close in [false, true] {
            tokio::task::unconstrained(cross_loss(point, close)).await;
        }
    }
}

#[tokio::test]
async fn a_second_real_denial_retires_a_rebound_reader_before_text_rearms() {
    let board = Board::new();
    let samples = Arc::new(AtomicU32::new(0));
    let (runtime, mut images) = session_on(&board, samples.clone(), ordinary).await;
    let relay = runtime.service_clipboard.as_ref().unwrap();
    let old = relay.image_generation();
    let first = reader(&images, old);
    deny_once(&board, 0);
    assert_eq!(relay.text_generation(), 0);
    assert_eq!(PROBES.take(), [false]);
    assert!(first.lost_desktop());
    // No foreground refresh: the original text loss is still latched.
    images.refresh(true, 1).await;
    let new = relay.image_generation();
    assert_ne!(new, old);
    let second = reader(&images, new);
    let (_pending, write) = held_write(relay, new).await;
    assert_eq!(PROBES.take().last(), Some(&true));
    assert_eq!(relay.text_generation(), 0);
    assert!(PROBES.take().is_empty());
    assert!(second.holds() && write.grant.holds());
    assert_eq!(relay.image_generation(), new);
    deny_once(&board, 0);
    assert_eq!(relay.generation(), 0);
    assert_eq!(PROBES.take(), [false]);
    assert!(second.lost_desktop() && write.grant.lost_desktop());
    assert_eq!(relay.image_generation(), 0);
    assert_eq!(samples.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn stale_completion_and_zero_selection_leave_new_image_permissions_intact() {
    let board = Board::new();
    let backend: Arc<dyn DesktopBackend> = board.desktop.clone();
    let (runtime, mut images) = session_on(&board, Arc::default(), ordinary).await;
    let relay = runtime.service_clipboard.as_ref().unwrap();
    let first = relay.generation();
    let old = relay.image_generation();
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(relay, &backend, Some(&board)));
    poll(forward.as_mut()).await;
    board.current.set(2);
    busy(&board, 2);
    poll(forward.as_mut()).await;
    let late = board.texts.borrow_mut().pop_front().unwrap();
    relay.allow(false);
    board.current.set(1);
    relay.allow(true);
    images.refresh(true, 1).await;
    let text = relay.generation();
    let new = relay.image_generation();
    assert_ne!(text, first);
    assert_ne!(new, old);
    let read = reader(&images, new);
    let (_pending, write) = held_write(relay, new).await;
    // Both busy cursors receive 3. The pending completion has priority.
    board.current.set(3);
    late.send(Some("late".into())).unwrap();
    assert_eq!(board.busy.send(Selection::new(3).unwrap()).unwrap(), 2);
    poll(forward.as_mut()).await;
    assert!(board.busy.is_empty());
    let live = board.texts.borrow_mut().pop_front().unwrap();
    board.current.set(0);
    busy(&board, 4);
    board.hint(4);
    poll(forward.as_mut()).await;
    assert_eq!(board.hints.take(), [Selection::new(4)]);
    assert!(board.busy.is_empty() && !live.is_closed());
    assert!(read.holds() && write.grant.holds());
    assert_eq!(relay.image_generation(), new);
    relay.publish_image(old, pixels());
    board.current.set(3);
    live.send(Some("new".into())).unwrap();
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv(), Ok((text, LocalCopy::Text("new".into()))));
    board.current.set(5);
    board.hint(5);
    poll(forward.as_mut()).await;
    assert_eq!(board.hints.take(), [Selection::new(5)]);
    board.finish(true);
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv(), Ok((new, LocalCopy::Image(pixels()))));
    assert_eq!(copies.try_recv(), Err(Empty));
    assert!(*board.reads.borrow() == [
        (Kind::Text, first, Selection::new(2).unwrap()),
        (Kind::Text, text, Selection::new(3).unwrap()),
        (Kind::Image, new, Selection::new(5).unwrap()),
    ]);
    assert!(read.holds() && write.grant.holds());
}
