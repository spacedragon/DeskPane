//! Keeps the policy of a running Host in step with the state file, which other
//! Host processes and one-shot commands change too.
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

use crate::config::{HostState, PairedClient};
use crate::session::{HostControlCommand, HostRuntime};

const WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// How soon a change by another process is noticed while a session may use the
/// gamepad. Only the time stamp of the file is read that often.
const GAMEPAD_INTERVAL: Duration = Duration::from_millis(100);
/// The lock may be held for as long as another Host shares on demand.
#[cfg(target_os = "linux")]
const SWEEP_RETRY: Duration = Duration::from_secs(60);

/// A permission taken away on this Host. It applies at once, whatever the state
/// file says, and until it has been saved by `persist`. Device entries name the
/// credential, so a later pairing of the same device is not affected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Withdrawal {
    Pairing(Credential),
    Gamepad(Credential),
    Terminal(Credential),
    FileTransfer(Credential),
    DeviceClipboard(Credential),
    Control,
    Clipboard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Credential {
    pub client_id: String,
    pub auth_token: String,
}

impl Credential {
    /// The current one of a paired device.
    pub(crate) fn of(state: &HostState, client_id: &str) -> Option<Self> {
        state
            .paired_clients
            .iter()
            .find(|c| c.client_id == client_id)
            .map(|c| Self {
                client_id: c.client_id.clone(),
                auth_token: c.auth_token.clone(),
            })
    }

    pub(crate) fn matches(&self, client: &PairedClient) -> bool {
        client.client_id == self.client_id && client.auth_token == self.auth_token
    }

    pub(crate) fn grant_clipboard(&self, state: &mut HostState, _revision: u64) -> Option<()> {
        self.find(state)?.clipboard_enabled = true;
        // Preserve a withdrawal that took effect before a failed save.
        #[cfg(target_os = "linux")]
        if _revision > state.device_clipboard_revision(&self.client_id) {
            state
                .device_clipboard_revisions
                .insert(self.client_id.clone(), _revision);
        }
        Some(())
    }

    pub(crate) fn find<'a>(&self, state: &'a mut HostState) -> Option<&'a mut PairedClient> {
        state.paired_clients.iter_mut().find(|c| self.matches(c))
    }
}

impl HostState {
    pub(crate) fn device_clipboard_revision(&self, _id: &str) -> u64 {
        #[cfg(target_os = "linux")]
        return self
            .device_clipboard_revisions
            .get(_id)
            .copied()
            .unwrap_or(0);
        #[cfg(not(target_os = "linux"))]
        0
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn portal_clipboard_policy(&self, id: &str) -> u64 {
        if self.clipboard_blocked
            || !self
                .paired_clients
                .iter()
                .any(|c| c.client_id == id && c.clipboard_enabled)
        {
            return 0;
        }
        // Either kind of withdrawal advances this device's generation.
        self.clipboard_revision
            .wrapping_add(self.device_clipboard_revision(id))
            .wrapping_add(1)
            .max(1)
    }

    pub(crate) fn shared_clipboard_policy(&self, _id: &str) -> u64 {
        #[cfg(target_os = "linux")]
        return self.portal_clipboard_policy(_id);
        #[cfg(not(target_os = "linux"))]
        if self.clipboard_blocked {
            0
        } else {
            self.clipboard_revision.wrapping_add(1).max(1)
        }
    }

    fn apply_clipboard_change(
        &self,
        previous: &Self,
        old: &PairedClient,
        new: &PairedClient,
        files: &crate::file_transfer::FileClipboardOfferStore,
        transfers: &crate::image_transfer::ImageTransfers,
        notices: &tokio::sync::broadcast::Sender<HostControlCommand>,
    ) {
        let withdrawn = self.clipboard_withdrawn_since(previous, &old.client_id);
        if withdrawn || new.clipboard_enabled != old.clipboard_enabled {
            if withdrawn || !new.clipboard_enabled {
                files.clear_client(&old.client_id);
                transfers.clear_client(&old.client_id);
            }
            let _ = notices.send(HostControlCommand::SetClipboardEnabled {
                client_id: new.client_id.clone(),
                enabled: new.clipboard_enabled,
            });
        }
    }

    fn clipboard_withdrawn_since(&self, previous: &Self, id: &str) -> bool {
        self.device_clipboard_revision(id) != previous.device_clipboard_revision(id)
    }
}

impl Withdrawal {
    /// Returns whether this changed anything.
    fn apply(&self, state: &mut HostState) -> bool {
        match self {
            Self::Pairing(credential) => {
                let before = state.paired_clients.len();
                state.paired_clients.retain(|c| !credential.matches(c));
                let removed = state.paired_clients.len() != before;
                #[cfg(target_os = "linux")]
                if removed {
                    state
                        .device_clipboard_revisions
                        .remove(&credential.client_id);
                }
                removed
            }
            Self::Gamepad(credential) => credential.find(state).is_some_and(|c| {
                let granted = std::mem::take(&mut c.gamepad_enabled);
                c.gamepad_revision = c.gamepad_revision.wrapping_add(granted.into());
                granted
            }),
            Self::Terminal(credential) => credential
                .find(state)
                .is_some_and(|c| std::mem::take(&mut c.terminal_enabled)),
            Self::FileTransfer(credential) => credential
                .find(state)
                .is_some_and(|c| std::mem::take(&mut c.file_transfer_enabled)),
            Self::DeviceClipboard(credential) => {
                let granted = credential
                    .find(state)
                    .is_some_and(|c| std::mem::take(&mut c.clipboard_enabled));
                #[cfg(target_os = "linux")]
                if granted {
                    let revision = state
                        .device_clipboard_revisions
                        .entry(credential.client_id.clone())
                        .or_default();
                    *revision = revision.wrapping_add(1);
                }
                granted
            }
            Self::Control => std::mem::take(&mut state.control_enabled),
            Self::Clipboard => {
                let allowed = !std::mem::replace(&mut state.clipboard_blocked, true);
                state.clipboard_revision = state.clipboard_revision.wrapping_add(allowed.into());
                allowed
            }
        }
    }

