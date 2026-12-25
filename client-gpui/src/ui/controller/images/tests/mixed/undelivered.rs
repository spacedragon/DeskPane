//! A copy that did not reach the Host keeps its reason, whatever ends and
//! starts again in between. Only a newer copy, or the Host, ends it.
use super::*;
use crate::model::clipboard_owner::Turn;
use crate::transport::client::shutdown::{block_write, write_progress};
use deskpane_protocol::{FileClipboardItem, FileClipboardUpdate, SelectDisplay};
use tokio::io::AsyncReadExt;

/// Shares nothing but text, and no more of that once it ended control.
const TEXT_ONLY: Terms = Terms { policy: None, files: false, ..OLD_HOST };
const NEW_HOST: Terms = Terms { epoch: Some(1), ..OLD_HOST };

impl Peer {
    /// The shortcut inserts nothing, and the user hears why.
    async fn holds_up(
        &mut self, c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>, why: &str, case: &str,
    ) {
        c.session_toast = None;
        shortcut(c, cx);
        let toast = c.session_toast.take().map(|toast| toast.message);
        assert_eq!(pastes(&self.drain(c).await), 0, "pasted something older: {case}");
        assert_eq!(toast.as_deref(), Some(why), "{case}");
    }

    /// The Host paused, so its text stays locked from now on.
    async fn locks(&mut self, c: &mut AppController, terms: Terms) {
        self.control(c, false, None).await;
        self.resumes(c, terms).await;
    }

    async fn switches(&mut self, c: &mut AppController, local: &Fake, enabled: bool) {
        let msg = c.clipboard_controller.set_enabled(enabled, local.count());
        c.send_control(msg.into_iter().collect());
        c.file_clipboard_controller.reset();
        assert_eq!(self.drain(c).await, [MessageBody::ClipboardToggle(ClipboardToggle { enabled })]);
    }

    /// The Host says that it takes images. The reader tells nobody, so follow
    /// it with an answer that concerns no copy.
    async fn shares_images(&mut self, c: &mut AppController) {
        self.send(MessageBody::ClipboardImageState { revision: self.revision, enabled: true }).await;
        self.send(ack("nobody")).await;
        let event = self.event().await;
        assert!(matches!(event, HostClientEvent::ClipboardAck(..)));
        c.text_event(event);
        self.drain(c).await;
    }

    /// Files that were copied on the Host are fetched to this clipboard.
    async fn places_files(
        &mut self, c: &mut AppController, cx: &mut gpui_kit::Context<'_, AppController>, desk: &Desk,
    ) {
        self.takes_files(c, cx).await;
        self.send(MessageBody::FileClipboardUpdate(FileClipboardUpdate {
            update_id: "theirs".into(), source_device_id: "host".into(), host_seq: Some(200),
            items: vec![FileClipboardItem { item_id: 1, name: "a".into(), is_dir: false, size_bytes: 3 }],
            total_bytes: 3,
        })).await;
        let event = self.event().await;
        assert!(matches!(event, HostClientEvent::FileClipboardUpdate(..)));
        c.handle_host_event(event, cx);
        assert!(matches!(&self.drain(c).await[..], [MessageBody::FileClipboardAck(a)] if a.applied));
        let held = c.hold_clipboard().unwrap();
        let claim = c.clipboard_owner.claim().unwrap().clone();
        let count = desk.local.count();
        let fetch = c.file_clipboard_controller.begin_fetch(&c.access.lease, &claim, count).unwrap();
        drop(held);
        assert!(c.place_fetched_files(&fetch, &[synthetic(desk)]));
        assert_eq!(desk.local.count(), count + 1);
    }

    /// Files are copied here and the Host hears of them. Returns their id.
    async fn hears_of_files(&mut self, c: &mut AppController, desk: &Desk) -> String {
        desk.local.copy_files(&[synthetic(desk)]);
        c.on_periodic_tick(1);
        let frames = self.drain(c).await;
        let [MessageBody::FileClipboardUpdate(offer)] = &frames[..] else { panic!("{frames:?}") };
        offer.update_id.clone()
    }
}

