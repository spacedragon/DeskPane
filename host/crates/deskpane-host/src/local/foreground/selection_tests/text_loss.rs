use super::*;
use broadcast::error::TryRecvError::Empty;

// Fail exactly one ordinary-desktop check. The private copy happens inside
// that check, before even the very next call can see the restored desktop.
thread_local! {
    static FAIL: Cell<Option<(usize, Arc<Sequence>)>> = const { Cell::new(None) };
    static CHECKS: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
}

fn ordinary() -> bool {
    let ok = match FAIL.take() {
        Some((0, sequence)) => {
            sequence.set(9);
            false
        }
        Some((n, sequence)) => {
            FAIL.set(Some((n - 1, sequence)));
            true
        }
        None => true,
    };
    CHECKS.with_borrow_mut(|seen| seen.push(ok));
    ok
}

fn busy(board: &Board, n: u32) {
    assert_eq!(board.busy.send(Selection::new(n).unwrap()).unwrap(), 1);
}

async fn transient_loss(point: &str, busy_first: bool) {
    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    board.current.set(if point.starts_with("unknown") { 0 } else { 7 });
    let relay = board.text_relay_on(ordinary);
    let grant = relay.generation();
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    poll(forward.as_mut()).await;
    assert_ne!(grant, 0);
    assert_eq!(board.busy.receiver_count(), 1);

    let mut old = None;
    if matches!(point, "pending" | "finished" | "worker" | "harvest") {
        let n = if point == "finished" { 9 } else { 8 };
        board.current.set(n);
        busy(&board, n);
        poll(forward.as_mut()).await;
        assert!(*board.reads.borrow() == [(Kind::Text, grant, Selection::new(n).unwrap())]);
        old = board.texts.borrow_mut().pop_front();
        assert!(!old.as_ref().unwrap().is_closed());
    }
    let started = board.reads.borrow().len();
    assert_eq!(CHECKS.take().last(), Some(&true));
    // The relay is already waiting in its biased select. Text wins over
    // even an overdue tick. No timer or sleep is used as evidence of loss.
    if point != "finished" { board.current.set(8); }
    let skip = usize::from(point == "publish");
    FAIL.set(Some((skip, board.current.clone())));
    match point {
        "busy" | "unknown busy" | "pending" => busy(&board, 8),
        "ordinary" | "unknown ordinary" | "publish" => board.notify(8, "old"),
        "harvest" => old.take().unwrap().send(Some("old".into())).unwrap(),
        "worker" | "finished" => {
            // Same grant probe as a bounded open attempt. No relay poll
            // between the failed check and a result becoming ready.
            assert_eq!(relay.generation(), 0);
            if point == "finished" {
                old.take().unwrap().send(Some("old".into())).unwrap();
            }
        }
        _ => unreachable!(),
    }
    poll(forward.as_mut()).await;
    let checks = CHECKS.take();
    assert_eq!(checks.get(skip), Some(&false), "{point}: {checks:?}");
    assert_eq!(checks.iter().filter(|ok| !**ok).count(), 1);
    assert_eq!(checks.last(), Some(&true), "must refresh before waiting again");
    assert_eq!(board.current.get(), 9);
    assert_eq!(relay.generation(), grant);
    if let Some(tx) = old {
        assert!(tx.is_closed(), "{point}");
        assert!(tx.send(Some("late".into())).is_err());
    }
    let ordinary_event = matches!(point, "ordinary" | "unknown ordinary" | "publish");
    assert_eq!(board.received.take(), vec![Selection::new(8).unwrap(); usize::from(ordinary_event)]);
    assert!(board.busy.is_empty());
    assert_eq!(copies.try_recv(), Err(Empty));

    for hint in [busy_first, !busy_first] {
        if hint { busy(&board, 9); } else { board.notify(9, "same"); }
        poll(forward.as_mut()).await;
        assert_eq!(board.busy.receiver_count(), 1);
        assert!(board.busy.is_empty());
        assert_eq!(board.reads.borrow().len(), started, "{point}");
        assert_eq!(copies.try_recv(), Err(Empty), "{point}");
    }
    assert_eq!(board.received.take(), [Selection::new(9).unwrap()]);

    board.current.set(10);
    if busy_first {
        busy(&board, 10);
        poll(forward.as_mut()).await;
        board.texts.borrow_mut().pop_front().unwrap().send(Some("same".into())).unwrap();
        poll(forward.as_mut()).await;
    }
    board.notify(10, "same");
    poll(forward.as_mut()).await;
    busy(&board, 10);
    poll(forward.as_mut()).await;
    assert_eq!(board.received.take(), [Selection::new(10).unwrap()]);
    assert!(board.busy.is_empty());
    assert_eq!(board.reads.borrow().len(), started + usize::from(busy_first));
    assert_eq!(copies.try_recv(), Ok((grant, LocalCopy::Text("same".into()))));
    assert_eq!(copies.try_recv(), Err(Empty));
}

#[tokio::test]
async fn a_loss_between_two_valid_refreshes_retires_both_text_cursors_and_old_results() {
    for point in ["busy", "ordinary", "unknown busy", "unknown ordinary", "publish",
                  "pending", "worker", "finished", "harvest"] {
        for busy_first in [true, false] {
            tokio::task::unconstrained(transient_loss(point, busy_first)).await;
        }
    }
}

#[tokio::test]
async fn a_stale_grant_and_an_unusable_number_do_not_rebase_a_valid_grant() {
    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    let relay = board.text_relay_on(ordinary);
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    let mut copies = relay.subscribe();
    let first = relay.generation();
    poll(forward.as_mut()).await;
    board.current.set(2);
    busy(&board, 2);
    poll(forward.as_mut()).await;
    let old = board.texts.borrow_mut().pop_front().unwrap();
    relay.allow(false);
    board.current.set(7);
    relay.allow(true);
    let next = relay.generation();
    assert_ne!(next, first);
    assert_ne!(next, 0);
    board.current.set(8);
    // The old task is ready first. It sees a different valid grant, while
    // only the new grant has the captured 7 and a queued copy of 8.
    old.send(Some("late".into())).unwrap();
    assert_eq!(board.busy.send(Selection::new(8).unwrap()).unwrap(), 2);
    poll(forward.as_mut()).await;
    assert!(board.busy.is_empty());
    assert!(*board.reads.borrow() == [
        (Kind::Text, first, Selection::new(2).unwrap()),
        (Kind::Text, next, Selection::new(8).unwrap()),
    ]);
    let live = board.texts.borrow_mut().pop_front().unwrap();
    board.current.set(0);
    busy(&board, 9);
    poll(forward.as_mut()).await;
    assert!(board.busy.is_empty());
    assert!(!live.is_closed());
    board.current.set(8);
    live.send(Some("fresh".into())).unwrap();
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv(), Ok((next, LocalCopy::Text("fresh".into()))));
    assert_eq!(copies.try_recv(), Err(Empty));
    assert_eq!(board.reads.borrow().len(), 2);
}
