use std::collections::VecDeque;

use crate::{InputEvent, MessageBody, WireMessage, MAX_OUTBOUND_QUEUE_LEN};

/// Input that a peer can miss without holding or typing anything wrong. A
/// first press or a release of a key or button is not: a shortcut without its
/// modifier is another shortcut.
pub fn is_expendable_input(msg: &WireMessage) -> bool {
    match &msg.body {
        // The next full snapshot follows, or the peer lets this one expire.
        MessageBody::Gamepad(_) => true,
        MessageBody::InputEvent(ev) => matches!(
            ev.event,
            InputEvent::MouseMoveAbs { .. }
                | InputEvent::MouseWheel { .. }
                | InputEvent::Key { pressed: true, repeat: true, .. }
        ),
        _ => false,
    }
}

fn moves_pointer(msg: &WireMessage) -> bool {
    matches!(&msg.body, MessageBody::InputEvent(ev) if matches!(ev.event, InputEvent::MouseMoveAbs { .. }))
}

fn starts_at_pointer(msg: &WireMessage) -> bool {
    matches!(&msg.body, MessageBody::InputEvent(ev) if matches!(ev.event,
        InputEvent::MouseButton { pressed: true, .. } | InputEvent::MouseWheel { .. }))
}

fn releases_button(msg: &WireMessage) -> bool {
    matches!(&msg.body, MessageBody::InputEvent(ev)
        if matches!(ev.event, InputEvent::MouseButton { pressed: false, .. }))
}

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
            | MessageBody::HostUpdate(_)
            | MessageBody::HostUpdateStatus(_)
            | MessageBody::ControlState(_)
            | MessageBody::ClipboardPolicy { .. }
            | MessageBody::ReleaseAllInput(_)
            | MessageBody::StartStream(_)
            | MessageBody::SetCursorMode { .. }
            | MessageBody::SetVideoPolicy(_)
            | MessageBody::StopStream(_)
            | MessageBody::RequestIdr(_)
            | MessageBody::RtcCandidate { .. }
            | MessageBody::RtcOffer { .. }
            | MessageBody::RtcAnswer { .. }
            | MessageBody::RtcStop { .. }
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
            | MessageBody::ListRemoteApps
            | MessageBody::RemoteAppsList(_)
            | MessageBody::RemoteAppState(_)
            | MessageBody::RemoteAppResize(_)
            | MessageBody::RemoteAppMove(_)
            | MessageBody::RemoteAppFocus(_)
            | MessageBody::RemoteAppQuit(_)
            | MessageBody::RemoteAppQuitResult(_)
            | MessageBody::RemoteAppTakeover
            | MessageBody::FileTransferCancel(_)
            | MessageBody::PowerResult(_)
            | MessageBody::Error(_) => Self::Control,
            MessageBody::InputEvent(_) | MessageBody::Gamepad(_) => Self::Input,
            MessageBody::VideoTrace(_)
            | MessageBody::ClipboardToggle(_)
            | MessageBody::ClipboardUpdate(_)
            | MessageBody::ClipboardAck(_)
            | MessageBody::FileClipboardState { .. }
            | MessageBody::FileClipboardUpdate(_)
            | MessageBody::FileClipboardAck(_)
            | MessageBody::FileClipboardFetch(_)
            | MessageBody::ClipboardImageState { .. }
            | MessageBody::ClipboardImageOffer(_)
            | MessageBody::ClipboardImageAck(_) => Self::Clipboard,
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
            | MessageBody::FileTransferComplete(_)
            | MessageBody::SnapshotAllowed
            | MessageBody::DesktopSnapshot(_)
            | MessageBody::CaptureRemoteAppSnapshots(_)
            | MessageBody::RemoteAppSnapshot(_)
            | MessageBody::RemoteAppSnapshotsDone => Self::FileTransfer,
        }
    }
}