fn synthetic(desk: &Desk) -> std::path::PathBuf {
    let file = desk.dir.path().join("synthetic.txt");
    std::fs::write(&file, b"abc").unwrap();
    file
}

fn hang_up(c: &mut AppController) {
    c.host_client.disconnect();
    c.clipboard_controller.set_session_connected(false, false, 0);
    c.file_clipboard_controller.reset();
    c.input_controller.set_host_state(false, false);
    c.sync_clipboard_access();
    c.session_toast = None;
}

/// Such a session never gets the clipboard again, so nothing but the count
/// tells about a copy. No detour may lose that.
#[test]
fn a_host_that_shares_only_text_does_not_lose_sight_of_a_copy() {
    exchange([TEXT_ONLY], async |c, cx, desk, terms| {
        let local = &desk.local;
        // A stream that closes before the client hung up reports an outage.
        let mut ended = Vec::new();
        for detour in ["sync", "reconnect", "another host"] {
            for counted in [true, false] {
                for copied in ["never", "before", "meanwhile"] {
                    let case = format!("{detour}, counted={counted}, copied {copied}");
                    hang_up(c);
                    local.board().stops_counting = !counted;
                    c.clipboard_controller = ClipboardSyncController::new("client".into(), 0);
                    c.clipboard_controller.for_host("host");
                    let mut p = Peer::open(c, desk, terms).await;
                    p.text_works(c, cx, local, 1).await;
                    p.locks(c, terms).await;
                    c.session_toast = None;
                    assert!(!c.access.lease.permitted());
                    if copied == "before" { local.copy(Some("private"), None); }
                    if !counted {
                        // Nobody can be sure, so the first one is held up.
                        p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;
                    }
                    if detour == "sync" {
                        p.switches(c, local, false).await;
                        if copied == "meanwhile" { local.copy(Some("private"), None); }
                        p.switches(c, local, true).await;
                    } else {
                        hang_up(c);
                        if detour == "another host" {
                            c.clipboard_controller.for_host("another");
                        }
                        if copied == "meanwhile" { local.copy(Some("private"), None); }
                        c.clipboard_controller.for_host("host");
                        p = Peer::open(c, desk, Terms { enabled: false, ..terms }).await;
                        p.resumes(c, terms).await;
                    }
                    if counted && copied == "never" {
                        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
                    } else {
                        p.holds_up(c, cx, tr::paste_text_stopped(), &case).await;
                        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
                    }
                    ended.push(p);
                }
            }
        }
    });
}

/// Text that is locked explains no image. One that failed stays refused until
/// there is a newer copy, however often access starts over.
#[test]
fn a_failed_image_stays_refused_when_access_starts_over() {
    exchange([OLD_HOST, NEW_HOST], async |c, cx, desk, terms| {
        let local = &desk.local;
        let locked = terms.epoch.is_none();
        let mut p = Peer::open(c, desk, terms).await;
        p.text_works(c, cx, local, 1).await;
        if locked { p.locks(c, terms).await; }
        p.shares_images(c).await;
        let (mut policy, mut epoch) = (1, terms.epoch);
        for counted in [true, false] {
            local.board().stops_counting = !counted;
            for detour in ["control", "sync", "policy"] {
                for (error, why) in [
                    (ImageError::TooLarge, tr::paste_image_too_large()),
                    (ImageError::Invalid("synthetic".into()), tr::paste_not_delivered()),
                ] {
                    let case = format!("locked={locked}, {detour}, counted={counted}, {error:?}");
                    local.copy(None, Some(Err(error)));
                    c.on_periodic_tick(1);
                    let event = p.event().await;
                    assert!(matches!(event, HostClientEvent::ClipboardImageFailed(..)));
                    c.handle_host_event(event, cx);
                    p.holds_up(c, cx, why, &case).await;
                    match detour {
                        "control" => {
                            p.control(c, false, epoch.map(|_| 0)).await;
                            epoch = epoch.map(|n| n + 1);
                            p.control(c, true, epoch).await;
                        }
                        "sync" => {
                            p.toggle(c, local, false).await;
                            p.toggle(c, local, true).await;
                        }
                        _ => {
                            p.host_policy(c, cx, 0).await;
                            policy += 1;
                            p.host_policy(c, cx, policy).await;
                        }
                    }
                    p.shares_images(c).await;
                    for _ in 0..2 { p.holds_up(c, cx, why, &case).await; }

                    // A newer copy is another matter.
                    local.copy(Some("newer"), None);
                    if locked {
                        p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;
                    } else {
                        c.on_periodic_tick(1);
                        let frames = p.drain(c).await;
                        let [MessageBody::ClipboardUpdate(copy)] = &frames[..] else { panic!("{frames:?}") };
                        p.send(ack(&copy.update_id)).await;
                        c.text_event(p.event().await);
                        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
                    }
                }
            }
        }
    });
}

