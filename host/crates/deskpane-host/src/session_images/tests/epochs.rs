//! Drive the same control and managed receivers used by the desktop loop.
use super::*;
use crate::{service_clipboard::{LocalCopy, ServiceClipboard}, session::HostControlCommand};

mod sampling;

fn encoded(value: u8) -> EncodedImage {
    EncodedImage::encode(&pixel(value)).unwrap()
}

impl Reader {
    fn relay(&self) -> &ServiceClipboard {
        self.images.runtime.service_clipboard.as_ref().unwrap()
    }

    async fn check_images(&mut self, active: bool, revision: u64, controls: &broadcast::Receiver<HostControlCommand>) -> bool {
        let policy = self.images.runtime.current_clipboard_policy("peer").await;
        let state = self.images.refresh_after_controls(
            active, policy, revision, || controls.is_empty(), #[cfg(target_os = "linux")] None,
        ).await;
        matches!(state, Some(MessageBody::ClipboardImageState { enabled: true, .. }))
    }

    async fn deliver(&mut self, (source, copy): (u64, LocalCopy)) -> Vec<MessageBody> {
        if source != self.relay().copy_generation(&copy) {
            return Vec::new();
        }
        let LocalCopy::Image(image) = copy else { panic!("expected an image") };
        let event = self.images.relayed(Some(source), image);
        self.images.handle(event, &mut self.text, None).await
    }

    async fn fetch(&mut self, copy: (u64, LocalCopy), value: u8) -> ClipboardImageOffer {
        let out = self.deliver(copy).await;
        let [MessageBody::ClipboardImageOffer(offer)] = &out[..] else { panic!("missing unique offer") };
        assert!(self.images.can_send(&offer.update_id).await);
        assert_eq!(self.claim(offer).unwrap().0.decode().unwrap(), pixel(value));
        offer.clone()
    }
}

#[tokio::test]
async fn first_confirmed_copy_survives_queued_off_and_on_notices() {
    for device in [false, true] {
        for tick_first in [false, true] {
            for offer_first in [false, true] {
                let mut r = Reader::new().await;
                let mut controls = r.images.runtime.control_tx.subscribe();
                for enabled in [false, true] {
                    if device { r.device("peer", enabled).await; } else { r.control(enabled).await; }
                }
                assert_eq!(controls.len(), 2);
                let mut active = true;
                let mut confirmations = 0;
                let mut first = None;
                for step in 0..=2 {
                    if step == 0 {
                        if !tick_first { continue; }
                    } else {
                        match controls.try_recv().unwrap() {
                            HostControlCommand::SetControlEnabled(on) => active = on,
                            HostControlCommand::SetClipboardEnabled { enabled, .. } => {
                                if !enabled { r.images.doubt(); }
                                // The session consults the current device flag.
                                active = r.images.runtime.state.lock().await.paired_clients[0].clipboard_enabled;
                            }
                            _ => panic!("unexpected control"),
                        }
                    }
                    if r.check_images(active, 1, &controls).await {
                        confirmations += 1;
                        if confirmations == 1 {
                            r.board.simulate_local_clipboard_image_copy(pixel(2));
                            if offer_first {
                                r.notice().await;
                                first = Some(r.download(2).await);
                            }
                        }
                    }
                }
                assert_eq!(confirmations, 1);
                let offer = match first {
                    Some(offer) => offer,
                    None => {
                        r.notice().await;
                        r.download(2).await
                    }
                };
                assert_eq!(r.text.current_seq(), 1);
                assert!(r.claim(&offer).is_some());
                assert!(r.images.copies.as_ref().unwrap().is_empty());
                r.control(false).await;
                assert!(r.claim(&offer).is_none(), "a real withdrawal is immediate");
            }
        }
    }
}

#[tokio::test]
async fn relay_pixels_cannot_cross_a_client_control_cycle() {
    for dequeue_first in [false, true] {
        let mut r = Reader::with_relay(true).await;
        let controls = r.images.runtime.control_tx.subscribe();
        let mut rx = r.relay().subscribe();
        let text = r.relay().generation();
        let source = r.relay().image_generation();
        r.relay().publish_image(source, encoded(1));
        let old = r.fetch(rx.try_recv().unwrap(), 1).await;
        let (_, alive) = r.claim(&old).unwrap();
        r.relay().publish_image(source, encoded(2));
        let pending = dequeue_first.then(|| rx.try_recv().unwrap());
        let ready = r.images.relayed(Some(source), encoded(2));
        r.images.pause();
        assert!(r.claim(&old).is_none());
        assert_eq!(r.relay().image_generation(), 0);
        assert!(!r.check_images(false, 2, &controls).await);
        assert_eq!(r.relay().image_generation(), 0);
        assert!(alive.has_changed().is_err());
        assert!(r.claim(&old).is_none());
        r.relay().publish(text, "still ordered".into());
        assert!(r.check_images(true, 3, &controls).await);
        assert_eq!(r.relay().generation(), text);
        let queued = pending.unwrap_or_else(|| rx.try_recv().unwrap());
        let stale = r.deliver(queued).await;
        for body in &stale {
            if let MessageBody::ClipboardImageOffer(offer) = body {
                assert!(r.claim(offer).is_none(), "old relay pixels could be downloaded");
            }
        }
        assert!(stale.is_empty());
        assert_eq!(rx.try_recv().unwrap(), (text, LocalCopy::Text("still ordered".into())));
        let fresh = r.relay().image_generation();
        assert_ne!(fresh, source);
        r.relay().publish_image(source, encoded(3));
        r.relay().publish_image(fresh, encoded(4));
        let offer = r.fetch(rx.try_recv().unwrap(), 4).await;
        assert_eq!(offer.host_seq, Some(2));
        assert!(r.images.handle(ready, &mut r.text, None).await.is_empty());
        let late = r.images.relayed(Some(source), encoded(2));
        assert!(r.images.handle(late, &mut r.text, None).await.is_empty());
        assert!(r.claim(&offer).is_some());
        assert!(rx.try_recv().is_err());
        assert!(r.claim(&old).is_none());
    }
}

