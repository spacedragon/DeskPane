//! A separate desktop owner publishes each offer immediately but serves its
//! bytes only on request, making the interval before completion deterministic.
use super::*;
use deskpane_protocol::InputEvent;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdout, Command, Stdio},
};

struct Owner {
    child: Child,
    lines: BufReader<ChildStdout>,
}

impl Owner {
    fn new() -> Self {
        assert_eq!(
            std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
            Ok("1")
        );
        let mut child = Command::new(std::env::var_os("DESKPANE_TEST_OWNER").unwrap())
            .args(["--ignored", "isolated_controlled_owner", "--nocapture"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap());
        Self { child, lines }
    }

    fn command(&mut self, command: &str) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{command}").unwrap();
        loop {
            let mut line = String::new();
            assert!(self.lines.read_line(&mut line).unwrap() > 0);
            if line.trim_end().ends_with("owner ready") {
                break;
            }
        }
    }

    fn publish(&mut self, text: &str) -> i64 {
        let previous = NativeBridge::clipboard_change_count();
        self.command(text);
        let pending = NativeBridge::clipboard_pending().unwrap();
        assert!(pending > previous);
        assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::Busy);
        assert_eq!(NativeBridge::clipboard_change_count(), previous);
        pending
    }

    fn complete(&mut self, expected: i64) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while NativeBridge::clipboard_change_count() != expected {
            assert!(Instant::now() < deadline, "reserved count did not complete");
            self.command("pump");
            std::thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(NativeBridge::clipboard_pending(), None);
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
        NativeBridge::clipboard_set_access(ClipboardAccess::Off);
    }
}

fn update(sync: &mut ClipboardSyncController) -> ClipboardUpdate {
    let MessageBody::ClipboardUpdate(copy) = poll(sync).unwrap().unwrap().body else {
        panic!("expected a text update")
    };
    copy
}

fn withhold(
    sync: &mut ClipboardSyncController,
    input: &mut InputSessionController,
    lease: &ClipboardLease,
) {
    assert!(
        !input
            .handle_key(KeyCode::ControlLeft, true, false)
            .0
            .is_empty()
    );
    let (mut keys, paste) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(paste && poll(sync).is_none());
    assert_eq!(sync.paste.paste(lease.generation()), Paste::Wait);
    input.withhold_paste(&mut keys, true);
    assert!(keys.is_empty());
    assert!(input.handle_key(KeyCode::KeyV, true, true).0.is_empty());
    assert!(input.handle_key(KeyCode::KeyV, false, false).0.is_empty());
    input.handle_key(KeyCode::ControlLeft, false, false);
}

fn settle(
    input: &mut InputSessionController,
    sync: &mut ClipboardSyncController,
    lease: &ClipboardLease,
) -> Option<Settled> {
    paste::settle(input, sync, &mut Desktop::default(), lease, Instant::now()).1
}

