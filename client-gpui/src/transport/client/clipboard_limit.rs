//! JSON escapes can double the size of text that is itself within its limit.
//! Such a copy must never reach the wire, where it would end the session.
use super::shutdown::{Pipe, connect};
use super::*;
use crate::model::clipboard::ClipboardSyncController;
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
    let (tx, peers) = async_channel::unbounded();
    let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
    let _peer = within(connect(&client, &peers, "host", true)).await;
    client.send(WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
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
    let (tx, peers) = async_channel::unbounded();
    let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
    let mut peer = within(connect(&client, &peers, "host", true)).await;
    let mut clip = ClipboardSyncController::new("client".into(), 0);
    clip.set_session_connected(true, true, 0);
    let mut received = async || within(read_message(&mut peer)).await.unwrap().unwrap().body;

    // Exactly at the limit still goes out.
    let largest = text_for(MAX_FRAME_BYTES);
    client.send(clip.poll_local_change(1, || Some(largest.clone())).unwrap().unwrap());
    let MessageBody::ClipboardUpdate(first) = received().await else { panic!() };
    assert_eq!(first.text, largest);

    // One byte more is refused while the first is still unconfirmed.
    assert!(clip.poll_local_change(2, || Some(text_for(MAX_FRAME_BYTES + 1))).unwrap().is_err());
    assert!(clip.paste_blocked());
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
    assert!(clip.paste_blocked());

    client.send(clip.poll_local_change(3, || Some("next".into())).unwrap().unwrap());
    assert!(matches!(received().await, MessageBody::ClipboardUpdate(u) if u.text == "next"));
    assert!(!clip.paste_blocked());
    client.send(key(2));
    assert!(matches!(received().await, MessageBody::InputEvent(e) if e.seq == 2));
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, HostClientEvent::Disconnected { .. }));
    }
}

#[tokio::test]
async fn a_paste_never_overtakes_its_text() {
    let (tx, peers) = async_channel::unbounded();
    let (client, _events) = HostSessionClient::new(Arc::new(Pipe(tx)));
    let mut peer = within(connect(&client, &peers, "host", true)).await;
    // Larger than the pipe, so everything after it waits in the queue.
    client.send(WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: "flight".into(),
        source_device_id: "client".into(),
        host_seq: None,
        text: "x".repeat(4096),
    })));
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.send(key(1));
    client.send(WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: "paste".into(),
        source_device_id: "client".into(),
        host_seq: None,
        text: "new".into(),
    })));
    client.send_paste(vec![key(2)]);
    let mut order = Vec::new();
    for _ in 0..4 {
        order.push(match within(read_message(&mut peer)).await.unwrap().unwrap().body {
            MessageBody::ClipboardUpdate(u) => u.update_id,
            MessageBody::InputEvent(e) => e.seq.to_string(),
            other => panic!("{other:?}"),
        });
    }
    assert_eq!(order, ["flight", "1", "paste", "2"]);
}