    fn credential(&self) -> Option<&Credential> {
        match self {
            Self::Pairing(c)
            | Self::Gamepad(c)
            | Self::Terminal(c)
            | Self::FileTransfer(c)
            | Self::DeviceClipboard(c) => Some(c),
            Self::Control | Self::Clipboard => None,
        }
    }
}

/// Keep Linux's pairing lock through the synchronous nearby handoff.
/// An on-demand or offline Host already owns it for its lifetime.
pub(crate) struct SavedPairing {
    _lock: Option<crate::config::FileLock>,
}

impl SavedPairing {
    pub(crate) fn rollback(
        self,
        runtime: &HostRuntime,
        current: &mut HostState,
        grant: Credential,
    ) -> Result<(), String> {
        let withdrawal = Withdrawal::Pairing(grant);
        runtime.stage_withdrawal(current, &withdrawal);
        runtime.persist_locked(current, &withdrawal)
    }
}

impl HostRuntime {
    /// The only way to save policy. Applies one change to the latest saved
    /// state, never to the copy in memory, and then adopts the result. `None`
    /// from `change` saves nothing. On an error memory is left as it was.
    /// Unsaved withdrawals stay in force but are not saved along with it.
    pub(crate) fn change_state<T>(
        &self,
        current: &mut HostState,
        change: impl FnOnce(&mut HostState) -> Option<T>,
    ) -> Result<Option<T>, String> {
        let (latest, result) = self.store.update_state(change).map_err(|e| e.to_string())?;
        self.adopt_latest(current, latest);
        Ok(result)
    }

    fn adopt_latest(&self, current: &mut HostState, mut latest: HostState) {
        for withdrawal in self.unsaved.lock().unwrap().iter() {
            withdrawal.apply(&mut latest);
        }
        self.adopt(current, latest);
    }

    /// Adopts what other processes saved.
    pub(crate) fn refresh_state(&self, current: &mut HostState) -> Result<(), String> {
        self.change_state(current, |_| None::<()>).map(|_| ())
    }

    /// Takes effect before anything is written. If saving fails it stays in
    /// force, and `watch_state` tries again.
    pub(crate) fn withdraw(
        &self,
        current: &mut HostState,
        withdrawal: Withdrawal,
    ) -> Result<(), String> {
        self.stage_withdrawal(current, &withdrawal);
        self.persist(current, &withdrawal)
    }

    fn stage_withdrawal(&self, current: &mut HostState, withdrawal: &Withdrawal) {
        let mut next = current.clone();
        withdrawal.apply(&mut next);
        {
            let mut unsaved = self.unsaved.lock().unwrap();
            if !unsaved.contains(withdrawal) {
                unsaved.push(withdrawal.clone());
            }
        }
        self.adopt(current, next);
    }

