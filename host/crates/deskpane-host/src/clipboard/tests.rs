use super::*;
use crate::desktop::{mock::MockDesktopBackend, DesktopBackend};
use crate::service_clipboard::ServiceClipboard;

mod service_pipe;

fn begin(clip: &mut ClipboardCoordinator, id: &str, text: &str) -> ClipboardAck {
    let update = ClipboardUpdate {
        update_id: id.into(),
        source_device_id: "client".into(),
        host_seq: None,
        text: text.into(),
    };
    let (ack, write) = clip.prepare_remote_update(&update, true);
    assert!(write);
    clip.forget_last(); // The text part of SessionImages::give_way.
    ack
}

#[test]
fn an_unopened_board_cannot_generate_an_echo() {
    let mut clip = ClipboardCoordinator::default();
    let mut board = MockDesktopBackend::default();
    board.refuse_text_open = true;
    board.simulate_local_clipboard_copy("before");
    let mut changes = board.subscribe_clipboard_changes();
    let mut ack = begin(&mut clip, "failed", "same");
    let result = board.set_clipboard_text("same").map_err(WriteFailure::direct);
    clip.finish_write(&mut ack, "same".into(), result);
    assert!(!ack.applied);
    assert_eq!(ack.reason.as_deref(), Some("OpenClipboard failed"));
    assert_eq!(ack.update_id, "failed");
    assert_eq!(ack.host_seq, 1);
    assert_eq!(board.get_clipboard_text().unwrap().as_deref(), Some("before"));
    assert!(changes.try_recv().is_err());

    board.simulate_local_clipboard_copy("same");
    let copy = changes.try_recv().unwrap();
    assert!(clip.is_news(&copy));
    let sent = clip.handle_local_change("host", copy.clone(), true).unwrap();
    assert_eq!(sent.text, "same");
    assert_eq!(sent.host_seq, Some(2));
    assert!(clip.handle_local_change("host", copy, true).is_none());
    assert_eq!(clip.current_seq(), 2);
}

#[test]
fn a_failed_attempt_preserves_the_echo_of_a_successful_write() {
    for late_failure in [true, false] {
        let mut clip = ClipboardCoordinator::default();
        let board = MockDesktopBackend::default();
        let mut changes = board.subscribe_clipboard_changes();
        let mut failed = late_failure.then(|| begin(&mut clip, "old", "same"));
        let mut success = begin(&mut clip, "ok", "same");
        let result = board.set_clipboard_text("same").map_err(WriteFailure::direct);
        clip.finish_write(&mut success, "same".into(), result);
        let failed = failed.get_or_insert_with(|| begin(&mut clip, "new", "same"));
        clip.finish_write(failed, "same".into(), Err(WriteFailure::direct("OpenClipboard failed".into())));
        assert!(!failed.applied);
        assert!(success.applied);
        let echo = changes.try_recv().unwrap();
        assert!(!clip.is_news(&echo));
        assert!(clip.handle_local_change("host", echo, true).is_none());
        assert_eq!(clip.current_seq(), 2);
    }
}

#[test]
fn an_uncertain_write_still_suppresses_a_possible_echo() {
    let mut clip = ClipboardCoordinator::default();
    let mut ack = begin(&mut clip, "partial", "same");
    clip.finish_write(&mut ack, "same".into(), Err(WriteFailure::direct("SetClipboardData failed".into())));
    assert!(!ack.applied);
    assert!(clip.handle_local_change("host", "same".into(), true).is_none());
    assert!(clip.handle_local_change("host", "private".into(), false).is_none());
    assert_eq!(clip.handle_local_change("host", "other".into(), true).unwrap().host_seq, Some(2));
}

