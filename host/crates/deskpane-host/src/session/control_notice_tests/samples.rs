use super::*;
use crate::desktop::text_samples::TextSample;
use deskpane_protocol::Ping;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

// The Windows listener thread with its steps taken apart. As there, one read
// goes to both channels. The session must consume just one of them.
struct Listener {
    board: Arc<MockDesktopBackend>,
    selection: Arc<AtomicU32>,
    samples: broadcast::Sender<TextSample>,
}

impl Listener {
    fn new() -> Self {
        let selection = Arc::new(AtomicU32::new(10));
        let samples = broadcast::channel(8).0;
        let mut board = MockDesktopBackend::default();
        let (tx, number) = (samples.clone(), selection.clone());
        board.text_samples = Some(Box::new(move || {
            let number = number.clone();
            TextSamples::new(tx.subscribe(), move || number.load(SeqCst))
        }));
        Self { board: Arc::new(board), selection, samples }
    }

    fn read(&self) -> (u32, String) {
        (self.selection.load(SeqCst), "X".into())
    }

    fn send(&self, (selection, text): (u32, String)) {
        let _ = self.samples.send(TextSample { text: text.clone(), selection });
        self.board.simulate_local_clipboard_copy(text);
    }

    async fn publish(&self, sample: (u32, String)) {
        self.send(sample);
        // A Ping alone can overtake the listener. Wait until the only
        // receiver has taken this sample before sending the FIFO marker.
        while self.samples.receiver_count() != 1 || !self.samples.is_empty() {
            tokio::task::yield_now().await;
        }
    }
}

impl Visit {
    async fn confirm(&mut self, epoch: u64) {
        self.send(MessageBody::ControlState(ControlState {
            active: true, reason: "ready".into(), text_control_epoch: Some(epoch),
        })).await;
    }

    // Commands and messages race. Only the notice proves that the session has
    // adopted this policy, and with it a new boundary for text.
    async fn share_board(&mut self, allowed: bool) {
        self.runtime.set_clipboard_allowed(allowed).await.unwrap();
        self.policy_notice(allowed).await;
    }

    async fn policy_notice(&mut self, allowed: bool) {
        match read_message(&mut self.stream).await.unwrap().unwrap().body {
            MessageBody::ClipboardPolicy { generation } => assert_eq!(generation != 0, allowed),
            other => panic!("expected a policy: {other:?}"),
        }
    }

    async fn barrier(&mut self, seq: u64, expected: &[(&str, u64)]) {
        self.send(MessageBody::Ping(Ping { seq, sent_at_ms: 0 })).await;
        let mut copies = Vec::new();
        loop {
            match read_message(&mut self.stream).await.unwrap().unwrap().body {
                MessageBody::Pong(pong) => {
                    assert_eq!(pong.seq, seq);
                    break;
                }
                MessageBody::ClipboardUpdate(copy) => {
                    copies.push((copy.text, copy.host_seq.unwrap()));
                }
                // Images restart with each declaration, whatever text does.
                MessageBody::ClipboardImageState { .. } => (),
                other => panic!("unexpected frame before {seq}: {other:?}"),
            }
        }
        let seen: Vec<_> = copies.iter().map(|(s, n)| (s.as_str(), *n)).collect();
        assert_eq!(seen, expected, "before Pong {seq}");
    }
}

fn negotiated() -> Capabilities {
    Capabilities {
        clipboard_policy: Some(0), control_state: true, text_control_epoch: Some(0),
        ..Default::default()
    }
}

#[tokio::test]
async fn delayed_host_text_cannot_borrow_a_confirmed_grant() {
    // Paused between the read and the broadcast, or before the window even
    // handles the notice. The user copies nothing else in the meantime.
    for late_notice in [false, true] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let source = Listener::new();
            let (mut visit, welcome) = Visit::on_board(
                negotiated(), false, true, None, source.board.clone(),
            ).await;
            assert_eq!(welcome.capabilities.text_control_epoch, Some(1));
            visit.confirm(1).await;
            visit.barrier(1, &[]).await;
            for (enabled, epoch) in [(false, 0), (true, 2)] {
                visit.runtime.set_control_enabled(enabled).await.unwrap();
                let MessageBody::ControlState(state) =
                    read_message(&mut visit.stream).await.unwrap().unwrap().body else { panic!() };
                assert_eq!((state.active, state.text_control_epoch), (enabled, Some(epoch)));
            }
            source.selection.store(11, SeqCst);
            let paused = (!late_notice).then(|| source.read());
            visit.confirm(2).await;
            visit.barrier(2, &[]).await;
            source.publish(paused.unwrap_or_else(|| source.read())).await;
            visit.barrier(3, &[]).await;
            source.selection.store(12, SeqCst);
            source.publish(source.read()).await;
            visit.barrier(4, &[("X", 1)]).await;
        }).await.unwrap_or_else(|_| panic!("session did not drain, {late_notice}"));
    }
}

