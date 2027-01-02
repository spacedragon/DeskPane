//! Keep the desktop writer stopped at a known frame, never by sleeping.
use super::*;
use super::shutdown::{Pipe, block_write, connect, text_grant, write_progress};
use deskpane_protocol::{ClipboardToggle, FileTransferCancel, MAX_OUTBOUND_QUEUE_LEN as N, ReleaseAllInput};
use tokio::io::AsyncReadExt;

fn toggle(enabled: bool) -> WireMessage {
    WireMessage::v1(MessageBody::ClipboardToggle(ClipboardToggle { enabled }))
}

fn filler(seq: usize) -> WireMessage {
    WireMessage::v1(MessageBody::Ping(Ping { seq: seq as u64, sent_at_ms: 0 }))
}

fn release() -> WireMessage {
    WireMessage::v1(MessageBody::ReleaseAllInput(ReleaseAllInput { reason: "window_blur".into() }))
}

fn cancel() -> WireMessage {
    WireMessage::v1(MessageBody::FileTransferCancel(FileTransferCancel {
        transfer_id: "synthetic".into(), reason: "stop".into(),
    }))
}

fn policy() -> WireMessage {
    WireMessage::v1(MessageBody::ClipboardPolicy { generation: 7 })
}

#[test]
fn rejected_cursor_change_ends_delivery_even_after_a_rapid_reversal() {
    use deskpane_protocol::StreamCursorMode::{LocalSynced, RemoteOnly};
    NativeBridge::isolate_test_process();
    let mut out = DesktopOutbound::default();
    for i in 0..N {
        assert!(out.push_from_ui(filler(i), None));
    }
    assert!(!out.delivery.failed);
    for cursor_mode in [RemoteOnly, LocalSynced] {
        let msg = WireMessage::v1(MessageBody::SetCursorMode { stream_id: 0, cursor_mode });
        assert!(!out.push_from_ui(msg, None));
        assert!(out.delivery.failed);
    }
}

#[test]
fn device_off_leaves_room_for_release_policy_and_cancel() {
    NativeBridge::isolate_test_process();
    for last in [release(), policy(), cancel()] {
        let mut out = DesktopOutbound { host_control: true, ..Default::default() };
        let grant = out.grant_text().unwrap();
        for i in 0..N - 2 {
            out.push(filler(i));
        }
        out.push(toggle(false));
        assert!(!grant.is_live());
        if last == policy() {
            out.host_policy(7);
            assert_eq!(out.clipboard_policy, Some(7));
        } else {
            out.push(last.clone());
        }
        assert_eq!(out.queue.len(), N);
        assert_eq!(out.pop(), Some(toggle(false)));
        for i in 0..N - 2 {
            assert_eq!(out.pop(), Some(filler(i)));
        }
        assert_eq!(out.pop(), Some(last));
        assert_eq!(out.pop(), None);
        assert!(out.grant_text().is_none());
    }
}

#[test]
fn earlier_enable_cannot_undo_a_later_close() {
    NativeBridge::isolate_test_process();
    let mut out = DesktopOutbound { host_control: true, ..Default::default() };
    out.push(toggle(true));
    out.push(toggle(false));
    out.push(toggle(true));
    out.push(toggle(false));
    for i in 0..N {
        out.push(filler(i));
    }
    assert!(out.grant_text().is_none());
    assert_eq!(out.queue.len(), N);
    for enabled in [true, false, true, false] {
        assert_eq!(out.pop(), Some(toggle(enabled)));
    }
    assert_eq!(out.revision, 4);
    for i in 0..N - 4 {
        assert_eq!(out.pop(), Some(filler(i)));
    }
    assert_eq!(out.pop(), None);
}

