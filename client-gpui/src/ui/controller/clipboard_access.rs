//! When the session may use the local clipboard.
//!
//! This does not need the window or the rest of the controller, so that tests
//! can run it against a real Host session.
use crate::bridge::{ClipboardText, PendingImage, Unreadable};
use crate::model::{
    clipboard::{ClipboardLease, ClipboardSyncController, LocalClipboard, TextAccess},
    clipboard_owner::{ClipboardOwner, Held, Turn},
    file_clipboard::FileClipboardController,
    input::InputSessionController,
};
use crate::transport::{Arrived, HostClientEvent, HostSessionClient, TextGrant};
use super::TextStop;
use deskpane_protocol::{ClipboardUpdate, ControlState, MessageBody, WireMessage};

#[cfg(all(test, deskpane_isolated_tests))]
mod tests;

#[derive(Default)]
pub(super) struct AccessState {
    pub lease: ClipboardLease,
    /// Session and control epoch actually processed on this UI thread.
    pub observed_control: Option<(u64, u64)>,
    /// Copied text leaves under this. The Host allows it, though another
    /// session may have the clipboard.
    pub grant: Option<TextGrant>,
    /// The Host allows it, but another session has the clipboard, or nobody
    /// can tell. The Host may then have something older than the user copied.
    pub barred: bool,
    // Keep the turn while verification is busy. Refusing a pending paste
    // can still retire its text grant without ending the turn.
    verifying: bool,
    /// A shortcut can outlive a lease even when the second check on the
    /// same tick succeeds. Preserve its original target across both checks.
    waiting_text: Option<WaitingText>,
}

struct WaitingText {
    generation: u64,
    grant: TextGrant,
    // The platform may still be reading this copy when the shortcut arrives.
    update_id: Option<String>,
}

/// The local clipboard as a poll of the session may see it. It passes on what
/// `ClipboardSyncController::poll` asks for, and nothing else.
pub(super) struct GuardedClipboard<'a> {
    pub local: &'a mut dyn LocalClipboard,
    pub client: &'a HostSessionClient,
    pub grant: Option<&'a TextGrant>,
}

impl LocalClipboard for GuardedClipboard<'_> {
    fn pending(&mut self) -> Option<i64> {
        self.local.pending()
    }
    fn change_count(&mut self) -> i64 {
        self.local.change_count()
    }
    fn text_access(&mut self) -> TextAccess {
        self.client.text_access(self.grant)
    }
    fn read_text(&mut self) -> ClipboardText {
        self.local.read_text()
    }
    fn read_image(&mut self) -> Result<Option<PendingImage>, Unreadable> {
        self.local.read_image()
    }
}

pub(super) struct Access<'a> {
    pub state: &'a mut AccessState,
    pub owner: &'a mut ClipboardOwner,
    pub client: &'a HostSessionClient,
    pub clip: &'a mut ClipboardSyncController,
    pub files: &'a mut FileClipboardController,
    pub local: &'a mut dyn LocalClipboard,
    pub host: Option<&'a str>,
    /// Connected, with sync on and in control.
    pub allowed: bool,
    pub focused: bool,
}