#[tokio::test]
async fn text_read_for_a_source_opened_by_images_ends_at_confirmation() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut visit, welcome) = Visit::configured(
            Capabilities { clipboard_image: true, ..negotiated() },
            false, true, Arc::new(MockDesktopBackend::default()),
            |runtime| runtime.service_clipboard = Some(
                crate::service_clipboard::ServiceClipboard::new(true, || true),
            ),
        ).await;
        assert!(welcome.capabilities.clipboard_image);
        let runtime = visit.runtime.clone();
        let relay = runtime.service_clipboard.as_ref().unwrap();
        let publish = |grant: u64| async move {
            relay.publish(grant, "X".into());
            while !relay.copies_drained() {
                tokio::task::yield_now().await;
            }
        };
        // Valid for images, but it does not name the current text grant.
        visit.send(MessageBody::ControlState(ControlState {
            active: true, reason: "ready".into(), text_control_epoch: None,
        })).await;
        visit.barrier(1, &[]).await;
        let before = relay.generation();
        assert_ne!(before, 0);
        assert_ne!(relay.image_generation(), 0);
        // The user's process has read X for `before` and is still sending it.
        visit.confirm(1).await;
        visit.barrier(2, &[]).await;
        publish(before).await;
        visit.barrier(3, &[]).await;
        assert_ne!(relay.image_generation(), 0);
        publish(relay.generation()).await;
        visit.barrier(4, &[("X", 1)]).await;
    }).await.expect("session did not drain");
}

// Text that the client may not get yet is still newer than its upload.
#[tokio::test]
async fn text_that_is_not_shared_yet_replaces_an_image_on_its_way() {
    use crate::clipboard_image::{ClipboardImage, EncodedImage};
    use deskpane_protocol::ClipboardImageStage::{Accepted, Rejected};
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut visit, _) = Visit::configured(
            Capabilities { clipboard_image: true, ..negotiated() },
            false, true, Arc::new(MockDesktopBackend::default()),
            |runtime| runtime.service_clipboard = Some(
                crate::service_clipboard::ServiceClipboard::new(true, || true),
            ),
        ).await;
        let runtime = visit.runtime.clone();
        let relay = runtime.service_clipboard.as_ref().unwrap();
        visit.send(MessageBody::ControlState(ControlState {
            active: true, reason: "ready".into(), text_control_epoch: None,
        })).await;
        visit.barrier(1, &[]).await;
        let image = ClipboardImage::new(1, 1, vec![1, 2, 3, 255]).unwrap();
        let offer = EncodedImage::encode(&image).unwrap().offer("up".into(), "peer".into(), None);
        visit.send(MessageBody::ClipboardImageOffer(offer)).await;
        let mut answers = Vec::new();
        for seq in [2, 3] {
            visit.send(MessageBody::Ping(Ping { seq, sent_at_ms: 0 })).await;
            loop {
                match read_message(&mut visit.stream).await.unwrap().unwrap().body {
                    MessageBody::Pong(_) => break,
                    MessageBody::ClipboardImageAck(ack) => answers.push((ack.stage, ack.reason)),
                    MessageBody::ClipboardImageState { .. } => (),
                    other => panic!("{other:?}"),
                }
            }
            if seq == 2 {
                assert_eq!(answers, [(Accepted, None)]);
                relay.publish(relay.generation(), "newer".into());
                while !relay.copies_drained() {
                    tokio::task::yield_now().await;
                }
            }
        }
        assert_eq!(answers[1..], [(Rejected, Some("superseded".into()))]);
    }).await.expect("session did not drain");
}

// The user's process runs on another thread. It can publish at any point of the
// confirmation, just before the relay's new generation or just after.
#[tokio::test]
async fn text_relayed_during_the_confirmation_counts_only_under_the_new_grant() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let renewed = Arc::new(AtomicU32::new(0));
        let count = renewed.clone();
        let (mut visit, _) = Visit::configured(
            Capabilities { clipboard_image: true, ..negotiated() },
            false, true, Arc::new(MockDesktopBackend::default()),
            |runtime| {
                let mut relay = crate::service_clipboard::ServiceClipboard::new(true, || true);
                relay.test_renewing = Some(Box::new(move |relay, after| {
                    relay.publish(relay.generation(), if after { "new" } else { "old" }.into());
                    count.fetch_add(after as u32, SeqCst);
                }));
                runtime.service_clipboard = Some(relay);
            },
        ).await;
        let runtime = visit.runtime.clone();
        let relay = runtime.service_clipboard.as_ref().unwrap();
        // Opened by images. Text is not confirmed yet.
        visit.send(MessageBody::ControlState(ControlState {
            active: true, reason: "ready".into(), text_control_epoch: None,
        })).await;
        visit.barrier(1, &[]).await;
        assert_ne!(relay.generation(), 0);
        assert_eq!(renewed.load(SeqCst), 0);
        visit.confirm(1).await;
        while renewed.load(SeqCst) == 0 || !relay.copies_drained() {
            tokio::task::yield_now().await;
        }
        visit.barrier(2, &[("new", 1)]).await;
        relay.publish(relay.generation(), "later".into());
        while !relay.copies_drained() {
            tokio::task::yield_now().await;
        }
        visit.barrier(3, &[("later", 2)]).await;
        assert_eq!(renewed.load(SeqCst), 1);
    }).await.expect("session did not drain");
}

