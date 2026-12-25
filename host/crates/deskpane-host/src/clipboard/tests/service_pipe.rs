//! Production service handoff, with a bounded in-memory pipe as the tray.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

fn active() -> ServiceClipboard {
    let relay = ServiceClipboard::new(true, || true);
    relay.requested(true);
    relay
}

// Poll once up to the queue, the pipe capacity or the missing reply.
async fn pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
    tokio::select! {
        biased;
        _ = future => panic!("unexpected completion"),
        _ = std::future::ready(()) => (),
    }
}

fn refused(result: Result<(), WriteFailure>) {
    assert!(matches!(result, Err(WriteFailure::NotWritten(_))));
    let mut clip = ClipboardCoordinator::default();
    let mut ack = begin(&mut clip, "refused", "A");
    clip.finish_write(&mut ack, "A".into(), result);
    assert_eq!(ack.update_id, "refused");
    assert!(!ack.applied && ack.host_seq == 1);
    assert_eq!(ack.reason.as_deref(), Some("clipboard helper unavailable"));
    let board = MockDesktopBackend::default();
    let mut changes = board.subscribe_clipboard_changes();
    board.simulate_local_clipboard_copy("A");
    let copy = changes.try_recv().unwrap();
    assert!(clip.is_news(&copy));
    let first = clip.handle_local_change("host", copy.clone(), true).unwrap();
    assert_eq!((first.text.as_str(), first.host_seq), ("A", Some(2)));
    assert!(clip.handle_local_change("host", copy, true).is_none());
    assert_eq!(clip.current_seq(), 2);
}

#[tokio::test]
async fn failed_id_or_positive_length_cannot_create_an_echo() {
    for capacity in [4, 8, 10] {
        let relay = active();
        let mut request = Box::pin(relay.write_at(relay.generation(), "A"));
        pending(request.as_mut()).await;
        let (mut pipe, tray) = duplex(capacity);
        let mut offer = Box::pin(relay.exchange_text_write(&mut pipe));
        pending(offer.as_mut()).await;
        assert!(relay.take_write().is_none());
        drop(tray);
        assert!(offer.await.is_err());
        refused(request.await);
    }
}

#[tokio::test]
async fn old_poll_sends_no_text_and_leaves_the_new_request_alone() {
    let relay = active();
    let id = relay.generation();
    let mut old = Box::pin(relay.write_at(id, "A"));
    pending(old.as_mut()).await;
    let (mut pipe, mut tray) = duplex(4);
    let mut offer = Box::pin(relay.exchange_text_write(&mut pipe));
    pending(offer.as_mut()).await;
    relay.requested(false);
    relay.requested(true);
    assert_ne!(id, relay.generation());
    let mut new = Box::pin(relay.write_at(relay.generation(), "B"));
    pending(new.as_mut()).await;
    let (sent, ()) = tokio::join!(offer, async {
        assert_eq!(tray.read_u64().await.unwrap(), id);
        assert_eq!(tray.read_u32().await.unwrap(), u32::MAX);
        tray.write_u8(1).await.unwrap();
    });
    assert_eq!(sent.unwrap(), id);
    refused(old.await);
    let (mut pipe, mut tray) = duplex(16);
    tray.write_u8(1).await.unwrap();
    assert_eq!(relay.exchange_text_write(&mut pipe).await.unwrap(), relay.generation());
    assert_eq!(tray.read_u64().await.unwrap(), relay.generation());
    assert_eq!(tray.read_u32().await.unwrap(), 1);
    assert_eq!(tray.read_u8().await.unwrap(), b'B');
    new.await.unwrap();
}

#[tokio::test]
async fn stalled_body_rechecks_grant_desktop_timeout_and_caller() {
    static ORDINARY: AtomicBool = AtomicBool::new(true);
    for action in ["regrant", "lock", "timeout", "cancel", "drop pipe"] {
        let relay = ServiceClipboard::new(true, || ORDINARY.load(Ordering::SeqCst));
        relay.requested(true);
        let id = relay.generation();
        let mut request = Box::pin(relay.write_at(id, "A"));
        pending(request.as_mut()).await;
        let (mut pipe, mut tray) = duplex(12);
        let mut offer = Box::pin(relay.exchange_text_write(&mut pipe));
        pending(offer.as_mut()).await;
        let mut request = Some(request);
        match action {
            "regrant" => {
                relay.allow(false);
                relay.allow(true);
            }
            "lock" => ORDINARY.store(false, Ordering::SeqCst),
            "timeout" => refused(request.take().unwrap().await),
            "cancel" => drop(request.take()),
            "drop pipe" => (),
            _ => unreachable!(),
        }
        assert_eq!(tray.read_u64().await.unwrap(), id);
        assert_eq!(tray.read_u32().await.unwrap(), 1);
        tray.shutdown().await.unwrap();
        if action == "drop pipe" {
            drop(offer);
        } else {
            assert!(offer.await.is_err());
        }
        drop(pipe);
        // No old text, injected no-change marker or transaction ACK.
        assert!(tray.read_u8().await.is_err());
        ORDINARY.store(true, Ordering::SeqCst);
        if let Some(request) = request {
            refused(request.await);
        }
    }
}