/// What the application itself puts on the clipboard is no copy of the user.
#[test]
fn files_fetched_from_the_host_are_not_taken_for_a_new_copy() {
    exchange([OLD_HOST, NEW_HOST], async |c, cx, desk, terms| {
        let local = &desk.local;
        let locked = terms.epoch.is_none();
        let mut p = Peer::open(c, desk, terms).await;
        p.text_works(c, cx, local, 1).await;
        if locked { p.locks(c, terms).await; }
        p.places_files(c, cx, desk).await;
        let before = reads(local);
        c.session_toast = None;
        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
        for _ in 0..3 { c.on_periodic_tick(1); }
        assert!(p.drain(c).await.is_empty(), "sent back what the Host copied");
        assert_eq!(reads(local), before, "read the files of the Host like a new copy");
        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;

        // Nor does the next connection miss anything.
        let mut p = p.reopen(c, desk, terms).await;
        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;

        // They do not make up for an earlier copy of the user either.
        if locked {
            p.text_works(c, cx, local, 1).await;
            p.locks(c, terms).await;
            local.copy(Some("private"), None);
            c.on_periodic_tick(1);
            p.places_files(c, cx, desk).await;
            p.holds_up(c, cx, tr::paste_text_stopped(), "an earlier copy").await;
            p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
        }
    });
}

/// Nothing locks the clipboard between the last look at the permission and the
/// read, since a slow source would then stop the network. What is read in this
/// moment stays here.
#[test]
fn text_that_is_read_while_the_host_ends_control_never_leaves() {
    exchange([OLD_HOST, NEW_HOST], async |c, cx, desk, terms| {
        let local = &desk.local;
        let mut p = Peer::open(c, desk, terms).await;
        p.text_works(c, cx, local, 1).await;
        let before = reads(local);
        local.copy(Some("too late"), None);
        // The read is under way. The network hears of the pause before it ends.
        let done = Arc::new(Mutex::new(None));
        let slot = done.clone();
        local.board().during_read = Some(Box::new(move || {
            let (p, event) = std::thread::spawn(move || shared_runtime().block_on(async move {
                let event = p.notice(false, terms.epoch.map(|_| 0)).await;
                (p, event)
            })).join().unwrap();
            *slot.lock().unwrap() = Some((p, event));
        }));
        c.on_periodic_tick(1);
        let (mut p, pause) = done.lock().unwrap().take().expect("the text was not read");
        assert_eq!(reads(local), before + 1);
        assert!(!c.clipboard_controller.unconfirmed());
        let frames = p.drain(c).await;
        assert!(frames.is_empty(), "{frames:?}");
        c.text_event(pause);
        let frames = p.drain(c).await;
        assert!(frames.iter().all(|f| matches!(f, MessageBody::ReleaseAllInput(_))), "{frames:?}");
        p.control(c, true, terms.epoch.map(|n| n + 1)).await;
        for _ in 0..3 { c.on_periodic_tick(1); }
        assert!(p.drain(c).await.is_empty(), "the text left later");
        assert_eq!(reads(local), before + 1);
        // The Host does not have it, and the next paste knows.
        let why = if terms.epoch.is_none() { tr::paste_text_stopped() } else { tr::paste_not_delivered() };
        p.holds_up(c, cx, why, "read too late").await;
    });
}

