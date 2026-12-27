//! Continue the same desktop session in the other direction. Keep the real
//! ready event in FIFO order, with the network reader running independently.
use super::*;
use async_channel::Receiver;
use deskpane_protocol::{ClipboardImageAck, ClipboardImageOffer};

pub(super) struct Gate {
    stopped: Receiver<(u64, String)>,
    resume: async_channel::Sender<()>,
    forwarded: Receiver<()>,
    pending: Receiver<HostClientEvent>,
}

pub(super) fn hold_second_ready(events: Receiver<HostClientEvent>) -> (Receiver<HostClientEvent>, Gate) {
    let (ui, pending) = async_channel::unbounded();
    let (stop, stopped) = async_channel::bounded(1);
    let (resume, wait) = async_channel::bounded(1);
    let (sent, forwarded) = async_channel::bounded(1);
    shared_runtime().spawn(async move {
        let mut ready = 0;
        while let Ok(event) = events.recv().await {
            let mut paused = false;
            if let HostClientEvent::ClipboardImageReady(session, id, _) = &event {
                ready += 1;
                if ready == 2 {
                    stop.try_send((*session, id.clone())).unwrap();
                    if wait.recv().await.is_err() {
                        break;
                    }
                    paused = true;
                }
            }
            if ui.try_send(event).is_err() {
                break;
            }
            if paused {
                sent.try_send(()).unwrap();
            }
        }
    });
    (
        pending.clone(),
        Gate {
            stopped,
            resume,
            forwarded,
            pending,
        },
    )
}

// An in-progress read or write can end partway through a heartbeat.
pub(super) fn complete(mut bytes: &[u8]) -> impl Iterator<Item = MessageBody> + '_ {
    std::iter::from_fn(move || {
        let len = u32::from_be_bytes(bytes.get(..4)?.try_into().unwrap()) as usize;
        (bytes.len() >= 4 + len).then(|| frame(&mut bytes))
    })
}

fn answers(control: &Bytes) -> Vec<ClipboardImageAck> {
    complete(&control.sent)
        .filter_map(|msg| match msg {
            MessageBody::ClipboardImageAck(ack) => Some(ack),
            _ => None,
        })
        .collect()
}

pub(super) fn policies(control: &Bytes) -> Vec<u64> {
    complete(&control.received)
        .filter_map(|msg| match msg {
            MessageBody::ClipboardPolicy { generation } => Some(generation),
            _ => None,
        })
        .collect()
}

// Wait for an ordinary heartbeat *written after* this ACK, and its answer
// on the same ordered stream. No probe or acknowledgement is injected.
fn host_read_past(control: &Bytes, id: &str) -> bool {
    let mut sent = complete(&control.sent);
    if !sent.any(|m| matches!(m, MessageBody::ClipboardImageAck(a) if a.update_id == id)) {
        return false;
    }
    let Some(ping) = sent.find_map(|m| match m {
        MessageBody::Ping(p) => Some(p),
        _ => None,
    }) else {
        return false;
    };
    complete(&control.received).any(|m| {
        matches!(m, MessageBody::Pong(p)
        if (p.seq, p.sent_at_ms) == (ping.seq, ping.sent_at_ms))
    })
}

fn picture(shade: u8) -> ClipboardImage {
    let rgba = (0..=255u8).flat_map(|a| [a, shade, 255 - a, a]).collect();
    ClipboardImage::new(32, 8, rgba).unwrap()
}

impl Visit {
    // Check cumulative counts, including while access is off. Every download
    // must carry the PNG advertised on the desktop connection, even the one
    // that reached the client but is not allowed onto its clipboard.
    fn downloads(&self, expected: &[ClipboardImage], applied: &[usize]) -> Vec<ClipboardImageOffer> {
        let streams = self.network.streams.lock();
        let uploads = self.delivered.len();
        assert_eq!(streams.len(), 1 + uploads + expected.len());
        let control = streams[0].lock();
        let offers: Vec<_> = complete(&control.received)
            .filter_map(|msg| match msg {
                MessageBody::ClipboardImageOffer(offer) => Some(offer),
                _ => None,
            })
            .collect();
        assert_eq!(offers.len(), expected.len());
        for (i, offer) in offers.iter().enumerate() {
            assert!(offer.host_seq.is_some());
            assert!(offers[..i].iter().all(|o| o.update_id != offer.update_id));
            let download = streams[1 + uploads + i].lock();
            let mut sent = download.sent.as_slice();
            let MessageBody::Hello(hello) = frame(&mut sent) else {
                panic!("missing download hello")
            };
            assert!(sent.is_empty());
            assert!(matches!(hello.session, Some(SessionRequest::ClipboardImage {
                update_id, direction: ClipboardImageDirection::Download
            }) if update_id == offer.update_id));
            let mut received = download.received.as_slice();
            assert!(
                matches!(frame(&mut received), MessageBody::Welcome(w) if w.capabilities.clipboard_image)
            );
            let png = EncodedImage::from_offer(offer, received.to_vec()).unwrap();
            assert_eq!(png.decode().unwrap(), expected[i]);
        }

        let replies = answers(&control);
        assert_eq!(replies.len(), applied.len());
        for (reply, &i) in replies.iter().zip(applied) {
            assert_eq!(reply.stage, ClipboardImageStage::Applied);
            assert!(reply.reason.is_none() && reply.update_id == offers[i].update_id);
            assert_eq!(Some(reply.host_seq), offers[i].host_seq);
        }
        let board = self.source.0.lock();
        assert_eq!(board.writes.len(), applied.len());
        for (image, &i) in board.writes.iter().zip(applied) {
            assert_eq!(image, &expected[i]);
        }
        assert_eq!(board.image.as_ref(), board.writes.last());
        assert_eq!(board.count, (uploads * 2 + applied.len()) as i64);
        assert_eq!(board.reads.len(), uploads);
        assert_eq!(self.destination.writes.load(SeqCst), uploads);
        let outgoing = complete(&control.sent).filter(|msg| {
            matches!(
                msg,
                MessageBody::ClipboardImageOffer(_) | MessageBody::ClipboardUpdate(_)
            )
        });
        assert_eq!(outgoing.count(), uploads, "unexpected echo");
        offers
    }
}