#[test]
fn a_relay_refusal_and_an_unconfirmed_handoff_are_different() {
    tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {
        let relay = ServiceClipboard::new(true, || true);
        relay.requested(true);
        let mut clip = ClipboardCoordinator::default();
        let mut ack = begin(&mut clip, "refused", "same");
        let stale = relay.generation();
        relay.requested(false);
        relay.requested(true);
        clip.finish_write(&mut ack, "same".into(), relay.write_at(stale, "same").await);
        assert!(!ack.applied);
        assert_eq!(ack.reason.as_deref(), Some("clipboard unavailable on this desktop"));
        assert!(relay.take_write().is_none());
        assert!(clip.handle_local_change("host", "same".into(), true).is_some());

        let mut board = MockDesktopBackend::default();
        board.refuse_text_open = true;
        let mut changes = board.subscribe_clipboard_changes();
        let mut ack = begin(&mut clip, "busy", "fresh");
        let (result, ()) = tokio::join!(biased;
            relay.write_at(relay.generation(), "fresh"),
            async { relay.take_foreground_write().unwrap()(&board) },
        );
        clip.finish_write(&mut ack, "fresh".into(), result);
        assert!(!ack.applied);
        assert_eq!(ack.reason.as_deref(), Some("clipboard helper unavailable"));
        assert!(changes.try_recv().is_err());
        board.simulate_local_clipboard_copy("fresh");
        let fresh = clip.handle_local_change("host", changes.try_recv().unwrap(), true).unwrap();
        assert_eq!(fresh.host_seq, Some(4));

        let mut ack = begin(&mut clip, "unknown", "later");
        let (result, ()) = tokio::join!(biased;
            relay.write_at(relay.generation(), "later"),
            async { drop(relay.take_write().unwrap()) },
        );
        clip.finish_write(&mut ack, "later".into(), result);
        assert!(!ack.applied);
        assert_eq!(ack.reason.as_deref(), Some("clipboard helper unavailable"));
        assert!(clip.handle_local_change("host", "later".into(), true).is_none());
        assert_eq!(clip.current_seq(), 5);

        // No receiver remains when the helper eventually reports success.
        let mut ack = begin(&mut clip, "slow", "late");
        let (result, write) = tokio::join!(biased;
            relay.write_at(relay.generation(), "late"),
            async { relay.take_write().unwrap() },
        );
        clip.finish_write(&mut ack, "late".into(), result);
        assert!(!ack.applied);
        board.refuse_text_open = false;
        board.set_clipboard_text(&write.text).unwrap();
        assert!(write.result.send(true).is_err());
        assert!(clip.handle_local_change("host", changes.try_recv().unwrap(), true).is_none());
        assert_eq!(clip.current_seq(), 6);
    });
}

mod regrant {
    use super::*;
    use crate::service_clipboard::LocalCopy;
    use std::sync::Arc;

    fn run(test: impl std::future::Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(test)
    }

    fn board(refuse: bool) -> (Arc<MockDesktopBackend>, ServiceClipboard) {
        let mut board = MockDesktopBackend::default();
        board.refuse_text_open = refuse;
        let board = Arc::new(board);
        let relay = ServiceClipboard::new(true, || true).with_foreground(board.clone());
        relay.requested(true);
        assert_ne!(relay.generation(), 0);
        (board, relay)
    }

    // Observe the session's local_text gate and the update from one notification.
    fn observe(
        clip: &mut ClipboardCoordinator,
        relay: &ServiceClipboard,
        text: String,
    ) -> (bool, Option<u64>, u64) {
        let news = clip.is_news(&text);
        let update = clip.handle_local_change("host", text, relay.generation() != 0);
        let seq = update.map(|u| {
            assert_eq!(u.text, "A");
            u.host_seq.unwrap()
        });
        (news, seq, clip.current_seq())
    }

    fn failed(
        clip: &mut ClipboardCoordinator,
        mut ack: ClipboardAck,
        text: &str,
        result: Result<(), WriteFailure>,
        seq: u64,
    ) {
        eprintln!("{text} result={result:?}");
        clip.finish_write(&mut ack, text.into(), result);
        eprintln!(
            "{text} applied={} seq={} reason={:?}",
            ack.applied, ack.host_seq, ack.reason
        );
        assert!(!ack.applied);
        assert_eq!(ack.host_seq, seq);
        assert_eq!(ack.reason.as_deref(), Some("clipboard helper unavailable"));
    }