#[tokio::test]
async fn a_backend_without_selections_still_shares_the_first_copy() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let board = Arc::new(MockDesktopBackend::default());
        let (mut visit, _) = Visit::on_board(negotiated(), false, true, None, board.clone()).await;
        visit.confirm(1).await;
        visit.barrier(1, &[]).await;
        board.simulate_local_clipboard_copy("first");
        while !board.listener_drained() {
            tokio::task::yield_now().await;
        }
        visit.barrier(2, &[("first", 1)]).await;
    }).await.expect("session did not drain");
}

// One confirmed visit of a numbered desktop. Selection 10 is from before.
async fn confirmed(capabilities: Capabilities) -> (Listener, Visit) {
    let source = Listener::new();
    let (mut visit, _) = Visit::on_board(capabilities, false, true, None, source.board.clone()).await;
    visit.confirm(1).await;
    visit.barrier(1, &[]).await;
    (source, visit)
}

impl Listener {
    fn copied(&self, selection: u32) -> (u32, String) {
        self.selection.store(selection, SeqCst);
        self.read()
    }
}

#[tokio::test]
async fn a_read_from_while_sharing_was_off_stays_private_after_reopening() {
    for device in [false, true] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (source, mut visit) = confirmed(negotiated()).await;
            let mut paused = None;
            for enabled in [false, true] {
                if device {
                    let toggle = deskpane_protocol::ClipboardToggle { enabled };
                    visit.send(MessageBody::ClipboardToggle(toggle)).await;
                    // There the number also covers the switch of the device.
                    #[cfg(target_os = "linux")]
                    visit.policy_notice(enabled).await;
                    visit.barrier(2, &[]).await;
                } else {
                    visit.share_board(enabled).await;
                }
                if !enabled {
                    paused = Some(source.copied(11));
                }
            }
            source.publish(paused.unwrap()).await;
            visit.barrier(3, &[]).await;
            source.publish(source.copied(12)).await;
            visit.barrier(4, &[("X", 1)]).await;
        }).await.unwrap_or_else(|_| panic!("session did not drain, device={device}"));
    }
}

#[tokio::test]
async fn repeated_and_hidden_declarations_keep_a_copy_on_its_way() {
    for (active, reason, epoch) in [(true, "ready", Some(1)), (false, "awaiting_picture", None)] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (source, mut visit) = confirmed(negotiated()).await;
            let paused = source.copied(11);
            visit.send(MessageBody::ControlState(ControlState {
                active, reason: reason.into(), text_control_epoch: epoch,
            })).await;
            visit.barrier(2, &[]).await;
            source.publish(paused.clone()).await;
            visit.barrier(3, &[("X", 1)]).await;
            // A second notice for the same selection is no second copy.
            source.publish(paused).await;
            visit.barrier(4, &[]).await;
        }).await.unwrap_or_else(|_| panic!("session did not drain, {reason}"));
    }
}

#[tokio::test]
async fn queued_private_copies_are_dropped_and_later_ones_all_arrive_in_order() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let source = Listener::new();
        let (mut visit, _) = Visit::on_board(
            negotiated(), false, true, None, source.board.clone(),
        ).await;
        let paused = source.copied(11);
        source.send((12, "private".into()));
        source.selection.store(12, SeqCst);
        visit.confirm(1).await;
        visit.barrier(1, &[]).await;
        // Neither the latest selection nor the one at the boundary.
        source.publish(paused).await;
        visit.barrier(2, &[]).await;
        source.selection.store(14, SeqCst);
        source.send((13, "first".into()));
        source.publish((14, "second".into())).await;
        visit.barrier(3, &[("first", 1), ("second", 2)]).await;
    }).await.expect("session did not drain");
}

