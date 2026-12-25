//! Whatever the user copied last wins, on either side. An older image that is
//! still on its way must never replace it.
use super::*;
use core::prelude::v1::test;

const THEIRS: &str = "DP-theirs";

fn files_enabled(host: &Host) {
    let set = host.runtime.set_file_transfer_enabled("client", true);
    crate::transport::client::shared_runtime().block_on(set).unwrap();
}

/// A Host that shares files as well, and one file to copy there.
fn with_files(case: impl FnOnce(&mut Desk<'_>, &Host, std::path::PathBuf)) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("theirs.txt");
    std::fs::write(&file, "theirs").unwrap();
    with_host(files_enabled, |desk, host| {
        desk.until(|ctrl| ctrl.file_clipboard_controller.is_authorized());
        desk.settle();
        case(desk, host, file);
    });
}

fn no_paste_key() {
    let keys = wire_keys();
    assert!(!keys.iter().any(|(key, _)| matches!(key, KeyV | Insert)), "{keys:?}");
}

/// The waiting paste runs out of time, and says so.
fn expires(desk: &mut Desk<'_>) {
    let id = desk.pending_image();
    desk.ctrl.update(desk.app, |ctrl, _| {
        let since = ctrl.input_controller.paste_waiting_since().unwrap();
        ctrl.settle_paste_at(since + Duration::from_secs(20));
    });
    assert!(!desk.waits());
    assert_eq!(desk.toast(), Some(tr::paste_not_delivered().to_string()));
    assert_eq!(desk.pending_image(), id, "the image itself goes on");
}

/// `Fake`, but the next image converts only once the gate opens.
struct Slow(Fake, Option<std::sync::mpsc::Receiver<()>>);

impl LocalClipboard for Slow {
    fn pending(&mut self) -> Option<i64> {
        self.0.pending()
    }
    fn change_count(&mut self) -> i64 {
        self.0.change_count()
    }
    #[cfg(windows)]
    fn download_count(&mut self) -> Option<i64> {
        self.0.download_count()
    }
    fn read_text(&mut self) -> crate::bridge::ClipboardText {
        self.0.read_text()
    }
    fn read_image(&mut self) -> Result<Option<PendingImage>, crate::bridge::Unreadable> {
        let Some(read) = self.0.read_image()? else { return Ok(None) };
        let gate = self.1.take();
        Ok(Some(Box::new(move || {
            if let Some(gate) = gate {
                gate.recv().unwrap();
            }
            read()
        })))
    }
    fn write_text(&mut self, text: &str) -> Option<i64> {
        self.0.write_text(text)
    }
    fn write_image(&mut self, image: crate::bridge::PreparedImage, expected: i64) -> Option<i64> {
        self.0.write_image(image, expected)
    }
}

impl Desk<'_> {
    /// The user copies `shade`, whose conversion takes until the sender is used.
    fn copies_slowly(&mut self, shade: u8) -> std::sync::mpsc::Sender<()> {
        let (open, gate) = std::sync::mpsc::channel();
        let slow = Slow(self.local.clone(), Some(gate));
        self.ctrl.update(self.app, |ctrl, _| ctrl.local_clipboard = Box::new(slow));
        self.toast();
        self.copy_image(shade);
        open
    }

    /// The user of the Host copies something, and this side has heard of it.
    #[track_caller]
    fn host_copies(&mut self, host: &Host, newer: &str, file: &std::path::Path) {
        let offers = wire_log::host_image_offers();
        match newer {
            "text" => host.desktop.simulate_local_clipboard_copy(THEIRS),
            "image" => host.desktop.simulate_local_clipboard_image_copy(picture(77)),
            _ => host.desktop.simulate_local_clipboard_files_copy(vec![file.into()]),
        }
        self.until(|ctrl| match newer {
            "text" => wire_log::since(0)
                .iter()
                .any(|(_, wire)| matches!(wire, Wire::HostCopy { name, .. } if name == THEIRS)),
            "image" => wire_log::host_image_offers() > offers,
            _ => ctrl.file_clipboard_controller.remote_offer.is_some(),
        });
        self.settle();
    }

    /// Both sides have what the Host's user copied.
    #[track_caller]
    fn has_theirs(&mut self, host: &Host, newer: &str, file: &std::path::Path) {
        let image = host.desktop.clipboard_image();
        // The first pixel is transparent and has no colour. The last one is opaque.
        let shade = image.as_ref().map(|image| image.rgba()[4 * 255]);
        println!("NEWEST {newer}: host text={:?}, host image shade={shade:?}", host.text());
        match newer {
            "text" => {
                assert_eq!((host.text().as_deref(), shade), (Some(THEIRS), None), "the older image is on the Host");
                assert_eq!(self.local.text().as_deref(), Some(THEIRS));
            }
            "image" => {
                assert_eq!((host.text(), image), (None, Some(picture(77))), "the older image is on the Host");
                assert_eq!(self.local.board().image, Some(Ok(picture(77))));
            }
            _ => {
                assert_eq!(image, None, "the older image came after the files");
                assert_eq!(host.desktop.get_clipboard_files().unwrap(), Some(vec![file.into()]));
                self.ctrl.read_with(self.app, |ctrl, _| {
                    assert!(ctrl.file_clipboard_controller.remote_offer.is_some());
                });
            }
        }
    }
}