/// The Host counts what it hears, and files and images need the same number.
#[test]
fn a_refused_change_does_not_cost_files_and_images() {
    NativeBridge::isolate_test_process();
    let click = || WireMessage::v1(MessageBody::ControlState(WireControlState {
        active: true, reason: "user_toggle".into(), text_control_epoch: None,
    }));
    for (refused, before) in [(toggle(true), vec![click(), toggle(false)]), (click(), vec![toggle(true)])] {
        let mut out = DesktopOutbound {
            host_control: true, clipboard_policy: Some(1), images: Images::Unconfirmed, ..Default::default()
        };
        let mut heard = before.len() as u64;
        for msg in before {
            out.push(msg);
        }
        while out.pop().is_some() {}
        for i in 0..N {
            out.push(filler(i));
        }
        out.push(refused.clone());
        assert_eq!(out.queue.len(), N);
        // What the Host said before does not count for the refused change.
        out.confirm_images(heard, true);
        assert!(out.confirm(heard, true).is_none());
        assert!(matches!(out.image_access(), super::images::ImageAccess::No));
        while let Some(msg) = out.pop() {
            assert_ne!(msg, refused);
        }
        out.push(refused.clone());
        assert_eq!(out.pop(), Some(refused));
        heard += 1;
        out.confirm_images(heard, true);
        assert!(out.confirm(heard, true).is_some(), "files stay off");
        assert!(matches!(out.image_access(), super::images::ImageAccess::Granted(_)), "images stay off");
    }
}

#[tokio::test]
async fn stalled_writer_delivers_off_before_resume() {
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(10), async {
        let (tx, peers) = async_channel::unbounded();
        let (client, _events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let mut peer = connect(&client, &peers, "recover", true).await;
        let old = text_grant(&client).await;
        let frame = block_write(&client, &mut peer).await;
        client.send_batch((0..N - 2).map(filler).collect());
        client.send(toggle(false));
        let ready = WireMessage::v1(MessageBody::ControlState(WireControlState {
            active: true, reason: "ready".into(), text_control_epoch: None,
        }));
        client.send(ready.clone());
        assert!(!old.is_live() && client.grant_clipboard_text().is_none());
        assert_eq!(write_progress(&client), (N, false));
        let mut tail = vec![0; frame.len() - 4];
        peer.read_exact(&mut tail).await.unwrap();
        assert_eq!(tail, frame[4..]);
        assert_eq!(read_message(&mut peer).await.unwrap(), Some(toggle(false)));
        for i in 0..N - 2 {
            assert_eq!(read_message(&mut peer).await.unwrap(), Some(filler(i)));
        }
        assert_eq!(read_message(&mut peer).await.unwrap(), Some(ready));
        client.send(toggle(true));
        assert_eq!(read_message(&mut peer).await.unwrap(), Some(toggle(true)));
        assert!(client.grant_clipboard_text().is_some());
        client.disconnect();
    }).await.unwrap();
}

#[tokio::test]
async fn undeliverable_controls_end_the_blocked_session() {
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(10), async {
        for critical in [release(), cancel(), policy()] {
            let (tx, peers) = async_channel::unbounded();
            let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
            let mut peer = connect(&client, &peers, "overloaded", true).await;
            let old = text_grant(&client).await;
            let frame = block_write(&client, &mut peer).await;
            client.send_batch((0..N).map(filler).collect());
            assert_eq!(write_progress(&client), (N, false));
            client.send(filler(N));
            assert!(old.is_live(), "ordinary pressure must not end the session");
            if critical == policy() {
                write_message(&mut peer, &critical).await.unwrap();
            } else {
                client.send(critical);
                assert!(!old.is_live(), "cannot keep granting after a lost control");
            }
            loop {
                match events.recv().await.unwrap() {
                    HostClientEvent::Disconnected { reason, .. } => {
                        assert_eq!(reason, tr::send_failed("desktop control queue full"));
                        break;
                    }
                    HostClientEvent::ClipboardPolicyChanged(_) => panic!("failed echo treated as delivered"),
                    _ => {}
                }
            }
            assert!(!old.is_live() && client.grant_clipboard_text().is_none());
            let mut tail = Vec::new();
            peer.read_to_end(&mut tail).await.unwrap();
            assert!(tail.len() < frame.len() - 4 && frame[4..].starts_with(&tail));
        }
    }).await.unwrap();
}