#[tokio::test]
async fn an_unknown_selection_delays_text_without_disabling_it() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let source = Listener::new();
        let (mut visit, _) = Visit::on_board(
            negotiated(), false, true, None, source.board.clone(),
        ).await;
        source.selection.store(0, SeqCst);
        visit.confirm(1).await;
        visit.barrier(1, &[]).await;
        source.publish(source.read()).await;
        visit.barrier(2, &[]).await;
        // The number is back, but it still belongs to the private copy.
        source.publish(source.copied(12)).await;
        visit.barrier(3, &[]).await;
        source.publish(source.copied(13)).await;
        visit.barrier(4, &[("X", 1)]).await;
        // One read without a number is lost. The next copy is not.
        source.publish((0, "Y".into())).await;
        visit.barrier(5, &[]).await;
        source.selection.store(14, SeqCst);
        source.publish((14, "Y".into())).await;
        visit.barrier(6, &[("Y", 2)]).await;
    }).await.expect("session did not drain");
}

#[tokio::test]
async fn a_peer_that_never_declares_control_gets_the_first_copy_of_its_visit() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let source = Listener::new();
        let paused = source.copied(11);
        let (mut visit, welcome) = Visit::on_board(
            Capabilities::default(), false, true, None, source.board.clone(),
        ).await;
        assert!(welcome.clipboard_enabled);
        source.publish(paused).await;
        visit.barrier(1, &[]).await;
        source.publish(source.copied(12)).await;
        visit.barrier(2, &[("X", 1)]).await;
    }).await.expect("session did not drain");
}

#[tokio::test]
async fn a_refused_text_does_not_hold_back_an_image() {
    use crate::clipboard_image::ClipboardImage;
    tokio::time::timeout(Duration::from_secs(5), async {
        let (source, mut visit) = confirmed(Capabilities { clipboard_image: true, ..negotiated() }).await;
        // Text and images are confirmed. Declare again without the text grant.
        for epoch in [None, Some(1)] {
            source.selection.fetch_add(1, SeqCst);
            visit.send(MessageBody::ControlState(ControlState {
                active: true, reason: "ready".into(), text_control_epoch: epoch,
            })).await;
            visit.barrier(2, &[]).await;
        }
        source.send(source.read());
        source.board.simulate_local_clipboard_image_copy(
            ClipboardImage::new(1, 1, vec![1, 2, 3, 255]).unwrap(),
        );
        loop {
            match read_message(&mut visit.stream).await.unwrap().unwrap().body {
                MessageBody::ClipboardImageState { .. } => (),
                MessageBody::ClipboardImageOffer(offer) => {
                    assert_eq!(offer.host_seq, Some(1));
                    break;
                }
                other => panic!("expected only the image: {other:?}"),
            }
        }
        source.publish(source.copied(20)).await;
        visit.barrier(3, &[("X", 2)]).await;
    }).await.expect("session did not drain");
}

#[tokio::test]
async fn pausing_or_unpairing_invalidates_service_images_before_the_session_drains() {
    use crate::{
        clipboard_image::{ClipboardImage, EncodedImage},
        local::{LocalHost, Request},
        service_clipboard::ServiceClipboard,
    };
    for request in [Request::Pause {}, Request::Revoke { id: "visitor".into() }] {
        let (mut visit, welcome) = Visit::configured(
            Capabilities { clipboard_text: true, clipboard_image: true, ..negotiated() },
            false, true, Arc::new(MockDesktopBackend::default()),
            |runtime| {
                runtime.service_gate = Some(tokio::sync::watch::channel(true).0);
                runtime.service_clipboard = Some(ServiceClipboard::new(true, || true));
            },
        ).await;
        assert!(welcome.capabilities.clipboard_image);
        visit.confirm(1).await;
        visit.barrier(1, &[]).await;
        let host = LocalHost::new(visit.runtime.clone(), String::new(), None, || None);
        let relay = visit.runtime.service_clipboard.as_ref().unwrap();
        let mut copies = relay.subscribe();
        let generation = relay.image_generation();
        assert_ne!(generation, 0);
        let image = ClipboardImage::new(1, 1, vec![1, 2, 3, 255]).unwrap();
        let png = EncodedImage::encode(&image).unwrap();
        // Poll once and let the tray take the write while it is still valid.
        let pending = relay.write_image(png.clone());
        tokio::pin!(pending);
        tokio::select! {
            biased;
            result = &mut pending => panic!("unexpected write result {result:?}"),
            () = std::future::ready(()) => (),
        }
        let write = relay.take_image_write().unwrap();
        assert!(write.grant.holds());
        host.apply(request).await.unwrap();
        assert!(!write.grant.holds());
        assert_eq!(relay.image_generation(), 0);
        relay.publish_image(generation, png);
        assert!(copies.try_recv().is_err());
    }
}
