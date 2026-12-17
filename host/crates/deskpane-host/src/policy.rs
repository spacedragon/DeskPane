//! Keeps the policy of a running Host in step with the state file, which other
//! Host processes and one-shot commands change too.
use std::time::Duration;

use crate::config::HostState;
use crate::session::{HostControlCommand, HostRuntime};

const WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// A permission taken away locally. It applies at once and stays applied on top
/// of whatever the state file says until a save succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Withdrawal {
    /// Names the credential, so a later pairing of the same device survives.
    Pairing {
        client_id: String,
        auth_token: String,
    },
    Terminal {
        client_id: String,
        auth_token: String,
    },
    Control,
    Clipboard,
}

impl Withdrawal {
    fn apply(&self, state: &mut HostState) {
        match self {
            Self::Pairing {
                client_id,
                auth_token,
            } => state
                .paired_clients
                .retain(|c| c.client_id != *client_id || c.auth_token != *auth_token),
            Self::Terminal {
                client_id,
                auth_token,
            } => {
                for client in &mut state.paired_clients {
                    if client.client_id == *client_id && client.auth_token == *auth_token {
                        client.terminal_enabled = false;
                    }
                }
            }
            Self::Control => state.control_enabled = false,
            Self::Clipboard => state.clipboard_blocked = true,
        }
    }
}

impl HostRuntime {
    /// The only way to save policy. Applies one change to the latest saved
    /// state, never to the copy in memory, and then adopts the result. `None`
    /// from `change` saves nothing. On an error memory is left as it was.
    pub(crate) fn change_state<T>(
        &self,
        current: &mut HostState,
        change: impl FnOnce(&mut HostState) -> Option<T>,
    ) -> Result<Option<T>, String> {
        let (latest, result) = {
            let mut unsaved = self.unsaved.lock().unwrap();
            let (latest, result) = self
                .store
                .update_state(|state| {
                    for withdrawal in unsaved.iter() {
                        withdrawal.apply(state);
                    }
                    change(state)
                })
                .map_err(|e| e.to_string())?;
            if result.is_some() {
                unsaved.clear();
            }
            (latest, result)
        };
        self.adopt(current, latest);
        Ok(result)
    }

    /// Adopts what other processes saved.
    pub(crate) fn refresh_state(&self, current: &mut HostState) -> Result<(), String> {
        self.change_state(current, |_| None::<()>).map(|_| ())
    }

    /// Takes effect in memory before anything is written. Follow it with
    /// `save_withdrawals`. If that fails, the withdrawal still holds until this
    /// Host restarts.
    pub(crate) fn withdraw(&self, current: &mut HostState, withdrawal: Withdrawal) {
        let mut next = current.clone();
        withdrawal.apply(&mut next);
        let mut unsaved = self.unsaved.lock().unwrap();
        if !unsaved.contains(&withdrawal) {
            unsaved.push(withdrawal);
        }
        drop(unsaved);
        self.adopt(current, next);
    }

    pub(crate) fn save_withdrawals(&self, current: &mut HostState) -> Result<(), String> {
        self.change_state(current, |_| Some(())).map(|_| ())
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
            match kept {
                None => {
                    // Only the holder of the portal lock removes saved consent.
                    #[cfg(target_os = "linux")]
                    if self
                        .disable_linux_share(Some(&old.client_id), self.on_demand.is_some())
                        .is_err()
                    {
                        tracing::warn!("previous portal consent could not be removed");
                    }
                    self.terminals.close_client(&old.client_id);
                    let _ = self
                        .control_tx
                        .send(HostControlCommand::RevokeClient(old.client_id.clone()));
                }
                Some(new) if new.terminal_enabled != old.terminal_enabled => {
                    if !new.terminal_enabled {
                        self.terminals.close_client(&old.client_id);
                    }
                    terminal_access_changed = true;
                }
                Some(_) => (),
            }
        }
        if terminal_access_changed {
            let _ = self
                .control_tx
                .send(HostControlCommand::TerminalAccessChanged);
        }
        if next.control_enabled != current.control_enabled {
            if !next.control_enabled {
                #[cfg(target_os = "linux")]
                let _ = self.disable_linux_share(None, false);
                self.terminals.close_all();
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
        loop {
            tokio::time::sleep(WATCH_INTERVAL).await;
            let result = self.refresh_state(&mut *self.state.lock().await);
            if let (Err(e), false) = (&result, failing) {
                tracing::warn!("cannot read the saved pairings: {e}");
            }
            failing = result.is_err();
        }
    }
}
