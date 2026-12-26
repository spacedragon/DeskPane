//! A selection can finish under one text grant and first reach the UI under
//! another, without a change of focus, owner, native session or connection.
use super::*;
use crate::model::clipboard_owner::Attempt;
use core::prelude::v1::test;

// Refresh the native snapshot only. Neither this read nor the writer's
// completion tells the controller about the new selection.
fn cached(previous: i64, expected: ClipboardText) -> i64 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let count = NativeBridge::clipboard_change_count();
        if count != previous
            && NativeBridge::clipboard_pending().is_none()
            && NativeBridge::clipboard_read_text() == expected
            && count == NativeBridge::clipboard_change_count()
        {
            return count;
        }
        assert!(
            Instant::now() < deadline,
            "native selection never settled: {expected:?}"
        );
        std::thread::yield_now();
    }
}

fn copy(owner: &Clipboard, text: &str) -> i64 {
    let before = NativeBridge::clipboard_change_count();
    assert!(owner.write(text));
    cached(before, ClipboardText::Text(text.into()))
}

// A refresh can transiently return Busy even after the native cache filled.
// Drive ordinary polls until that decision resolves before testing a shortcut.
fn poll_copy(s: &mut Session<'_>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        s.tick();
        if !s
            .ctrl
            .read_with(s.app, |c, _| c.clipboard_controller.paste.is_unread())
        {
            return;
        }
        assert!(Instant::now() < deadline, "copy remained unread");
        std::thread::yield_now();
    }
}

// The pipe peer applies each update once, separately from returning its ACK.
// Each barrier below has either updates or presses, never both.
#[derive(Debug)]
struct Peer {
    board: String,
    writes: usize,
    acks: usize,
    pasted: Vec<String>,
}

impl Peer {
    fn drain(&mut self, s: &mut Session<'_>) {
        let mut ctrl = false;
        let mut v = false;
        let mut keys = Vec::new();
        let presses = s.observe_input(|event| {
            let InputEvent::Key { key, pressed, repeat } = *event else {
                return;
            };
            keys.push((key, pressed, repeat));
            assert!(!repeat, "repeated key: {keys:?}");
            let down = match key {
                KeyCode::ControlLeft => &mut ctrl,
                KeyCode::KeyV => {
                    assert!(ctrl, "V outside Ctrl: {keys:?}");
                    &mut v
                }
                _ => panic!("unexpected key: {keys:?}"),
            };
            assert_ne!(*down, pressed, "unbalanced key: {keys:?}");
            *down = pressed;
        });
        println!("wire keys={keys:?}");
        assert!(!ctrl && !v, "key left down: {keys:?}");
        assert!(
            presses == 0 || self.writes == s.updates.len(),
            "paste raced a write"
        );
        for (_, text, _) in &s.updates[self.writes..] {
            self.board.clone_from(text);
            self.writes += 1;
        }
        for _ in 0..presses {
            self.pasted.push(self.board.clone());
        }
    }

