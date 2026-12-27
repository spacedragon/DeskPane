#![cfg(target_os = "linux")]

use deskpane_gpui::{
    bridge::{ClipboardAccess, ClipboardText, NativeBridge},
    model::{
        clipboard::{ClipboardLease, ClipboardSyncController, LocalClipboard, TextTooLarge},
        input::InputSessionController,
        paste::{self, Paste, Settled, Undelivered},
    },
};
use deskpane_host::linux::clipboard::{Clipboard, TextRead};
use deskpane_protocol::{ClipboardAck, ClipboardUpdate, KeyCode, MessageBody, WireMessage};
use std::time::{Duration, Instant};

// Forward every read to the real bridge. The trace records only what the
// production polling and settlement functions themselves asked for.
#[derive(Default)]
struct Desktop {
    pending: Option<i64>,
    count: Option<i64>,
}

impl LocalClipboard for Desktop {
    fn pending(&mut self) -> Option<i64> {
        self.pending = NativeBridge::clipboard_pending();
        self.pending
    }
    fn change_count(&mut self) -> i64 {
        let count = NativeBridge::clipboard_change_count();
        self.count = Some(count);
        count
    }
    fn read_text(&mut self) -> ClipboardText {
        NativeBridge::clipboard_read_text()
    }
}

fn poll(sync: &mut ClipboardSyncController) -> Option<Result<WireMessage, TextTooLarge>> {
    sync.poll(&mut Desktop::default()).map(text_news)
}

fn text_news(news: deskpane_gpui::model::clipboard::News) -> Result<WireMessage, TextTooLarge> {
    let deskpane_gpui::model::clipboard::News::Text(text) = news else {
        panic!("unexpected image")
    };
    text
}

fn oversized_local_copy() -> String {
    "🦀".repeat(deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES / 4) + "x"
}

