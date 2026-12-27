//! What really went over the network, in order, for tests that must know when a
//! key left compared with an answer of the Host. It keeps the names of synthetic
//! copies (`DP-…`), but no text.
use deskpane_protocol::{InputEvent, KeyCode, MessageBody};
use std::{sync::{Mutex, atomic::{AtomicUsize, Ordering::SeqCst}}, time::Instant};

#[derive(Clone, Debug, PartialEq)]
pub enum Wire {
    /// This side sent a copy.
    Copy { name: String, id: String },
    /// The Host answered whether it wrote the copy.
    Answer { id: String, applied: bool, reason: Option<String> },
    /// The Host sent a copy.
    HostCopy { name: String, id: String },
    /// This side answered whether it wrote the copy.
    Answered { id: String, applied: bool },
    #[cfg(windows)]
    ImageAnswered { id: String, stage: deskpane_protocol::ClipboardImageStage },
    Key(KeyCode, bool),
    /// Why the connection ended.
    End(String),
}

static LOG: Mutex<Vec<(Instant, Wire)>> = Mutex::new(Vec::new());
/// Images that this side offered.
static OFFERS: AtomicUsize = AtomicUsize::new(0);
/// Images that the Host offered.
static HOST_OFFERS: AtomicUsize = AtomicUsize::new(0);

fn name(text: &str) -> String {
    let name: String = text.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    if name.starts_with("DP-") { name.trim_end_matches('-').into() } else { "other".into() }
}

/// Call after writing (`sent`) or reading a message.
pub fn note(sent: bool, body: &MessageBody) {
    if matches!(body, MessageBody::ClipboardImageOffer(_)) {
        if sent { &OFFERS } else { &HOST_OFFERS }.fetch_add(1, SeqCst);
    }
    push(match body {
        MessageBody::ClipboardUpdate(copy) => {
            let (name, id) = (name(&copy.text), copy.update_id.clone());
            if sent { Wire::Copy { name, id } } else { Wire::HostCopy { name, id } }
        }
        MessageBody::ClipboardAck(ack) => {
            let (id, applied) = (ack.update_id.clone(), ack.applied);
            if sent { Wire::Answered { id, applied } } else { Wire::Answer { id, applied, reason: ack.reason.clone() } }
        }
        #[cfg(windows)]
        MessageBody::ClipboardImageAck(ack) if sent => {
            Wire::ImageAnswered { id: ack.update_id.clone(), stage: ack.stage }
        }
        MessageBody::InputEvent(input) => match input.event {
            InputEvent::Key { key, pressed, .. } => Wire::Key(key, pressed),
            _ => return,
        },
        _ => return,
    });
}

pub fn push(entry: Wire) {
    LOG.lock().unwrap().push((Instant::now(), entry));
}

pub fn image_offers() -> usize {
    OFFERS.load(SeqCst)
}

#[cfg(deskpane_isolated_tests)]
pub fn host_image_offers() -> usize {
    HOST_OFFERS.load(SeqCst)
}

/// Everything after the first `skip` entries.
pub fn since(skip: usize) -> Vec<(Instant, Wire)> {
    LOG.lock().unwrap().iter().skip(skip).cloned().collect()
}
