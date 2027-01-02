//! The desktop queue holds at most 256 frames, including a device withdrawal
//! that has not left. What the Host must hear either gets one of these places
//! or ends this connection, so that the Host lets go of everything.
use super::*;

#[derive(Default)]
pub(super) struct Delivery {
    // A live reader does not imply progress on a stalled write.
    unwritten_off: usize,
    waiting_since: Option<Instant>,
    /// The last control state that the Host will hear of.
    told_active: bool,
    pub(super) failed: bool,
    pub(super) overload: Arc<Notify>,
}

pub(super) fn overloaded() -> String {
    tr::send_failed("desktop control queue full")
}

impl Delivery {
    pub(super) fn stalled(&self, limit: Duration) -> bool {
        self.waiting_since.is_some_and(|start| start.elapsed() > limit)
    }

    // The writer submitted a complete frame. Only the Host can say when
    // it took effect. In particular, dequeue must not clear this deadline.
    pub(super) fn wrote_off(&mut self) {
        self.unwritten_off -= 1;
        self.waiting_since = (self.unwritten_off != 0).then(Instant::now);
    }
}

impl DesktopOutbound {
    fn fail_delivery(&mut self) {
        self.delivery.failed = true;
        self.controlling = false;
        self.close();
        // Wake even when a partially written frame has blocked the writer.
        self.delivery.overload.notify_one();
    }

    pub(super) fn enqueue(&mut self, msg: WireMessage) -> bool {
        let off = matches!(&msg.body, MessageBody::ClipboardToggle(t) if !t.enabled);
        let required = off || match &msg.body {
            // The window confirms control by itself just once, whatever had
            // suspended it. A click says "user_toggle" and can be repeated.
            MessageBody::ControlState(s) if s.active => s.reason == "ready",
            // Without a picture that click asks for no more than a display.
            MessageBody::ControlState(s) => self.delivery.told_active || s.reason != "awaiting_picture",
            MessageBody::ReleaseAllInput(_) | MessageBody::FileTransferCancel(_)
            | MessageBody::StartStream(_) | MessageBody::SetCursorMode { .. }
            | MessageBody::StopStream(_) | MessageBody::StopAudioStream(_) => true,
            // A press or release. Nobody sends it again, and what follows it
            // would mean something else.
            MessageBody::InputEvent(_) => !deskpane_protocol::priority::is_expendable_input(&msg),
            _ => false,
        };
        let told = match &msg.body {
            MessageBody::ControlState(s) => s.active,
            _ => self.delivery.told_active,
        };
        if !self.queue.push(msg) {
            if required {
                self.fail_delivery();
            }
            return false;
        }
        self.delivery.told_active = told;
        if off {
            self.delivery.unwritten_off += 1;
            self.delivery.waiting_since.get_or_insert_with(Instant::now);
        }
        true
    }
}
