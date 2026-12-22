use std::collections::VecDeque;

use crate::{InputEvent, MessageBody, WireMessage, MAX_OUTBOUND_QUEUE_LEN};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MessagePriority {
    Control,
    Input,
    Clipboard,
}

impl MessagePriority {
    pub fn for_message(msg: &WireMessage) -> Self {
        match &msg.body {
            MessageBody::PairRequest(_)
            | MessageBody::PairResponse(_)
            | MessageBody::Hello(_)
            | MessageBody::Welcome(_)
            | MessageBody::Ping(_)
            | MessageBody::Pong(_)
            | MessageBody::DisplayState(_)
            | MessageBody::SelectDisplay(_)
            | MessageBody::ControlState(_)
            | MessageBody::ReleaseAllInput(_)
            | MessageBody::StartStream(_)
            | MessageBody::SetVideoPolicy(_)
            | MessageBody::StopStream(_)
            | MessageBody::RequestIdr(_)
            | MessageBody::VideoHealth(_)
            | MessageBody::VideoPresented(_)
            | MessageBody::VideoStreamStatus(_)
            | MessageBody::AppScene(_)
            | MessageBody::SetAppScene(_)
            | MessageBody::SceneChanged(_)
            | MessageBody::SceneLock(_)
            | MessageBody::PcmAvailable(_)
            | MessageBody::AudioCaptureMode(_)
            | MessageBody::StartAudioStream(_)
            | MessageBody::StopAudioStream(_)
            | MessageBody::AudioStreamStatus(_)
            | MessageBody::TerminalInput(_)
            | MessageBody::TerminalResize(_)
            | MessageBody::TerminalClose(_)
            | MessageBody::TerminalOutput(_)
            | MessageBody::TerminalExit(_)
            | MessageBody::VirtualDisplay(_)
            | MessageBody::VirtualDisplayStatus(_)
            | MessageBody::Error(_) => Self::Control,
            MessageBody::InputEvent(_) | MessageBody::Gamepad(_) => Self::Input,
            MessageBody::VideoTrace(_)
            | MessageBody::ClipboardToggle(_)
            | MessageBody::ClipboardUpdate(_)
            | MessageBody::ClipboardAck(_) => Self::Clipboard,
        }
    }
}

/// Bounded outbound send queue that prioritizes control and input messages ahead of clipboard data,
/// coalescing consecutive absolute mouse move events to keep input latency low.
#[derive(Debug)]
pub struct PrioritizedOutboundQueue {
    max_total: usize,
    control: VecDeque<WireMessage>,
    input: VecDeque<WireMessage>,
    clipboard: VecDeque<WireMessage>,
    dropped_count: u64,
}

impl Default for PrioritizedOutboundQueue {
    fn default() -> Self {
        Self::new(MAX_OUTBOUND_QUEUE_LEN)
    }
}

impl PrioritizedOutboundQueue {
    pub fn new(max_total: usize) -> Self {
        Self {
            max_total: max_total.max(4),
            control: VecDeque::new(),
            input: VecDeque::new(),
            clipboard: VecDeque::new(),
            dropped_count: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.control.len() + self.input.len() + self.clipboard.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped_count
    }

    /// Enqueues a message. Returns `true` if accepted (possibly after coalescing or dropping lower-priority
    /// stale data), or `false` if dropped because queue is saturated with equal/higher priority frames.
    pub fn push(&mut self, msg: WireMessage) -> bool {
        let priority = MessagePriority::for_message(&msg);

        // ReleaseAllInput invalidates any unsent queued input events so a stale KeyDown
        // can never be transmitted after ReleaseAllInput.
        if matches!(msg.body, MessageBody::ReleaseAllInput(_)) {
            self.dropped_count += self.input.len() as u64;
            self.input.clear();
        }

        // Coalesce consecutive mouse move events at the tail of the input queue.
        if priority == MessagePriority::Input {
            if let MessageBody::InputEvent(new_ev) = &msg.body {
                if matches!(new_ev.event, InputEvent::MouseMoveAbs { .. }) {
                    if let Some(last) = self.input.back_mut() {
                        if let MessageBody::InputEvent(last_ev) = &last.body {
                            if matches!(last_ev.event, InputEvent::MouseMoveAbs { .. }) {
                                *last = msg;
                                return true;
                            }
                        }
                    }
                }
            }
        }

        if self.len() >= self.max_total {
            match priority {
                MessagePriority::Control => {
                    if self.clipboard.pop_front().is_some() || self.input.pop_front().is_some() {
                        self.dropped_count += 1;
                    } else {
                        self.dropped_count += 1;
                        return false;
                    }
                }
                MessagePriority::Input => {
                    if self.clipboard.pop_front().is_some() {
                        self.dropped_count += 1;
                    } else {
                        self.dropped_count += 1;
                        return false;
                    }
                }
                MessagePriority::Clipboard => {
                    // Replace stale queued clipboard update if possible.
                    if self.clipboard.pop_front().is_some() {
                        self.dropped_count += 1;
                    } else {
                        self.dropped_count += 1;
                        return false;
                    }
                }
            }
        }

        match priority {
            MessagePriority::Control => self.control.push_back(msg),
            MessagePriority::Input => self.input.push_back(msg),
            MessagePriority::Clipboard => self.clipboard.push_back(msg),
        }
        true
    }

    pub fn pop(&mut self) -> Option<WireMessage> {
        self.control
            .pop_front()
            .or_else(|| self.input.pop_front())
            .or_else(|| self.clipboard.pop_front())
    }
}
