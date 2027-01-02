//! Power actions from the device page: shutdown and sleep over a one-shot
//! connection, and wake-on-LAN over the local network.
//!
//! An accepted power request only *expects* a disconnect. The expectation
//! is bound to the pairing (certificate fingerprint) and the connection
//! generation (session ID) that was live when the request was sent, and it
//! expires. A failed execution leaves the session connected, so a later
//! network drop must still reconnect; a replacement session likewise
//! supersedes the expectation.

use super::*;
use crate::transport::{
    client::shared_runtime,
    power, wake,
};
use deskpane_protocol::PowerAction;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long an accepted power request may still explain a disconnect.
/// Shutdown and sleep act within seconds; anything later is a new event.
const POWER_OFF_GRACE: Duration = Duration::from_secs(60);

struct PendingPowerOff {
    action: PowerAction,
    fingerprint: String,
    session_id: u64,
    deadline: Instant,
}

/// Accepted power requests whose disconnect has not been seen yet.
#[derive(Default)]
pub(super) struct PendingPowerOffs(HashMap<String, PendingPowerOff>);

impl PendingPowerOffs {
    /// Records an accepted request against the session that was live.
    /// Without a live session there is no disconnect to expect.
    pub(super) fn mark(&mut self, host_id: &str, fingerprint: &str, session_id: u64, action: PowerAction, now: Instant) {
        if session_id == 0 {
            return;
        }
        self.0.insert(
            host_id.to_owned(),
            PendingPowerOff {
                action,
                fingerprint: fingerprint.to_owned(),
                session_id,
                deadline: now + POWER_OFF_GRACE,
            },
        );
    }

    /// Takes the expectation when this disconnect is the one the request
    /// caused: same pairing, same connection generation, still in grace.
    pub(super) fn take_if_expected(
        &mut self,
        host_id: &str,
        fingerprint: &str,
        session_id: u64,
        now: Instant,
    ) -> Option<PowerAction> {
        let pending = self.0.get(host_id)?;
        if now > pending.deadline || pending.fingerprint != fingerprint || pending.session_id != session_id {
            return None;
        }
        Some(self.0.remove(host_id)?.action)
    }

    /// A new session for the host supersedes any earlier expectation.
    pub(super) fn clear_for(&mut self, host_id: &str) {
        self.0.remove(host_id);
    }

    /// Drops expectations that have outlived their grace period.
    pub(super) fn expire(&mut self, now: Instant) {
        self.0.retain(|_, pending| now <= pending.deadline);
    }
}

