//! Exercise device intent before and after the desktop writer takes it.
use super::*;
use super::super::mixed::{SHORTCUTS, pastes, press, reads};
use deskpane_host::desktop::mock::RecordedInput;
use deskpane_i18n as tr;
use deskpane_protocol::{KeyCode, MAX_OUTBOUND_QUEUE_LEN as N, Pong};

fn off() -> MessageBody {
    MessageBody::ClipboardToggle(ClipboardToggle { enabled: false })
}

/// The window confirms the permission that it has just heard of.
fn ready(w: &Wire) -> MessageBody {
    MessageBody::ControlState(ControlState {
        active: true, reason: "ready".into(), text_control_epoch: Some(w.epoch),
    })
}

fn pause(c: &mut AppController, w: &mut Wire) {
    w.host_switch(c, false);
    let released = w.flush(c);
    assert!(matches!(&released[..], [MessageBody::ReleaseAllInput(r)] if r.reason == "host_paused"));
    assert!(!c.access.lease.permitted());
}

// Unlike Ping, each Pong needs no reply. Check every sequence on dequeue.
fn fill(c: &AppController, count: usize) -> Vec<MessageBody> {
    let frames: Vec<_> = (0..count).map(|seq| MessageBody::Pong(Pong {
        seq: seq as u64, sent_at_ms: 0,
    })).collect();
    c.host_client.send_batch(frames.iter().cloned().map(WireMessage::v1).collect());
    frames
}

fn saved(w: &Wire) -> bool {
    let state = w.host.runtime.store.load_state().unwrap();
    assert!(state.control_enabled && !state.clipboard_blocked);
    state.paired_clients[0].clipboard_enabled
}

fn reopen(c: &mut AppController, w: &mut Wire) {
    assert!(!saved(w) && !c.access.lease.permitted());
    w.denied(c);
    w.toggle(c, true);
    assert!(saved(w) && c.access.lease.permitted());
    w.works(c, "new host text", "new client text");
    assert!(c.host_client.memory_sent().is_empty() && w.exchange([]).is_empty());
}

#[test]
fn ready_cannot_overtake_device_off() {
    controlled(|c, w| {
        pause(c, w);
        c.set_clipboard_sync("host", false);
        w.host_switch(c, true);
        let frames = c.host_client.memory_sent();
        assert_eq!(frames.len(), 2);
        assert!(saved(w), "dequeue is not delivery");
        assert!(w.exchange([frames[0].clone()]).is_empty());
        w.host.desktop.simulate_local_clipboard_copy("between frames");
        let seen = w.exchange([]);
        assert!(seen.is_empty(), "Host sent before the second frame: {seen:?}");
        assert!(!saved(w));
        assert_eq!(frames, [off(), ready(w)]);
        assert!(w.exchange([frames[1].clone()]).is_empty());
        reopen(c, w);
    });
}

#[test]
fn ready_cannot_evict_device_off() {
    controlled(|c, w| {
        pause(c, w);
        let filler = fill(c, N - 2);
        c.set_clipboard_sync("host", false);
        w.host_switch(c, true);
        let frames = c.host_client.memory_sent();
        // Break the backlog into small exchanges, preserving exact stream order.
        for batch in frames.chunks(16) {
            assert!(w.exchange(batch.iter().cloned()).is_empty());
        }
        w.host.desktop.simulate_local_clipboard_copy("after draining");
        let seen = w.exchange([]);
        assert!(seen.is_empty(), "Host still publishing: {seen:?}");
        assert_eq!(frames.len(), N);
        assert_eq!(frames[0], off());
        assert_eq!(frames[1..N - 1], filler[..]);
        assert_eq!(frames[N - 1], ready(w));
        reopen(c, w);
    });
}

#[test]
fn delivered_off_survives_rejected_enable() {
    controlled(|c, w| {
        w.toggle(c, false);
        assert!(!saved(w));
        pause(c, w);
        let filler = fill(c, N);
        c.set_clipboard_sync("host", true);
        assert!(!c.access.lease.permitted());
        assert_eq!(c.host_client.memory_sent(), filler);
        for batch in filler.chunks(16) {
            assert!(w.exchange(batch.iter().cloned()).is_empty());
        }
        w.host_switch(c, true);
        assert_eq!(w.flush(c), [ready(w)]);
        reopen(c, w);
    });
}

