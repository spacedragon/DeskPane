//! Stop the desktop loop between its policy sample and reader registration.
use super::*;
use crate::session::refresh_clipboard_queue;

struct Session {
    policy: u64,
    confirmed: u64,
    controls: broadcast::Receiver<HostControlCommand>,
    enabled: Vec<u64>,
}

impl Session {
    async fn sample(&mut self, r: &mut Reader, mut check: bool) -> bool {
        let latest = r.images.runtime.current_clipboard_policy("peer").await;
        let changed = latest != self.policy;
        let mut outbound = PrioritizedOutboundQueue::default();
        assert!(refresh_clipboard_queue(
            latest, &mut self.policy, &mut self.confirmed, &mut outbound,
            &mut r.images, &mut check, &mut r.text, &mut r.changes, true,
        ));
        if changed {
            assert_eq!(self.confirmed, 0);
            assert!(matches!(outbound.pop().unwrap().body,
                MessageBody::ClipboardPolicy { generation } if generation == latest));
            assert!(check);
        }
        assert!(outbound.is_empty());
        check
    }

    async fn register(&mut self, r: &mut Reader) {
        let state = r.images.refresh_after_controls(
            true, self.policy, 1, || self.controls.is_empty(),
            #[cfg(target_os = "linux")] None,
        ).await;
        if let Some(MessageBody::ClipboardImageState { enabled: true, .. }) = state {
            self.enabled.push(self.policy);
        }
    }

    async fn notice(&mut self, r: &mut Reader) {
        match self.controls.try_recv().unwrap() {
            HostControlCommand::ClipboardPolicyChanged => (),
            HostControlCommand::SetClipboardEnabled { client_id, .. } if client_id == "other" => (),
            _ => panic!("unexpected command"),
        }
        assert!(self.sample(r, true).await);
        self.register(r).await;
    }
}

async fn block(r: &Reader, blocked: bool) {
    r.images.runtime.adopt_for_test(|state| {
        state.clipboard_blocked = blocked;
        if blocked { state.clipboard_revision += 1; }
    }).await;
}

#[derive(Clone, Copy)]
enum Sample { BeforeClose, WhileClosed, AfterReopen }

async fn exercise(at: Sample, copy_first: bool, rounds: usize) {
    let mut r = Reader::with_relay(true).await;
    r.images.runtime.adopt_for_test(|state| {
        let mut other = state.paired_clients[0].clone();
        other.client_id = "other".into();
        state.paired_clients.push(other);
    }).await;
    let policy = r.images.runtime.current_clipboard_policy("peer").await;
    let mut session = Session {
        policy, confirmed: policy, controls: r.images.runtime.control_tx.subscribe(), enabled: vec![],
    };
    let mut copies = r.relay().subscribe();
    let old = r.relay().image_generation();
    r.relay().publish_image(old, encoded(1));
    let previous = r.fetch(copies.try_recv().unwrap(), 1).await;
    let ready = r.images.relayed(Some(old), encoded(3));
    let mut current = old;
    let publish_early = matches!(at, Sample::WhileClosed) || rounds > 1;
    for round in 1..=rounds {
        if matches!(at, Sample::BeforeClose) { assert!(session.sample(&mut r, true).await); }
        block(&r, true).await;
        assert!(r.claim(&previous).is_none());
        assert_eq!(r.relay().image_generation(), 0);
        if matches!(at, Sample::WhileClosed) {
            assert!(session.sample(&mut r, true).await);
            assert_eq!(session.policy, 0);
        }
        block(&r, false).await;
        let retired = current;
        current = r.relay().image_generation();
        assert_ne!(current, 0);
        assert_ne!(current, retired);
        r.relay().publish_image(retired, encoded(3));
        assert!(copies.is_empty());
        if matches!(at, Sample::AfterReopen) { assert!(session.sample(&mut r, true).await); }
        if publish_early && round == rounds {
            r.relay().publish_image(current, encoded(2));
            assert_eq!(copies.len(), 1);
        }
        session.register(&mut r).await;
    }

    // In the other order the tick could already have confirmed the new reader.
    let latest = r.images.runtime.current_clipboard_policy("peer").await;
    assert_ne!(latest, policy);
    if !publish_early { r.relay().publish_image(current, encoded(2)); }
    if !copy_first { session.notice(&mut r).await; }
    let copy = copies.try_recv().expect("new source lost during registration");
    assert_eq!(copy.0, r.relay().copy_generation(&copy.1));
    // Relay-ready can drive policy refresh without a control command.
    if session.sample(&mut r, false).await { session.register(&mut r).await; }
    let offer = r.fetch(copy, 2).await;
    assert_eq!(offer.host_seq, Some(2));
    assert_ne!(offer.update_id, previous.update_id);
    r.device("other", false).await;
    while !session.controls.is_empty() {
        session.notice(&mut r).await;
        assert_eq!(r.relay().image_generation(), current);
        assert!(r.claim(&offer).is_some());
    }
    assert_eq!(session.enabled, [latest]);
    assert_eq!(session.confirmed, 0);
    assert!(r.images.handle(ready, &mut r.text, None).await.is_empty());
    r.relay().publish_image(old, encoded(3));
    assert!(copies.is_empty());
    assert!(r.claim(&previous).is_none());
    assert_eq!(r.claim(&offer).unwrap().0.decode().unwrap(), pixel(2));
    assert_eq!(r.text.current_seq(), 2);
    block(&r, true).await;
    assert!(r.claim(&offer).is_none());
    assert_eq!(r.relay().image_generation(), 0);
}

#[tokio::test]
async fn a_reopen_between_the_two_samples_keeps_the_first_tagged_copy() {
    for copy_first in [true, false] {
        exercise(Sample::BeforeClose, copy_first, 1).await;
        exercise(Sample::AfterReopen, copy_first, 1).await;
    }
}

#[tokio::test]
async fn a_closed_sample_cannot_stop_the_source_opened_before_registration() {
    for copy_first in [true, false] {
        exercise(Sample::WhileClosed, copy_first, 1).await;
    }
}

#[tokio::test]
async fn successive_split_samples_bind_only_the_last_source() {
    for copy_first in [true, false] {
        for at in [Sample::BeforeClose, Sample::WhileClosed] {
            exercise(at, copy_first, 3).await;
        }
    }
}