impl Access<'_> {
    fn sync_grant(&mut self) {
        // The Host may have ended control before the news of it got here. That
        // counts even if control is back by now.
        if !self.allowed || !self.granted() {
            self.end();
            self.grant();
            // Permission may have ended and returned between owner checks.
            if self.granted() {
                self.owner.resume_expired();
            }
        }
    }

    /// Tells the platform at once when the session gains or loses the right to
    /// use the local clipboard, so that nothing read earlier outlives it.
    pub fn sync(&mut self) {
        self.owner.window_focus(self.focused);
        self.sync_grant();
        let barred = std::mem::take(&mut self.state.barred);
        // Only a session that both sides allow to use the clipboard takes it
        // from another one.
        let grant = self.state.grant.as_ref();
        let previous = self.owner.claim().cloned();
        let turn = self.owner.check(|| grant.is_some_and(TextGrant::is_live), self.host, self.focused);
        // Even a successful answer may date from before the last failed
        // ownership check. A new copy must establish what the Host has.
        if previous.is_some_and(|claim| claim.unreadable()) {
            self.clip.withdrawn();
        }
        match turn {
            Turn::Ours => self.begin(),
            Turn::Taken { held, .. } => {
                self.end_turn();
                self.begin();
                // Nobody else copied anything between the two.
                drop(held);
            }
            Turn::Theirs => {
                self.state.barred = self.granted();
                if self.state.barred && self.owner.claim().is_some() {
                    // A failed verification drops the claim. Only contention
                    // leaves it in place with permission still live.
                    self.state.verifying = true;
                    if let Some(access) = self.state.lease.update(false, self.focused) {
                        self.local.set_access(access);
                    }
                    return;
                }
                if self.state.barred && (!barred || self.state.verifying) {
                    self.end_turn();
                }
                self.end();
            }
        }
        // Also without access, which a Host that shares only text never gives
        // again. The first access must come first, since it settles things.
        if self.clip.connected && let Some(TextStop::Locked { only_text }) = self.client.text_stop() {
            self.clip.text_stopped(only_text);
        }
    }

    /// For everything that reads, sends or writes a copy: nobody takes the
    /// clipboard meanwhile. Nothing if the session may not use it now.
    pub fn hold(&mut self) -> Option<Held> {
        self.sync();
        if !self.state.lease.permitted() {
            return None;
        }
        // Permission may have ended while we waited for the lock.
        let held = self.owner.claim().and_then(|claim| claim.hold()).filter(|_| self.granted());
        if held.is_none() {
            // Someone took it since the last look, or the lock is busy.
            self.owner.expire();
            self.sync();
        }
        #[cfg(windows)]
        if let Some(held) = &held {
            self.local.check_windows_write(held);
        }
        held
    }

    fn text_target(&self) -> Option<WaitingText> {
        Some(WaitingText {
            generation: self.state.lease.generation(),
            grant: self.state.grant.clone()?,
            // An outstanding ACK while unread belongs to an earlier copy.
            update_id: if self.clip.paste.is_unread() {
                None
            } else {
                Some(self.clip.pending_update_id()?.to_owned())
            },
        })
    }

    pub fn remember_paste(&mut self, text: bool) {
        self.state.waiting_text = if text || self.clip.paste.is_unread() { self.text_target() } else { None };
    }

    /// Complete the original target once, only after a successful text enqueue.
    pub fn text_enqueued(&mut self) {
        if let Some(target) = &mut self.state.waiting_text
            && target.update_id.is_none()
            && target.grant.is_live()
            && self.state.lease.holds(target.generation)
            && let Some(id) = self.clip.paste.waiting_update(target.generation)
        {
            target.update_id = Some(id.to_owned());
        }
    }

    /// An expired shortcut is refused even if access has since returned.
    /// None means there was no expired text shortcut to cancel.
    pub fn cancel_expired_paste(&mut self) -> Option<bool> {
        let target = self.state.waiting_text.take_if(|text| !self.state.lease.holds(text.generation))?;
        Some(self.cancel_text(target))
    }

    pub fn cancel_busy_text(&mut self) -> bool {
        (self.state.verifying || self.state.lease.permitted())
            && self.text_target().is_some_and(|target| self.cancel_text(target))
    }

    fn cancel_text(&mut self, target: WaitingText) -> bool {
        let Some(id) = target.update_id else { return false };
        let replacement = self.client.cancel_pending_text(&target.grant, &id);
        // A newer copy may already be waiting for its own acknowledgement.
        if self.clip.pending_update_id() == Some(&id) {
            self.clip.withdrawn();
        }
        if let Some(grant) = replacement {
            self.state.grant = Some(grant);
            #[cfg(target_os = "linux")]
            self.bind_linux_text();
            return true;
        }
        false
    }

    #[cfg(windows)]
    pub(super) fn sync_formats(&mut self) {
        if self.state.lease.permitted() && let Some(text) = &self.state.grant {
            self.local.set_windows_grants(self.client.clipboard_grants(text, self.files.grant()));
        }
    }

    fn granted(&self) -> bool {
        self.state.grant.as_ref().is_some_and(TextGrant::is_live)
    }

    fn grant(&mut self) {
        self.state.grant = self.allowed.then(|| self.client.grant_ui_clipboard_text()).flatten();
    }

    #[cfg(target_os = "linux")]
    fn bind_linux_text(&mut self) {
        if let Some(grant) = &self.state.grant {
            let access = self.client.text_access(Some(grant));
            self.local.set_linux_text_permission(grant.linux_text_permission(access));
        }
    }

    fn begin(&mut self) {
        self.state.verifying = false;
        let before = self.state.lease.permitted();
        #[cfg(target_os = "linux")]
        if !before {
            self.bind_linux_text();
        }
        if let Some(access) = self.state.lease.update(true, self.focused) {
            self.local.set_access(access);
        }
        #[cfg(windows)]
        self.sync_formats();
        if !before {
            self.client.begin_clipboard_turn(self.owner.claim().cloned());
            self.clip.access_started(self.local.change_count(), self.local.counts_while_off());
        }
    }

    fn end(&mut self) {
        let verifying = std::mem::take(&mut self.state.verifying);
        let changed = self.state.lease.update(false, self.focused);
        if let Some(access) = changed {
            self.local.set_access(access);
        }
        // A fully submitted copy can still have its answer waiting in
        // the UI queue. A later grant must not inherit that pending ID.
        if verifying || changed.is_some() {
            let withdrawn = if self.clip.connected && !self.clip.enabled {
                self.client.disable_clipboard_text()
            } else {
                self.client.withdraw_clipboard_text()
            };
            if withdrawn || self.clip.unconfirmed() {
                self.clip.withdrawn();
            }
        }
    }

    /// Nothing from before counts any more, in either direction.
    fn end_turn(&mut self) {
        self.end();
        // The turn can also end while we have no active lease.
        if self.clip.unconfirmed() {
            self.clip.withdrawn();
        }
        let files = self.client.end_clipboard_turn();
        self.files.turn_ended(files, self.local.change_count());
        self.grant();
    }
}

