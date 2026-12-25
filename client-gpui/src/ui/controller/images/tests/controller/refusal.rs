//! One isolated process, one controller and one in-memory session per test.
//! Hold terminal events outside the UI so the writer can drain before each decision.
use super::*;
use crate::model::paste::{Settled, settle};
use crate::ui::controller::NoticeLevel;
use core::prelude::v1::test;
use deskpane_host::desktop::mock::RecordedInput;
use deskpane_protocol::{
    KeyCode::{ControlLeft, ControlRight, Enter, Insert, KeyV, MetaLeft, ShiftLeft, ShiftRight},
    MouseButton,
};

mod newest;

const OLD: &str = "DP-old";

fn old_board(host: &Host) {
    assert_eq!(host.text().as_deref(), Some(OLD));
    assert_eq!(host.desktop.clipboard_image(), None);
}

fn wire_keys() -> Vec<(KeyCode, bool)> {
    wire_log::since(0)
        .into_iter()
        .filter_map(|(_, wire)| match wire {
            Wire::Key(key, pressed) => Some((key, pressed)),
            _ => None,
        })
        .collect()
}

#[track_caller]
fn assert_modifiers_paired(keys: &[(KeyCode, bool)]) {
    let mut held = Vec::new();
    for &(key, pressed) in keys {
        if matches!(key, ControlLeft | ControlRight | ShiftLeft | ShiftRight) {
            if pressed {
                assert!(!held.contains(&key), "duplicate modifier press for {key:?}: {keys:?}");
                held.push(key);
            } else {
                let pos = held
                    .iter()
                    .position(|&k| k == key)
                    .unwrap_or_else(|| panic!("unmatched modifier release for {key:?}: {keys:?}"));
                held.remove(pos);
            }
        }
    }
    assert!(held.is_empty(), "unreleased modifiers {held:?}: {keys:?}");
}