pub(super) fn exercise(s: &mut Session<'_, Visit>, gate: Gate) {
    let desktop = s.host.destination.clone();
    let control = s.host.network.streams.lock()[0].clone();
    let board = s.host.source.clone();
    let before = policies(&control.lock());
    let images = [picture(21), picture(22), picture(23)];
    let (old, grant) = s.ctrl.read_with(s.app, |ctrl, _| {
        let ImageAccess::Granted(grant) = ctrl.host_client.image_access() else {
            panic!("no initial image grant")
        };
        assert!(ctrl.access.lease.permitted() && grant.is_live());
        (ctrl.access.lease.generation(), grant)
    });

    println!("download: initial image");
    desktop
        .mock
        .simulate_local_clipboard_image_copy(images[0].clone());
    s.until("first board write and outgoing ACK", |_| {
        board.0.lock().writes.len() == 1 && answers(&control.lock()).len() == 1
    });
    let first = s.host.downloads(&images[..1], &[0]);
    s.until("Host reads past first ACK", |_| {
        host_read_past(&control.lock(), &first[0].update_id)
    });
    let initial_ms = s.observe(400);
    s.host.downloads(&images[..1], &[0]);

    println!("download: holding the prepared image");
    desktop
        .mock
        .simulate_local_clipboard_image_copy(images[1].clone());
    s.until("second PNG ready before UI delivery", |_| {
        !gate.stopped.is_empty()
    });
    let (session, id) = gate.stopped.try_recv().unwrap();
    let held = s.host.downloads(&images[..2], &[0]);
    assert!(held[1].update_id == id && grant.is_live());
    s.ctrl.read_with(s.app, |ctrl, _| {
        assert!(ctrl.host_client.is_current_session(session) && ctrl.access.lease.holds(old));
    });

    // The GUI event stream is paused, not the transport. The ordinary tick
    // sees the invalidated grant before the queued ready event reaches it.
    s.switch(true, false);
    s.until("withdrawal before release", |ctrl| {
        !grant.is_live()
            && !ctrl.access.lease.permitted()
            && matches!(ctrl.host_client.image_access(), ImageAccess::No)
    });
    assert_eq!(board.0.lock().access, ClipboardAccess::Off);
    assert_eq!(&policies(&control.lock())[before.len()..], &[0]);
    println!("download: withdrawn, releasing the queued event");
    gate.resume.try_send(()).unwrap();
    s.until("ready event delivered and drained", |ctrl| {
        assert!(!ctrl.access.lease.permitted() && ctrl.host_client.is_current_session(session));
        !gate.forwarded.is_empty() && gate.pending.is_empty()
    });
    s.app.run_until_parked();
    s.host.downloads(&images[..2], &[0]);
    desktop.mock.simulate_local_clipboard_image_copy(picture(24));
    let off_ms = s.observe(250);
    s.host.downloads(&images[..2], &[0]);

    println!("download: new grant");
    s.switch(true, true);
    s.until("new image access", |ctrl| {
        ctrl.access.lease.permitted()
            && !ctrl.access.lease.holds(old)
            && ctrl.clipboard_controller.images == ImageSharing::Yes
    });
    let new = s.ctrl.read_with(s.app, |ctrl, _| ctrl.access.lease.generation());
    let after = policies(&control.lock());
    assert!(matches!(&after[before.len()..], [0, next] if *next != 0 && Some(next) != before.last()));
    assert!(!grant.is_live());
    let replay_ms = s.observe(400);
    s.host.downloads(&images[..2], &[0]);
    desktop
        .mock
        .simulate_local_clipboard_image_copy(images[2].clone());
    s.until("fresh board write and outgoing ACK", |_| {
        board.0.lock().writes.len() == 2 && answers(&control.lock()).len() == 2
    });
    let offers = s.host.downloads(&images, &[0, 2]);
    s.until("Host reads past fresh ACK", |_| {
        host_read_past(&control.lock(), &offers[2].update_id)
    });
    let echo_ms = s.observe(400);
    s.host.downloads(&images, &[0, 2]);
    s.ctrl.read_with(s.app, |ctrl, _| {
        assert!(ctrl.host_client.is_current_session(session) && ctrl.access.lease.holds(new));
        assert_eq!(
            Some(ctrl.clipboard_controller.last_confirmed_host_seq),
            offers[2].host_seq
        );
    });
    std::fs::write(
        crate::platform::profile_dir().join("image-download"),
        format!(
            "{old} {new} {} {} {} {initial_ms} {off_ms} {replay_ms} {echo_ms}",
            offers[0].size_bytes, offers[1].size_bytes, offers[2].size_bytes
        ),
    )
    .unwrap();
}