#[test]
fn device_off_survives_a_full_queue_and_failed_reopen() {
    controlled(|c, w| {
        let old = c.access.grant.clone().unwrap();
        // The off itself fills the last slot. A 257th obligation must fail.
        let filler = fill(c, N - 1);
        c.set_clipboard_sync("host", false);
        c.set_clipboard_sync("host", true);
        assert!(!old.is_live() && !c.access.lease.permitted());
        let frames = c.host_client.memory_sent();
        assert!(saved(w));
        assert_eq!(frames.len(), N);
        assert_eq!(frames[0], off());
        assert_eq!(frames[1..], filler[..]);
        for batch in frames.chunks(16) {
            assert!(w.exchange(batch.iter().cloned()).is_empty());
        }
        reopen(c, w);
    });
}

/// Everything the user can see, what is saved, and what both ends do agree.
#[track_caller]
fn agree(c: &AppController, w: &Wire, on: bool) {
    let ours = |hosts: &[PairedHostRecord]| hosts.iter().find(|h| h.host_id == "host").unwrap().clipboard_enabled;
    assert_eq!(c.clipboard_state.is_on(), on, "shown");
    assert_eq!(ours(&c.store_data.hosts), on, "in memory");
    c.pairings.wait_idle();
    assert_eq!(ours(&c.pairings.store().load().hosts), on, "saved");
    assert_eq!(c.clipboard_controller.enabled, on, "used by a paste");
    assert_eq!(c.access.lease.permitted(), on, "shared");
    assert_eq!(saved(w), on, "on the Host");
}

fn deliver(w: &mut Wire, frames: &[MessageBody]) {
    for batch in frames.chunks(16) {
        assert!(w.exchange(batch.iter().cloned()).is_empty());
    }
}

#[test]
fn an_enable_that_cannot_leave_turns_the_switch_back() {
    controlled_in(|c, w, cx| {
        let paste = |c: &mut AppController, cx: &mut _| {
            press(c, cx, SHORTCUTS[0]);
            c.host_client.memory_sent()
        };
        w.toggle(c, false);
        agree(c, w, false);
        c.session_toast = None;
        // Twice, as the user tries again too early.
        for _ in 0..2 {
            let filler = fill(c, N);
            c.set_clipboard_sync("host", true);
            agree(c, w, false);
            let toast = c.session_toast.take().expect("the switch went back without a word");
            assert_eq!(toast.message, tr::clipboard_sync_not_enabled());
            assert_eq!(c.notices[0].message, toast.message);
            // Neither now nor later does a tick make up for it.
            c.on_periodic_tick(1);
            let sent = c.host_client.memory_sent();
            assert_eq!(sent, filler);
            deliver(w, &sent);
        }

        // What is copied now stays here. The Host pastes its own, as whenever
        // the user turned sync off.
        w.local.copy(Some("private"), None);
        let before = reads(&w.local);
        for _ in 0..3 { c.on_periodic_tick(1); }
        assert!(c.host_client.memory_sent().is_empty());
        for _ in 0..2 {
            assert_eq!(pastes(&paste(c, cx)), 1);
            assert!(c.session_toast.is_none());
        }
        assert_eq!(reads(&w.local), before);
        agree(c, w, false);

        w.toggle(c, true);
        agree(c, w, true);
        assert!(c.session_toast.is_none());
        w.works(c, "new host text", "new client text");
        assert_eq!(pastes(&paste(c, cx)), 1);

        // A copy that has not arrived yet still holds up the paste.
        w.local.copy(Some("newer"), None);
        let frames = paste(c, cx);
        let (copies, keys): (Vec<_>, Vec<_>) = frames.into_iter()
            .partition(|f| matches!(f, MessageBody::ClipboardUpdate(_)));
        assert!(matches!(&copies[..], [MessageBody::ClipboardUpdate(copy)] if copy.text == "newer"));
        assert_eq!(pastes(&keys), 0);
        assert!(c.input_controller.paste_waiting_since().is_some());
    });
}