#[tokio::test]
async fn a_foreground_read_keeps_the_epoch_from_before_it_started() {
    let mut r = Reader::with_relay(true).await;
    let controls = r.images.runtime.control_tx.subscribe();
    let mut rx = r.relay().subscribe();
    let mut images = None;
    let old = r.relay().refresh_foreground_images(&mut images);
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    images.as_mut().unwrap().try_recv().unwrap();
    let result = EncodedImage::encode(&r.board.read_clipboard_image().unwrap().unwrap()).unwrap();
    assert!(!r.check_images(false, 2, &controls).await);
    assert!(r.check_images(true, 3, &controls).await);
    r.board.simulate_local_clipboard_image_copy(pixel(2));
    let current = r.relay().refresh_foreground_images(&mut images);
    images.as_mut().unwrap().try_recv().unwrap();
    r.relay().publish_image(old, result);
    assert!(rx.try_recv().is_err());
    r.relay().publish_image(current, encoded(2));
    r.fetch(rx.try_recv().unwrap(), 2).await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn relay_policy_reopen_preserves_a_copy_that_precedes_the_notice() {
    let mut r = Reader::with_relay(true).await;
    let mut controls = r.images.runtime.control_tx.subscribe();
    let mut rx = r.relay().subscribe();
    let old = r.relay().image_generation();
    for blocked in [true, false] {
        r.images.runtime.adopt_for_test(|state| {
            state.clipboard_blocked = blocked;
            if blocked { state.clipboard_revision += 1; }
        }).await;
    }
    let current = r.relay().image_generation();
    assert_ne!(current, 0);
    assert_ne!(current, old);
    r.relay().publish_image(old, encoded(1));
    r.relay().publish_image(current, encoded(2));
    let copy = rx.try_recv().unwrap();
    assert_eq!(controls.len(), 2);
    r.images.doubt();
    assert!(r.check_images(true, 1, &controls).await);
    let offer = r.fetch(copy, 2).await;
    while let Ok(cmd) = controls.try_recv() {
        assert!(matches!(cmd, HostControlCommand::ClipboardPolicyChanged));
        assert!(!r.check_images(true, 1, &controls).await);
    }
    assert!(r.claim(&offer).is_some());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn relay_withdrawal_is_immediate_and_scoped_to_the_active_device() {
    for global in [false, true] {
        let mut r = Reader::with_relay(true).await;
        r.images.runtime.adopt_for_test(|state| {
            let mut other = state.paired_clients[0].clone();
            other.client_id = "other".into();
            state.paired_clients.push(other);
        }).await;
        let mut rx = r.relay().subscribe();
        let mut controls = r.images.runtime.control_tx.subscribe();
        let old = r.relay().image_generation();
        r.relay().publish_image(old, encoded(1));
        r.device("other", false).await;
        assert!(!r.check_images(true, 1, &controls).await);
        assert_eq!(r.relay().image_generation(), old);
        let offer = r.fetch(rx.try_recv().unwrap(), 1).await;
        r.relay().publish_image(old, encoded(2));
        for enabled in [false, true] {
            if global { r.control(enabled).await; } else { r.device("peer", enabled).await; }
            assert!(r.claim(&offer).is_none());
            assert_eq!(r.relay().image_generation(), 0);
        }
        assert!(!r.check_images(true, 1, &controls).await);
        while controls.try_recv().is_ok() {}
        assert!(r.check_images(true, 1, &controls).await);
        assert!(r.deliver(rx.try_recv().unwrap()).await.is_empty());
        r.relay().publish_image(old, encoded(3));
        r.relay().publish_image(r.relay().image_generation(), encoded(4));
        r.fetch(rx.try_recv().unwrap(), 4).await;
        assert!(rx.try_recv().is_err());
    }
}
