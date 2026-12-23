use std::collections::VecDeque;

use crate::{InputEvent, MessageBody, WireMessage, MAX_OUTBOUND_QUEUE_LEN};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MessagePriority {
    Control,
    Input,
    Clipboard,
    FileTransfer,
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
            | MessageBody::FileTransferCancel(_)
            | MessageBody::Error(_) => Self::Control,
            MessageBody::InputEvent(_) | MessageBody::Gamepad(_) => Self::Input,
            MessageBody::VideoTrace(_)
            | MessageBody::ClipboardToggle(_)
            | MessageBody::ClipboardUpdate(_)
            | MessageBody::ClipboardAck(_)
            | MessageBody::FileClipboardState { .. }
            | MessageBody::FileClipboardUpdate(_)
            | MessageBody::FileClipboardAck(_)
            | MessageBody::FileClipboardFetch(_) => Self::Clipboard,
            MessageBody::FileTransferListDir(_)
            | MessageBody::FileTransferDirListing(_)
            | MessageBody::FileTransferMkdir(_)
            | MessageBody::FileTransferMkdirResult(_)
            | MessageBody::FileTransferStart(_)
            | MessageBody::FileTransferManifest(_)
            | MessageBody::FileTransferAccept(_)
            | MessageBody::FileTransferConflictResolve(_)
            | MessageBody::FileTransferChunk(_)
            | MessageBody::FileTransferAck(_)
            | MessageBody::FileTransferComplete(_) => Self::FileTransfer,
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
    file_transfer: VecDeque<WireMessage>,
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
            file_transfer: VecDeque::new(),
            dropped_count: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.control.len() + self.input.len() + self.clipboard.len() + self.file_transfer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Retire unsent desktop offers and acknowledgements with their grant.
    pub fn discard_file_clipboard(&mut self) {
        self.clipboard.retain(|m| !matches!(m.body,
            MessageBody::FileClipboardUpdate(_) | MessageBody::FileClipboardAck(_)));
    }

    /// Discard only this download's unsent data. The completion and
    /// concurrent transfers on the same connection must still be delivered.
    pub fn discard_download(&mut self, transfer_id: &str) {
        self.file_transfer.retain(|msg| match &msg.body {
            MessageBody::FileTransferManifest(m) => m.transfer_id != transfer_id,
            MessageBody::FileTransferChunk(c) => c.transfer_id != transfer_id,
            _ => true,
        });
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

        // Coalesce consecutive clipboard updates at the tail of the clipboard queue so
        // rapid copies send only the latest snapshot instead of queuing stale values.
        if priority == MessagePriority::Clipboard {
            match &msg.body {
                MessageBody::ClipboardUpdate(_) => {
                    if let Some(last) = self.clipboard.back_mut() {
                        if matches!(last.body, MessageBody::ClipboardUpdate(_)) {
                            *last = msg;
                            return true;
                        }
                    }
                }
                MessageBody::FileClipboardUpdate(_) => {
                    if let Some(last) = self.clipboard.back_mut() {
                        if matches!(last.body, MessageBody::FileClipboardUpdate(_)) {
                            *last = msg;
                            return true;
                        }
                    }
                }
                MessageBody::ClipboardToggle(toggle) if !toggle.enabled => {
                    let before = self.clipboard.len();
                    self.clipboard.retain(|m| {
                        !matches!(
                            m.body,
                            MessageBody::ClipboardUpdate(_) | MessageBody::FileClipboardUpdate(_)
                        )
                    });
                    self.dropped_count += (before - self.clipboard.len()) as u64;
                }
                _ => {}
            }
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
                    if self.file_transfer.pop_front().is_some()
                        || self.clipboard.pop_front().is_some()
                        || self.input.pop_front().is_some()
                    {
                        self.dropped_count += 1;
                    } else {
                        self.dropped_count += 1;
                        return false;
                    }
                }
                MessagePriority::Input => {
                    if self.file_transfer.pop_front().is_some()
                        || self.clipboard.pop_front().is_some()
                    {
                        self.dropped_count += 1;
                    } else {
                        self.dropped_count += 1;
                        return false;
                    }
                }
                MessagePriority::Clipboard => {
                    if self.file_transfer.pop_front().is_some()
                        || self.clipboard.pop_front().is_some()
                    {
                        self.dropped_count += 1;
                    } else {
                        self.dropped_count += 1;
                        return false;
                    }
                }
                MessagePriority::FileTransfer => {
                    self.dropped_count += 1;
                    return false;
                }
            }
        }

        match priority {
            MessagePriority::Control => self.control.push_back(msg),
            MessagePriority::Input => self.input.push_back(msg),
            MessagePriority::Clipboard => self.clipboard.push_back(msg),
            MessagePriority::FileTransfer => self.file_transfer.push_back(msg),
        }
        true
    }

    pub fn pop(&mut self) -> Option<WireMessage> {
        self.control
            .pop_front()
            .or_else(|| self.input.pop_front())
            .or_else(|| self.clipboard.pop_front())
            .or_else(|| self.file_transfer.pop_front())
    }

    /// Discards any unsent outbound clipboard text or file updates while keeping
    /// acknowledgements and toggles intact. Used when clipboard authorization is
    /// withdrawn or paused so queued updates never cross a permission boundary.
    pub fn clear_clipboard_updates(&mut self) -> usize {
        let before = self.clipboard.len();
        self.clipboard.retain(|m| {
            !matches!(
                m.body,
                MessageBody::ClipboardUpdate(_) | MessageBody::FileClipboardUpdate(_)
            )
        });
        let removed = before - self.clipboard.len();
        self.dropped_count += removed as u64;
        removed
    }

    /// Discards only unsent `FileClipboardUpdate` entries while keeping plain-text
    /// clipboard updates and acknowledgements intact.
    pub fn clear_file_clipboard_updates(&mut self) -> usize {
        let before = self.clipboard.len();
        self.clipboard
            .retain(|m| !matches!(m.body, MessageBody::FileClipboardUpdate(_)));
        let removed = before - self.clipboard.len();
        self.dropped_count += removed as u64;
        removed
    }
}
