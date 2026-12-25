use super::*;
use crate::linux::clipboard::{Clipboard, TextRead};
use std::time::Duration;

// Exercise the actual INCR deletion handshake, including a split UTF-8
// codepoint and a sender that announces only a lower bound.
#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh"]
fn isolated_x11_incremental() {
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    let mut owner = connect(true).unwrap();
    let a = owner.atoms;
    let reader = Clipboard::open().unwrap();
    let text = "🦀".repeat(LIMIT / 4);
    let bytes = text.as_bytes();
    for (announced, extra) in [(0, false), (0, true), (LIMIT + 1, true)] {
        let before = reader.count();
        owner.write("chunked".into()).unwrap();
        let mut chunks = [
            &bytes[..3],
            &bytes[3..],
            if extra { &b"x"[..] } else { &[] },
        ]
        .into_iter();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut requestor = NONE;
        while reader.count() == before {
            assert!(Instant::now() < deadline, "INCR did not complete");
            while let Some(event) = owner.conn.poll_for_event().unwrap() {
                match event {
                    Event::SelectionRequest(e) if e.target == a.TARGETS => owner.serve(e).unwrap(),
                    Event::SelectionRequest(e) => {
                        assert_eq!(e.target, a.UTF8_STRING);
                        requestor = e.requestor;
                        owner
                            .conn
                            .change_window_attributes(
                                requestor,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            )
                            .unwrap();
                        owner
                            .conn
                            .change_property32(
                                PropMode::REPLACE,
                                requestor,
                                e.property,
                                a.INCR,
                                &[announced as u32],
                            )
                            .unwrap();
                        owner
                            .conn
                            .send_event(
                                false,
                                requestor,
                                EventMask::NO_EVENT,
                                SelectionNotifyEvent {
                                    response_type: SELECTION_NOTIFY_EVENT,
                                    sequence: 0,
                                    time: e.time,
                                    requestor,
                                    selection: e.selection,
                                    target: e.target,
                                    property: e.property,
                                },
                            )
                            .unwrap();
                    }
                    Event::PropertyNotify(e)
                        if e.window == requestor
                            && e.atom == a.DESKPANE_TEXT
                            && e.state == Property::DELETE
                            && announced <= LIMIT =>
                    {
                        if let Some(chunk) = chunks.next() {
                            assert_eq!(reader.read_text(), TextRead::Busy);
                            assert_eq!(reader.count(), before);
                            owner
                                .conn
                                .change_property8(
                                    PropMode::REPLACE,
                                    requestor,
                                    e.atom,
                                    a.UTF8_STRING,
                                    chunk,
                                )
                                .unwrap();
                        }
                    }
                    _ => (),
                }
            }
            owner.conn.flush().unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        if extra {
            assert_eq!(reader.read_text(), TextRead::TooLarge);
        } else {
            assert_eq!(reader.read_text(), TextRead::Text(text.clone()));
        }
        let settled = reader.count();
        if before != 0 {
            assert_eq!(settled, before + 1);
        }
        assert_eq!(reader.read_text() == TextRead::TooLarge, extra);
        assert_eq!(reader.count(), settled);
    }
}
