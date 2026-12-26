use super::*;
use deskpane_protocol::{ClipboardToggle, ClipboardUpdate};

impl Visit {
    async fn toggle(&mut self, enabled: bool) {
        self.send(MessageBody::ClipboardToggle(ClipboardToggle { enabled })).await;
    }

    async fn copy(&mut self, id: &str) {
        self.send(MessageBody::ClipboardUpdate(ClipboardUpdate {
            source_device_id: "visitor".into(),
            update_id: id.into(),
            host_seq: None,
            text: id.into(),
        })).await;
    }

    async fn through_pong(&mut self) -> Vec<(String, bool)> {
        self.send(MessageBody::Ping(deskpane_protocol::Ping { seq: 73, sent_at_ms: 0 })).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut answers = Vec::new();
            loop {
                match read_message(&mut self.stream).await.unwrap().unwrap().body {
                    MessageBody::ClipboardAck(a) => answers.push((a.update_id, a.applied)),
                    MessageBody::Pong(p) if p.seq == 73 => return answers,
                    _ => (),
                }
            }
        }).await.unwrap()
    }
}

#[tokio::test]
async fn seventeen_copies_do_not_disconnect_a_busy_session() {
    let desktop = Arc::new(MockDesktopBackend::default());
    let (mut visit, _) = Visit::on_board(Capabilities::default(), false, true, None, desktop.clone()).await;
    let stall = visit.runtime.store.stall_next_save();
    visit.toggle(true).await;
    let resume = stall.await.unwrap();
    for n in 0..17 {
        visit.copy(&n.to_string()).await;
    }
    visit.send(MessageBody::InputEvent(InputEventMessage::display(1, InputEvent::Key {
        key: KeyCode::KeyA, pressed: true, repeat: false,
    }))).await;
    let overflow = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let MessageBody::ClipboardAck(a) = read_message(&mut visit.stream).await.unwrap().unwrap().body {
                break a;
            }
        }
    }).await.unwrap();
    assert_eq!(overflow.update_id, "16");
    assert!(!overflow.applied);
    assert_eq!(overflow.reason.as_deref(), Some("write_failed"));
    let mut answers = vec![(overflow.update_id, overflow.applied)];
    answers.extend(visit.through_pong().await);
    assert_eq!(desktop.recorded_inputs().len(), 1);
    visit.toggle(false).await;
    answers.extend(visit.through_pong().await);
    assert_eq!(answers.len(), 17);
    assert!(answers.iter().all(|(_, applied)| !applied));
    drop(resume);
    visit.runtime.refresh_state().await.unwrap();
    assert!(!visit.runtime.store.load_state().unwrap().paired_clients[0].clipboard_enabled);
    assert_eq!(desktop.get_clipboard_text().unwrap(), None);
}

#[tokio::test]
async fn a_full_save_queue_cannot_block_a_withdrawal() {
    let (mut visit, _) = Visit::open(Capabilities::default(), false, true).await;
    let stall = visit.runtime.store.stall_next_save();
    visit.toggle(true).await;
    let resume = stall.await.unwrap();
    for n in 0..31 {
        visit.send(MessageBody::SelectDisplay(SelectDisplay {
            display_id: if n % 2 == 0 { "DISPLAY2" } else { "DISPLAY1" }.into(),
        })).await;
    }
    visit.toggle(false).await;
    visit.through_pong().await;
    assert!(!visit.runtime.state.lock().await.paired_clients[0].clipboard_enabled);
    drop(resume);
    visit.runtime.refresh_state().await.unwrap();
    visit.through_pong().await;
    let saved = visit.runtime.store.read_state().unwrap();
    assert!(!saved.paired_clients[0].clipboard_enabled);
    assert_eq!(saved.selected_display_id.as_deref(), Some("DISPLAY2"));
}

#[tokio::test]
async fn old_copies_cannot_cross_a_control_handoff() {
    let (mut visit, _) = Visit::open(Capabilities::default(), false, true).await;
    let stall = visit.runtime.store.stall_next_save();
    visit.toggle(true).await;
    let resume = stall.await.unwrap();
    visit.copy("old").await;
    visit.mode(false).await;
    visit.mode(true).await;
    let mut answers = visit.through_pong().await;
    drop(resume);
    visit.runtime.refresh_state().await.unwrap();
    visit.copy("new").await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while answers.len() < 2 {
            if let MessageBody::ClipboardAck(a) = read_message(&mut visit.stream).await.unwrap().unwrap().body {
                answers.push((a.update_id, a.applied));
            }
        }
    }).await.unwrap();
    assert_eq!(answers, [("old".into(), false), ("new".into(), true)]);
    assert_eq!(visit.runtime.desktop.get_clipboard_text().unwrap().as_deref(), Some("new"));
}


#[tokio::test]
async fn a_new_clipboard_grant_never_replays_old_text() {
    let (mut visit, _) = Visit::open(Capabilities::default(), false, true).await;
    let stall = visit.runtime.store.stall_next_save();
    visit.toggle(true).await;
    let resume = stall.await.unwrap();
    visit.copy("before").await;
    visit.toggle(false).await;
    visit.toggle(true).await;
    assert_eq!(visit.through_pong().await, [("before".into(), false)]);
    drop(resume);
    visit.runtime.refresh_state().await.unwrap();
    assert!(visit.runtime.store.read_state().unwrap().paired_clients[0].clipboard_enabled);
    assert_eq!(visit.runtime.desktop.get_clipboard_text().unwrap(), None);
}