fn assert_single_paste(keys: &[WireMessage]) {
    assert_eq!(keys.len(), 4);
    assert_eq!(
        keys.iter()
            .filter(|key| matches!(&key.body, MessageBody::InputEvent(e)
        if matches!(e.event, InputEvent::Key { key: KeyCode::KeyV, pressed: true, .. })))
            .count(),
        1
    );
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --client"]
fn isolated_client_pending_paste() {
    use NativeBridge as Bridge;
    let mut owner = Owner::new();
    let mut lease = ClipboardLease::default();
    Bridge::clipboard_set_access(lease.update(true, true).unwrap());
    let mut sync = ClipboardSyncController::new("fixture".into(), 0);
    sync.set_session_connected(true, true, Bridge::clipboard_change_count());
    let mut input = InputSessionController::native();
    input.set_host_state(true, true);
    input.set_window_focused(true);
    input.set_video_signal_active(true);
    input.set_user_control_enabled(true);

    let id = owner.publish("previously confirmed");
    owner.complete(id);
    let old = update(&mut sync);
    sync.handle_host_ack(&ack(&old, true));
    assert_eq!(sync.paste.paste(lease.generation()), Paste::Now);

    let pending = owner.publish("new 中文 🦀");
    assert_eq!(Bridge::clipboard_change_count(), id);
    withhold(&mut sync, &mut input, &lease);
    sync.handle_host_ack(&ack(&old, true));
    assert!(matches!(
        settle(&mut input, &mut sync, &lease),
        Some(Settled::Wait(_))
    ));
    owner.complete(pending);
    let current = update(&mut sync);
    assert_eq!(current.text, "new 中文 🦀");
    assert!(matches!(
        settle(&mut input, &mut sync, &lease),
        Some(Settled::Wait(_))
    ));
    sync.handle_host_ack(&ack(&current, true));
    let Some(Settled::Send(keys)) = settle(&mut input, &mut sync, &lease) else {
        panic!("confirmed copy did not release paste")
    };
    assert_single_paste(&keys);
    sync.handle_host_ack(&ack(&current, true));
    assert_eq!(settle(&mut input, &mut sync, &lease), None);

    let id = owner.publish("oversized");
    withhold(&mut sync, &mut input, &lease);
    owner.complete(id);
    assert_eq!(Bridge::clipboard_read_text(), ClipboardText::TooLarge);
    assert_eq!(poll(&mut sync), Some(Err(TextTooLarge)));
    assert_eq!(poll(&mut sync), None);
    assert_eq!(
        settle(&mut input, &mut sync, &lease),
        Some(Settled::Refuse(Undelivered::TooLarge))
    );

    // Replacement while the original is unread must have a different token.
    let a = owner.publish("unread A");
    withhold(&mut sync, &mut input, &lease);
    let b = owner.publish("unread B");
    assert!(b > a);
    assert!(poll(&mut sync).is_none());
    owner.complete(b);
    let copy = update(&mut sync);
    sync.handle_host_ack(&ack(&copy, true));
    assert_eq!(
        settle(&mut input, &mut sync, &lease),
        Some(Settled::Refuse(Undelivered::Failed))
    );

    for outcome in ["refused", "timeout", "revoked"] {
        let id = owner.publish(outcome);
        withhold(&mut sync, &mut input, &lease);
        owner.complete(id);
        let sent = update(&mut sync);
        match outcome {
            "refused" => {
                sync.handle_host_ack(&ack(&sent, false));
                assert_eq!(
                    settle(&mut input, &mut sync, &lease),
                    Some(Settled::Refuse(Undelivered::Failed))
                );
            }
            "timeout" => {
                assert_eq!(
                    paste::settle(
                        &mut input,
                        &mut sync,
                        &mut Desktop::default(),
                        &lease,
                        Instant::now() + Duration::from_secs(21)
                    )
                    .1,
                    Some(Settled::Refuse(Undelivered::Failed))
                );
            }
            _ => {
                input.set_host_state(true, false);
                Bridge::clipboard_set_access(lease.update(false, true).unwrap());
                assert_eq!(Bridge::clipboard_pending(), None);
                assert_eq!(Bridge::clipboard_read_text(), ClipboardText::None);
                owner.command("private");
                Bridge::clipboard_set_access(lease.update(true, true).unwrap());
                input.set_host_state(true, true);
                sync.rebaseline(Bridge::clipboard_change_count());
                assert_eq!(poll(&mut sync), None);
            }
        }
        sync.handle_host_ack(&ack(&sent, true));
        assert_eq!(settle(&mut input, &mut sync, &lease), None);
    }
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --client"]
fn isolated_client_ack_revalidation() {
    let mut owner = Owner::new();
    let mut lease = ClipboardLease::default();
    NativeBridge::clipboard_set_access(lease.update(true, true).unwrap());
    let mut sync = ClipboardSyncController::new("fixture".into(), 0);
    sync.set_session_connected(true, true, NativeBridge::clipboard_change_count());
    let mut input = InputSessionController::native();
    input.set_host_state(true, true);
    input.set_window_focused(true);
    input.set_video_signal_active(true);
    input.set_user_control_enabled(true);

    // Same ACK path without a replacement. Only the first ACK may release A.
    let a = owner.publish("unchanged A");
    owner.complete(a);
    let waiting = update(&mut sync);
    withhold(&mut sync, &mut input, &lease);
    sync.handle_host_ack(&ack(&waiting, true));
    let (None, Some(Settled::Send(keys))) = paste::settle(
        &mut input,
        &mut sync,
        &mut Desktop::default(),
        &lease,
        Instant::now(),
    ) else {
        panic!("unchanged A was not released");
    };
    assert_single_paste(&keys);
    sync.handle_host_ack(&ack(&waiting, true));
    assert_eq!(settle(&mut input, &mut sync, &lease), None);

    for completed in [false, true] {
        let a = owner.publish("sending A");
        owner.complete(a);
        let waiting = update(&mut sync);
        withhold(&mut sync, &mut input, &lease);

        // Do not inspect the bridge or call the controller between B and
        // A's ACK. Only the independent selection owner may process events.
        owner.command("replacement B");
        if completed {
            for _ in 0..40 {
                owner.command("pump");
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        sync.handle_host_ack(&ack(&waiting, true));
        let mut desktop = Desktop::default();
        let (news, outcome) =
            paste::settle(&mut input, &mut sync, &mut desktop, &lease, Instant::now());
        assert_eq!(outcome, Some(Settled::Refuse(Undelivered::Failed)));
        let replacement = if completed {
            assert_eq!(desktop.pending, None);
            assert!(desktop.count.unwrap() > a);
            let MessageBody::ClipboardUpdate(copy) = text_news(news.unwrap()).unwrap().body else {
                panic!("B was not forwarded from settlement");
            };
            copy
        } else {
            assert_eq!(desktop.count, Some(a));
            assert!(desktop.pending.unwrap() > a);
            assert!(news.is_none());
            owner.complete(desktop.pending.unwrap());
            update(&mut sync)
        };
        assert_eq!(replacement.text, "replacement B");

        // Neither a late answer about A nor B's answer revives A's keys.
        for confirmed in [&waiting, &replacement, &replacement] {
            sync.handle_host_ack(&ack(confirmed, true));
            assert!(matches!(
                paste::settle(&mut input, &mut sync, &mut desktop, &lease, Instant::now()),
                (None, None)
            ));
        }
        // An explicit new Ctrl+V is now allowed for B.
        input.handle_key(KeyCode::ControlLeft, true, false);
        let (keys, paste) = input.handle_key(KeyCode::KeyV, true, false);
        assert!(paste && poll(&mut sync).is_none());
        assert_eq!(sync.paste.paste(lease.generation()), Paste::Now);
        assert_eq!(keys.len(), 1);
        assert!(matches!(&keys[0].body, MessageBody::InputEvent(e)
            if matches!(e.event, InputEvent::Key { key: KeyCode::KeyV, pressed: true, .. })));
        input.handle_key(KeyCode::KeyV, false, false);
        input.handle_key(KeyCode::ControlLeft, false, false);
    }

    // Keep the input path alive to test a clipboard-only lease change.
    let a = owner.publish("A before revocation");
    owner.complete(a);
    let waiting = update(&mut sync);
    withhold(&mut sync, &mut input, &lease);
    NativeBridge::clipboard_set_access(lease.update(false, true).unwrap());
    owner.command("private while revoked");
    NativeBridge::clipboard_set_access(lease.update(true, true).unwrap());
    sync.rebaseline(NativeBridge::clipboard_change_count());
    sync.handle_host_ack(&ack(&waiting, true));
    assert!(matches!(
        paste::settle(
            &mut input,
            &mut sync,
            &mut Desktop::default(),
            &lease,
            Instant::now()
        ),
        (None, Some(Settled::Refuse(Undelivered::Failed)))
    ));
    assert_eq!(settle(&mut input, &mut sync, &lease), None);
}