#[tokio::test]
async fn a_second_close_cannot_be_lost_behind_a_saturated_reopen() {
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(10), async {
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let mut peer = connect(&client, &peers, "second-close", true).await;
        let frame = block_write(&client, &mut peer).await;
        client.send(toggle(false));
        client.send(toggle(true));
        let transient = client.grant_clipboard_text().unwrap();
        client.send_batch((0..N - 1).map(filler).collect());
        assert_eq!(write_progress(&client), (N, false));
        client.send(toggle(false));
        assert!(!transient.is_live());
        loop {
            if let HostClientEvent::Disconnected { reason, .. } = events.recv().await.unwrap() {
                assert_eq!(reason, tr::send_failed("desktop control queue full"));
                break;
            }
        }
        let mut tail = Vec::new();
        peer.read_to_end(&mut tail).await.unwrap();
        assert!(tail.len() < frame.len() - 4 && frame[4..].starts_with(&tail));
    }).await.unwrap();
}

#[test]
fn protecting_a_toggle_cannot_cost_a_queued_key_release() {
    NativeBridge::isolate_test_process();
    use deskpane_protocol::{InputEvent, InputEventMessage, KeyCode};
    let up = WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        2, InputEvent::Key { key: KeyCode::KeyA, pressed: false, repeat: false },
    )));
    let mut out = DesktopOutbound { host_control: true, ..Default::default() };
    out.push(toggle(true));
    out.push(up.clone());
    for i in 0..N - 2 {
        out.push(filler(i));
    }
    out.push(filler(N));
    assert_eq!(out.pop(), Some(toggle(true)));
    for i in 0..N - 2 {
        assert_eq!(out.pop(), Some(filler(i)));
    }
    assert_eq!(out.pop(), Some(up.clone()));
    assert_eq!(out.pop(), None);

    // With the opposite arrival order there is no safe space left.
    out.push(toggle(true));
    let grant = out.grant_text().unwrap();
    for i in 0..N - 1 {
        out.push(filler(i));
    }
    out.push(up);
    assert!(!grant.is_live() && out.grant_text().is_none());
    assert!(out.pop().is_none());
}

#[test]
fn a_full_control_fifo_cannot_promise_a_257th_frame() {
    NativeBridge::isolate_test_process();
    assert_eq!(N, 256);
    let mut out = DesktopOutbound { host_control: true, ..Default::default() };
    let grant = out.grant_text().unwrap();
    for i in 0..N {
        out.push(filler(i));
    }
    out.push(toggle(false));
    out.push(toggle(true));
    assert!(out.delivery.failed && !grant.is_live() && out.grant_text().is_none());
    assert_eq!(out.queue.len(), N);
    assert_eq!(out.pop(), None);
    for i in 0..N {
        assert_eq!(out.queue.pop(), Some(filler(i)));
    }
    assert_eq!(out.queue.pop(), None);

    for last in [release(), cancel(), WireMessage::v1(MessageBody::ControlState(
        WireControlState { active: true, reason: "ready".into(), text_control_epoch: None },
    ))] {
        let mut out = DesktopOutbound { controlling: true, host_control: true, ..Default::default() };
        for i in 0..N - 1 {
            out.push(filler(i));
        }
        out.push(toggle(false));
        assert_eq!(out.queue.len(), N);
        out.push(last);
        assert!(out.delivery.failed && !out.controlling);
        assert_eq!(out.pop(), None);
    }
}

/// Ends one key or one button that the Host may be holding.
fn key_ups() -> [WireMessage; 2] {
    use deskpane_protocol::{InputEvent, InputEventMessage, KeyCode, MouseButton};
    [
        InputEvent::Key { key: KeyCode::KeyA, pressed: false, repeat: false },
        InputEvent::MouseButton { button: MouseButton::Left, pressed: false },
    ]
    .map(|event| WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(9, event))))
}

fn mouse_move(seq: u64) -> WireMessage {
    use deskpane_protocol::{InputEvent, InputEventMessage};
    WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        seq, InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
    )))
}