    /// Saves one withdrawal, at first and on every retry. A revocation needs
    /// the pairing lock and also removes the saved portal consent.
    fn persist(&self, current: &mut HostState, withdrawal: &Withdrawal) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        let _lock = match withdrawal {
            Withdrawal::Pairing(_) => self.lock_pairings()?,
            _ => None,
        };
        self.persist_locked(current, withdrawal)
    }

    fn persist_locked(&self, current: &mut HostState, withdrawal: &Withdrawal) -> Result<(), String> {
        self.change_state(current, |latest| withdrawal.apply(latest).then_some(()))?;
        #[cfg(target_os = "linux")]
        if let Withdrawal::Pairing(credential) = withdrawal {
            // Consent given to a newer pairing is not ours to remove.
            if Credential::of(current, &credential.client_id).is_none() {
                self.disable_linux_share(Some(&credential.client_id), true)?;
            }
        }
        self.unsaved.lock().unwrap().retain(|w| w != withdrawal);
        Ok(())
    }

    /// Gives back what `withdrawal` took. Takes effect only once it is saved.
    pub(crate) fn grant(
        &self,
        current: &mut HostState,
        withdrawal: Withdrawal,
        change: impl FnOnce(&mut HostState) -> Option<()>,
    ) -> Result<bool, String> {
        let before = self.unsaved.lock().unwrap().clone();
        self.unsaved.lock().unwrap().retain(|w| *w != withdrawal);
        let result = self.change_state(current, change);
        if result.is_err() {
            *self.unsaved.lock().unwrap() = before;
        }
        result.map(|granted| granted.is_some())
    }

    /// Revocations of this device that could not be saved yet.
    pub(crate) fn unsaved_revocations(&self, client_id: &str) -> Vec<Withdrawal> {
        let unsaved = self.unsaved.lock().unwrap();
        unsaved
            .iter()
            .filter(|w| matches!(w, Withdrawal::Pairing(c) if c.client_id == client_id))
            .cloned()
            .collect()
    }

    pub(crate) fn device_limit_reached(&self, state: &HostState, id: &str) -> bool {
        if !self.system_service || state.paired_clients.len() < crate::local::MAX_DEVICES {
            return false;
        }
        // matches_peer reserves this namespace for authenticated QUIC peers.
        // Never look up a self-reported TLS ID to decide whether there is room.
        !id.starts_with(deskpane_iroh::PREFIX)
            || state.paired_clients.iter().filter(|c| c.client_id != id).count()
                >= crate::local::MAX_DEVICES
    }

    /// Saves a new pairing. One that replaces a saved credential needs the same
    /// lock as a revocation and removes the old portal consent first. If either
    /// fails, the old pairing stays as it was and pairing can be repeated.
    /// Nearby requests require the lock even for a first pairing, for rollback.
    pub(crate) fn pair(
        &self,
        current: &mut HostState,
        client: PairedClient,
        only_new: bool,
        commit: impl FnOnce() -> bool,
    ) -> Result<Option<SavedPairing>, String> {
        #[cfg(target_os = "linux")]
        let lock = if only_new { Ok(self.lock_pairings()?) } else { self.lock_pairings() };
        let id = client.client_id.clone();
        // A device whose revocation is not saved yet is no longer paired.
        let revoked = self.unsaved_revocations(&id);
        let failure = std::cell::OnceCell::<String>::new();
        let (latest, saved) = self.store.update_state_if(|latest| {
            // Recheck under the store lock. A new service credential must
            // always fit in the panel and have an ID the pipe can revoke.
            if !latest.control_enabled {
                return None;
            }
            if !crate::local::valid_device_id(&id) || self.device_limit_reached(latest, &id) {
                return None;
            }
            if let Some(old) = Credential::of(latest, &id).map(Withdrawal::Pairing) {
                if only_new && !revoked.contains(&old) {
                    return None;
                }
                #[cfg(target_os = "linux")]
                if let Err(e) = lock
                    .as_ref()
                    .map_or_else(|refused| Err(refused.clone()), |_| self.forget_consent(&id))
                {
                    let _ = failure.set(e);
                    return None;
                }
            }
            latest.paired_clients.retain(|c| c.client_id != id);
            #[cfg(target_os = "linux")]
            latest.device_clipboard_revisions.remove(&id);
            latest.paired_clients.push(client);
            Some(())
        }, commit).map_err(|e| e.to_string())?;
        self.adopt_latest(current, latest);
        if let Some(e) = failure.into_inner() {
            return Err(e);
        }
        if saved.is_some() {
            // They named the credential that is now gone for good.
            let mut unsaved = self.unsaved.lock().unwrap();
            unsaved.retain(|w| w.credential().is_none_or(|c| c.client_id != id));
        }
        Ok(saved.map(|()| SavedPairing {
            #[cfg(target_os = "linux")]
            _lock: lock.ok().flatten(),
            #[cfg(not(target_os = "linux"))]
            _lock: None,
        }))
    }

