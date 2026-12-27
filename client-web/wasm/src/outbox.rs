//! Control messages waiting for the network.
use std::collections::VecDeque;

use deskpane_protocol::{InputEvent, MessageBody, WireMessage};

/// More than this only piles up when nothing gets through any more.
const MAX_QUEUED: usize = 512;

#[derive(Default)]
pub struct Outbox(VecDeque<WireMessage>);

fn moves(msg: &WireMessage) -> bool {
    matches!(&msg.body, MessageBody::InputEvent(ev) if matches!(ev.event, InputEvent::MouseMoveAbs { .. }))
}

impl Outbox {
    /// A newer pointer position replaces one that is still waiting. Everything
    /// else keeps its order. Returns false when the queue is full.
    pub fn push(&mut self, msg: WireMessage) -> bool {
        if moves(&msg) && self.0.back().is_some_and(moves) {
            self.0.pop_back();
        }
        self.0.push_back(msg);
        self.0.len() <= MAX_QUEUED
    }

    pub fn pop(&mut self) -> Option<WireMessage> {
        self.0.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_protocol::{InputEventMessage, KeyCode};

    fn at(seq: u64, x: f64) -> WireMessage {
        let event = InputEvent::MouseMoveAbs { x, y: 0.0 };
        WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(seq, event)))
    }

    fn key(seq: u64, pressed: bool) -> WireMessage {
        let event = InputEvent::Key { key: KeyCode::KeyA, pressed, repeat: false };
        WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(seq, event)))
    }

    #[test]
    fn only_neighboring_pointer_positions_are_merged() {
        let mut out = Outbox::default();
        let sent = [at(1, 0.1), at(2, 0.2), key(3, true), at(4, 0.4), key(5, false), at(6, 0.6), at(7, 0.7)];
        for msg in sent.clone() {
            assert!(out.push(msg));
        }
        let left: Vec<_> = std::iter::from_fn(|| out.pop()).collect();
        assert_eq!(left, [1, 2, 3, 4, 6].map(|i: usize| sent[i].clone()));
    }

    #[test]
    fn a_dead_connection_does_not_queue_forever() {
        let mut out = Outbox::default();
        assert_eq!((0..1000).take_while(|n| out.push(key(*n, true))).count(), MAX_QUEUED);
    }
}