/// Bounded outbound send queue that prioritizes control and input messages ahead of clipboard data,
/// coalescing consecutive absolute mouse move events to keep input latency low.
///
/// `max_total` counts every frame that has not been handed out by `pop`. An accepted control, device
/// toggle, first press or release is never evicted. A caller that cannot lose one must handle a refusal.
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

    /// Retire unsent copied text. Returns whether there was any.
    pub fn discard_clipboard_text(&mut self) -> bool {
        let before = self.clipboard.len();
        self.clipboard.retain(|m| !matches!(m.body, MessageBody::ClipboardUpdate(_)));
        self.clipboard.len() != before
    }

    /// Withdraw one paste target without discarding later copies in the FIFO.
    pub fn discard_clipboard_update(&mut self, update_id: &str) -> bool {
        let before = self.clipboard.len();
        self.clipboard.retain(|msg| !matches!(&msg.body,
            MessageBody::ClipboardUpdate(update) if update.update_id == update_id));
        self.clipboard.len() != before
    }

    /// Take back the offer of one image. Returns whether it had yet to leave.
    pub fn discard_clipboard_image_offer(&mut self, update_id: &str) -> bool {
        let before = self.clipboard.len();
        self.clipboard.retain(|msg| !matches!(&msg.body,
            MessageBody::ClipboardImageOffer(offer) if offer.update_id == update_id));
        self.clipboard.len() != before
    }

    /// Retire everything unsent about images. A change of permission overtakes
    /// it, so it would seem to belong to the new permission.
    pub fn discard_clipboard_images(&mut self) {
        self.clipboard.retain(|m| !matches!(m.body,
            MessageBody::ClipboardImageState { .. }
                | MessageBody::ClipboardImageOffer(_)
                | MessageBody::ClipboardImageAck(_)));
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
        // Turning device sync off is admitted like control. Turning it on is
        // not, so it can never evict input.
        let withdrawal = matches!(&msg.body, MessageBody::ClipboardToggle(t) if !t.enabled);
        let priority = if withdrawal {
            MessagePriority::Control
        } else {
            MessagePriority::for_message(&msg)
        };

        // ReleaseAllInput invalidates any unsent queued keyboard/mouse events so a stale
        // KeyDown can never be transmitted after ReleaseAllInput, while preserving queued
        // Gamepad snapshots (including one-shot None unplugs) in FIFO order.
        if matches!(msg.body, MessageBody::ReleaseAllInput(_)) {
            let before = self.input.len();
            self.input
                .retain(|queued| matches!(queued.body, MessageBody::Gamepad(_)));
            self.dropped_count += (before - self.input.len()) as u64;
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
                        || self.evict_input(&msg)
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
                        || self.evict_input(&msg)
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
            // Ahead of anything that could renew control, but behind earlier
            // toggles, which must not undo it.
            MessagePriority::Control if withdrawal => {
                let at = self
                    .control
                    .iter()
                    .rposition(|m| matches!(m.body, MessageBody::ClipboardToggle(_)))
                    .map_or(0, |last| last + 1);
                self.control.insert(at, msg);
            }
            MessagePriority::Control => self.control.push_back(msg),
            MessagePriority::Input => self.input.push_back(msg),
            // Once accepted, order an enable with control and never evict it.
            MessagePriority::Clipboard if matches!(msg.body, MessageBody::ClipboardToggle(_)) => {
                self.control.push_back(msg)
            }
            MessagePriority::Clipboard => self.clipboard.push_back(msg),
            MessagePriority::FileTransfer => self.file_transfer.push_back(msg),
        }
        true
    }

    /// Drops the oldest expendable input, but not the move that tells where a
    /// later click or wheel step happens. `incoming` comes after all of it.
    /// The last move of a drag goes only if there is nothing else: if the
    /// session ended instead, the peer would let go at that older place too.
    /// An expendable `incoming` cannot end the session, so it goes instead.
    fn evict_input(&mut self, incoming: &WireMessage) -> bool {
        let (mut position_used, mut drag_ends) = (starts_at_pointer(incoming), releases_button(incoming));
        let (mut oldest, mut last_resort) = (None, None);
        for (at, msg) in self.input.iter().enumerate().rev() {
            if moves_pointer(msg) {
                match (position_used, drag_ends) {
                    (true, _) => {}
                    (false, true) => last_resort = Some(at),
                    (false, false) => oldest = Some(at),
                }
                // Any earlier position is overruled by this one.
                (position_used, drag_ends) = (false, false);
                continue;
            }
            position_used |= starts_at_pointer(msg);
            drag_ends |= releases_button(msg);
            if is_expendable_input(msg) {
                oldest = Some(at);
            }
        }
        if is_expendable_input(incoming) {
            last_resort = None;
        }
        oldest.or(last_resort).and_then(|at| self.input.remove(at)).is_some()
    }

    pub fn pop(&mut self) -> Option<WireMessage> {
        self.control
            .pop_front()
            .or_else(|| self.input.pop_front())
            .or_else(|| self.clipboard.pop_front())
            .or_else(|| self.file_transfer.pop_front())
    }
}