/// Controller event handling shared with the in-memory, single-owner fixture.
/// The window, ownership lock and image/paste side effects stay with the caller.
pub(super) trait TextEvents {
    type Hold;
    fn access(&mut self) -> Access<'_>;
    fn control_sender(&self) -> (&HostSessionClient, &InputSessionController);
    fn control_inputs(&mut self) -> Option<(&mut InputSessionController, &mut bool)>;
    fn refresh(&mut self);
    /// Nothing if a copy of ours will replace `update` on the Host.
    fn hold_for_text(&mut self, update: &ClipboardUpdate) -> Option<Self::Hold>;
    fn text_written(&mut self);
    fn text_answered(&mut self);

    /// Withdraw before sending. A new controller can claim the clipboard
    /// only after enqueue succeeds, but before the Host can answer.
    fn send_control(&mut self, msgs: Vec<WireMessage>) {
        let taking_control = msgs.iter().any(|msg| matches!(&msg.body, MessageBody::ControlState(cs) if cs.active));
        if !taking_control || self.access().granted() { self.refresh(); }
        let observed = self.access().state.observed_control;
        let (client, input) = self.control_sender();
        let pending = client.queue_control(msgs, input, observed);
        self.refresh();
        drop(pending);
    }

    /// Only control changes need more work in the window.
    fn text_event(&mut self, event: HostClientEvent) -> Option<ControlState> {
        match event {
            HostClientEvent::ControlStateChanged(id, generation, cs) => {
                if !self.access().client.consume_control(id, generation, cs.active) { return None; }
                let confirm_text = cs.active && self.access().clip.connected;
                let (input, host_enabled) = self.control_inputs()?;
                // Display changes pause input until the new layout is confirmed.
                let msgs = if !cs.active && cs.reason == "display_changed" {
                    input.pause_for_displays()
                } else {
                    let resumed = confirm_text && !*host_enabled;
                    *host_enabled = cs.active;
                    let mut msgs = input.set_host_state(true, cs.active);
                    if !cs.active {
                        self.access().files.reset();
                    } else if resumed && input.has_control() && input.video_signal_active {
                        // A live picture can confirm again immediately. Otherwise
                        // the first new picture will send its own ready message.
                        msgs.push(WireMessage::v1(MessageBody::ControlState(ControlState {
                            text_control_epoch: None,
                            active: true, reason: "ready".into(),
                        })));
                    }
                    msgs
                };
                if cs.active || cs.reason != "display_changed" {
                    self.access().state.observed_control = cs.text_control_epoch
                        .filter(|&epoch| cs.active && epoch != 0).map(|epoch| (id, epoch));
                }
                self.send_control(msgs);
                return Some(cs);
            }
            HostClientEvent::ClipboardUpdate(id, arrived, update) => {
                if self.access().client.clipboard_still_holds(id, arrived) {
                    self.apply_host_text(id, arrived, &update, |local, text| local.write_text(text));
                }
            }
            HostClientEvent::ClipboardAck(id, ack) => {
                let access = self.access();
                if access.client.is_current_session(id) && access.granted()
                    && access.clip.pending_update_id() == Some(&ack.update_id)
                {
                    access.clip.handle_host_ack(&ack);
                    self.text_answered();
                }
            }
            _ => unreachable!("not a text or control event"),
        }
        None
    }

    fn apply_host_text(
        &mut self,
        id: u64,
        arrived: Arrived,
        update: &ClipboardUpdate,
        write: impl FnOnce(&mut dyn LocalClipboard, &str) -> Option<i64>,
    ) {
        let Some(_held) = self.hold_for_text(update) else { return };
        let Access { state, client, clip, local, .. } = self.access();
        let Some(grant) = state.grant.as_ref() else { return };
        if let Some(ack) = clip.handle_remote_update(update, |text| {
            #[cfg(windows)]
            if !local.accepts_text_grant(grant) {
                return None;
            }
            client.write_clipboard_text(id, arrived, grant, || write(local, text))
        }) {
            client.send(ack);
            self.text_written();
        }
    }
}