    fn acknowledge(&mut self, s: &mut Session<'_>) {
        let ack = ClipboardAck {
            update_id: s.updates[0].0.clone(),
            host_seq: 1,
            applied: true,
            reason: None,
        };
        let frame = WireMessage::v1(MessageBody::ClipboardAck(ack.clone()));
        shared_runtime()
            .block_on(deskpane_protocol::write_message(&mut s.peer, &frame))
            .unwrap();
        let event = s.next_event();
        assert!(
            matches!(&event, Event::ClipboardAck(id, got) if *id == s.session_id && got == &ack)
        );
        self.acks += 1;
        s.ctrl.update(s.app, |c, cx| c.handle_host_event(event, cx));
        self.drain(s);
    }
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --renewal-checks"]
fn isolated_cached_copy() {
    assert!(deskpane_iroh::loopback_only() && crate::platform::local_host::mock());
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(std::env::var_os("DESKPANE_PROFILE_DIR").is_some());
    assert_session_off();
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let mut s = Session::open(&mut app, false, true);
    let mut host = Peer {
        board: "older".into(),
        writes: 0,
        acks: 0,
        pasted: vec![],
    };
    host.drain(&mut s);
    let owner = Clipboard::open().unwrap();
    let (client, claim, grant, epoch) = s.ctrl.read_with(s.app, |c, _| {
        assert!(c.access.lease.permitted());
        assert!(matches!(
            c.clipboard_controller.images,
            crate::model::clipboard::ImageSharing::No
        ));
        (
            c.host_client.clone(),
            c.clipboard_owner.claim().unwrap().clone(),
            c.access.grant.clone().unwrap(),
            c.access.lease.generation(),
        )
    });

    // The frame exceeds pipe capacity. Keep its body unread through renewal.
    let frame = shared_runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(5), block_write(&client, &mut s.peer))
            .await
            .unwrap()
    });
    s.begun.extend_from_slice(&frame[..4]);
    copy(&owner, "A");
    poll_copy(&mut s);
    let queued = s.ctrl.read_with(s.app, |c, _| {
        c.clipboard_controller
            .pending_update_id()
            .unwrap()
            .to_owned()
    });
    let b = copy(&owner, "B");
    assert_eq!(write_progress(&client), (1, false));
    assert!(grant.is_live());
    s.ctrl.read_with(s.app, |c, _| {
        assert_eq!(
            c.clipboard_controller.pending_update_id(),
            Some(queued.as_str())
        );
    });

    // Hold only the main lock. Access::hold expires the owner's check after
    // contention and can still verify the independent intent/focus records.
    let busy = claim.hold().unwrap();
    assert!(matches!(claim.try_hold(), Attempt::Busy));
    assert!(claim.holds());
    s.shortcut();
    assert!(claim.holds());
    assert!(!grant.is_live());
    assert!(client.is_current_session(s.session_id));
    s.ctrl.read_with(s.app, |c, _| {
        assert!(Arc::ptr_eq(&claim, c.clipboard_owner.claim().unwrap()));
        assert!(c.access.lease.holds(epoch));
        assert!(c.access.grant.as_ref().unwrap().is_live());
        assert!(!c.clipboard_controller.unconfirmed());
    });
    assert_eq!(NativeBridge::clipboard_change_count(), b);
    drop(busy);
    host.drain(&mut s);
    assert_eq!((host.writes, host.acks, host.pasted.len()), (0, 0, 0));

    // Only a positive revoked read for B can pass, never a Busy timeout.
    poll_copy(&mut s);
    s.ctrl.read_with(s.app, |c, _| {
        assert_eq!(c.clipboard_controller.last_revoked_count, Some(b));
        assert!(!c.clipboard_controller.paste.is_unread());
    });
    s.shortcut();
    s.ctrl.read_with(s.app, |c, _| {
        assert_eq!(
            c.clipboard_controller.paste.outcome(),
            Some(Paste::Refuse(Undelivered::Failed))
        );
        assert!(c.input_controller.paste_waiting_since().is_none());
    });
    s.tick();
    host.drain(&mut s);
    assert!(s.updates.is_empty());
    assert_eq!(NativeBridge::clipboard_change_count(), b);
    let stale = std::mem::take(&mut host.pasted);
    println!(
        "retry updates={} host={host:?} pasted={stale:?}",
        s.updates.len()
    );

    // Run both controls even if the retry pasted the stale board.
    let c = copy(&owner, "C");
    s.shortcut();
    poll_copy(&mut s);
    host.drain(&mut s);
    assert_eq!(s.texts(), ["C"]);
    assert_ne!(s.updates[0].0, queued);
    assert_eq!((host.writes, host.acks, host.pasted.len()), (1, 0, 0));
    host.acknowledge(&mut s);
    assert_eq!(host.pasted, ["C"]);
    host.acknowledge(&mut s);
    assert_eq!(host.pasted, ["C"]);
    assert_eq!((host.writes, host.acks), (1, 2));
    println!(
        "fresh and duplicate ACK updates={} host={host:?}",
        s.updates.len()
    );

    // A genuine PNG on a text-only session should still allow ordinary paste.
    owner.write_png(&sample_png(), owner.count()).unwrap();
    cached(c, ClipboardText::None);
    poll_copy(&mut s);
    s.shortcut();
    host.drain(&mut s);
    assert_eq!(s.texts(), ["C"]);
    assert_eq!(host.pasted, ["C", "C"]);
    println!("PNG updates={} host={host:?}", s.updates.len());
    assert!(
        stale.is_empty(),
        "retry pasted stale Host content: {stale:?}"
    );
}