/// The Host learns of an image only from the offer, which follows the
/// conversion. What its user copied in between is newer than the image.
fn during_the_conversion(newer: &str) {
    with_files(|desk, host, file| {
        let [_, offers, _] = desk.sent();
        let open = desk.copies_slowly(9);
        desk.shortcut(ControlLeft, KeyV);
        assert!(desk.waits());
        expires(desk);
        assert_eq!(desk.sent()[1], offers, "nothing is offered before the conversion ends");

        desk.host_copies(host, newer, &file);
        open.send(()).unwrap();
        // Time enough for the image to arrive, if it still wants to.
        let end = Instant::now() + Duration::from_secs(1);
        desk.until(|_| host.desktop.clipboard_image() == Some(picture(9)) || Instant::now() >= end);
        desk.has_theirs(host, newer, &file);
        assert_eq!(desk.sent()[1], offers, "the older image is never offered");
        no_paste_key();

        // The session goes on, and the next copy of this side counts again.
        desk.shares_text(host, "DP-after");
        assert_eq!(desk.sent()[1], offers);
    });
}

#[test]
fn host_text_copied_during_the_conversion_wins() {
    during_the_conversion("text");
}

#[test]
fn host_image_copied_during_the_conversion_wins() {
    during_the_conversion("image");
}

#[test]
fn host_files_copied_during_the_conversion_win() {
    during_the_conversion("files");
}

/// The Host knows of the image, and ends the upload before it passes on what
/// its own user copied.
#[test]
fn a_host_copy_wins_over_an_accepted_upload() {
    with_files(|desk, host, file| {
        for (round, newer) in ["text", "image", "files"].into_iter().enumerate() {
            desk.shares_text(host, &format!("DP-before-{round}"));
            desk.toast();
            desk.holds_up(|desk| {
                desk.copy_image(20 + round as u8);
                desk.shortcut(ControlLeft, KeyV);
            });
            expires(desk);
            let id = desk.pending_image();
            match newer {
                "text" => host.desktop.simulate_local_clipboard_copy(THEIRS),
                "image" => host.desktop.simulate_local_clipboard_image_copy(picture(77)),
                _ => host.desktop.simulate_local_clipboard_files_copy(vec![file.clone()]),
            }
            let end = desk.image_result(&id);
            let HostClientEvent::ClipboardImageAck(_, ack) = &end else { panic!("{newer}: {end:?}") };
            assert_eq!((ack.stage, ack.reason.as_deref()), (ClipboardImageStage::Rejected, Some("superseded")));
            desk.deliver(end);
            desk.joined.open.send_replace(true);
            let local = desk.local.clone();
            desk.until(|ctrl| match newer {
                "text" => local.text().as_deref() == Some(THEIRS),
                "image" => local.board().image == Some(Ok(picture(77))),
                _ => ctrl.file_clipboard_controller.remote_offer.is_some(),
            });
            desk.settle();
            desk.has_theirs(host, newer, &file);
            no_paste_key();
        }
    });
}

