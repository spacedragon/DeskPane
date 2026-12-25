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
    /// Keyboard and mouse never outlast the view.
    DesktopView(Credential),
    DesktopInput(Credential),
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

    pub(crate) fn find<'a>(&self, state: &'a mut HostState) -> Option<&'a mut PairedClient> {
        state.paired_clients.iter_mut().find(|c| self.matches(c))
    }
}

impl Withdrawal {
    /// Returns whether this changed anything.
    fn apply(&self, state: &mut HostState) -> bool {
        match self {
            Self::Pairing(credential) => {
                let before = state.paired_clients.len();
                state.paired_clients.retain(|c| !credential.matches(c));
                state.paired_clients.len() != before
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
            Self::DeviceClipboard(credential) => credential
                .find(state)
                .is_some_and(|c| std::mem::take(&mut c.clipboard_enabled)),
            Self::DesktopView(credential) => credential.find(state).is_some_and(|c| {
                std::mem::take(&mut c.desktop_share) != Default::default()
            }),
            Self::DesktopInput(credential) => credential
                .find(state)
                .is_some_and(|c| std::mem::take(&mut c.desktop_share.input)),
            Self::Control => std::mem::take(&mut state.control_enabled),
            Self::Clipboard => !std::mem::replace(&mut state.clipboard_blocked, true),
        }
    }

    fn credential(&self) -> Option<&Credential> {
        match self {
            Self::Pairing(c)
            | Self::Gamepad(c)
            | Self::Terminal(c)
            | Self::FileTransfer(c)
            | Self::DeviceClipboard(c)
            | Self::DesktopView(c)
            | Self::DesktopInput(c) => Some(c),
            Self::Control | Self::Clipboard => None,
        }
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
        let (mut latest, result) = self.store.update_state(change).map_err(|e| e.to_string())?;
        for withdrawal in self.unsaved.lock().unwrap().iter() {
            withdrawal.apply(&mut latest);
        }
        self.adopt(current, latest);
        Ok(result)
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
        let mut next = current.clone();
        withdrawal.apply(&mut next);
        {
            let mut unsaved = self.unsaved.lock().unwrap();
            if !unsaved.contains(&withdrawal) {
                unsaved.push(withdrawal.clone());
            }
        }
        self.adopt(current, next);
        self.persist(current, &withdrawal)
    }

    /// Saves one withdrawal, at first and on every retry. A revocation needs
    /// the pairing lock and also removes the saved portal consent.
    fn persist(&self, current: &mut HostState, withdrawal: &Withdrawal) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        let _lock = match withdrawal {
            Withdrawal::Pairing(_) => self.lock_pairings()?,
            _ => None,
        };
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

    /// Saves a new pairing. One that replaces a saved credential needs the same
    /// lock as a revocation and removes the old portal consent first. If either
    /// fails, the old pairing stays as it was and pairing can be repeated.
    /// `only_new` refuses a device that is still paired, with `false`.
    pub(crate) fn pair(
        &self,
        current: &mut HostState,
        client: PairedClient,
        only_new: bool,
    ) -> Result<bool, String> {
        #[cfg(target_os = "linux")]
        let lock = self.lock_pairings();
        let id = client.client_id.clone();
        // A device whose revocation is not saved yet is no longer paired.
        let revoked = self.unsaved_revocations(&id);
        let failure = std::cell::OnceCell::<String>::new();
        let saved = self.change_state(current, |latest| {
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
            latest.paired_clients.push(client);
            Some(())
        })?;
        if let Some(e) = failure.into_inner() {
            return Err(e);
        }
        if saved.is_some() {
            // They named the credential that is now gone for good.
            let mut unsaved = self.unsaved.lock().unwrap();
            unsaved.retain(|w| w.credential().is_none_or(|c| c.client_id != id));
        }
        Ok(saved.is_some())
    }

    fn synchronize(&self, current: &mut HostState) -> Result<(), String> {
        let unsaved = self.unsaved.lock().unwrap().clone();
        let mut result = self.refresh_state(current);
        for withdrawal in &unsaved {
            result = result.and(self.persist(current, withdrawal));
        }
        result
    }

    /// Ends everything that `next` no longer permits. The caller holds the
    /// state lock, so a connection authorized later never sees these commands.
    fn adopt(&self, current: &mut HostState, next: HostState) {
        let mut terminal_access_changed = false;
        for old in &current.paired_clients {
            let kept = next
                .paired_clients
                .iter()
                .find(|c| c.client_id == old.client_id && c.auth_token == old.auth_token);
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
                    let _ = self
                        .control_tx
                        .send(HostControlCommand::RevokeClient(old.client_id.clone()));
                }
                Some(new) => {
                    // Less than this desktop session was granted. The device
                    // can open it again with what is left.
                    #[cfg(target_os = "linux")]
                    if self.sharing_by_grant()
                        && (old.desktop_share.view && !new.desktop_share.view
                            || old.desktop_share.input && !new.desktop_share.input)
                    {
                        let _ = self.disable_linux_share(Some(&old.client_id), false);
                    }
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
                    if new.clipboard_enabled != old.clipboard_enabled {
                        if !new.clipboard_enabled {
                            self.file_clipboard_offers.clear_client(&old.client_id);
                        }
                        let _ = self
                            .control_tx
                            .send(HostControlCommand::SetClipboardEnabled {
                                client_id: new.client_id.clone(),
                                enabled: new.clipboard_enabled,
                            });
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
                // Keep the switch of a managed Host in step.
                if let Some(gate) = &self.service_gate {
                    gate.send_if_modified(std::mem::take);
                }
            }
            let _ = self
                .control_tx
                .send(HostControlCommand::SetControlEnabled(next.control_enabled));
        }
        if next.clipboard_blocked != current.clipboard_blocked {
            let _ = self.control_tx.send(HostControlCommand::ClipboardPolicyChanged);
            if next.clipboard_blocked {
                self.file_clipboard_offers.clear_all();
            }
            if let Some(clipboard) = &self.service_clipboard {
                clipboard.allow(!next.clipboard_blocked);
            }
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
mod tests {
    use super::*;
    use crate::{config::HostStore, desktop::mock::MockDesktopBackend};
    use std::sync::Arc;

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
                desktop_share: Default::default(),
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