#[test]
fn turning_sync_off_always_counts() {
    for count in [0, N - 1, N] {
        controlled(|c, w| {
            let old = c.access.grant.clone().unwrap();
            w.local.copy(Some("queued"), None);
            c.on_periodic_tick(1);
            let filler = fill(c, count);
            c.set_clipboard_sync("host", false);
            assert!(!old.is_live() && !c.access.lease.permitted());
            c.pairings.wait_idle();
            assert!(!c.clipboard_state.is_on() && !c.pairings.store().load().hosts[0].clipboard_enabled);
            w.local.copy(Some("private"), None);
            c.on_periodic_tick(1);
            let sent = c.host_client.memory_sent();
            if count == N {
                // Nothing could give up its place, so the session is over.
                assert!(sent.is_empty(), "{sent:?}");
                fill(c, 1);
                assert!(c.host_client.memory_sent().is_empty());
                return;
            }
            assert_eq!(sent[0], off());
            assert_eq!(sent[1..], filler[..]);
            deliver(w, &sent);
            agree(c, w, false);
        });
    }
}

#[test]
fn toggling_twice_cannot_replay_a_superseded_copy() {
    controlled(|c, w| {
        let old = c.access.grant.clone().unwrap();
        c.set_clipboard_sync("host", false);
        c.set_clipboard_sync("host", true);
        let transient = c.access.grant.clone().unwrap();
        w.local.copy(Some("short lived"), None);
        c.on_periodic_tick(1);
        assert!(c.clipboard_controller.unconfirmed());
        c.set_clipboard_sync("host", false);
        assert!(!old.is_live() && !transient.is_live());
        let frames = c.host_client.memory_sent();
        assert_eq!(frames, [off(), MessageBody::ClipboardToggle(ClipboardToggle { enabled: true }), off()]);
        for frame in frames {
            assert!(w.exchange([frame]).is_empty());
        }
        reopen(c, w);
    });
}

#[test]
fn device_off_preserves_input_release() {
    controlled(|c, w| {
        let filler = fill(c, N - 2);
        c.set_clipboard_sync("host", false);
        c.set_session_window_focused(false);
        let frames = c.host_client.memory_sent();
        assert_eq!(frames.len(), N);
        assert_eq!(frames[0], off());
        assert_eq!(frames[1..N - 1], filler[..]);
        assert!(matches!(&frames[N - 1], MessageBody::ReleaseAllInput(r) if r.reason == "window_blur"));
        for batch in frames.chunks(16) {
            assert!(w.exchange(batch.iter().cloned()).is_empty());
        }
        c.set_session_window_focused(true);
        reopen(c, w);
    });
}

fn key(c: &mut AppController, pressed: bool) {
    let (msgs, _) = c.input_controller.handle_key(KeyCode::KeyA, pressed, false);
    assert_eq!(msgs.len(), 1);
    c.host_client.send_batch(msgs);
}

/// What the desktop of the Host was told about that key.
fn typed(w: &Wire) -> Vec<bool> {
    w.host.desktop.recorded_inputs().into_iter().filter_map(|input| match input {
        RecordedInput::Key { key: KeyCode::KeyA, pressed, .. } => Some(pressed),
        _ => None,
    }).collect()
}

#[test]
fn the_host_lets_go_of_a_key_after_device_off_left() {
    controlled(|c, w| {
        key(c, true);
        w.flush(c);
        assert_eq!(typed(w), [true]);
        let filler = fill(c, N - 2);
        key(c, false);
        c.set_clipboard_sync("host", false);
        // Only the withdrawal reaches the writer before more controls arrive.
        let first = c.host_client.memory_take().unwrap();
        assert_eq!(first, off());
        assert!(w.exchange([first]).is_empty());
        let late = fill(c, 2);
        let rest = c.host_client.memory_sent();
        for batch in rest.chunks(16) {
            assert!(w.exchange(batch.iter().cloned()).is_empty());
        }
        assert_eq!(typed(w), [true, false], "the Host still holds the key");
        assert_eq!(rest.len(), N);
        assert_eq!(rest[..N - 2], filler[..]);
        assert_eq!(rest[N - 2], late[0]);
        reopen(c, w);
    });
}