/// The Host paused and resumed at once. The window still believes that it has
/// control, but its permission for the clipboard is gone.
#[test]
fn a_paste_stops_while_the_window_has_yet_to_hear_of_a_pause() {
    exchange([OLD_HOST, TEXT_ONLY, NEW_HOST], async |c, cx, desk, terms| {
        let local = &desk.local;
        let locked = terms.epoch.is_none();
        let mut ended = Vec::new();
        for copied in [false, true] {
            hang_up(c);
            c.clipboard_controller = ClipboardSyncController::new("client".into(), local.count());
            let mut p = Peer::open(c, desk, terms).await;
            p.text_works(c, cx, local, 1).await;
            c.session_toast = None;
            if copied { local.copy(Some("private"), None); }
            let before = reads(local);
            let pause = p.notice(false, terms.epoch.map(|_| 0)).await;
            let resume = p.notice(true, terms.epoch.map(|n| n + 1)).await;
            assert!(c.input_controller.has_control());
            let why = if locked { tr::paste_text_stopped() } else { tr::paste_not_delivered() };
            if copied {
                p.holds_up(c, cx, why, "before the news").await;
            }
            if !copied || locked {
                p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
            } else {
                p.holds_up(c, cx, why, "again before the news").await;
            }

            assert!(!c.text_event(pause).unwrap().active);
            assert!(c.text_event(resume).unwrap().active);
            p.drain(c).await;
            if !copied || locked {
                p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
            } else {
                p.holds_up(c, cx, why, "after the news").await;
            }
            assert_eq!(reads(local), before);
            if !locked { p.text_works(c, cx, local, 2).await; }
            ended.push(p);
        }
        // Nobody counted, so nobody can tell.
        hang_up(c);
        c.clipboard_controller = ClipboardSyncController::new("client".into(), local.count());
        local.board().stops_counting = true;
        let mut p = Peer::open(c, desk, terms).await;
        p.text_works(c, cx, local, 1).await;
        let _pause = p.notice(false, terms.epoch.map(|_| 0)).await;
        let _resume = p.notice(true, terms.epoch.map(|n| n + 1)).await;
        let why = if locked { tr::paste_text_stopped() } else { tr::paste_not_delivered() };
        p.holds_up(c, cx, why, "uncounted").await;
    });
}

/// Files count as known to the Host only if the offer was queued, and only
/// this very offer can be refused.
#[test]
fn an_offer_of_files_counts_only_if_it_was_queued_and_not_refused() {
    exchange([OLD_HOST], async |c, cx, desk, terms| {
        let mut p = Peer::open(c, desk, terms).await;
        p.text_works(c, cx, &desk.local, 1).await;
        p.locks(c, terms).await;
        p.takes_files(c, cx).await;
        c.session_toast = None;

        // The Host took them. The grant ended before the answer got here.
        let id = p.hears_of_files(c, desk).await;
        p.send(MessageBody::FileClipboardState { revision: p.revision, enabled: false }).await;
        c.handle_host_event(p.event().await, cx);
        assert!(!c.file_clipboard_controller.is_authorized());
        p.answers_files(c, cx, &id, true).await;
        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;

        // The Host refused them.
        p.takes_files(c, cx).await;
        let id = p.hears_of_files(c, desk).await;
        p.answers_files(c, cx, &id, false).await;
        p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;

        // The queue is full of what matters more. The Host never hears of them.
        // The writer is stuck in a frame, or it could make room again.
        p.takes_files(c, cx).await;
        let frame = block_write(&c.host_client, &mut p.stream).await;
        let full = deskpane_protocol::MAX_OUTBOUND_QUEUE_LEN;
        for _ in 0..full {
            c.host_client.send(WireMessage::v1(MessageBody::SelectDisplay(SelectDisplay {
                display_id: "filler".into(),
            })));
        }
        assert_eq!(write_progress(&c.host_client).0, full);
        // Not by a shortcut: a key that finds no place ends the session.
        desk.local.copy_files(&[synthetic(desk)]);
        c.on_periodic_tick(1);
        assert_eq!(write_progress(&c.host_client).0, full);
        p.stream.read_exact(&mut vec![0; frame.len() - 4]).await.unwrap();
        for _ in 0..full {
            assert!(matches!(p.next().await, MessageBody::SelectDisplay(_)));
        }
        let frames = p.drain(c).await;
        assert!(!frames.iter().any(|f| matches!(f, MessageBody::FileClipboardUpdate(_))), "{frames:?}");
        p.holds_up(c, cx, tr::paste_text_stopped(), "counted an offer that never left").await;
        p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
    });
}