#[test]
fn a_key_up_stays_safe_after_the_toggle_leaves() {
    NativeBridge::isolate_test_process();
    for up in key_ups() {
        for enabled in [false, true] {
            // Queued before the toggle left. Later controls cannot evict it.
            let mut out = DesktopOutbound { host_control: true, ..Default::default() };
            out.push(toggle(enabled));
            for i in 0..N - 2 {
                out.push(filler(i));
            }
            out.push(up.clone());
            assert_eq!(out.pop(), Some(toggle(enabled)));
            out.push(filler(N - 2));
            out.push(filler(N - 1));
            for i in 0..N - 1 {
                assert_eq!(out.pop(), Some(filler(i)));
            }
            assert_eq!(out.pop(), Some(up.clone()));
            assert_eq!(out.pop(), None);
            assert!(!out.delivery.failed);

            // Released only when controls already hold every place.
            out.push(toggle(enabled));
            for i in 0..N - 1 {
                out.push(filler(i));
            }
            assert_eq!(out.pop(), Some(toggle(enabled)));
            out.push(filler(N - 1));
            assert!(!out.delivery.failed, "ordinary pressure is no failure");
            out.push(up.clone());
            assert!(out.delivery.failed, "a lost key-up went unnoticed");
            assert_eq!(out.pop(), None);
        }
    }
}

#[test]
fn a_key_up_or_withdrawal_may_replace_a_mouse_move() {
    NativeBridge::isolate_test_process();
    for up in key_ups() {
        for off in [false, true] {
            let mut out = DesktopOutbound { host_control: true, ..Default::default() };
            let count = if off { N - 2 } else { N - 1 };
            for i in 0..count {
                out.push(filler(i));
            }
            // Moves still share one place.
            for seq in 1..=8 {
                out.push(mouse_move(seq));
            }
            assert_eq!(out.queue.len(), count + 1);
            out.push(up.clone());
            if off {
                out.push(toggle(false));
            }
            assert_eq!(out.queue.len(), N);
            assert!(!out.delivery.failed);
            if off {
                assert_eq!(out.pop(), Some(toggle(false)));
            }
            for i in 0..count {
                assert_eq!(out.pop(), Some(filler(i)));
            }
            assert_eq!(out.pop(), Some(up.clone()));
            assert_eq!(out.pop(), None);
        }
    }
}

#[tokio::test]
async fn a_key_up_survives_a_stalled_frame_after_the_withdrawal() {
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(10), async {
        for up in key_ups() {
            for fits in [true, false] {
                let (tx, peers) = async_channel::unbounded();
                let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
                let mut peer = connect(&client, &peers, "key-up", true).await;
                client.send(toggle(false));
                assert_eq!(read_message(&mut peer).await.unwrap(), Some(toggle(false)));
                let frame = block_write(&client, &mut peer).await;
                if fits {
                    client.send(up.clone());
                }
                client.send_batch((0..N).map(filler).collect());
                assert_eq!(write_progress(&client), (N, false));
                let mut tail = Vec::new();
                if fits {
                    tail.resize(frame.len() - 4, 0);
                    peer.read_exact(&mut tail).await.unwrap();
                    assert_eq!(tail, frame[4..]);
                    for i in 0..N - 1 {
                        assert_eq!(read_message(&mut peer).await.unwrap(), Some(filler(i)));
                    }
                    assert_eq!(read_message(&mut peer).await.unwrap(), Some(up.clone()));
                    client.disconnect();
                } else {
                    client.send(up.clone());
                    loop {
                        if let HostClientEvent::Disconnected { reason, .. } = events.recv().await.unwrap() {
                            assert_eq!(reason, tr::send_failed("desktop control queue full"));
                            break;
                        }
                    }
                    peer.read_to_end(&mut tail).await.unwrap();
                    assert!(tail.len() < frame.len() - 4 && frame[4..].starts_with(&tail));
                }
            }
        }
    }).await.unwrap();
}

