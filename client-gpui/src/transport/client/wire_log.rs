//! What really went over the network, in order, for tests that must know when a
//! key left compared with an answer of the Host. It keeps no copied text.
use deskpane_protocol::{InputEvent, KeyCode, MessageBody};
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq)]
pub enum Wire {
    /// This side sent a copy with this id.
    Copy(String),
    /// The Host answered whether it wrote the copy.
    Answer(String, bool),
    Key(KeyCode, bool),
}

static LOG: Mutex<Vec<Wire>> = Mutex::new(Vec::new());

/// Call after writing or reading a message.
pub fn note(body: &MessageBody) {
    let entry = match body {
        MessageBody::ClipboardUpdate(copy) if copy.host_seq.is_none() => Wire::Copy(copy.update_id.clone()),
        MessageBody::ClipboardAck(ack) => Wire::Answer(ack.update_id.clone(), ack.applied),
        MessageBody::InputEvent(input) => match input.event {
            InputEvent::Key { key, pressed, .. } => Wire::Key(key, pressed),
            _ => return,
        },
        _ => return,
    };
    LOG.lock().unwrap().push(entry);
}

/// Everything since the last call.
#[cfg(target_os = "macos")]
pub fn take() -> Vec<Wire> {
    std::mem::take(&mut LOG.lock().unwrap())
}