#[test]
fn an_unsendable_key_up_ends_the_session_and_releases_it() {
    controlled(|c, w| {
        key(c, true);
        w.flush(c);
        fill(c, N - 1);
        c.set_clipboard_sync("host", false);
        let first = c.host_client.memory_take().unwrap();
        assert_eq!(first, off());
        assert!(w.exchange([first]).is_empty());
        fill(c, 1);
        key(c, false);
        assert!(c.host_client.memory_sent().is_empty(), "went on without the key-up");
        assert_eq!(typed(w), [true]);
        // The network task drops its stream now, and so does the Host.
        w.session = Box::pin(std::future::pending());
        assert_eq!(typed(w), [true, false]);
        assert!(!saved(w));
    });
}

#[test]
fn the_host_never_types_a_part_of_a_shortcut() {
    controlled(|c, w| {
        let press = |c: &mut AppController, code, pressed| {
            let (msgs, _) = c.input_controller.handle_key(code, pressed, false);
            c.host_client.send_batch(msgs);
        };
        for (code, pressed) in [
            (KeyCode::ControlLeft, true), (KeyCode::KeyA, true), (KeyCode::KeyA, false), (KeyCode::ControlLeft, false),
        ] {
            press(c, code, pressed);
        }
        fill(c, N - 4);
        // This needs a place, and nothing in the queue can give up its own.
        c.set_clipboard_sync("host", false);
        for batch in c.host_client.memory_sent().chunks(16) {
            w.exchange(batch.iter().cloned());
        }
        let typed = w.host.desktop.recorded_inputs();
        assert!(!typed.iter().any(|i| matches!(i, RecordedInput::Key { .. })), "the Host typed {typed:?}");
        assert!(!c.access.lease.permitted());
    });
}

#[derive(Clone, Copy, Debug)]
enum Before {
    HostPausedWhileHidden,
    DisplaysChangedWhileHidden,
    SignalLost,
    FirstPicture,
}

#[test]
fn a_new_picture_confirms_control_or_ends_the_session() {
    for before in [
        Before::HostPausedWhileHidden, Before::DisplaysChangedWhileHidden, Before::SignalLost, Before::FirstPicture,
    ] {
        for full in [false, true] {
            controlled(|c, w| {
                let signal = |c: &mut AppController, active| {
                    let msgs = c.input_controller.set_video_signal_active(active);
                    c.send_control(msgs.clone());
                    msgs
                };
                match before {
                    Before::HostPausedWhileHidden => {
                        w.hide(c);
                        w.host_switch(c, false);
                        w.flush(c);
                        w.host_switch(c, true);
                    }
                    Before::DisplaysChangedWhileHidden => {
                        w.hide(c);
                        let event = w.event(c, MessageBody::ControlState(ControlState {
                            active: false, reason: "display_changed".into(), text_control_epoch: None,
                        }));
                        c.text_event(event);
                    }
                    Before::SignalLost => {
                        c.input_controller.picture_failed();
                        signal(c, false);
                    }
                    Before::FirstPicture => {
                        c.set_control_state(Mode::ViewOnly);
                        signal(c, false);
                        w.flush(c);
                        c.set_control_state(Mode::Controlling);
                    }
                }
                w.flush(c);
                assert!(!c.input_controller.is_forwarding_active(), "{before:?}");
                let filler = fill(c, if full { N } else { N - 1 });
                // The only one that the window will ever send.
                let confirmations = signal(c, true);
                assert!(matches!(&confirmations[..], [WireMessage { body: MessageBody::ControlState(s), .. }]
                    if s.active && s.reason == "ready"), "{before:?}: {confirmations:?}");
                let sent = c.host_client.memory_sent();
                if full {
                    assert!(sent.is_empty(), "{before:?}: went on without control");
                    assert!(!c.access.lease.permitted());
                } else {
                    assert_eq!(sent[..N - 1], filler[..]);
                    assert_eq!(sent[N - 1..], [ready(w)]);
                }
            });
        }
    }
}

#[test]
fn a_refused_click_can_be_repeated() {
    controlled(|c, w| {
        c.set_control_state(Mode::ViewOnly);
        w.flush(c);
        let filler = fill(c, N);
        c.set_control_state(Mode::Controlling);
        assert_eq!(c.host_client.memory_sent(), filler, "the session went on without the click");
        w.denied(c);
        c.set_control_state(Mode::Controlling);
        assert!(matches!(&w.flush(c)[..], [MessageBody::ControlState(s)] if s.active && s.reason == "user_toggle"));
        w.works(c, "after the second click", "from the second click");
    });
}