#[test]
fn a_local_copy_wins_over_an_accepted_upload() {
    with_desk(|desk, host| {
        for (round, newer) in ["text", "image"].into_iter().enumerate() {
            desk.shares_text(host, &format!("DP-before-{round}"));
            desk.toast();
            desk.holds_up(|desk| {
                desk.copy_image(20 + round as u8);
                desk.shortcut(ControlLeft, KeyV);
            });
            expires(desk);
            let count = match newer {
                "text" => desk.local.copy(Some("DP-mine"), None),
                _ => desk.local.copy(None, Some(Ok(picture(88)))),
            };
            // Both uploads may run from here on.
            desk.ctrl.update(desk.app, |ctrl, _| ctrl.on_periodic_tick(1));
            desk.joined.open.send_replace(true);
            desk.until(|ctrl| !ctrl.clipboard_controller.unconfirmed());
            for _ in 0..2 {
                if newer == "text" {
                    assert_eq!(host.text().as_deref(), Some("DP-mine"));
                    assert_eq!(host.desktop.clipboard_image(), None);
                } else {
                    assert_eq!(host.desktop.clipboard_image(), Some(picture(88)));
                }
                assert_eq!(desk.local.count(), count);
                desk.settle();
            }
            no_paste_key();
        }
    });
}

/// Sync does not depend on a paste. Once the image is there, pasting again is
/// enough.
#[test]
fn an_image_that_outlives_its_paste_serves_the_next_one() {
    with_desk(|desk, host| {
        desk.toast();
        desk.holds_up(|desk| {
            desk.copy_image(9);
            desk.shortcut(ControlLeft, KeyV);
        });
        expires(desk);
        let id = desk.pending_image();
        desk.joined.open.send_replace(true);
        let late = desk.applied(host, &id, 9);
        desk.deliver(late);
        let start = desk.flush_keys(host).len();
        desk.shortcut(ControlLeft, KeyV);
        assert!(!desk.waits());
        assert_eq!(
            desk.flush_keys(host)[start..],
            [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]
        );
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));
        assert_eq!(desk.toast(), None);
    });
}