/// Without an answer nobody knows whether the Host heard of the files.
#[test]
fn an_unanswered_offer_of_files_does_not_outlive_the_connection() {
    exchange([OLD_HOST], async |c, cx, desk, terms| {
        let mut ended = Vec::new();
        for answered in [true, false] {
            hang_up(c);
            let mut p = Peer::open(c, desk, terms).await;
            p.text_works(c, cx, &desk.local, 1).await;
            p.locks(c, terms).await;
            p.takes_files(c, cx).await;
            c.session_toast = None;
            let id = p.hears_of_files(c, desk).await;
            if answered { p.answers_files(c, cx, &id, true).await; }
            p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
            let mut p = p.reopen(c, desk, terms).await;
            if answered {
                p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
            } else {
                p.holds_up(c, cx, tr::paste_not_delivered(), "unanswered").await;
            }
            ended.push(p);
        }
    });
}

/// More looks than the controller spends on a copy that nobody can read.
const PATIENCE: u32 = 30;

/// Nobody knows what a copy was that never could be read, so it is no reason
/// to refuse more than one paste while text is locked.
#[test]
fn a_copy_that_was_never_read_holds_up_one_paste_only() {
    exchange([OLD_HOST], async |c, cx, desk, terms| {
        let local = &desk.local;
        let mut p = Peer::open(c, desk, terms).await;
        p.text_works(c, cx, local, 1).await;

        // Files of the Host arrive while nobody knows yet whether it takes
        // images, and so whether to look for one in the copy before them.
        p.control(c, false, None).await;
        p.control(c, true, None).await;
        local.copy(Some("private"), None);
        c.on_periodic_tick(1);
        assert!(c.clipboard_controller.paste.is_unread());
        p.places_files(c, cx, desk).await;
        assert!(!c.clipboard_controller.paste.is_unread(), "still waits for a copy that is gone");
        c.on_periodic_tick(1);
        p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;

        // The platform cannot tell for a while whether something was copied.
        p.shares_images(c).await;
        for gives_up in ["the platform", "the controller"] {
            let count = local.count();
            local.board().pending = Some(count + 1);
            for _ in 0..if gives_up == "the platform" { 3 } else { PATIENCE } { c.on_periodic_tick(1); }
            if gives_up == "the platform" { local.board().pending = None; }
            c.on_periodic_tick(1);
            p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;
            local.board().pending = None;
            c.on_periodic_tick(1);
            p.pastes_at_once(c, cx, SHORTCUTS[0]).await;
            // A real copy now gets the number that was announced.
            local.copy(Some("private"), None);
            c.on_periodic_tick(1);
            p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;
        }
    });
}