fn wait_for_copy(clipboard: &Clipboard, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while clipboard.read().as_deref() != Some(expected) {
        assert!(Instant::now() < deadline, "clipboard transfer timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --client"]
fn isolated_client_access() {
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(NativeBridge::clipboard_supported());
    assert_eq!(
        NativeBridge::clipboard_image_supported(),
        NativeBridge::clipboard_supported()
    );
    let peer = Clipboard::open().unwrap();
    assert!(peer.write("private baseline"));

    let mut lease = ClipboardLease::default();
    let mut access = |sync: &mut ClipboardSyncController, permitted, focused| {
        let granted_before = lease.permitted();
        let generation = lease.generation();
        if let Some(next) = lease.update(permitted, focused) {
            NativeBridge::clipboard_set_access(next);
            NativeBridge::clipboard_set_access(next);
            if !granted_before {
                sync.rebaseline(NativeBridge::clipboard_change_count());
            }
            if granted_before {
                assert_eq!(lease.holds(generation), permitted);
            }
        }
    };
    let count = NativeBridge::clipboard_change_count;
    let read = NativeBridge::clipboard_read_text;
    let write = |text: &str| NativeBridge::clipboard_write_string(text).then(count);
    let mut sync = ClipboardSyncController::new("fixture".into(), count());
    assert!(!NativeBridge::clipboard_write_string("off"));
    access(&mut sync, true, true);
    sync.set_session_connected(true, true, count());
    assert_eq!(read(), ClipboardText::None);
    assert_eq!(poll(&mut sync), None);
    let remote = ClipboardUpdate {
        source_device_id: "host".into(),
        update_id: "fixture".into(),
        host_seq: Some(1),
        text: "remote 🦀".into(),
    };
    access(&mut sync, true, false);
    assert_eq!(sync.handle_remote_update(&remote, write), None);
    assert_eq!(sync.last_confirmed_host_seq, 0);
    let before = count();
    assert!(peer.write("while blurred 😀"));
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(before, count());
    assert_eq!(read(), ClipboardText::Busy);
    access(&mut sync, true, true);
    // The controller checks this synchronously before forwarding Ctrl+V.
    let Some(MessageBody::ClipboardUpdate(copy)) = poll(&mut sync).map(|m| m.unwrap().body) else {
        panic!("missing copy on refocus")
    };
    assert_eq!(copy.text, "while blurred 😀");
    assert_eq!(poll(&mut sync), None);
    assert_eq!(NativeBridge::local_clipboard_read_string(), None);
    assert!(!NativeBridge::local_clipboard_write_string("local action"));
    assert!(sync.handle_remote_update(&remote, write).is_some());
    wait_for_copy(&peer, &remote.text);
    assert_eq!(poll(&mut sync), None);

    access(&mut sync, true, false);
    access(&mut sync, true, true);
    assert_eq!(poll(&mut sync), None);
    access(&mut sync, true, false);
    assert!(peer.write("old grant"));
    access(&mut sync, false, false);
    assert!(peer.write("private during withdrawal"));
    access(&mut sync, true, false);
    access(&mut sync, true, true);
    assert_eq!(read(), ClipboardText::None);
    assert_eq!(poll(&mut sync), None);
    assert!(peer.write("fresh grant"));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !matches!(read(), ClipboardText::Text(_)) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(read(), ClipboardText::Text("fresh grant".into()));
    assert!(matches!(poll(&mut sync), Some(Ok(_))));
    access(&mut sync, false, true);
    assert!(peer.write("private while viewing"));
    assert!(
        sync.handle_remote_update(
            &ClipboardUpdate {
                host_seq: Some(2),
                ..remote
            },
            write
        )
        .is_none()
    );
    assert_eq!(sync.last_confirmed_host_seq, 1);
    access(&mut sync, true, true);
    assert_eq!(poll(&mut sync), None);
    assert_eq!(read(), ClipboardText::None);
    NativeBridge::clipboard_set_access(ClipboardAccess::Off);
    assert_eq!(read(), ClipboardText::None);
    assert!(!NativeBridge::clipboard_write_string("disconnected"));
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --client"]
fn isolated_client_local_actions() {
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    let platform = gpui_linux::current_platform(false);
    let app = platform.clone();
    platform.run(Box::new(move || {
        let peer = Clipboard::open().unwrap();
        assert!(peer.write("terminal input 🦀"));
        assert!(!NativeBridge::clipboard_write_string("off"));
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            // A connection without a focused window has no input serial.
            assert!(!NativeBridge::local_clipboard_write_string("no serial"));
            assert_eq!(NativeBridge::local_clipboard_read_string(), None);
        } else {
            assert_eq!(
                NativeBridge::local_clipboard_read_string().as_deref(),
                Some("terminal input 🦀")
            );
            assert!(NativeBridge::local_clipboard_write_string("测试地址 🦀"));
            wait_for_copy(&peer, "测试地址 🦀");
            assert_eq!(
                NativeBridge::local_clipboard_read_string().as_deref(),
                Some("测试地址 🦀")
            );
            let text = oversized_local_copy();
            assert!(NativeBridge::local_clipboard_write_string(&text));
            let deadline = Instant::now() + Duration::from_secs(2);
            while peer.read_text() != TextRead::TooLarge {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(NativeBridge::local_clipboard_read_string(), Some(text));
            assert_eq!(peer.read(), None);
        }
        NativeBridge::clipboard_set_access(ClipboardAccess::Active);
        assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::None);
        NativeBridge::clipboard_set_access(ClipboardAccess::Off);
        app.foreground_executor()
            .spawn(async move { app.quit() })
            .detach();
    }));
}

#[test]
#[ignore = "requires a private nested compositor with synthetic input"]
fn isolated_focused_local_copy() {
    use gpui::{
        AppContext, Context, InteractiveElement, IntoElement, MouseButton, Render, Styled, Window,
        WindowOptions, div,
    };
    use std::{cell::Cell, rc::Rc};
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    struct Fixture {
        peer: Clipboard,
        ready: std::path::PathBuf,
        completed: Rc<Cell<bool>>,
    }
    impl Render for Fixture {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .on_mouse_move(cx.listener(|this, _, _, _| {
                    std::fs::write(&this.ready, []).unwrap();
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        assert_eq!(
                            NativeBridge::local_clipboard_read_string().as_deref(),
                            Some("terminal input 中文 🦀")
                        );
                        assert!(!NativeBridge::clipboard_write_string("no session"));
                        let mut observed = this.peer.subscribe();
                        assert!(NativeBridge::local_clipboard_write_string("测试地址 🦀"));
                        let completed = this.completed.clone();
                        cx.spawn(async move |this, cx| {
                            assert_eq!(observed.recv().await.unwrap(), "测试地址 🦀");
                            assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::None);
                            // A local terminal may copy more than desktop sync accepts.
                            let text = oversized_local_copy();
                            assert!(NativeBridge::local_clipboard_write_string(&text));
                            let deadline = Instant::now() + Duration::from_secs(2);
                            loop {
                                cx.background_executor()
                                    .timer(Duration::from_millis(5))
                                    .await;
                                let state =
                                    this.update(cx, |this, _| this.peer.read_text()).unwrap();
                                if state == TextRead::TooLarge {
                                    break;
                                }
                                assert!(Instant::now() < deadline);
                            }
                            assert_eq!(NativeBridge::local_clipboard_read_string(), Some(text));
                            assert!(observed.try_recv().is_err());
                            completed.set(true);
                            cx.update(|cx| cx.quit());
                        })
                        .detach();
                    }),
                )
        }
    }
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let finished = Rc::new(Cell::new(false));
    let completed = finished.clone();
    gpui_kit::application().run(move |cx| {
        let peer = Clipboard::open().unwrap();
        assert!(peer.write("terminal input 中文 🦀"));
        let opening = cx.open_window(WindowOptions::default(), move |_, cx| {
            cx.new(|_| Fixture {
                peer,
                completed,
                ready: home.join("ready"),
            })
        });
        cx.spawn(async move |_| {
            opening.await.unwrap();
        })
        .detach();
    });
    assert!(finished.get());
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --client"]
fn isolated_client_escaped_frame() {
    use deskpane_protocol::{MAX_FRAME_BYTES, decode_frame, encode_frame};
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    let peer = Clipboard::open().unwrap();
    NativeBridge::clipboard_set_access(ClipboardAccess::Active);
    let mut sync = ClipboardSyncController::new("fixture".into(), 0);
    sync.set_session_connected(true, true, NativeBridge::clipboard_change_count());
    let copy = |text: &str| {
        let before = NativeBridge::clipboard_change_count();
        assert!(peer.write(text));
        let deadline = Instant::now() + Duration::from_secs(2);
        while NativeBridge::clipboard_change_count() == before {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            NativeBridge::clipboard_read_text(),
            ClipboardText::Text(text.into())
        );
    };

    // Keep both native texts within the byte limit. Only the escaped JSON
    // goes over, by one byte, when the final ASCII character is added.
    let envelope = WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        source_device_id: "fixture".into(),
        update_id: uuid::Uuid::nil().to_string(),
        host_seq: None,
        text: String::new(),
    }));
    let left = MAX_FRAME_BYTES - serde_json::to_vec(&envelope).unwrap().len();
    let text = "\u{1}".repeat(left / 6) + &"a".repeat(left % 6);
    copy(&text);
    let frame = encode_frame(&poll(&mut sync).unwrap().unwrap()).unwrap();
    assert_eq!(frame.len() - 4, 131_072);
    let MessageBody::ClipboardUpdate(first) = decode_frame(&frame).unwrap().body else {
        panic!("missing clipboard frame");
    };
    assert_eq!(first.text, text);
    copy(&(text + "b"));
    assert_eq!(poll(&mut sync), Some(Err(TextTooLarge)));

    let mut input = InputSessionController::native();
    input.set_host_state(true, true);
    input.set_window_focused(true);
    input.set_video_signal_active(true);
    input.set_user_control_enabled(true);
    assert!(
        !input
            .handle_key(KeyCode::ControlLeft, true, false)
            .0
            .is_empty()
    );
    for attempt in 0..2 {
        if attempt == 1 {
            sync.handle_host_ack(&ClipboardAck {
                update_id: first.update_id.clone(),
                host_seq: 1,
                applied: true,
                reason: None,
            });
            assert_eq!(sync.last_confirmed_host_seq, 1);
        }
        let (mut keys, paste) = input.handle_key(KeyCode::KeyV, true, false);
        assert!(paste && poll(&mut sync).is_none());
        assert_eq!(sync.paste.paste(0), Paste::Refuse(Undelivered::TooLarge));
        input.withhold_paste(&mut keys, false);
        assert!(keys.is_empty());
        assert!(input.handle_key(KeyCode::KeyV, true, true).0.is_empty());
        assert!(input.handle_key(KeyCode::KeyV, false, false).0.is_empty());
    }
    assert!(input.is_forwarding_active());
    copy("next 有效 🦀");
    let MessageBody::ClipboardUpdate(next) = poll(&mut sync).unwrap().unwrap().body else {
        panic!("missing copy after rejection");
    };
    assert_eq!(next.text, "next 有效 🦀");
    assert_eq!(sync.last_confirmed_host_seq, 1);
    assert_eq!(sync.paste.paste(0), Paste::Wait);
    sync.handle_host_ack(&ack(&next, true));
    assert_eq!(sync.paste.outcome(), Some(Paste::Now));
    NativeBridge::clipboard_set_access(ClipboardAccess::Off);
}

fn ack(update: &ClipboardUpdate, applied: bool) -> ClipboardAck {
    ClipboardAck {
        update_id: update.update_id.clone(),
        host_seq: 2,
        applied,
        reason: None,
    }
}

#[path = "linux_clipboard/pending.rs"]
mod pending;