    async fn independent(with_b: bool) {
        let (board, relay) = board(true);
        let mut clip = ClipboardCoordinator::default();
        let mut copies = relay.subscribe();
        let mut changes = board.subscribe_clipboard_changes();
        let mut generation = 0;
        relay.refresh_foreground(&mut generation, &mut changes);
        let old = generation;
        let ack = begin(&mut clip, "old", "A");
        // No consumer polls the relay until write_at has returned.
        let result = relay.write_at(old, "A").await;
        failed(&mut clip, ack, "A", result, 1);
        assert!(relay.take_foreground_write().is_none());
        eprintln!("after timeout foreground take=None");
        relay.requested(false);
        assert_eq!(relay.generation(), 0);
        board.simulate_local_clipboard_copy("private");
        relay.requested(true);
        relay.refresh_foreground(&mut generation, &mut changes);
        assert_eq!(generation, old + 2);
        assert_eq!(generation, relay.generation());
        eprintln!("generation {old} -> 0 -> {generation}");
        relay.publish(old, "stale".into());
        assert!(copies.try_recv().is_err());
        if with_b {
            let ack = begin(&mut clip, "new", "B");
            let (result, ()) = tokio::join!(biased;
                relay.write_at(generation, "B"),
                async { relay.take_foreground_write().unwrap()(board.as_ref()) },
            );
            assert!(matches!(result, Err(WriteFailure::NotWritten(_))));
            failed(&mut clip, ack, "B", result, 2);
        }
        assert_eq!(
            board.get_clipboard_text().unwrap().as_deref(),
            Some("private")
        );
        assert!(changes.try_recv().is_err());
        board.simulate_local_clipboard_copy("A");
        relay.publish(generation, changes.try_recv().unwrap());
        let (tag, LocalCopy::Text(text)) = copies.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(tag, relay.generation());
        assert_eq!(text, "A");
        assert!(copies.try_recv().is_err());
        assert!(changes.try_recv().is_err());
        let first = observe(&mut clip, &relay, text.clone());
        eprintln!("first (is_news, update_seq, current_seq)={first:?}");
        let expected = if with_b { 3 } else { 2 };
        // Probe duplicate handling separately, without publishing another copy.
        let replay = observe(&mut clip, &relay, text);
        eprintln!("same notification replay={replay:?}");
        assert_eq!(
            (first, replay),
            ((true, Some(expected), expected), (false, None, expected))
        );
    }

    #[test]
    fn first_copy_after_refused_b() {
        run(async {
            independent(true).await;
        });
    }

    #[test]
    fn first_copy_without_b() {
        run(async {
            independent(false).await;
        });
    }

    #[test]
    fn successful_echo_after_refused_b() {
        run(async {
            let mut board = MockDesktopBackend::default();
            let relay = ServiceClipboard::new(true, || true);
            relay.requested(true);
            let mut clip = ClipboardCoordinator::default();
            let mut changes = board.subscribe_clipboard_changes();
            let generation = relay.generation();
            let mut ack = begin(&mut clip, "ok", "A");
            let (result, ()) = tokio::join!(biased;
                relay.write_at(generation, "A"),
                async { relay.take_foreground_write().unwrap()(&board) },
            );
            assert!(result.is_ok());
            clip.finish_write(&mut ack, "A".into(), result);
            assert!(ack.applied && ack.host_seq == 1);
            let ack = begin(&mut clip, "busy", "B");
            board.refuse_text_open = true;
            let (result, ()) = tokio::join!(biased;
                relay.write_at(generation, "B"),
                async { relay.take_foreground_write().unwrap()(&board) },
            );
            assert!(matches!(result, Err(WriteFailure::NotWritten(_))));
            failed(&mut clip, ack, "B", result, 2);
            assert_eq!(generation, relay.generation());
            assert_eq!(
                observe(&mut clip, &relay, changes.try_recv().unwrap()),
                (false, None, 2)
            );
        });
    }

    #[test]
    fn dispatched_helper_timeout() {
        run(async {
            let (board, relay) = board(false);
            let mut clip = ClipboardCoordinator::default();
            let mut changes = board.subscribe_clipboard_changes();
            let ack = begin(&mut clip, "slow", "A");
            let (result, write) = tokio::join!(biased;
                relay.write_at(relay.generation(), "A"),
                async { relay.take_write().unwrap() },
            );
            assert!(matches!(result, Err(WriteFailure::Uncertain(_))));
            failed(&mut clip, ack, "A", result, 1);
            board.set_clipboard_text(&write.text).unwrap();
            assert!(write.result.send(true).is_err());
            assert_eq!(
                observe(&mut clip, &relay, changes.try_recv().unwrap()),
                (false, None, 1)
            );
        });
    }

    #[test]
    fn foreground_closure_after_timeout() {
        run(async {
            let (board, relay) = board(false);
            let (result, apply) = tokio::join!(biased;
                relay.write_at(relay.generation(), "A"),
                async { relay.take_foreground_write().unwrap() },
            );
            eprintln!("held foreground result={result:?}");
            assert!(result.is_err());
            apply(board.as_ref());
            assert_eq!(board.get_clipboard_text().unwrap(), None);
        });
    }
}

#[cfg(windows)]
mod native_echo;

#[test]
fn pairing_details_are_not_sent_even_if_a_clipboard_manager_drops_metadata() {
    let mut clip = ClipboardCoordinator::default();
    let details = crate::local::Snapshot {
        code: Some("482913".into()),
        fingerprint: "ab".repeat(32),
        ..Default::default()
    }.pairing_info();
    assert!(clip.handle_local_change("host", details, true).is_none());
    assert!(clip.handle_local_change("host", "482913\r\nordinary text".into(), true).is_some());
}