/// While text is shared, the answer about files is about files. Whoever
/// looks at the clipboard first, and whatever ends before the answer.
#[test]
fn an_offer_of_files_holds_up_no_paste_while_text_is_shared() {
    exchange([NEW_HOST], async |c, cx, desk, terms| {
        let local = &desk.local;
        let mut ended = Vec::new();
        for first in ["text", "files"] {
            for answer in ["refused", "refused without a name", "control", "sync", "policy", "reconnect", "taken"] {
                let case = format!("{first} first, {answer}");
                hang_up(c);
                c.clipboard_controller = ClipboardSyncController::new("client".into(), local.count());
                let mut p = Peer::open(c, desk, terms).await;
                p.text_works(c, cx, local, 1).await;
                p.shares_images(c).await;
                p.takes_files(c, cx).await;
                c.session_toast = None;
                let id = if first == "files" {
                    p.hears_of_files(c, desk).await
                } else {
                    local.copy_files(&[synthetic(desk)]);
                    shortcut(c, cx);
                    let frames = p.drain(c).await;
                    assert_eq!(pastes(&frames), 1, "{case}: {frames:?}");
                    assert!(!frames.iter().any(|f| matches!(f, MessageBody::FileClipboardUpdate(_))));
                    c.on_periodic_tick(1);
                    let frames = p.drain(c).await;
                    let [MessageBody::FileClipboardUpdate(offer)] = &frames[..] else { panic!("{frames:?}") };
                    offer.update_id.clone()
                };
                match answer {
                    "refused" => p.answers_files(c, cx, &id, false).await,
                    "refused without a name" => p.answers_files(c, cx, "", false).await,
                    "taken" => p.answers_files(c, cx, &id, true).await,
                    "control" => {
                        p.control(c, false, Some(0)).await;
                        p.control(c, true, Some(2)).await;
                    }
                    "sync" => {
                        p.toggle(c, local, false).await;
                        p.toggle(c, local, true).await;
                    }
                    "policy" => {
                        p.host_policy(c, cx, 0).await;
                        p.host_policy(c, cx, 2).await;
                    }
                    _ => {
                        hang_up(c);
                        ended.push(std::mem::replace(&mut p, Peer::open(c, desk, terms).await));
                    }
                }
                c.session_toast = None;
                for _ in 0..2 {
                    shortcut(c, cx);
                    let toast = c.session_toast.take().map(|toast| toast.message);
                    let frames = p.drain(c).await;
                    assert_eq!((pastes(&frames), toast), (1, None), "{case}");
                    c.on_periodic_tick(1);
                }
                // Files that the Host refused do not leave through that offer.
                if answer != "taken" {
                    let held = c.hold_clipboard().unwrap();
                    let claim = c.clipboard_owner.claim().unwrap().clone();
                    let upload = c.file_clipboard_controller.begin_upload(&c.access.lease, &claim, local.count());
                    assert!(upload.is_none(), "{case}");
                    drop(held);
                }
                ended.push(p);
            }
        }
    });
}

/// Another session has the clipboard while text gets locked here. What
/// happened before the first turn of this session is no missed copy.
#[test]
fn a_first_turn_after_another_session_misses_nothing() {
    exchange([OLD_HOST], async |c, cx, desk, terms| {
        let local = &desk.local;
        let mut ended = Vec::new();
        for counted in [true, false] {
            for copied in [false, true] {
                hang_up(c);
                c.input_controller.set_window_focused(false);
                c.sync_clipboard_access();
                let file = desk.dir.path().join("owner");
                let mut other = ClipboardOwner::new(Some(file.clone()));
                c.clipboard_owner = ClipboardOwner::new(Some(file));
                c.clipboard_controller = ClipboardSyncController::new("client".into(), local.count());
                c.clipboard_controller.for_host("host");
                local.board().stops_counting = !counted;
                assert!(matches!(other.check(|| true, Some("other"), true), Turn::Taken { .. }));
                let held = other.claim().unwrap().hold().unwrap();

                let mut p = Peer::open(c, desk, terms).await;
                assert!(!c.access.lease.permitted(), "both sessions have the clipboard");
                p.locks(c, terms).await;
                assert!(!c.access.lease.permitted());
                if copied { local.copy(Some("theirs"), None); }
                drop(held);
                drop(other);
                c.input_controller.set_window_focused(false);
                c.sync_clipboard_access();
                c.input_controller.set_window_focused(true);
                c.sync_clipboard_access();
                assert!(c.access.lease.permitted(), "no turn");
                c.session_toast = None;
                shortcut(c, cx);
                let toast = c.session_toast.take().map(|toast| toast.message);
                assert_eq!((pastes(&p.drain(c).await), toast), (1, None), "counted={counted}, copied={copied}");
                p.shares_images(c).await;
                local.copy(Some("private"), None);
                p.holds_up_one_paste(c, cx, SHORTCUTS[0]).await;
                ended.push(p);
            }
        }
    });
}