    fn synchronize(&self, current: &mut HostState) -> Result<(), String> {
        let unsaved = self.unsaved.lock().unwrap().clone();
        let mut result = self.refresh_state(current);
        for withdrawal in &unsaved {
            result = result.and(self.persist(current, withdrawal));
        }
        result
    }

    /// Exercise the policy commit point without a store or a watcher.
    #[cfg(test)]
    pub(crate) async fn adopt_for_test(&self, update: impl FnOnce(&mut HostState)) {
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        update(&mut next);
        self.adopt(&mut state, next);
    }

    /// Ends everything that `next` no longer permits. The caller holds the
    /// state lock, so a connection authorized later never sees these commands.
    fn adopt(&self, current: &mut HostState, next: HostState) {
        if current.control_enabled && !next.control_enabled {
            self.pairing_codes.lock().unwrap().active = None;
            self.revoke_text_control();
        }
        let mut terminal_access_changed = false;
        for old in &current.paired_clients {
            let kept = next
                .paired_clients
                .iter()
                .find(|c| c.client_id == old.client_id && c.auth_token == old.auth_token);
            // End the source under the policy lock even if control or the
            // device switch is back on by the time the session reads its mail.
            if !next.control_enabled || kept.is_none_or(|c| !c.clipboard_enabled)
                || next.clipboard_withdrawn_since(current, &old.client_id)
            {
                self.stop_clipboard_source(&old.client_id);
            }
            // Directly, so it never waits for the session to read a command.
            let same_grant = kept.is_some_and(|c| {
                c.gamepad_enabled && c.gamepad_revision == old.gamepad_revision
            });
            if old.gamepad_enabled && !same_grant {
                self.gamepad.lock().unwrap().revoke(&old.client_id);
            }
            match kept {
                None => {
                    // Saved consent is removed by `persist` and `pair`, which
                    // hold the lock for it.
                    #[cfg(target_os = "linux")]
                    let _ = self.disable_linux_share(Some(&old.client_id), false);
                    self.terminals.close_client(&old.client_id);
                    self.file_transfers.close_client(&old.client_id);
                    self.file_clipboard_offers.clear_client(&old.client_id);
                    self.image_transfers.clear_client(&old.client_id);
                    if let Some(relay) = &self.service_clipboard {
                        relay.stop_images_for(&old.client_id);
                    }
                    let _ = self
                        .control_tx
                        .send(HostControlCommand::RevokeClient(old.client_id.clone()));
                }
                Some(new) => {
                    if new.terminal_enabled != old.terminal_enabled {
                        if !new.terminal_enabled {
                            self.terminals.close_client(&old.client_id);
                        }
                        terminal_access_changed = true;
                    }
                    if new.file_transfer_enabled != old.file_transfer_enabled {
                        if !new.file_transfer_enabled {
                            self.file_transfers.close_client(&old.client_id);
                            self.file_clipboard_offers.clear_client(&old.client_id);
                        }
                        let _ = self.control_tx.send(HostControlCommand::FileTransferAccessChanged {
                            client_id: old.client_id.clone(),
                            enabled: new.file_transfer_enabled,
                        });
                    }
                    next.apply_clipboard_change(
                        current, old, new, &self.file_clipboard_offers,
                        &self.image_transfers, &self.control_tx,
                    );
                    if !new.clipboard_enabled || next.clipboard_withdrawn_since(current, &old.client_id) {
                        if let Some(relay) = &self.service_clipboard {
                            relay.stop_images_for(&old.client_id);
                        }
                    }
                }
            }
        }
        if terminal_access_changed {
            let _ = self
                .control_tx
                .send(HostControlCommand::TerminalAccessChanged);
        }
        if next.control_enabled != current.control_enabled {
            if !next.control_enabled {
                self.gamepad.lock().unwrap().reset();
                #[cfg(target_os = "linux")]
                let _ = self.disable_linux_share(None, false);
                self.terminals.close_all();
                self.file_transfers.close_all();
                self.file_clipboard_offers.clear_all();
                self.image_transfers.withdraw();
                if let Some(relay) = &self.service_clipboard {
                    relay.want_images(false);
                }
                // Keep the switch of a managed Host in step.
                if let Some(gate) = &self.service_gate {
                    gate.send_if_modified(std::mem::take);
                }
            }
            let _ = self
                .control_tx
                .send(HostControlCommand::SetControlEnabled(next.control_enabled));
        }
        if next.clipboard_blocked != current.clipboard_blocked
            || next.clipboard_revision != current.clipboard_revision
        {
            self.file_clipboard_offers.clear_all();
            self.image_transfers.withdraw();
            if let Some(clipboard) = &self.service_clipboard {
                clipboard.allow(!next.clipboard_blocked);
            }
            let _ = self.control_tx.send(HostControlCommand::ClipboardPolicyChanged);
        }
        *current = next;
    }