#[tokio::test]
async fn partial_body_keeps_the_claim_but_stops_on_revocation() {
    let relay = active();
    let mut request = Box::pin(relay.write_at(relay.generation(), "AB"));
    pending(request.as_mut()).await;
    let (mut pipe, mut tray) = duplex(13);
    let mut offer = Box::pin(relay.exchange_text_write(&mut pipe));
    pending(offer.as_mut()).await;
    relay.requested(false);
    assert_ne!(tray.read_u64().await.unwrap(), 0);
    assert_eq!(tray.read_u32().await.unwrap(), 2);
    assert_eq!(tray.read_u8().await.unwrap(), b'A');
    tray.shutdown().await.unwrap();
    assert!(offer.await.is_err());
    drop(pipe);
    assert!(matches!(request.await, Err(WriteFailure::Uncertain(_))));
    assert!(tray.read_u8().await.is_err());
}

#[tokio::test]
async fn error_at_the_first_possible_handoff_is_not_a_refusal() {
    for (text, capacity) in [("", 8), ("A", 12)] {
        let relay = active();
        let mut request = Box::pin(relay.write_at(relay.generation(), text));
        pending(request.as_mut()).await;
        let (mut pipe, tray) = duplex(capacity);
        let mut offer = Box::pin(relay.exchange_text_write(&mut pipe));
        pending(offer.as_mut()).await;
        drop(tray);
        assert!(offer.await.is_err());
        assert!(matches!(request.await, Err(WriteFailure::Uncertain(_))));
    }
}

#[tokio::test]
async fn accepted_empty_or_nonempty_text_keeps_its_echo_even_without_confirmation() {
    for (text, reply) in [("A", "ok"), ("", "lost"), ("A", "false"), ("A", "late"), ("A", "stale")] {
        let relay = active();
        let id = relay.generation();
        let mut clip = ClipboardCoordinator::default();
        let mut ack = begin(&mut clip, "sent", text);
        let mut request = Box::pin(relay.write_at(id, text));
        pending(request.as_mut()).await;
        let (mut pipe, mut tray) = duplex(16);
        let mut offer = Box::pin(relay.exchange_text_write(&mut pipe));
        pending(offer.as_mut()).await;
        assert_eq!(tray.read_u64().await.unwrap(), id);
        assert_eq!(tray.read_u32().await.unwrap() as usize, text.len());
        let mut body = vec![0; text.len()];
        tray.read_exact(&mut body).await.unwrap();
        assert_eq!(body, text.as_bytes());
        let board = MockDesktopBackend::default();
        let mut changes = board.subscribe_clipboard_changes();
        board.set_clipboard_text(text).unwrap();
        let result = if reply == "late" {
            let expired = request.await;
            tray.write_u8(1).await.unwrap();
            offer.await.unwrap();
            expired
        } else {
            if reply == "lost" {
                drop(tray);
                assert!(offer.await.is_err());
            } else {
                if reply == "stale" {
                    relay.requested(false);
                    relay.requested(true);
                }
                tray.write_u8(u8::from(reply != "false")).await.unwrap();
                offer.await.unwrap();
            }
            request.await
        };
        if reply == "ok" {
            assert!(result.is_ok());
        } else {
            assert!(matches!(result, Err(WriteFailure::Uncertain(_))));
        }
        clip.finish_write(&mut ack, text.into(), result);
        assert_eq!(ack.applied, reply == "ok");
        assert_eq!(ack.host_seq, 1);
        let mut failed = begin(&mut clip, "next", "B");
        let (mut pipe, tray) = duplex(8);
        drop(tray);
        let (failure, io) = tokio::join!(biased;
            relay.write_at(relay.generation(), "B"),
            relay.exchange_text_write(&mut pipe),
        );
        assert!(io.is_err() && matches!(failure, Err(WriteFailure::NotWritten(_))));
        clip.finish_write(&mut failed, "B".into(), failure);
        let echo = changes.try_recv().unwrap();
        assert!(!clip.is_news(&echo));
        assert!(clip.handle_local_change("host", echo, true).is_none());
        assert_eq!(clip.current_seq(), 2);
    }
}