#[test]
fn a_controller_whose_picture_returns_must_be_heard() {
    NativeBridge::isolate_test_process();
    let state = |active, reason: &str| WireControlState { active, reason: reason.into(), text_control_epoch: None };
    let control = |active, reason: &str| WireMessage::v1(MessageBody::ControlState(state(active, reason)));
    // What came before the one automatic confirmation: from the window, then
    // from the Host.
    let hidden = &[(true, "ready"), (false, "awaiting_picture")][..];
    for (window, host) in [
        (hidden, &[][..]),
        (hidden, &[(false, "host_paused"), (true, "ready")]),
        (hidden, &[(false, "display_changed")]),
        // Chosen before the first picture arrived.
        (&[(false, "awaiting_picture")], &[]),
        (&[(true, "user_toggle"), (false, "signal_lost")], &[]),
        (&[(true, "ready")], &[(false, "display_changed")]),
    ] {
        for (full, rounds) in [(true, true), (true, false), (false, true), (false, false)] {
            // An old Host numbers no rounds of control. Control comes back
            // there all the same, but text only with a new connection.
            let text = rounds || !host.contains(&(false, "host_paused"));
            let mut round = 1;
            let mut out = DesktopOutbound {
                host_control: true,
                text_control: if rounds { TextControl::Waiting(round) } else { TextControl::Legacy },
                ..Default::default()
            };
            for &(active, reason) in window {
                out.push_from_ui(control(active, reason), rounds.then_some(round));
            }
            for &(active, reason) in host {
                round += u64::from(active);
                let mut state = state(active, reason);
                // As the Host does it: a change of displays ends no round.
                state.text_control_epoch = (rounds && reason != "display_changed")
                    .then_some(if active { round } else { 0 });
                out.host_control(&state);
            }
            while out.pop().is_some() {}
            for i in 0..if full { N } else { N - 1 } {
                out.push(filler(i));
            }
            out.push_from_ui(control(true, "ready"), rounds.then_some(round));
            assert_eq!(out.delivery.failed, full, "{window:?} {host:?}");
            assert_eq!(out.controlling, !full);
            assert_eq!(out.grant_text().is_some(), !full && text, "{window:?} {host:?} rounds={rounds}");
            assert_eq!(std::iter::from_fn(|| out.pop()).count(), if full { 0 } else { N });
        }
    }

    // The user can click again. Nothing is granted for a click that was lost,
    // with or without a picture.
    for (active, reason) in [(true, "user_toggle"), (false, "awaiting_picture")] {
        let mut out = DesktopOutbound { host_control: true, ..Default::default() };
        out.push(control(false, "user_toggle"));
        while out.pop().is_some() {}
        for i in 0..N {
            out.push(filler(i));
        }
        out.push(control(active, reason));
        assert!(!out.delivery.failed && !out.controlling, "{reason}");
        assert!(out.grant_text().is_none());
        for i in 0..N {
            assert_eq!(out.pop(), Some(filler(i)));
        }
        assert_eq!(out.pop(), None);
        out.push(control(active, reason));
        assert_eq!(out.pop(), Some(control(active, reason)));
        assert_eq!(out.controlling, active);
        assert_eq!(out.grant_text().is_some(), active);
    }

    // The Host has to hear that a controller looks away.
    let mut out = DesktopOutbound { host_control: true, ..Default::default() };
    out.push(control(true, "user_toggle"));
    while out.pop().is_some() {}
    for i in 0..N {
        out.push(filler(i));
    }
    out.push(control(false, "awaiting_picture"));
    assert!(out.delivery.failed);
}

fn input(event: deskpane_protocol::InputEvent) -> WireMessage {
    WireMessage::v1(MessageBody::InputEvent(deskpane_protocol::InputEventMessage::display(9, event)))
}

fn key(key: deskpane_protocol::KeyCode, pressed: bool) -> WireMessage {
    input(deskpane_protocol::InputEvent::Key { key, pressed, repeat: false })
}

fn button(pressed: bool) -> WireMessage {
    use deskpane_protocol::{InputEvent, MouseButton};
    input(InputEvent::MouseButton { button: MouseButton::Left, pressed })
}

fn wheel() -> WireMessage {
    input(deskpane_protocol::InputEvent::MouseWheel { delta_x: 0, delta_y: 120 })
}

fn repeat(key: deskpane_protocol::KeyCode) -> WireMessage {
    input(deskpane_protocol::InputEvent::Key { key, pressed: true, repeat: true })
}

fn pad() -> WireMessage {
    WireMessage::v1(MessageBody::Gamepad(deskpane_protocol::GamepadMessage {
        video_epoch: None, state: Some(Default::default()),
    }))
}

fn drain(out: &mut DesktopOutbound) -> Vec<WireMessage> {
    std::iter::from_fn(|| out.pop()).collect()
}