/// Like `Desk::flush_keys`, also after an image of the Host arrived here.
#[track_caller]
fn keys_since(desk: &mut Desk<'_>, host: &Host, start: usize) -> Vec<(KeyCode, bool)> {
    let _ = desk.presses_since(0);
    let keys = wire_keys();
    let injected = || {
        host.desktop
            .recorded_inputs()
            .into_iter()
            .filter_map(|input| match input {
                RecordedInput::Key { key, pressed, .. } => Some((key, pressed)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    desk.until(|_| injected().len() >= keys.len());
    assert_eq!(injected(), keys);
    keys[start..].to_vec()
}

#[track_caller]
fn refused(desk: &mut Desk<'_>, why: &str) {
    assert!(!desk.waits(), "{why}");
    let level = desk.ctrl.read_with(desk.app, |ctrl, _| ctrl.session_toast.as_ref().map(|toast| toast.level));
    assert_eq!(level, Some(NoticeLevel::Warning), "{why}");
    assert_eq!(desk.toast(), Some(tr::paste_not_delivered().to_string()), "{why}");
}

/// The paste was for the image. It must not insert what replaced the image.
#[test]
fn a_paste_ends_with_the_image_that_gave_way() {
    with_files(|desk, host, file| {
        for (round, (newer, modifier, on_wire, key, held)) in [
            ("text", ControlLeft, ControlLeft, KeyV, false),
            ("files", MetaLeft, ControlLeft, KeyV, true),
            ("image", ShiftLeft, ShiftLeft, Insert, true),
        ]
        .into_iter()
        .enumerate()
        {
            desk.shares_text(host, &format!("DP-before-{round}"));
            let offers = desk.sent()[1];
            let start = keys_since(desk, host, 0).len();
            let open = desk.copies_slowly(9);
            desk.key(modifier, true);
            desk.key(key, true);
            if !held {
                desk.key(key, false);
                desk.key(modifier, false);
            }
            assert!(desk.waits());

            desk.host_copies(host, newer, &file);
            refused(desk, newer);
            if held {
                assert_eq!(keys_since(desk, host, start), [(on_wire, true)], "{newer}");
                desk.key_event(key, true, true);
                desk.key(key, false);
                desk.key(modifier, false);
            }
            let released = [(on_wire, true), (on_wire, false)];
            assert_eq!(keys_since(desk, host, start), released, "{newer}");

            open.send(()).unwrap();
            for _ in 0..3 {
                desk.settle();
            }
            desk.has_theirs(host, newer, &file);
            assert_eq!(desk.sent()[1], offers, "{newer}");
            assert_eq!(keys_since(desk, host, start), released, "{newer}");
            assert_eq!(desk.toast(), None, "{newer}: told once");

            // A new paste is for the newest copy, which the Host has.
            desk.shortcut(modifier, key);
            assert!(!desk.waits(), "{newer}");
            assert_eq!(
                keys_since(desk, host, start)[2..],
                [(on_wire, true), (key, true), (key, false), (on_wire, false)],
                "{newer}"
            );
            desk.has_theirs(host, newer, &file);
        }
    });
}

/// The Host was about to write the image. Its refusal is no delivery.
#[test]
fn a_paste_ends_with_the_upload_that_the_host_refused() {
    with_desk(|desk, host| {
        desk.toast();
        desk.holds_up(|desk| {
            desk.copy_image(9);
            desk.shortcut(ControlLeft, KeyV);
        });
        assert!(desk.waits());
        desk.toast();
        let id = desk.pending_image();
        host.desktop.simulate_local_clipboard_copy(THEIRS);
        let end = desk.image_result(&id);
        assert!(matches!(&end, HostClientEvent::ClipboardImageAck(_, ack)
            if ack.stage == ClipboardImageStage::Rejected && ack.reason.as_deref() == Some("superseded")));
        assert!(desk.waits());
        desk.deliver(end);
        refused(desk, "superseded");
        desk.joined.open.send_replace(true);
        let local = desk.local.clone();
        desk.until(|_| local.text().as_deref() == Some(THEIRS));
        let released = [(ControlLeft, true), (ControlLeft, false)];
        assert_eq!(keys_since(desk, host, 0), released);
        assert_eq!((host.text().as_deref(), host.desktop.clipboard_image()), (Some(THEIRS), None));
        desk.shortcut(ControlLeft, KeyV);
        assert_eq!(
            keys_since(desk, host, 0)[2..],
            [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]
        );
    });
}

/// The user of the Host copied something newer, so the image never gets there.
/// Only the paste that waited for it ends. Pressing it again inserts what the
/// Host has, whether or not that is known, or can be shared, here.
#[test]
fn pasting_again_inserts_what_replaced_the_upload() {
    with_files(|desk, host, file| {
        for (round, newer) in ["files", "text", "image"].into_iter().enumerate() {
            desk.shares_text(host, &format!("DP-before-{round}"));
            let start = keys_since(desk, host, 0).len();
            desk.toast();
            desk.holds_up(|desk| {
                desk.copy_image(20 + round as u8);
                desk.shortcut(ControlLeft, KeyV);
            });
            assert!(desk.waits(), "{newer}");
            desk.toast();
            let id = desk.pending_image();
            match newer {
                "text" => host.desktop.simulate_local_clipboard_copy(THEIRS),
                "image" => host.desktop.simulate_local_clipboard_image_copy(picture(77)),
                _ => host.desktop.simulate_local_clipboard_files_copy(vec![file.clone()]),
            }
            let end = desk.image_result(&id);
            assert!(matches!(&end, HostClientEvent::ClipboardImageAck(_, ack)
                if ack.stage == ClipboardImageStage::Rejected && ack.reason.as_deref() == Some("superseded")));
            desk.deliver(end);
            refused(desk, newer);
            desk.joined.open.send_replace(true);

            let mut keys = vec![(ControlLeft, true), (ControlLeft, false)];
            assert_eq!(keys_since(desk, host, start), keys, "{newer}");
            for again in ["at once", "later"] {
                desk.shortcut(ControlLeft, KeyV);
                assert!(!desk.waits(), "{newer} {again}");
                assert_eq!(desk.toast(), None, "{newer} {again}");
                keys.extend([(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]);
                assert_eq!(keys_since(desk, host, start), keys, "{newer} {again}");
                let local = desk.local.clone();
                desk.until(|ctrl| match newer {
                    "text" => local.text().as_deref() == Some(THEIRS),
                    "image" => local.board().image == Some(Ok(picture(77))),
                    _ => ctrl.file_clipboard_controller.remote_offer.is_some(),
                });
                desk.settle();
                desk.has_theirs(host, newer, &file);
            }
        }
    });
}

impl Desk<'_> {
    /// Takes the next copy of the Host from the network, undelivered.
    #[track_caller]
    fn next_host_copy(&mut self) -> HostClientEvent {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = crate::transport::client::shared_runtime()
                .block_on(async { tokio::time::timeout_at(end, self.events.recv()).await })
                .unwrap()
                .unwrap();
            if matches!(event, HostClientEvent::ClipboardUpdate(..) | HostClientEvent::ClipboardImageOffer(..)) {
                return event;
            }
            self.deliver(event);
        }
    }

    /// The image is still on its way, and the paste waits for it.
    #[track_caller]
    fn still_sends(&mut self, id: &str, why: &str) {
        assert!(self.waits(), "{why}");
        assert_eq!(self.pending_image(), id, "{why}");
        assert_eq!(self.local.board().image, Some(Ok(picture(9))), "{why}");
    }

    #[track_caller]
    fn pastes_the_slow_image(&mut self, host: &Host, start: usize) {
        self.until(|ctrl| ctrl.input_controller.paste_waiting_since().is_none());
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));
        assert_eq!(
            keys_since(self, host, start),
            [
                (ControlLeft, true),
                (ControlLeft, false),
                (ControlLeft, true),
                (KeyV, true),
                (KeyV, false),
                (ControlLeft, false),
            ]
        );
    }
}

/// None of these is a new copy of the Host's user.
#[test]
fn an_echo_or_a_repetition_does_not_end_an_image() {
    with_desk(|desk, host| {
        // Text of this side that the Host announces once more, as some of its
        // programs do. The Host suppresses only the first echo.
        let open = desk.copies_slowly(9);
        desk.shortcut(ControlLeft, KeyV);
        let id = desk.pending_image();
        host.desktop.simulate_local_clipboard_copy(OLD);
        let again = desk.next_host_copy();
        let HostClientEvent::ClipboardUpdate(session, arrived, update) = again.clone() else { panic!("{again:?}") };
        let us = desk.ctrl.read_with(desk.app, |ctrl, _| ctrl.clipboard_controller.local_device_id.clone());
        assert_eq!(update.text, OLD);
        assert_ne!(update.source_device_id, us, "the Host takes it for a copy of its own");
        desk.deliver(again);
        desk.still_sends(&id, "a repeated echo");
        let known = desk.ctrl.read_with(desk.app, |ctrl, _| ctrl.clipboard_controller.last_confirmed_host_seq);
        for (why, source, seq) in [
            ("an echo", us.as_str(), known + 5),
            ("an outdated notice", "host", known),
        ] {
            let update = deskpane_protocol::ClipboardUpdate {
                source_device_id: source.into(),
                host_seq: Some(seq),
                text: "DP-other".into(),
                ..update.clone()
            };
            desk.deliver(HostClientEvent::ClipboardUpdate(session, arrived, update));
            desk.still_sends(&id, why);
        }
        open.send(()).unwrap();
        desk.pastes_the_slow_image(host, 0);

        // The same for an image of the Host that both sides have.
        host.desktop.simulate_local_clipboard_image_copy(picture(77));
        let local = desk.local.clone();
        desk.until(|_| local.board().image == Some(Ok(picture(77))));
        let start = keys_since(desk, host, 0).len();
        let open = desk.copies_slowly(9);
        desk.shortcut(ControlLeft, KeyV);
        let id = desk.pending_image();
        host.desktop.simulate_local_clipboard_image_copy(picture(77));
        let again = desk.next_host_copy();
        let HostClientEvent::ClipboardImageOffer(session, arrival, offer) = again.clone() else { panic!("{again:?}") };
        desk.deliver(again);
        desk.still_sends(&id, "a repeated image");
        let known = desk.ctrl.read_with(desk.app, |ctrl, _| ctrl.clipboard_controller.last_confirmed_host_seq);
        for (why, source, seq) in [
            ("an echo of an image", us.as_str(), Some(known + 5)),
            ("an outdated image", "host", Some(known)),
            ("an image without a number", "host", None),
        ] {
            let mut offer = offer.clone();
            (offer.source_device_id, offer.host_seq, offer.sha256) = (source.into(), seq, "0".repeat(64));
            desk.deliver(HostClientEvent::ClipboardImageOffer(session, arrival.clone(), offer));
            desk.still_sends(&id, why);
        }
        open.send(()).unwrap();
        desk.pastes_the_slow_image(host, start);
    });
}

/// No clock is common to both sides, so order of arrival decides, as it does
/// for text. What the Host copied shortly before the image, but which arrives
/// after it, therefore counts as newer until the offer has left.
#[test]
fn an_earlier_host_copy_that_arrives_later_wins_like_text() {
    with_desk(|desk, host| {
        host.desktop.simulate_local_clipboard_copy(THEIRS);
        let early = desk.next_host_copy();
        let offers = desk.sent()[1];
        let open = desk.copies_slowly(9);
        desk.shortcut(ControlLeft, KeyV);
        assert!(desk.waits());
        desk.deliver(early);
        desk.ctrl.update(desk.app, |ctrl, _| ctrl.on_periodic_tick(1));
        refused(desk, "crossed");
        open.send(()).unwrap();
        for _ in 0..3 {
            desk.settle();
        }
        desk.has_theirs(host, "text", std::path::Path::new(""));
        assert_eq!(desk.sent()[1], offers);
        no_paste_key();
    });
}

/// Once the Host has the offer, it decides. What it sent before that is older.
#[test]
fn an_offered_image_still_replaces_what_the_host_sent_before() {
    with_desk(|desk, host| {
        host.desktop.simulate_local_clipboard_copy(THEIRS);
        let early = desk.next_host_copy();
        desk.toast();
        let before = desk.sent();
        desk.copy_image(9);
        desk.shortcut(ControlLeft, KeyV);
        let id = desk.pending_image();
        let began = Instant::now();
        while desk.sent()[1] == before[1] {
            assert!(began.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(1));
        }
        desk.deliver(early);
        desk.still_sends(&id, "offered");
        desk.pastes_the_slow_image(host, 0);
        assert_eq!(desk.local.text(), None);
    });
}

/// A paste of text or files waits, or not, as if there were no images.
#[test]
fn copies_of_text_and_files_cross_as_before() {
    with_files(|desk, host, file| {
        // Text of both sides crosses: each side ends up with the other's, and
        // the paste is for ours.
        host.desktop.simulate_local_clipboard_copy(THEIRS);
        let theirs = desk.next_host_copy();
        desk.local.copy(Some("DP-mine"), None);
        desk.shortcut(ControlLeft, KeyV);
        assert!(desk.waits());
        desk.deliver(theirs);
        assert!(desk.waits());
        assert_eq!(desk.local.text().as_deref(), Some(THEIRS));
        desk.until(|ctrl| ctrl.input_controller.paste_waiting_since().is_none());
        assert_eq!(host.text().as_deref(), Some("DP-mine"));
        let pasted = keys_since(desk, host, 0);
        assert_eq!(pasted.iter().filter(|(key, down)| *key == KeyV && *down).count(), 1);
        desk.settle();

        // Files of the Host arrive while a paste waits for text.
        host.desktop.simulate_local_clipboard_files_copy(vec![file]);
        let files = desk.ctrl.read_with(desk.app, |ctrl, _| ctrl.file_clipboard_controller.remote_offer.is_some());
        assert!(!files);
        desk.local.copy(Some("DP-more"), None);
        desk.shortcut(ControlLeft, KeyV);
        desk.until(|ctrl| ctrl.input_controller.paste_waiting_since().is_none());
        desk.until(|ctrl| ctrl.file_clipboard_controller.remote_offer.is_some());
        assert_eq!(host.text().as_deref(), Some("DP-more"));
        assert_eq!(keys_since(desk, host, 0).iter().filter(|(key, down)| *key == KeyV && *down).count(), 2);
        assert_eq!(desk.sent()[1], 0, "no image");
        assert_ne!(desk.toast(), Some(tr::paste_not_delivered().to_string()));
    });
}