    /// Runs for as long as the Host listens. New connections read the saved
    /// state themselves. This ends the ones that are already open.
    pub(crate) async fn watch_state(&self) {
        let mut failing = false;
        let mut seen = None;
        #[cfg(target_os = "linux")]
        let mut sweep_at = Some(Instant::now());
        loop {
            let mut waited = Duration::ZERO;
            while waited < WATCH_INTERVAL {
                let claimed = self.gamepad.lock().unwrap().claimed();
                let step = if claimed { GAMEPAD_INTERVAL } else { WATCH_INTERVAL };
                tokio::time::sleep(step).await;
                waited += step;
                if claimed && self.store.modified() != seen {
                    break;
                }
            }
            // Before reading, so that a later change is noticed next time.
            seen = self.store.modified();
            let mut state = self.state.lock().await;
            let result = self.synchronize(&mut state);
            #[cfg(target_os = "linux")]
            if result.is_ok() && sweep_at.is_some_and(|at| at <= Instant::now()) {
                sweep_at = self.sweep_consent().err().map(|e| {
                    tracing::debug!("portal consent is not cleaned up yet: {e}");
                    Instant::now() + SWEEP_RETRY
                });
            }
            drop(state);
            if let (Err(e), false) = (&result, failing) {
                tracing::warn!("cannot synchronize the saved policy: {e}");
            }
            failing = result.is_err();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(target_os = "linux")]
    mod reader;
    use super::*;
    use crate::{config::HostStore, desktop::mock::MockDesktopBackend};
    use std::sync::Arc;

    #[cfg(target_os = "linux")]
    fn two_devices() -> HostState {
        serde_json::from_value(serde_json::json!({
            "host_id": "model", "host_name": "model", "control_enabled": true,
            "paired_clients": [
                {"client_id":"one","client_name":"A","auth_token":"a","clipboard_enabled":true,"paired_at_unix":1},
                {"client_id":"two","client_name":"B","auth_token":"b","clipboard_enabled":true,"paired_at_unix":1}
            ]
        })).unwrap()
    }

    #[cfg(target_os = "linux")]
    pub(crate) mod storage {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use tokio::sync::broadcast::error::TryRecvError;

        pub(crate) fn hosts() -> (tempfile::TempDir, HostRuntime, HostRuntime) {
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            HostStore::new(dir.path())
                .unwrap()
                .save_state(&two_devices())
                .unwrap();
            let open = || {
                let store = HostStore::new(dir.path()).unwrap();
                let state = store.read_current().unwrap();
                HostRuntime::new(
                    store,
                    state,
                    Arc::new(MockDesktopBackend::default()),
                    false,
                    None,
                )
            };
            let (writer, reader) = (open(), open());
            (dir, writer, reader)
        }

        fn check(state: &HostState, enabled: bool, revision: u64) {
            let granted = |id: &str| {
                state
                    .paired_clients
                    .iter()
                    .find(|c| c.client_id == id)
                    .unwrap()
                    .clipboard_enabled
            };
            assert_eq!(granted("one"), enabled);
            assert!(granted("two"));
            assert_eq!(state.clipboard_revision, 0);
            assert_eq!(state.device_clipboard_revision("one"), revision);
            assert_eq!(state.device_clipboard_revision("two"), 0);
            assert_eq!(
                state.shared_clipboard_policy("one"),
                if enabled { revision + 1 } else { 0 }
            );
            assert_eq!(state.shared_clipboard_policy("two"), 1);
        }

        #[tokio::test]
        async fn missed_withdrawal_reaches_only_its_device() {
            let (_dir, writer, reader) = hosts();
            let mut notices = reader.control_tx.subscribe();
            let mut current = reader.state.lock().await;
            check(&current, true, 0);
            assert!(writer
                .set_clipboard_enabled("one", "a", false)
                .await
                .unwrap());
            check(&writer.store.read_current().unwrap(), false, 1);
            assert!(writer
                .set_clipboard_enabled("one", "a", true)
                .await
                .unwrap());

            // The reader only sees the reopened grant.
            reader.refresh_state(&mut current).unwrap();
            check(&current, true, 1);
            assert!(matches!(
                notices.try_recv().unwrap(),
                HostControlCommand::SetClipboardEnabled { client_id, enabled: true } if client_id == "one"
            ));
            reader.synchronize(&mut current).unwrap();
            check(&current, true, 1);
            assert!(writer
                .set_clipboard_enabled("one", "a", true)
                .await
                .unwrap());
            reader.refresh_state(&mut current).unwrap();
            check(&current, true, 1);
            writer
                .store
                .update_state(|state| {
                    state.host_name = "renamed".into();
                    Some(())
                })
                .unwrap();
            reader.synchronize(&mut current).unwrap();
            assert_eq!(current.host_name, "renamed");
            check(&current, true, 1);
            check(&reader.store.read_current().unwrap(), true, 1);
            assert!(matches!(notices.try_recv(), Err(TryRecvError::Empty)));
        }

        #[tokio::test]
        async fn one_refresh_fences_old_work_and_preserves_the_other_route() {
            use crate::session::DesktopControls;
            use std::sync::atomic::{AtomicBool, Ordering};

            let (_dir, writer, reader) = hosts();
            let mut a = DesktopControls::new(reader.control_tx.subscribe(), "one");
            let mut b = DesktopControls::new(reader.control_tx.subscribe(), "two");
            let hello = deskpane_protocol::Hello {
                client_id: "one".into(),
                client_name: "A".into(),
                auth_token: "a".into(),
                capabilities: Default::default(),
                session: None,
            };
            let old_image = reader.image_clipboard_generation(&hello).await;
            let writing = reader.image_transfers.grant("one");
            assert!(writing.holds());

            // The registered route belongs to B throughout the device change.
            let route = Arc::new(AtomicBool::new(true));
            *reader.image_transfers.route.lock().unwrap() = Some(("two".into(), route.clone()));
            let mut state = reader.state.lock().await;
            check(&state, true, 0);
            let old_text = state.shared_clipboard_policy("one");
            let original = state.shared_clipboard_policy("two");
            assert_eq!(old_image, old_text);
            assert!(a.keep_route(state.portal_clipboard_policy("one"), old_text));
            assert!(b.keep_route(state.portal_clipboard_policy("two"), original));

            for enabled in [false, true] {
                assert!(writer
                    .set_clipboard_enabled("one", "a", enabled)
                    .await
                    .unwrap());
                check(&writer.store.read_current().unwrap(), enabled, 1);
            }
            reader.refresh_state(&mut state).unwrap();
            check(&state, true, 1);
            let fresh = state.shared_clipboard_policy("one");
            assert_ne!(fresh, old_text);
            assert!(!writing.holds());
            assert!(b.keep_route(state.portal_clipboard_policy("two"), original));
            assert!(route.load(Ordering::Acquire));
            assert!(reader
                .image_transfers
                .route
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(id, live)| id == "two" && Arc::ptr_eq(live, &route)));

            // Drain A's notice so the queue alone cannot reject the stale grant.
            assert!(!a.keep_route(fresh, fresh));
            assert!(matches!(
                a.recv().await.unwrap(),
                HostControlCommand::SetClipboardEnabled { client_id, enabled: true } if client_id == "one"
            ));
            let current = state.portal_clipboard_policy("one");
            assert!(!a.keep_route(current, old_text));
            assert!(a.keep_route(current, fresh));
            drop(state);
            let new_image = reader.image_clipboard_generation(&hello).await;
            assert_ne!(new_image, old_image);
            assert_eq!(new_image, fresh);
            let renewed = reader.image_transfers.grant("one");
            assert!(renewed.holds());
            assert!(!writing.holds());

            reader.set_clipboard_allowed(false).await.unwrap();
            assert!(!renewed.holds());
            assert!(!route.load(Ordering::Acquire));
            assert_eq!(reader.image_clipboard_generation(&hello).await, 0);
            let state = reader.state.lock().await;
            assert_eq!(state.shared_clipboard_policy("one"), 0);
            assert_eq!(state.shared_clipboard_policy("two"), 0);
            assert!(!a.keep_route(state.portal_clipboard_policy("one"), fresh));
            assert!(!b.keep_route(state.portal_clipboard_policy("two"), original));
        }

        #[tokio::test]
        async fn failed_saves_keep_the_withdrawal_until_retry() {
            let (_dir, writer, reader) = hosts();
            writer.store.fail_next_write();
            assert!(writer
                .set_clipboard_enabled("one", "a", false)
                .await
                .is_err());
            check(&*writer.state.lock().await, false, 1);
            check(&reader.store.read_current().unwrap(), true, 0);

            // A failed grant must leave the pending withdrawal in force.
            let mut notices = writer.control_tx.subscribe();
            writer.store.fail_next_write();
            assert!(writer
                .set_clipboard_enabled("one", "a", true)
                .await
                .is_err());
            check(&*writer.state.lock().await, false, 1);
            check(&reader.store.read_current().unwrap(), true, 0);
            assert!(matches!(notices.try_recv(), Err(TryRecvError::Empty)));

            {
                let mut current = writer.state.lock().await;
                writer.synchronize(&mut current).unwrap();
                check(&current, false, 1);
                assert!(writer.unsaved.lock().unwrap().is_empty());
            }
            check(&reader.store.read_current().unwrap(), false, 1);
            assert!(writer
                .set_clipboard_enabled("one", "a", true)
                .await
                .unwrap());
            check(&*writer.state.lock().await, true, 1);
            check(&reader.store.read_current().unwrap(), true, 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unrelated_refresh_preserves_image_route() {
        use crate::session::DesktopControls;
        use tokio::sync::broadcast;

        let mut state = two_devices();
        let (tx, rx) = broadcast::channel(8);
        let mut controls = DesktopControls::new(rx, "two");
        let policy = state.portal_clipboard_policy("two");
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let route = |controls: &mut DesktopControls, state: &HostState| {
            controls
                .keep_route(state.portal_clipboard_policy("two"), policy)
                .then(|| live.clone())
        };
        let old = route(&mut controls, &state).unwrap();
        let a = Credential::of(&state, "one").unwrap();
        assert!(Withdrawal::DeviceClipboard(a.clone()).apply(&mut state));
        a.grant_clipboard(&mut state, 0).unwrap();
        for _ in 0..2 {
            tx.send(HostControlCommand::SetClipboardEnabled {
                client_id: "one".into(),
                enabled: true,
            }).unwrap();
        }
        assert_eq!(state.portal_clipboard_policy("two"), policy);
        assert!(route(&mut controls, &state).is_some_and(|new| Arc::ptr_eq(&old, &new)));
        assert!(route(&mut controls, &state).is_some());
        let receive = |controls: &mut DesktopControls| {
            use std::task::{Context, Poll, Waker};
            let mut future = std::pin::pin!(controls.recv());
            match std::future::Future::poll(future.as_mut(), &mut Context::from_waker(Waker::noop())) {
                Poll::Ready(cmd) => cmd,
                Poll::Pending => panic!("missing buffered control"),
            }
        };
        tx.send(HostControlCommand::SetClipboardEnabled {
            client_id: "two".into(),
            enabled: false,
        }).unwrap();
        tx.send(HostControlCommand::ClipboardPolicyChanged).unwrap();
        assert!(route(&mut controls, &state).is_none());
        assert!(matches!(receive(&mut controls),
            Ok(HostControlCommand::SetClipboardEnabled { enabled: false, .. })));
        assert!(route(&mut controls, &state).is_none());
        assert!(route(&mut controls, &state).is_none());
        assert!(matches!(receive(&mut controls), Ok(HostControlCommand::ClipboardPolicyChanged)));
        assert!(Withdrawal::Clipboard.apply(&mut state));
        assert!(route(&mut controls, &state).is_none());
        state.clipboard_blocked = false;
        assert!(route(&mut controls, &state).is_none());
        for _ in 0..9 {
            tx.send(HostControlCommand::SetControlEnabled(false)).unwrap();
        }
        assert!(!controls.keep_route(2, 2));
        assert!(matches!(receive(&mut controls), Err(broadcast::error::RecvError::Lagged(1))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_policy_tracks_device_withdrawals() {
        let mut state = two_devices();
        assert!(state.device_clipboard_revisions.is_empty());
        let check = |state: &HostState, a, b| {
            for (id, expected) in [("one", a), ("two", b)] {
                assert_eq!(state.portal_clipboard_policy(id), expected);
                assert_eq!(state.shared_clipboard_policy(id), expected, "{id}");
            }
        };
        check(&state, 1, 1);
        let device = Credential::of(&state, "one").unwrap();
        device.grant_clipboard(&mut state, 0).unwrap();
        state.host_name.push('x');
        check(&state, 1, 1);
        let off = Withdrawal::DeviceClipboard(device.clone());
        assert!(off.apply(&mut state));
        assert!(!off.apply(&mut state));
        let disabled = state.clone();
        device.grant_clipboard(&mut state, 0).unwrap();
        check(&state, 2, 1);
        check(&disabled, 0, 1);
        assert!(Withdrawal::Clipboard.apply(&mut state));
        assert!(!Withdrawal::Clipboard.apply(&mut state));
        check(&state, 0, 0);
        state.clipboard_blocked = false;
        check(&state, 3, 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn device_clipboard_revision_survives_a_missed_withdrawal() {
        // In-memory legacy JSON only. No store, runtime, desktop or transport.
        let previous = two_devices();
        let round_trip = |state: &HostState| -> HostState {
            serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap()
        };
        let mut saved = round_trip(&previous);
        let device = Credential::of(&saved, "one").unwrap();
        let withdrawal = Withdrawal::DeviceClipboard(device.clone());
        let old = previous.portal_clipboard_policy("one");
        assert_eq!(old, 1);
        device.grant_clipboard(&mut saved, 0).unwrap();
        assert!(!saved.clipboard_withdrawn_since(&previous, "one"));
        assert!(withdrawal.apply(&mut saved));
        assert!(!withdrawal.apply(&mut saved));
        assert_eq!(saved.portal_clipboard_policy("one"), 0);
        let mut reopened = round_trip(&saved);
        device.grant_clipboard(&mut reopened, 0).unwrap();
        let next = round_trip(&reopened);
        assert!(next.clipboard_withdrawn_since(&previous, "one"));
        assert!(!next.clipboard_withdrawn_since(&saved, "one"));
        assert_eq!(next.portal_clipboard_policy("one"), old + 1);
        assert_eq!(next.clipboard_revision, previous.clipboard_revision);
        assert!(!next.clipboard_withdrawn_since(&previous, "two"));
        assert_eq!(
            next.portal_clipboard_policy("two"),
            previous.portal_clipboard_policy("two")
        );

        let mut retry = previous.clone();
        device
            .grant_clipboard(&mut retry, saved.device_clipboard_revision("one"))
            .unwrap();
        assert_eq!(retry.portal_clipboard_policy("one"), old + 1);
        assert!(Withdrawal::Clipboard.apply(&mut retry));
        assert_eq!(retry.portal_clipboard_policy("one"), 0);
        retry.clipboard_blocked = false;
        assert_eq!(retry.portal_clipboard_policy("one"), old + 2);
        assert_eq!(retry.portal_clipboard_policy("two"), old + 1);
        assert!(Withdrawal::Pairing(device).apply(&mut retry));
        assert_eq!(retry.device_clipboard_revision("one"), 0);
    }

    #[tokio::test]
    async fn a_claim_ends_even_if_both_the_withdrawal_and_a_new_grant_were_missed() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = || {
            let store = HostStore::new(dir.path()).unwrap();
            let state = store.load_state().unwrap();
            let desktop = Arc::new(MockDesktopBackend::default());
            HostRuntime::new(store, state, desktop, false, None)
        };
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        for id in ["one", "two"] {
            state.paired_clients.push(PairedClient {
                client_id: id.into(),
                client_name: id.into(),
                auth_token: "token".into(),
                clipboard_enabled: false,
                gamepad_enabled: true,
                gamepad_revision: 0,
                terminal_enabled: false,
                file_transfer_enabled: false,
                paired_at_unix: 1,
            });
        }
        store.save_state(&state).unwrap();
        let (host, other) = (runtime(), runtime());
        let open: crate::gamepad::Open = Arc::new(|| Err("unused".into()));
        host.gamepad.lock().unwrap().claim("one", open);
        for (id, claimed) in [("two", true), ("one", false)] {
            other.set_gamepad_enabled(id, false).await.unwrap();
            other.set_gamepad_enabled(id, true).await.unwrap();
            let mut state = host.state.lock().await;
            host.refresh_state(&mut state).unwrap();
            assert!(state.paired_clients.iter().all(|c| c.gamepad_enabled));
            assert_eq!(host.gamepad.lock().unwrap().claimed(), claimed, "{id}");
        }
    }
}
