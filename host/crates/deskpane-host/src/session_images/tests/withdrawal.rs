//! Order real blocking reads and policy changes without timers or disk I/O.
use super::*;
use crate::session::HostControlCommand;
use std::sync::{atomic::Ordering, mpsc};
use tokio::sync::oneshot;

impl Reader {
    pub(super) async fn control(&self, enabled: bool) {
        self.images.runtime.adopt_for_test(|state| state.control_enabled = enabled).await;
    }

    pub(super) async fn device(&self, id: &str, enabled: bool) {
        self.images.runtime.adopt_for_test(|state| {
            let peer = state.paired_clients.iter_mut().find(|c| c.client_id == id).unwrap();
            peer.clipboard_enabled = enabled;
        }).await;
    }

    async fn current_generation(&self) -> u64 {
        self.images.runtime.image_clipboard_generation(&self.images.hello).await
    }

    async fn unclaimed(&mut self) -> ClipboardImageOffer {
        self.board.simulate_local_clipboard_image_copy(pixel(1));
        self.notice().await;
        let read = self.finish().await;
        let out = self.handle(read).await;
        let [MessageBody::ClipboardImageOffer(offer)] = &out[..] else { panic!("missing offer") };
        offer.clone()
    }
}

#[test]
fn queued_work_cannot_start_after_withdrawal_or_cancellation() {
    enum Stop { Policy, Refresh, Superseded }
    for stop in [Stop::Policy, Stop::Refresh, Stop::Superseded] {
        let executor = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1).build().unwrap();
        let board = executor.block_on(async {
            let mut r = Reader::new().await;
            // Occupy the sole worker until the real read has a JoinHandle.
            let (busy, occupied) = oneshot::channel();
            let (release, wait) = mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                busy.send(()).unwrap();
                let _ = wait.recv();
            });
            occupied.await.unwrap();
            let (queued, submitted) = oneshot::channel();
            r.images.queued = Some(queued);
            r.board.simulate_local_clipboard_image_copy(pixel(1));
            r.notice().await;
            tokio::select! {
                result = submitted => result.unwrap(),
                _ = r.images.next() => panic!("read completed on an occupied worker"),
            }
            assert_eq!(r.board.image_reads.load(Ordering::SeqCst), 0);
            match stop {
                Stop::Policy => {
                    r.images.runtime.adopt_for_test(|state| state.clipboard_blocked = true).await;
                    assert_eq!(r.current_generation().await, 0);
                }
                Stop::Refresh => {
                    r.images.doubt();
                    r.images.refresh(true, 1, #[cfg(target_os = "linux")] None).await;
                }
                Stop::Superseded => {
                    assert!(r.images.give_way(&mut r.text).await.is_empty());
                }
            }
            release.send(()).unwrap();
            blocker.await.unwrap();
            if matches!(stop, Stop::Policy) {
                assert!(matches!(r.finish().await, Event::Read(None)));
            }
            // Drain the queue even if refresh detached the read.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            r.board
        });
        drop(executor);
        assert_eq!(board.image_reads.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn in_flight_pixels_cannot_borrow_a_reopened_grant_before_control_is_consumed() {
    let mut r = Reader::new().await;
    let mut commands = r.images.runtime.control_tx.subscribe();
    let generation = r.current_generation().await;
    let (started, inside) = oneshot::channel();
    let (resume, wait) = mpsc::channel();
    *r.board.after_image_read.lock().unwrap() = Some(Box::new(move || {
        started.send(()).unwrap();
        let _ = wait.recv();
    }));
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    tokio::select! {
        result = inside => result.unwrap(),
        _ = r.images.next() => panic!("read did not stop in the backend"),
    }
    r.control(false).await;
    assert_eq!(r.current_generation().await, 0);
    r.control(true).await;
    assert_eq!(r.current_generation().await, generation);
    assert_eq!(commands.len(), 2);
    resume.send(()).unwrap();
    let event = r.images.next().await;
    let bodies = r.handle(event).await;
    assert_eq!(r.board.image_reads.load(Ordering::SeqCst), 1);
    for body in &bodies {
        if let MessageBody::ClipboardImageOffer(offer) = body {
            assert!(r.claim(offer).is_none(), "old pixels were claimable");
        }
    }
    assert!(bodies.is_empty());
    assert_eq!(r.text.current_seq(), 0);
    assert!(!r.images.still_allowed().await);
    for enabled in [false, true] {
        assert!(matches!(commands.try_recv(), Ok(HostControlCommand::SetControlEnabled(v)) if v == enabled));
        r.images.refresh(enabled, 1, #[cfg(target_os = "linux")] None).await;
    }
    r.board.simulate_local_clipboard_image_copy(pixel(2));
    r.notice().await;
    assert_eq!(r.download(2).await.host_seq, Some(1));
    assert_eq!(r.board.image_reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_ready_result_and_unclaimed_offer_expire_at_the_policy_commit() {
    for global in [true, false] {
        let mut r = Reader::new().await;
        let old = r.unclaimed().await;
        assert!(r.images.can_send(&old.update_id).await);
        let generation = r.current_generation().await;
        let notices = r.images.runtime.control_tx.subscribe();
        for enabled in [false, true] {
            if global { r.control(enabled).await; } else { r.device("peer", enabled).await; }
            assert!(r.claim(&old).is_none());
            assert!(!r.images.can_send(&old.update_id).await);
        }
        assert_eq!(notices.len(), 2);
        assert_eq!(r.current_generation().await, generation);
        assert!(!r.images.still_allowed().await);
        r.images.doubt();
        r.images.refresh(true, 1, #[cfg(target_os = "linux")] None).await;
        assert!(!r.images.can_send(&old.update_id).await);
        r.board.simulate_local_clipboard_image_copy(pixel(2));
        r.notice().await;
        let ready = r.finish().await;
        assert!(matches!(ready, Event::Read(Some(_))));
        for enabled in [false, true] {
            if global { r.control(enabled).await; } else { r.device("peer", enabled).await; }
        }
        assert_eq!(notices.len(), 4);
        assert_eq!(r.current_generation().await, generation);
        assert!(r.handle(ready).await.is_empty());
        assert!(r.claim(&old).is_none());
        assert_eq!(r.text.current_seq(), 1);
    }
}

#[tokio::test]
async fn a_late_completion_cannot_replace_a_new_readers_download() {
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    let old = r.finish().await;
    assert!(matches!(old, Event::Read(Some(_))));
    r.control(false).await;
    r.control(true).await;
    r.images.refresh(true, 1, #[cfg(target_os = "linux")] None).await;
    r.board.simulate_local_clipboard_image_copy(pixel(2));
    r.notice().await;
    let current = r.download(2).await;
    assert!(r.handle(old).await.is_empty());
    assert!(r.images.can_send(&current.update_id).await);
    assert!(r.claim(&current).is_some());
    assert_eq!(r.text.current_seq(), 1);
}

#[tokio::test]
async fn withdrawing_another_device_preserves_this_read_and_its_download() {
    let mut r = Reader::new().await;
    r.images.runtime.adopt_for_test(|state| {
        let mut other = state.paired_clients[0].clone();
        other.client_id = "other".into();
        state.paired_clients.push(other);
    }).await;
    r.board.simulate_local_clipboard_image_copy(pixel(3));
    r.notice().await;
    r.device("other", false).await;
    let offer = r.download(3).await;
    let (_, alive) = r.claim(&offer).unwrap();
    r.device("other", true).await;
    r.device("other", false).await;
    assert!(alive.has_changed().is_ok());
    assert!(r.claim(&offer).is_some());
    r.device("peer", false).await;
    assert!(alive.has_changed().is_err());
    assert!(r.claim(&offer).is_none());
}