impl AppController {
    /// Asks a Host to shut down or sleep, after the user confirmed it. An
    /// accepted answer records the expectation for the disconnect that
    /// follows; a refusal keeps its reason, and no answer at all is
    /// reported separately.
    pub fn request_power(&mut self, host_id: String, action: PowerAction, cx: &mut Context<Self>) {
        let Some(record) = self.host(&host_id).cloned() else {
            return;
        };
        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        let session_id = self.host_client.current_session_id();
        let fingerprint = record.cert_fingerprint.clone();
        let answer = shared_runtime().spawn(power::request(
            transport,
            record,
            client_id,
            client_name,
            action,
        ));
        cx.spawn(async move |this, cx| {
            let outcome = match answer.await {
                Ok(Ok(result)) => Some(result),
                _ => None,
            };
            let _ = this.update(cx, |ctrl, cx| {
                let name = ctrl.host(&host_id).map_or_else(String::new, |h| h.host_name.clone());
                match outcome {
                    Some(result) if result.accepted => {
                        ctrl.pending_power_off.mark(
                            &host_id,
                            &fingerprint,
                            session_id,
                            action,
                            Instant::now(),
                        );
                        let action_name = match action {
                            PowerAction::Shutdown => tr::power_shutdown().to_string(),
                            PowerAction::Sleep => tr::power_sleep().to_string(),
                        };
                        ctrl.push_notice(NoticeLevel::Info, tr::power_sent(action_name, name));
                    }
                    Some(result) => {
                        let message = match result.reason.as_deref() {
                            Some("power_automation_prompt") => tr::power_automation_prompt().into(),
                            Some("power_permission_denied") => tr::power_denied().into(),
                            Some("power_unsupported") => tr::power_unsupported().into(),
                            // An explicit refusal from the Host, distinct
                            // from a missing reply below.
                            _ => tr::power_refused().into(),
                        };
                        ctrl.push_notice(NoticeLevel::Error, message);
                    }
                    None => ctrl.push_notice(NoticeLevel::Error, tr::power_failed().into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Wakes a Host over the local network from its recorded physical
    /// interfaces. No connection to the Host is involved.
    pub fn request_wake(&mut self, host_id: String, cx: &mut Context<Self>) {
        let Some(record) = self.host(&host_id).cloned() else {
            return;
        };
        let interfaces = record.wake_interfaces.clone();
        if interfaces.is_empty() {
            return;
        }
        let answer = shared_runtime().spawn(wake::wake(interfaces));
        cx.spawn(async move |this, cx| {
            let sent = answer.await.unwrap_or(Err(()));
            let _ = this.update(cx, |ctrl, cx| {
                let name = ctrl.host(&host_id).map_or_else(String::new, |h| h.host_name.clone());
                match sent {
                    Ok(_) => ctrl.push_notice(NoticeLevel::Info, tr::power_wake_sent(name)),
                    Err(()) => ctrl.push_notice(NoticeLevel::Error, tr::power_wake_failed(name)),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::PendingPowerOffs;
    use deskpane_protocol::PowerAction;
    use std::time::{Duration, Instant};

    fn at(seconds: u64) -> Instant {
        Instant::now() + Duration::from_secs(seconds)
    }

    #[test]
    fn an_accepted_request_explains_only_its_own_session() {
        let mut pending = PendingPowerOffs::default();
        pending.mark("host", "fp", 7, PowerAction::Shutdown, at(0));
        // A different connection generation is a new event.
        assert_eq!(pending.take_if_expected("host", "fp", 8, at(1)), None);
        assert_eq!(pending.take_if_expected("host", "fp", 7, at(1)), Some(PowerAction::Shutdown));
        // Taken once; a second disconnect is not explained again.
        assert_eq!(pending.take_if_expected("host", "fp", 7, at(2)), None);
    }

    #[test]
    fn a_repaired_pairing_does_not_inherit_the_expectation() {
        let mut pending = PendingPowerOffs::default();
        pending.mark("host", "old-fp", 7, PowerAction::Sleep, at(0));
        assert_eq!(pending.take_if_expected("host", "new-fp", 7, at(1)), None);
        assert_eq!(pending.take_if_expected("host", "old-fp", 7, at(1)), Some(PowerAction::Sleep));
    }

    #[test]
    fn the_expectation_expires_so_a_late_drop_still_reconnects() {
        let mut pending = PendingPowerOffs::default();
        pending.mark("host", "fp", 7, PowerAction::Shutdown, at(0));
        pending.expire(at(61));
        assert_eq!(pending.take_if_expected("host", "fp", 7, at(61)), None);
        // Without the tick, the deadline itself also refuses.
        pending.mark("host", "fp", 7, PowerAction::Shutdown, at(0));
        assert_eq!(pending.take_if_expected("host", "fp", 7, at(61)), None);
    }

    #[test]
    fn a_replacement_session_supersedes_the_expectation() {
        let mut pending = PendingPowerOffs::default();
        pending.mark("host", "fp", 7, PowerAction::Sleep, at(0));
        pending.clear_for("host");
        assert_eq!(pending.take_if_expected("host", "fp", 7, at(1)), None);
        // A request with no live session expects no disconnect.
        pending.mark("host", "fp", 0, PowerAction::Sleep, at(0));
        assert_eq!(pending.take_if_expected("host", "fp", 0, at(1)), None);
    }
}
