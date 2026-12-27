//! JSON escapes can double the size of text that is itself within its limit.
//! Such a copy must never reach the wire, where it would end the session.
use super::shutdown::{Pipe, connect, text_grant};
use super::*;
use crate::bridge::ClipboardText;
use crate::model::{clipboard::{ClipboardSyncController, TextTooLarge}, paste::{Paste, Undelivered}};
use deskpane_protocol::{
    ClipboardAck, InputEvent, InputEventMessage, KeyCode, MAX_CLIPBOARD_TEXT_BYTES, MAX_FRAME_BYTES,
};

/// Text that makes the finished message exactly `size` bytes long.
fn text_for(size: usize) -> String {
    let envelope = serde_json::to_vec(&WireMessage::v1(MessageBody::ClipboardUpdate(
        ClipboardUpdate {
            update_id: uuid::Uuid::nil().to_string(),
            source_device_id: "client".into(),
            host_seq: None,
            text: String::new(),
        },
    )))
    .unwrap();
    let left = size - envelope.len();
    let text = "\u{1}".repeat(left / 6) + &"x".repeat(left % 6);
    assert!(text.len() < MAX_CLIPBOARD_TEXT_BYTES);
    text
}

fn key(seq: u64) -> WireMessage {
    WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        seq,
        InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false },
    )))
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), work).await.unwrap()
}

/// The hard limit stays. This is what the check before sending prevents.
#[tokio::test]
async fn a_frame_over_the_limit_ends_the_session() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let (tx, peers) = async_channel::unbounded();
    let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
    let _peer = within(connect(&client, &peers, "host", true)).await;
    let grant = within(text_grant(&client)).await;
    client.send_clipboard_text(&grant, WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: uuid::Uuid::nil().to_string(),
        source_device_id: "client".into(),
        host_seq: None,
        text: text_for(MAX_FRAME_BYTES + 1),
    })));
    within(async {
        while !matches!(events.recv().await.unwrap(), HostClientEvent::Disconnected { .. }) {}
    })
    .await;
}

#[tokio::test]
async fn an_oversize_copy_is_refused_and_the_session_goes_on() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let (tx, peers) = async_channel::unbounded();
    let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
    let mut peer = within(connect(&client, &peers, "host", true)).await;
    let mut clip = ClipboardSyncController::new("client".into(), 0);
    clip.set_session_connected(true, true, 0);
    let grant = within(text_grant(&client)).await;
    let send = |copy: Option<Result<WireMessage, TextTooLarge>>| {
        assert!(client.send_clipboard_text(&grant, copy.unwrap().unwrap()));
    };
    let mut received = async || within(read_message(&mut peer)).await.unwrap().unwrap().body;

    // Exactly at the limit still goes out.
    let largest = text_for(MAX_FRAME_BYTES);
    send(clip.poll_local_change(1, || ClipboardText::Text(largest.clone())));
    let MessageBody::ClipboardUpdate(first) = received().await else { panic!() };
    assert_eq!(first.text, largest);

    // One byte more is refused while the first is still unconfirmed.
    assert!(clip.poll_local_change(2, || ClipboardText::Text(text_for(MAX_FRAME_BYTES + 1))).unwrap().is_err());
    let refused = Paste::Refuse(Undelivered::TooLarge);
    assert_eq!(clip.paste.paste(0), refused);
    client.send(key(1));
    assert!(matches!(received().await, MessageBody::InputEvent(e) if e.seq == 1));

    // The late confirmation belongs to the first update alone.
    clip.handle_host_ack(&ClipboardAck {
        update_id: first.update_id,
        host_seq: 1,
        applied: true,
        reason: None,
    });
    assert!(clip.last_synced_at.is_some() && clip.last_confirmed_host_seq == 1);
    assert_eq!(clip.paste.paste(0), refused);

    send(clip.poll_local_change(3, || ClipboardText::Text("next".into())));
    let MessageBody::ClipboardUpdate(next) = received().await else { panic!() };
    assert_eq!(next.text, "next");
    assert_eq!(clip.paste.paste(0), Paste::Wait);
    let ack = ClipboardAck { update_id: next.update_id, host_seq: 2, applied: true, reason: None };
    clip.handle_host_ack(&ack);
    assert_eq!(clip.paste.outcome(), Some(Paste::Now));
    client.send(key(2));
    assert!(matches!(received().await, MessageBody::InputEvent(e) if e.seq == 2));
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, HostClientEvent::Disconnected { .. }));
    }
}
