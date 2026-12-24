//! The Host ends control while the UI still acts on the old state. Whatever
//! the UI sends then must not leave, not even after control has returned.
use super::shutdown::{Pipe, connect, text_grant};
use super::*;
use tokio::io::{AsyncReadExt, DuplexStream};

fn text(id: &str) -> WireMessage {
    WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: id.into(),
        source_device_id: "client".into(),
        host_seq: None,
        text: id.into(),
    }))
}

fn ack(id: &str, size: usize) -> WireMessage {
    WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
        update_id: id.into(),
        host_seq: 0,
        applied: true,
        reason: Some("x".repeat(size)),
    }))
}

fn control(active: bool, reason: &str) -> WireMessage {
    WireMessage::v1(MessageBody::ControlState(WireControlState { active, reason: reason.into() }))
}

struct Link {
    client: HostSessionClient,
    peer: DuplexStream,
    events: Receiver<HostClientEvent>,
}

impl Link {
    async fn new() -> Self {
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let peer = connect(&client, &peers, "host", true).await;
        Self { client, peer, events }
    }

    /// The network loop has handled it. Nothing else has.
    async fn host_says(&mut self, active: bool, reason: &str) {
        write_message(&mut self.peer, &control(active, reason)).await.unwrap();
        while !matches!(
            self.events.recv().await.unwrap(),
            HostClientEvent::ControlStateChanged(state) if state.active == active
        ) {}
    }

    /// The texts that left, up to now.
    async fn texts(&mut self) -> Vec<String> {
        self.client.send(ack("marker", 0));
        let mut texts = Vec::new();
        loop {
            match read_message(&mut self.peer).await.unwrap().unwrap().body {
                MessageBody::ClipboardUpdate(update) => texts.push(update.text),
                MessageBody::ClipboardAck(ack) if ack.update_id == "marker" => return texts,
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn text_from_before_the_host_ended_control_never_leaves() {
    tokio::time::timeout(Duration::from_secs(20), async {
        for reason in ["paused", "display_changed"] {
            let mut link = Link::new().await;
            let old = text_grant(&link.client).await;
            assert!(link.client.send_clipboard_text(&old, text("first")));
            assert_eq!(link.texts().await, ["first"]);

            link.host_says(false, reason).await;
            assert!(!old.is_live());
            assert!(!link.client.send_clipboard_text(&old, text("late")));
            link.client.send(text("without a grant"));
            assert!(link.client.grant_clipboard_text().is_none(), "nothing to grant yet");
            assert_eq!(link.texts().await, [""; 0]);

            // The Host waits for this side to confirm control of new displays.
            if reason == "display_changed" {
                link.client.send(control(false, "signal_lost"));
                assert!(link.client.grant_clipboard_text().is_none());
                link.client.send(control(true, "ready"));
            } else {
                link.client.send(control(true, "ready"));
                assert!(link.client.grant_clipboard_text().is_none(), "only the Host can return it");
                link.host_says(true, "resumed").await;
            }
            assert!(!link.client.send_clipboard_text(&old, text("later")));
            let new = link.client.grant_clipboard_text().unwrap();
            assert!(!link.client.send_clipboard_text(&old, text("latest")));
            assert!(link.client.send_clipboard_text(&new, text("new")));
            assert_eq!(link.texts().await, ["new"]);
            assert!(new.is_live() && !old.is_live());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn queued_text_does_not_outlive_its_grant() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut link = Link::new().await;
        let old = text_grant(&link.client).await;
        // A long message fills the pipe, so the text waits behind it.
        link.client.send(ack("long", 8000));
        let mut first = [0];
        link.peer.read_exact(&mut first).await.unwrap();
        assert!(link.client.send_clipboard_text(&old, text("queued")));
        assert!(link.client.withdraw_clipboard_text());
        assert!(!link.client.withdraw_clipboard_text(), "said once");
        let new = link.client.grant_clipboard_text().unwrap();
        assert!(link.client.send_clipboard_text(&new, text("new")));
        let mut peer = (&first[..]).chain(&mut link.peer);
        let MessageBody::ClipboardAck(long) = read_message(&mut peer).await.unwrap().unwrap().body
        else {
            panic!()
        };
        assert_eq!(long.update_id, "long");
        assert_eq!(link.texts().await, ["new"]);

        // Another session does not honor it either.
        link.client.disconnect();
        assert!(!new.is_live());
        assert!(link.client.grant_clipboard_text().is_none());
    })
    .await
    .unwrap();
}

/// Even text that somehow stayed in the queue does not get past its end.
#[test]
fn taking_from_the_queue_checks_the_grant() {
    let mut out = DesktopOutbound { host_control: true, ..Default::default() };
    let grant = out.grant_text().unwrap();
    assert!(out.push_text(&grant, text("queued")));
    out.text_grant = None;
    assert_eq!(out.pop(), None);
    assert!(out.text_withdrawn);
}