impl Desk<'_> {
    fn key_event(&mut self, key: KeyCode, pressed: bool, is_repeat: bool) {
        let raw = RawKeyEvent {
            captured: Instant::now(),
            key,
            pressed,
            is_repeat,
            modifier_bits: 0,
        };
        self.ctrl.update(self.app, |ctrl, cx| {
            ctrl.handle_bridge_event(BridgeEvent::RawKey(raw), cx);
        });
    }

    fn key(&mut self, key: KeyCode, pressed: bool) {
        self.key_event(key, pressed, false);
    }

    fn shortcut(&mut self, modifier: KeyCode, key: KeyCode) {
        self.key(modifier, true);
        self.key(key, true);
        self.key(key, false);
        self.key(modifier, false);
    }

    /// Whether there is a notice yet depends on how long it took. Any other
    /// one is wrong. Leaves none, so that a later one is new.
    #[track_caller]
    fn only_said_that_it_waits(&mut self) {
        let early = self.toast();
        assert!(early.is_none() || early.as_deref() == Some(tr::paste_waiting()), "{early:?}");
        assert_eq!(self.toast(), None);
    }

    fn pending_image(&self) -> String {
        self.ctrl.read_with(self.app, |ctrl, _| {
            let id = &ctrl.images.outgoing.as_ref().unwrap().update_id;
            assert_eq!(ctrl.clipboard_controller.pending_update_id(), Some(id.as_str()));
            id.clone()
        })
    }

    fn deliver(&mut self, event: HostClientEvent) {
        self.ctrl.update(self.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
    }

    // The transport consumes Accepted internally. Keep the final ACK or the
    // local conversion failure, checking its identity before handing it back.
    fn image_result(&mut self, id: &str) -> HostClientEvent {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = crate::transport::client::shared_runtime().block_on(async {
                tokio::time::timeout_at(deadline, self.events.recv())
                    .await
                    .unwrap()
                    .unwrap()
            });
            let (session, actual) = match &event {
                HostClientEvent::ClipboardImageAck(session, ack) => (*session, &ack.update_id),
                HostClientEvent::ClipboardImageFailed(session, actual, _) => (*session, actual),
                _ => {
                    self.deliver(event);
                    continue;
                }
            };
            assert_eq!(session, self.session);
            assert_eq!(actual, id);
            assert_eq!(self.pending_image(), id);
            return event;
        }
    }

    fn applied(&mut self, host: &Host, id: &str, shade: u8) -> HostClientEvent {
        let event = self.image_result(id);
        assert!(matches!(&event, HostClientEvent::ClipboardImageAck(_, ack)
            if ack.stage == ClipboardImageStage::Applied && ack.reason.is_none()));
        assert_eq!(host.text(), None);
        assert_eq!(host.desktop.clipboard_image(), Some(picture(shade)));
        event
    }

    #[track_caller]
    fn flush_keys(&mut self, host: &Host) -> Vec<(KeyCode, bool)> {
        let _ = self.presses_since(0);
        let keys = wire_keys();
        let injected = || {
            host.desktop
                .recorded_inputs()
                .into_iter()
                .filter_map(|input| match input {
                    RecordedInput::Key { key, pressed, repeat } => {
                        assert!(!repeat);
                        Some((key, pressed))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        self.until(|_| injected().len() >= keys.len());
        assert_eq!(injected(), keys);
        assert_eq!(self.local.images_written(), 0);
        keys
    }

    // The existing clipboard marker follows all queued input. Count from the
    // start, including releases, then wait for the mock desktop to catch up.
    #[track_caller]
    fn check_keys(&mut self, host: &Host, pasted: bool) {
        assert_eq!(self.presses_since(0), usize::from(pasted));
        let keys = wire_keys();
        let paste: Vec<_> = keys
            .iter()
            .copied()
            .filter(|(key, _)| matches!(key, KeyV | Insert))
            .collect();
        if pasted {
            assert_eq!(paste, [(KeyV, true), (KeyV, false)]);
            assert!(keys.ends_with(&[(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]));
        } else {
            assert!(paste.is_empty(), "{keys:?}");
        }
        assert!(!keys.is_empty(), "the shortcut must still forward its modifiers");
        assert_modifiers_paired(&keys);
        let injected = || {
            host.desktop
                .recorded_inputs()
                .into_iter()
                .filter_map(|input| match input {
                    RecordedInput::Key { key, pressed, repeat } => {
                        assert!(!repeat);
                        Some((key, pressed))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        self.until(|_| injected().len() >= keys.len());
        assert_eq!(injected(), keys);
        assert_eq!(self.local.images_written(), 0);
    }
}

fn with_desk(case: impl FnOnce(&mut Desk<'_>, &Host)) {
    with_host(|_| {}, case);
}

fn with_host(prepare: impl FnOnce(&Host), case: impl FnOnce(&mut Desk<'_>, &Host)) {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
    let mut host = Host::new();
    let runtime = Arc::get_mut(&mut host.runtime).unwrap();
    runtime.video_stream_provider = None;
    runtime.audio_stream_provider = None;
    runtime.scene_source = None;
    runtime.gamepad_source = None;
    prepare(&host);
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let mut desk = Desk::new(&mut app, &host);
    desk.shares_text(&host, OLD);
    old_board(&host);
    let session = desk.session;
    case(&mut desk, &host);
    desk.ctrl.update(desk.app, |ctrl, _| {
        assert!(ctrl.host_client.is_current_session(session));
        assert!(!ctrl.clipboard_controller.unconfirmed());
        ctrl.disconnect_host();
    });
}

// Every failure gets a positive control in the same session. Even when the
// pixels are on the Host, only the matching UI event may release the shortcut.
fn session(case: impl FnOnce(&mut Desk<'_>, &Host) -> String) {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
    let mut host = Host::new();
    let runtime = Arc::get_mut(&mut host.runtime).unwrap();
    runtime.video_stream_provider = None;
    runtime.audio_stream_provider = None;
    runtime.scene_source = None;
    runtime.gamepad_source = None;
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let mut desk = Desk::new(&mut app, &host);
    desk.shares_text(&host, OLD);
    old_board(&host);
    let session = desk.session;
    let count = desk.local.count();
    let previous = case(&mut desk, &host);
    desk.check_keys(&host, false);
    assert!(!desk.waits());
    desk.ctrl.read_with(desk.app, |ctrl, _| {
        assert!(!ctrl.clipboard_controller.unconfirmed());
        assert!(ctrl.images.outgoing.is_none());
    });
    assert_eq!(desk.local.count(), count + 1);

    let [texts, offers, pixels] = desk.sent();
    desk.copy_image(42);
    assert!(desk.paste());
    let id = desk.pending_image();
    assert_ne!(id, previous);
    let ack = desk.applied(&host, &id, 42);
    desk.check_keys(&host, false);
    assert!(desk.waits());
    // Deliberately keep the real sequence and change only the update ID.
    let HostClientEvent::ClipboardImageAck(_, mut stale) = ack.clone() else {
        unreachable!()
    };
    stale.update_id = previous;
    desk.deliver(HostClientEvent::ClipboardImageAck(session, stale));
    desk.check_keys(&host, false);
    assert!(desk.waits());
    assert_eq!(desk.pending_image(), id);
    desk.deliver(ack.clone());
    desk.check_keys(&host, true);
    assert!(!desk.waits());
    desk.deliver(ack);
    desk.check_keys(&host, true);
    assert_eq!(desk.session, session);
    assert_eq!(desk.sent(), [texts, offers + 1, pixels + 1]);
    assert_eq!(desk.local.count(), count + 2);
    assert_eq!(desk.local.board().image, Some(Ok(picture(42))));
    assert_eq!(host.desktop.clipboard_image(), Some(picture(42)));
    desk.ctrl.update(desk.app, |ctrl, _| {
        assert!(ctrl.host_client.is_current_session(session));
        assert!(!ctrl.clipboard_controller.unconfirmed());
        ctrl.disconnect_host();
    });
}

fn refused(image: Result<ClipboardImage, ImageError>, problem: Option<ImageProblem>) {
    session(|desk, host| {
        let busy = problem.is_none();
        host.desktop.clipboard_busy.store(busy, SeqCst);
        let before = desk.sent();
        desk.local.copy(None, Some(image.clone()));
        assert!(desk.paste());
        let id = desk.pending_image();
        let result = desk.image_result(&id);
        match (&result, problem) {
            (HostClientEvent::ClipboardImageFailed(_, _, actual), Some(expected)) => assert_eq!(*actual, expected),
            (HostClientEvent::ClipboardImageAck(_, ack), None) => {
                assert_eq!(ack.stage, ClipboardImageStage::Rejected);
                assert_eq!(ack.reason.as_deref(), Some("write_failed"));
            }
            _ => panic!("unexpected image result: {result:?}"),
        }
        desk.check_keys(host, false);
        assert!(desk.waits());
        old_board(host);
        desk.deliver(result);
        assert!(!desk.waits());
        host.desktop.clipboard_busy.store(false, SeqCst);
        let reason = if problem == Some(ImageProblem::TooLarge) {
            tr::paste_image_too_large().to_string()
        } else {
            tr::paste_not_delivered().to_string()
        };
        assert_eq!(desk.toast(), Some(reason.clone()));
        desk.check_keys(host, false);
        old_board(host);
        // Simulate a spurious late success for the already failed copy.
        let host_seq = desk
            .ctrl
            .read_with(desk.app, |ctrl, _| ctrl.clipboard_controller.last_confirmed_host_seq);
        desk.deliver(HostClientEvent::ClipboardImageAck(
            desk.session,
            ClipboardImageAck {
                update_id: id.clone(),
                host_seq,
                stage: ClipboardImageStage::Applied,
                reason: None,
            },
        ));
        desk.check_keys(host, false);
        assert!(!desk.waits());
        old_board(host);
        // A new shortcut cannot insert the old text either.
        for (modifier, key) in [(ControlLeft, KeyV), (MetaLeft, KeyV), (ShiftLeft, Insert)] {
            desk.shortcut(modifier, key);
            assert!(!desk.waits());
            assert_eq!(desk.toast(), Some(reason.clone()));
            desk.check_keys(host, false);
            old_board(host);
        }
        assert_eq!(
            wire_keys(),
            [
                (ControlLeft, true),
                (ControlLeft, false),
                (ControlLeft, true),
                (ControlLeft, false),
                (ControlLeft, true),
                (ControlLeft, false),
                (ShiftLeft, true),
                (ShiftLeft, false),
            ]
        );
        assert_eq!(desk.local.board().image, Some(image));
        let n = usize::from(busy);
        assert_eq!(desk.sent(), [before[0], before[1] + n, before[2] + n]);
        id
    });
}

#[test]
fn oversized_image_never_pastes_old_text() {
    refused(Err(ImageError::TooLarge), Some(ImageProblem::TooLarge));
}

#[test]
fn invalid_image_never_pastes_old_text() {
    refused(Err(ImageError::Invalid("synthetic".into())), Some(ImageProblem::Failed));
}

#[test]
fn busy_host_never_pastes_old_text() {
    refused(Ok(picture(7)), None);
}

// Keep the upload open through the user's next action. Ending the shortcut
// must not stop the upload, and the real Applied must not revive the shortcut.
fn abandoned(modifier: KeyCode, key: KeyCode, cancel: impl FnOnce(&mut Desk<'_>, &Host)) {
    session(|desk, host| {
        desk.holds_up(|desk| {
            desk.copy_image(9);
            desk.shortcut(modifier, key);
            assert!(desk.waits());
        });
        let id = desk.pending_image();
        desk.check_keys(host, false);
        assert!(desk.waits());
        old_board(host);
        cancel(desk, host);
        assert!(!desk.waits());
        desk.check_keys(host, false);
        old_board(host);
        desk.joined.open.send_replace(true);
        let late = desk.applied(host, &id, 9);
        desk.deliver(late.clone());
        desk.check_keys(host, false);
        assert!(!desk.waits());
        desk.deliver(late);
        assert_eq!(desk.local.board().image, Some(Ok(picture(9))));
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));
        id
    });
}

#[test]
fn enter_cancels_a_pending_command_v() {
    abandoned(MetaLeft, KeyV, |desk, host| {
        desk.key(Enter, true);
        assert!(!desk.waits());
        desk.key(Enter, false);
        desk.ctrl.update(desk.app, |ctrl, _| ctrl.settle_paste());
        assert_eq!(desk.toast(), Some(tr::paste_overtaken().to_string()));
        desk.check_keys(host, false);
        assert_eq!(
            wire_keys(),
            [(ControlLeft, true), (ControlLeft, false), (Enter, true), (Enter, false)]
        );
    });
}

fn click(desk: &mut Desk<'_>, host: &Host) {
    // Same input path as a canvas click after coordinate conversion.
    for pressed in [true, false] {
        desk.ctrl.update(desk.app, |ctrl, _| {
            let msgs = ctrl
                .input_controller
                .handle_mouse_button(MouseButton::Left, pressed, Some((0.5, 0.5)));
            assert!(!msgs.is_empty());
            ctrl.note_pointer_button(pressed);
            ctrl.host_client.send_batch(msgs);
        });
        assert!(!desk.waits());
    }
    desk.ctrl.update(desk.app, |ctrl, _| ctrl.settle_paste());
    assert_eq!(desk.toast(), Some(tr::paste_overtaken().to_string()));
    let clicks = || {
        host.desktop
            .recorded_inputs()
            .into_iter()
            .filter_map(|event| match event {
                RecordedInput::MouseButton {
                    button: MouseButton::Left,
                    pressed,
                } => Some(pressed),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    desk.until(|_| clicks().len() >= 2);
    assert_eq!(clicks(), [true, false]);
}

#[test]
fn click_cancels_a_pending_control_v() {
    abandoned(ControlLeft, KeyV, |desk, host| {
        click(desk, host);
        desk.check_keys(host, false);
        assert_eq!(wire_keys(), [(ControlLeft, true), (ControlLeft, false)]);
    });
}

#[test]
fn click_cancels_a_pending_shift_insert() {
    abandoned(ShiftLeft, Insert, |desk, host| {
        click(desk, host);
        desk.check_keys(host, false);
        assert_eq!(wire_keys(), [(ShiftLeft, true), (ShiftLeft, false)]);
    });
}

#[test]
fn an_expired_control_v_ignores_the_late_image_ack() {
    abandoned(ControlLeft, KeyV, |desk, host| {
        // Only the model accepts an explicit clock. Keep the controller's
        // actual input, clipboard, ownership lock and lease throughout.
        desk.ctrl.update(desk.app, |ctrl, _| {
            let _held = ctrl.hold_clipboard().unwrap();
            let since = ctrl.input_controller.paste_waiting_since().unwrap();
            let mut at = |elapsed: Duration| {
                let (news, settled) = settle(
                    &mut ctrl.input_controller,
                    &mut ctrl.clipboard_controller,
                    &mut *ctrl.local_clipboard,
                    &ctrl.access.lease,
                    since + elapsed,
                );
                assert!(news.is_none());
                settled.unwrap()
            };
            let last = Duration::from_millis(19_999);
            assert_eq!(at(last), Settled::Wait(last));
            assert_eq!(at(Duration::from_secs(20)), Settled::Refuse(Undelivered::Failed));
        });
        desk.check_keys(host, false);
        assert_eq!(wire_keys(), [(ControlLeft, true), (ControlLeft, false)]);
    });
}

#[test]
fn expired_image_paste_refuses_via_settle_paste_and_documents_uncanceled_upload() {
    session(|desk, host| {
        desk.toast();
        desk.holds_up(|desk| {
            desk.copy_image(9);
            desk.shortcut(ControlLeft, KeyV);
            assert!(desk.waits());
        });
        let id = desk.pending_image();
        desk.check_keys(host, false);
        assert_eq!(wire_keys(), [(ControlLeft, true), (ControlLeft, false)]);
        assert!(desk.waits());
        old_board(host);

        let since = desk
            .ctrl
            .read_with(desk.app, |ctrl, _| ctrl.input_controller.paste_waiting_since().unwrap());

        // Just before the 20s limit, settle_paste_at keeps waiting and shows
        // the info toast without emitting any paste key. An earlier look may
        // have shown it already, so take that away first.
        desk.toast();
        desk.ctrl.update(desk.app, |ctrl, _| {
            ctrl.settle_paste_at(since + Duration::from_millis(19_999));
        });
        assert!(desk.waits());
        let waiting = desk
            .ctrl
            .read_with(desk.app, |ctrl, _| ctrl.session_toast.as_ref().map(|t| t.level));
        assert_eq!(waiting, Some(NoticeLevel::Info));
        assert_eq!(desk.toast(), Some(tr::paste_waiting().to_string()));
        assert_eq!(desk.pending_image(), id);
        desk.check_keys(host, false);
        assert_eq!(wire_keys(), [(ControlLeft, true), (ControlLeft, false)]);
        old_board(host);

        // At the 20s limit, settle_paste_at refuses the waiting shortcut.
        // Because clipboard access is still held and images do not register
        // waiting_text, uncertain is false and explain_refused_paste emits
        // tr::paste_not_delivered() ("Paste canceled. Copy again to retry..."),
        // not tr::paste_delivery_unconfirmed().
        desk.ctrl.update(desk.app, |ctrl, _| {
            ctrl.settle_paste_at(since + Duration::from_secs(20));
        });
        assert!(!desk.waits());
        let refused = desk
            .ctrl
            .read_with(desk.app, |ctrl, _| ctrl.session_toast.as_ref().map(|t| t.level));
        assert_eq!(refused, Some(NoticeLevel::Warning));
        let told = desk.toast().unwrap();
        assert_eq!(told, tr::paste_not_delivered());
        assert_ne!(told, tr::paste_delivery_unconfirmed());
        desk.check_keys(host, false);
        assert_eq!(wire_keys(), [(ControlLeft, true), (ControlLeft, false)]);
        old_board(host);

        // Records current behavior (not desired behavior): settle_paste_at
        // forgets only the waiting shortcut on timeout and leaves the outgoing
        // image upload active. Once unblocked, the timed-out image still writes
        // to the Host clipboard, though its late Applied ACK never replays the
        // expired paste shortcut.
        assert_eq!(desk.pending_image(), id);
        desk.joined.open.send_replace(true);
        let late = desk.applied(host, &id, 9);
        assert_eq!(host.text(), None);
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));
        desk.deliver(late.clone());
        desk.check_keys(host, false);
        assert!(!desk.waits());
        assert_eq!(wire_keys(), [(ControlLeft, true), (ControlLeft, false)]);
        desk.deliver(late);
        desk.check_keys(host, false);
        assert_eq!(desk.local.board().image, Some(Ok(picture(9))));
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));
        id
    });
}

#[test]
fn held_modifiers_release_paste_cleanly_on_matching_image_ack() {
    with_desk(|desk, host| {
        for (shade, modifier, wire_modifier, paste_key, release_key_before_ack) in [
            (11u8, ControlLeft, ControlLeft, KeyV, false),
            (12, ControlLeft, ControlLeft, KeyV, true),
            (13, MetaLeft, ControlLeft, KeyV, false),
            (14, ShiftLeft, ShiftLeft, Insert, false),
        ] {
            let start = wire_keys().len();
            desk.holds_up(|desk| {
                desk.copy_image(shade);
                desk.key(modifier, true);
                desk.key(paste_key, true);
                assert!(desk.waits());
            });
            let id = desk.pending_image();
            if release_key_before_ack {
                desk.key(paste_key, false);
            } else {
                // Repeats while waiting must not emit a premature paste.
                desk.key_event(paste_key, true, true);
            }
            assert!(desk.waits());
            assert_eq!(&desk.flush_keys(host)[start..], &[(wire_modifier, true)][..]);

            desk.joined.open.send_replace(true);
            let ack = desk.applied(host, &id, shade);
            assert!(desk.waits());
            assert_eq!(&desk.flush_keys(host)[start..], &[(wire_modifier, true)][..]);

            desk.only_said_that_it_waits();
            // While the modifier is still held, release_paste emits only the
            // paste key press/release without duplicating or dropping the modifier.
            desk.deliver(ack.clone());
            assert!(!desk.waits());
            let before_release = [
                (wire_modifier, true),
                (paste_key, true),
                (paste_key, false),
            ];
            assert_eq!(&desk.flush_keys(host)[start..], &before_release[..]);

            // A duplicate ACK must not paste again while the modifier stays held.
            desk.deliver(ack);
            assert_eq!(&desk.flush_keys(host)[start..], &before_release[..]);

            if !release_key_before_ack {
                desk.key_event(paste_key, true, true);
                desk.key(paste_key, false);
                assert_eq!(&desk.flush_keys(host)[start..], &before_release[..]);
            }

            desk.key(modifier, false);
            let keys = desk.flush_keys(host);
            assert_eq!(
                &keys[start..],
                &[
                    (wire_modifier, true),
                    (paste_key, true),
                    (paste_key, false),
                    (wire_modifier, false),
                ][..]
            );
            assert_modifiers_paired(&keys);
            assert_eq!(desk.toast(), None, "a paste that went through needs no notice");
        }
    });
}

fn positive_shortcut_control(modifier: KeyCode, wire_modifier: KeyCode, paste_key: KeyCode) {
    with_desk(|desk, host| {
        let [texts, offers, pixels] = desk.sent();
        let session = desk.session;
        let count = desk.local.count();

        desk.holds_up(|desk| {
            desk.copy_image(42);
            desk.shortcut(modifier, paste_key);
            assert!(desk.waits());
        });
        let id = desk.pending_image();
        let before_ack = [(wire_modifier, true), (wire_modifier, false)];
        assert_eq!(desk.flush_keys(host), before_ack);
        assert_modifiers_paired(&before_ack);
        assert!(desk.waits());
        old_board(host);

        desk.joined.open.send_replace(true);
        let ack = desk.applied(host, &id, 42);
        assert_eq!(desk.flush_keys(host), before_ack);
        assert!(desk.waits());

        // Only the matching update ID may release the waiting shortcut.
        let HostClientEvent::ClipboardImageAck(_, mut stale) = ack.clone() else {
            unreachable!()
        };
        stale.update_id = "stale-update-id".into();
        desk.deliver(HostClientEvent::ClipboardImageAck(session, stale));
        assert_eq!(desk.flush_keys(host), before_ack);
        assert!(desk.waits());
        assert_eq!(desk.pending_image(), id);

        desk.only_said_that_it_waits();
        desk.deliver(ack.clone());
        let expected = [
            (wire_modifier, true),
            (wire_modifier, false),
            (wire_modifier, true),
            (paste_key, true),
            (paste_key, false),
            (wire_modifier, false),
        ];
        let keys = desk.flush_keys(host);
        assert_eq!(keys, expected);
        assert_modifiers_paired(&keys);
        assert!(!desk.waits());
        assert_eq!(desk.toast(), None, "a paste that went through needs no notice");

        // A duplicate matching ACK must never emit a second paste.
        desk.deliver(ack);
        assert_eq!(desk.flush_keys(host), expected);
        assert!(!desk.waits());
        assert_eq!(desk.session, session);
        assert_eq!(desk.sent(), [texts, offers + 1, pixels + 1]);
        assert_eq!(desk.local.count(), count + 1);
        assert_eq!(desk.local.board().image, Some(Ok(picture(42))));
        assert_eq!(host.desktop.clipboard_image(), Some(picture(42)));
        assert_eq!(host.text(), None);
    });
}

#[test]
fn command_v_releases_once_after_matching_image_ack() {
    positive_shortcut_control(MetaLeft, ControlLeft, KeyV);
}

#[test]
fn shift_insert_releases_once_after_matching_image_ack() {
    positive_shortcut_control(ShiftLeft, ShiftLeft, Insert);
}

#[test]
fn repaste_after_cancel_while_upload_in_flight_waits_for_image() {
    with_desk(|desk, host| {
        let [texts, offers, pixels] = desk.sent();
        desk.holds_up(|desk| {
            desk.copy_image(9);
            desk.shortcut(ControlLeft, KeyV);
            assert!(desk.waits());
        });
        let id = desk.pending_image();
        assert_eq!(desk.flush_keys(host), [(ControlLeft, true), (ControlLeft, false)]);
        old_board(host);

        // Cancel the first paste while the image upload is still held up.
        desk.key(Enter, true);
        assert!(!desk.waits());
        desk.key(Enter, false);
        desk.ctrl.update(desk.app, |ctrl, _| ctrl.settle_paste());
        assert_eq!(desk.toast(), Some(tr::paste_overtaken().to_string()));
        assert_eq!(
            desk.flush_keys(host),
            [
                (ControlLeft, true),
                (ControlLeft, false),
                (Enter, true),
                (Enter, false),
            ]
        );
        assert_eq!(desk.pending_image(), id);
        old_board(host);

        // Pasting again while the same upload is still in flight must wait
        // rather than pasting OLD on the Host clipboard.
        desk.shortcut(ControlLeft, KeyV);
        assert!(desk.waits());
        assert_eq!(desk.pending_image(), id);
        let before_ack = [
            (ControlLeft, true),
            (ControlLeft, false),
            (Enter, true),
            (Enter, false),
            (ControlLeft, true),
            (ControlLeft, false),
        ];
        assert_eq!(desk.flush_keys(host), before_ack);
        assert_modifiers_paired(&before_ack);
        old_board(host);
        assert_eq!(desk.sent(), [texts, offers + 1, pixels + 1]);

        // Once the in-flight image finishes writing to the Host and its
        // matching ACK arrives, the second paste releases once onto picture(9).
        desk.joined.open.send_replace(true);
        let ack = desk.applied(host, &id, 9);
        assert!(desk.waits());
        assert_eq!(desk.flush_keys(host), before_ack);
        desk.deliver(ack.clone());
        let expected = [
            (ControlLeft, true),
            (ControlLeft, false),
            (Enter, true),
            (Enter, false),
            (ControlLeft, true),
            (ControlLeft, false),
            (ControlLeft, true),
            (KeyV, true),
            (KeyV, false),
            (ControlLeft, false),
        ];
        let keys = desk.flush_keys(host);
        assert_eq!(keys, expected);
        assert_modifiers_paired(&keys);
        assert!(!desk.waits());
        desk.deliver(ack);
        assert_eq!(desk.flush_keys(host), expected);
        assert_eq!(desk.sent(), [texts, offers + 1, pixels + 1]);
        assert_eq!(host.text(), None);
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));
    });
}

#[test]
fn direct_paste_after_late_image_write_never_pastes_stale_content() {
    with_desk(|desk, host| {
        let [texts, offers, pixels] = desk.sent();
        desk.holds_up(|desk| {
            desk.copy_image(9);
            desk.shortcut(ControlLeft, KeyV);
            assert!(desk.waits());
        });
        let id = desk.pending_image();
        assert_eq!(desk.flush_keys(host), [(ControlLeft, true), (ControlLeft, false)]);
        old_board(host);

        // Cancel the waiting paste with a canvas click while the upload stays open.
        click(desk, host);
        assert!(!desk.waits());
        assert_eq!(desk.flush_keys(host), [(ControlLeft, true), (ControlLeft, false)]);
        assert_eq!(desk.pending_image(), id);
        old_board(host);

        // Let the canceled paste's upload finish late and overwrite OLD on the Host.
        desk.joined.open.send_replace(true);
        let late = desk.applied(host, &id, 9);
        assert_eq!(host.text(), None);
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));
        desk.deliver(late);
        assert!(!desk.waits());
        assert_eq!(desk.flush_keys(host), [(ControlLeft, true), (ControlLeft, false)]);

        // Pasting directly with picture(9) still on both clipboards sends the
        // shortcut once onto picture(9) (never OLD) without re-uploading.
        desk.shortcut(ControlLeft, KeyV);
        assert!(!desk.waits());
        let after_direct = [
            (ControlLeft, true),
            (ControlLeft, false),
            (ControlLeft, true),
            (KeyV, true),
            (KeyV, false),
            (ControlLeft, false),
        ];
        let keys = desk.flush_keys(host);
        assert_eq!(keys, after_direct);
        assert_modifiers_paired(&keys);
        assert_eq!(desk.sent(), [texts, offers + 1, pixels + 1]);
        assert_eq!(host.text(), None);
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));

        // Copying a newer undeliverable image while picture(9) sits on the Host
        // must refuse direct paste rather than pasting the older picture(9).
        desk.local.copy(None, Some(Err(ImageError::TooLarge)));
        desk.shortcut(ControlLeft, KeyV);
        assert!(desk.waits());
        let failed_id = desk.pending_image();
        assert_ne!(failed_id, id);
        let failed = desk.image_result(&failed_id);
        assert!(matches!(
            &failed,
            HostClientEvent::ClipboardImageFailed(_, _, ImageProblem::TooLarge)
        ));
        desk.deliver(failed);
        assert!(!desk.waits());
        assert_eq!(desk.toast(), Some(tr::paste_image_too_large().to_string()));
        desk.shortcut(ControlLeft, KeyV);
        assert!(!desk.waits());
        assert_eq!(desk.toast(), Some(tr::paste_image_too_large().to_string()));

        let final_keys = desk.flush_keys(host);
        assert_eq!(
            final_keys,
            [
                (ControlLeft, true),
                (ControlLeft, false),
                (ControlLeft, true),
                (KeyV, true),
                (KeyV, false),
                (ControlLeft, false),
                (ControlLeft, true),
                (ControlLeft, false),
                (ControlLeft, true),
                (ControlLeft, false),
            ]
        );
        assert_modifiers_paired(&final_keys);
        assert_eq!(desk.sent(), [texts, offers + 1, pixels + 1]);
        assert_eq!(host.text(), None);
        assert_eq!(host.desktop.clipboard_image(), Some(picture(9)));
    });
}