#[test]
fn a_shortcut_or_click_arrives_whole_or_ends_the_session() {
    use deskpane_protocol::KeyCode::{AltLeft, ControlLeft, Delete, KeyA};
    NativeBridge::isolate_test_process();
    let chords = [
        vec![key(ControlLeft, true), key(KeyA, true), key(KeyA, false), key(ControlLeft, false)],
        vec![
            key(ControlLeft, true), key(AltLeft, true), key(Delete, true),
            key(Delete, false), key(AltLeft, false), key(ControlLeft, false),
        ],
        // Twice the same key.
        vec![key(KeyA, true), key(KeyA, false), key(KeyA, true), key(KeyA, false)],
        vec![button(true), button(false)],
    ];
    for chord in chords {
        let start = |room: usize| {
            let mut out = DesktopOutbound { host_control: true, ..Default::default() };
            for i in 0..N - room {
                out.push(filler(i));
            }
            out
        };
        // More controls cannot take a part of it out again.
        let mut out = start(chord.len());
        for msg in &chord {
            out.push(msg.clone());
        }
        out.push(filler(N));
        assert!(!out.delivery.failed, "ordinary pressure is no failure");
        assert_eq!(drain(&mut out)[N - chord.len()..], chord[..]);

        // One that must be heard ends the session with all of it unsent.
        let mut out = start(chord.len());
        for msg in &chord {
            out.push(msg.clone());
        }
        out.push(toggle(false));
        assert!(out.delivery.failed);
        assert_eq!(out.pop(), None);

        // Neither can only the first part of it get in.
        for room in 0..chord.len() {
            let mut out = start(room);
            for msg in &chord {
                out.push(msg.clone());
            }
            assert!(out.delivery.failed, "{room} of {chord:?}");
            assert_eq!(out.pop(), None);
        }
    }
}

#[test]
fn only_replaceable_input_makes_room() {
    use deskpane_protocol::KeyCode::{ControlLeft, KeyA};
    NativeBridge::isolate_test_process();
    let sent = [
        key(ControlLeft, true), mouse_move(1), wheel(), key(KeyA, true), repeat(KeyA), pad(), key(KeyA, false),
        mouse_move(2), button(true), mouse_move(3), button(false), key(ControlLeft, false), mouse_move(4),
    ];
    // Without the wheel, the second move overrules the first. The last one
    // matters to nobody yet.
    let kept = [
        key(ControlLeft, true), key(KeyA, true), key(KeyA, false),
        mouse_move(2), button(true), button(false), key(ControlLeft, false),
    ];
    let mut out = DesktopOutbound { host_control: true, ..Default::default() };
    for msg in &sent {
        out.push(msg.clone());
    }
    let room = N - sent.len();
    let extra = sent.len() - kept.len();
    for i in 0..room + extra + 1 {
        out.push(filler(i));
    }
    assert!(!out.delivery.failed);
    let mut all: Vec<_> = (0..room + extra).map(filler).collect();
    all.extend(kept);
    assert_eq!(drain(&mut out), all);

    // Where a drag ends is given up last, and only that.
    let drag = [button(true), wheel(), mouse_move(1), button(false)];
    for (more, left) in [
        (1, &[button(true), mouse_move(1), button(false)][..]),
        (3, &[button(true), button(false)][..]),
    ] {
        let mut out = DesktopOutbound { host_control: true, ..Default::default() };
        for msg in &drag {
            out.push(msg.clone());
        }
        for i in 0..N - drag.len() + more {
            out.push(filler(i));
        }
        assert!(!out.delivery.failed);
        let sent = drain(&mut out);
        assert_eq!(sent.len(), N);
        assert_eq!(sent[N - left.len()..], *left);
    }

    // Input that can go itself never takes it. The newcomer is dropped.
    for late in [mouse_move(2), wheel(), repeat(KeyA), pad()] {
        let mut out = DesktopOutbound { host_control: true, ..Default::default() };
        let drag = [button(true), mouse_move(1), button(false)];
        for msg in &drag {
            out.push(msg.clone());
        }
        for i in 0..N - drag.len() {
            out.push(filler(i));
        }
        out.push(late.clone());
        assert!(!out.delivery.failed);
        let sent = drain(&mut out);
        assert_eq!(sent.len(), N);
        assert_eq!(sent[N - drag.len()..], drag, "after {late:?}");
    }

    // A click never goes to where the pointer was before.
    for spare in [true, false] {
        let mut out = DesktopOutbound { host_control: true, ..Default::default() };
        if spare {
            out.push(pad());
        }
        out.push(mouse_move(1));
        for i in 0..N - out.queue.len() {
            out.push(filler(i));
        }
        out.push(mouse_move(2));
        out.push(button(true));
        assert_eq!(out.delivery.failed, !spare);
        let sent = drain(&mut out);
        if spare {
            assert_eq!(sent[N - 2..], [mouse_move(2), button(true)]);
        } else {
            assert!(sent.is_empty());
        }
    }
}

/// What busy hands and the client itself send per millisecond of a stall.
/// Returns the frames that nothing may drop.
fn busy(ms: usize, typing: bool, out: &mut DesktopOutbound) -> Vec<WireMessage> {
    use deskpane_protocol::KeyCode::{KeyD, KeyW};
    let mut essential = Vec::new();
    let mut push = |msg: WireMessage, keep: bool| {
        out.push(msg.clone());
        if keep {
            essential.push(msg);
        }
    };
    if ms.is_multiple_of(8) {
        push(mouse_move(ms as u64), false);
        push(wheel(), false);
        push(pad(), false);
    }
    if ms.is_multiple_of(33) {
        push(repeat(KeyW), false);
    }
    // The window acknowledges the picture five times a second.
    if ms.is_multiple_of(200) {
        push(WireMessage::v1(MessageBody::VideoPresented(deskpane_protocol::VideoPresented {
            epoch: 1, seq: ms as u16,
        })), true);
    }
    // Its own heartbeat, and its answer to that of the Host.
    if ms.is_multiple_of(deskpane_protocol::DEFAULT_HEARTBEAT_INTERVAL_MS as usize) {
        push(filler(ms), true);
        push(filler(ms), true);
    }
    if typing && ms.is_multiple_of(100) {
        push(key(KeyD, true), true);
        push(key(KeyD, false), true);
    }
    if typing && ms.is_multiple_of(500) {
        push(mouse_move(ms as u64), true);
        push(button(true), true);
        push(mouse_move(ms as u64 + 1), true);
        push(button(false), true);
    }
    essential
}

#[test]
fn busy_input_outlasts_any_stall_that_the_heartbeat_allows() {
    use deskpane_protocol::KeyCode::KeyW;
    NativeBridge::isolate_test_process();
    let heartbeat = deskpane_protocol::DEFAULT_HEARTBEAT_TIMEOUT_MS as usize;
    // Nothing leaves. Fast typing, or only a held key, the wheel and moves.
    for (typing, limit) in [(true, heartbeat + 1_000), (false, 5 * heartbeat)] {
        let mut out = DesktopOutbound { host_control: true, ..Default::default() };
        out.push(key(KeyW, true));
        let mut essential = vec![key(KeyW, true)];
        for ms in 0..limit {
            essential.extend(busy(ms, typing, &mut out));
            assert!(!out.delivery.failed, "typing={typing}: ended after {ms} ms");
            assert!(out.queue.len() <= N);
        }
        out.push(key(KeyW, false));
        essential.push(key(KeyW, false));
        let inputs = |msgs: &[WireMessage]| -> Vec<_> {
            msgs.iter().filter(|m| matches!(m.body, MessageBody::InputEvent(_))).cloned().collect()
        };
        let sent = drain(&mut out);
        let moved = |m: &WireMessage| matches!(&m.body, MessageBody::InputEvent(e)
            if matches!(e.event, deskpane_protocol::InputEvent::MouseMoveAbs { .. }));
        // Every press and release, in order, and each click where it was made.
        let presses = |msgs: Vec<WireMessage>| -> Vec<_> {
            let mut at = None;
            msgs.into_iter().filter_map(|m| {
                if moved(&m) {
                    at = Some(m);
                    return None;
                }
                (m != wheel() && m != repeat(KeyW))
                    .then(|| (at.clone().filter(|_| m == button(true) || m == button(false)), m))
            }).collect()
        };
        assert_eq!(presses(inputs(&sent)), presses(inputs(&essential)), "typing={typing}");
    }
}
