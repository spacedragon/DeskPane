//! Keeps the policy of a running Host in step with the state file, which other
//! Host processes and one-shot commands change too.
use std::sync::{Arc, Weak, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

#[cfg(target_os = "linux")]
use std::time::Instant;

use crate::config::{HostState, PairedClient, Staged};
use crate::session::{HostControlCommand, HostRuntime};

mod disk;

/// Serialize each read/modify/write through publication, independently of the
/// short lock that authorizes input and clipboard work.
#[derive(Default)]
pub(crate) struct Saves {
    #[cfg(test)]
    pub(crate) lose_result: AtomicBool,
    /// After the rename of a pairing by code, before it is accepted.
    #[cfg(test)]
    pub(crate) committed: Checkpoint,
    /// After a pairing is accepted and listed, before its cleanup.
    #[cfg(test)]
    pub(crate) accepted: Checkpoint,
    /// After a nearby client has its token, before the pairing is listed.
    #[cfg(test)]
    pub(crate) answered: Checkpoint,
    /// Lets a retry give up at once instead of waiting for its device.
    #[cfg(test)]
    pub(crate) impatient: AtomicBool,
    /// Runs right after a code was claimed and the state lock released.
    #[cfg(test)]
    pub(crate) claimed: std::sync::Mutex<Option<Hook>>,
    // Pass ownership to the disk worker and back. Dropping a waiter must
    // not let more transactions pile up behind a stalled file operation.
    turn: Arc<tokio::sync::Mutex<()>>,
    grants: std::sync::Mutex<Vec<Weak<Grant>>>,
    /// What to put back when the removal of a refused pairing is saved.
    replaced: std::sync::Mutex<Vec<Replaced>>,
    pub(crate) disk: disk::Disk,
}

/// The state file can still name `by` after it was refused. Until that is
/// undone, this is the only copy of the pairing it replaced.
struct Replaced {
    by: Credential,
    /// Only the entries of this device.
    old: HostState,
}

#[cfg(test)]
pub(crate) type Hook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
pub(crate) type Checkpoint =
    std::sync::Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>;

/// Waits here if a test asked for it.
#[cfg(test)]
pub(crate) async fn pause_at(checkpoint: &Checkpoint) {
    let reached = checkpoint.lock().unwrap().take();
    if let Some(reached) = reached {
        let (resume, wait) = tokio::sync::oneshot::channel();
        reached.send(resume).unwrap();
        wait.await.unwrap();
    }
}

pub(crate) type RouteCheck = Arc<dyn Fn() -> bool + Send + Sync>;

pub(crate) struct Nearby {
    pub check: RouteCheck,
    pub ready: tokio::sync::oneshot::Sender<Handoff>,
}

pub(crate) struct Handoff {
    /// Nothing is on disk before the session commits this. Dropped before
    /// `receipt`, because a rollback needs the lock in it.
    pub staged: Staged<()>,
    pub receipt: tokio::sync::oneshot::Sender<PairOutcome>,
}

pub(crate) enum PairOutcome {
    Saved,
    Failed,
    RouteChanged,
    Undelivered,
}

/// Each authorization has its own generation. Invalidation is permanent,
/// even after a withdrawal leaves the retry list or another grant succeeds.
pub(crate) struct Grant {
    permission: Withdrawal,
    revoked: AtomicBool,
    requester: Option<Weak<()>>,
}

impl Grant {
    pub(crate) fn revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    fn valid(&self) -> bool {
        !self.revoked() && self.requester.as_ref().is_none_or(|r| r.strong_count() != 0)
    }
}

impl Saves {
    pub(crate) fn register(&self, permission: Withdrawal, requester: Option<Weak<()>>) -> Arc<Grant> {
        let grant = Arc::new(Grant { permission, revoked: AtomicBool::new(false), requester });
        let mut grants = self.grants.lock().unwrap();
        grants.retain(|w| w.strong_count() != 0);
        grants.push(Arc::downgrade(&grant));
        grant
    }

    /// `None` if the grant was revoked. `invalidate` waits for `send`, so that
    /// nothing leaves after a cancellation has returned. Never block in it.
    pub(crate) fn send_if_valid<T>(&self, grant: &Grant, send: impl FnOnce() -> T) -> Option<T> {
        let _grants = self.grants.lock().unwrap();
        (!grant.revoked()).then(send)
    }

    /// Whether this credential belongs to a pairing that is being saved. Its
    /// device can be back before the pairing is published.
    pub(crate) fn pairing(&self, client_id: &str, auth_token: &str) -> bool {
        self.grants.lock().unwrap().iter().filter_map(Weak::upgrade).any(|g| {
            matches!(&g.permission, Withdrawal::Pairing(c) if !g.revoked() && c.client_id == client_id
                && crate::pairing::constant_time_eq(c.auth_token.as_bytes(), auth_token.as_bytes()))
        })
    }

    /// Like `Withdrawal::apply`. Taking back a refused pairing also restores
    /// the one it replaced, but never over a newer one: that is not `by`.
    fn take_back(&self, withdrawal: &Withdrawal, state: &mut HostState) -> bool {
        let changed = withdrawal.apply(state);
        if let Some(old) = self.replaced_by(withdrawal).filter(|_| changed) {
            old.restore(state);
        }
        changed
    }

    fn replaced_by(&self, withdrawal: &Withdrawal) -> Option<HostState> {
        let Withdrawal::Pairing(by) = withdrawal else { return None };
        self.replaced.lock().unwrap().iter().find(|r| r.by == *by).map(|r| r.old.clone())
    }

    pub(crate) fn invalidate(&self, withdrawal: &Withdrawal) {
        for grant in self.grants.lock().unwrap().iter().filter_map(Weak::upgrade) {
            use Withdrawal::*;
            let revoked = match (withdrawal, &grant.permission) {
                (Control, Pairing(_)) => true,
                (Pairing(old), DeviceClipboard(c) | Gamepad(c) | FileTransfer(c) | Terminal(c)) => old == c,
                _ => grant.permission == *withdrawal,
            };
            if revoked {
                grant.revoked.store(true, Ordering::Release);
            }
        }
    }
}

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
        let client = self.find(state)?;
        if client.kind == deskpane_protocol::code::Kind::Browser { return None; }
        client.clipboard_enabled = true;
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
    /// The saved pairing of one device with all its settings.
    fn only(&self, id: &str) -> Self {
        let mut state = self.clone();
        state.paired_clients.retain(|c| c.client_id == id);
        #[cfg(target_os = "linux")]
        state.device_clipboard_revisions.retain(|k, _| k == id);
        state
    }

    /// Puts back what `only` returned.
    fn restore(self, state: &mut Self) {
        state.paired_clients.extend(self.paired_clients);
        #[cfg(target_os = "linux")]
        state.device_clipboard_revisions.extend(self.device_clipboard_revisions);
    }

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
    pub(crate) fn apply(&self, state: &mut HostState) -> bool {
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
}

impl HostRuntime {
    /// Publish only committed data. Even a save already in progress must
    /// respect withdrawals made while it was writing. A grant can supersede
    /// only the exact withdrawal that preceded it, never a newer one.
    async fn publish(&self, latest: HostState, completed: Option<&Arc<Withdrawal>>) {
        let mut current = self.state.lock().await;
        self.publish_locked(&mut current, latest, completed);
    }

    fn publish_locked(
        &self,
        current: &mut HostState,
        mut latest: HostState,
        completed: Option<&Arc<Withdrawal>>,
    ) {
        // The state file knows nothing about these.
        latest.temporary.clone_from(&current.temporary);
        {
            let mut pending = self.unsaved.lock().unwrap();
            if let Some(done) = completed {
                pending.retain(|w| !Arc::ptr_eq(w, done));
            }
            for withdrawal in pending.iter() {
                self.saves.take_back(withdrawal, &mut latest);
            }
        }
        self.adopt(current, latest);
    }

    pub(crate) async fn change_state(
        &self,
        grant: Option<Arc<Grant>>,
        change: impl FnOnce(&mut HostState) -> Option<()> + Send + 'static,
    ) -> Result<bool, String> {
        let previous = grant.as_ref().and_then(|grant| {
            self.unsaved.lock().unwrap().iter().find(|w| w.as_ref() == &grant.permission).cloned()
        });
        let turn = self.saves.turn.clone().lock_owned().await;
        let store = self.store.clone();
        let (_turn, result) = self.saves.disk.run(move || {
            (turn, store.update_if(change, || grant.as_ref().is_none_or(|g| g.valid())))
        }).await?;
        let (latest, result) = result.map_err(|e| e.to_string())?;
        self.publish(latest, result.and(previous.as_ref())).await;
        Ok(result.is_some())
    }

    pub(crate) async fn refresh_state(&self) -> Result<(), String> {
        self.change_state(None, |_| None).await.map(|_| ())
    }

    /// Takes effect before waiting for any other transaction. Keep one
    /// pending write per permission, including after a failure or cancellation.
    pub(crate) fn withdraw(&self, current: &mut HostState, withdrawal: Withdrawal) -> Arc<Withdrawal> {
        self.saves.invalidate(&withdrawal);
        let mut next = current.clone();
        withdrawal.apply(&mut next);
        // A failed credential handoff can be present in core before its
        // publication in HostState. Do not retire a replacement credential.
        if let Withdrawal::Pairing(c) = &withdrawal {
            if Credential::of(&next, &c.client_id).is_none() {
                self.codes().change(crate::short_id::key(&c.client_id), false);
            }
        }
        // A replaced pairing must not come back with what is withdrawn now.
        for r in self.saves.replaced.lock().unwrap().iter_mut() {
            withdrawal.apply(&mut r.old);
        }
        let withdrawal = Arc::new(withdrawal);
        {
            let mut pending = self.unsaved.lock().unwrap();
            pending.retain(|w| *w != withdrawal);
            pending.push(withdrawal.clone());
        }
        self.adopt(current, next);
        withdrawal
    }

    /// Takes back a pairing that may already be on disk. `old` is what it
    /// replaced there. The rollback is saved by `persist`, like any withdrawal.
    fn refuse(&self, current: &mut HostState, candidate: &Credential, old: Option<HostState>) -> Arc<Withdrawal> {
        if let Some(mut old) = old {
            // The user can have removed or restricted the device meanwhile.
            for withdrawal in self.unsaved.lock().unwrap().iter() {
                withdrawal.apply(&mut old);
            }
            self.saves.replaced.lock().unwrap().push(Replaced { by: candidate.clone(), old });
        }
        self.withdraw(current, Withdrawal::Pairing(candidate.clone()))
    }

    /// The consent belongs to a credential that is gone. Its scope no longer
    /// matches, so a leftover is unusable and removed at the next start.
    #[cfg(target_os = "linux")]
    async fn forget_replaced_consent(
        &self,
        id: String,
        turn: tokio::sync::OwnedMutexGuard<()>,
        pairing_lock: Option<crate::config::FileLock>,
    ) {
        let store = self.store.clone();
        let result = self.saves.disk.run(move || {
            let _held = (turn, pairing_lock);
            store.forget_consent(&id)
        }).await;
        if let Err(e) = result.and_then(|r| r) {
            tracing::warn!("outdated portal consent could not be removed: {e}");
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn clean_unpaired(&self, id: String) -> Result<(), String> {
        let _turn = self.saves.turn.lock().await;
        let store = self.store.clone();
        let locked = self.on_demand.is_some() || self.pairing_lock.is_some();
        self.saves.disk.run(move || store.forget_unpaired(&id, locked)).await?
    }

    pub(crate) async fn persist(&self, withdrawal: Arc<Withdrawal>) -> Result<(), String> {
        let turn = self.saves.turn.clone().lock_owned().await;
        self.persist_in_turn(withdrawal, turn, None).await
    }

    // A nearby rollback still owns both locks. Never queue it behind itself.
    async fn persist_in_turn(
        &self,
        withdrawal: Arc<Withdrawal>,
        turn: tokio::sync::OwnedMutexGuard<()>,
        pairing_lock: Option<crate::config::FileLock>,
    ) -> Result<(), String> {
        // A duplicate withdrawal can supersede the original while it
        // waits. Persist the current identical operation (including token).
        let Some(withdrawal) = self.unsaved.lock().unwrap().iter()
            .find(|w| **w == withdrawal).cloned() else {
            return Ok(());
        };
        let store = self.store.clone();
        let save = withdrawal.clone();
        // What is withdrawn from here on waits for its own turn.
        let old = self.saves.replaced_by(&withdrawal);
        #[cfg(target_os = "linux")]
        let locked = self.on_demand.is_some() || self.pairing_lock.is_some();
        let (_turn, latest) = self.saves.disk.run(move || {
            let _held = pairing_lock;
            #[cfg(target_os = "linux")]
            let _lock = match &*save {
                Withdrawal::Pairing(_) if _held.is_none() => store.lock_pairings(locked)?,
                _ => None,
            };
            let (latest, _) = store.update_state(|st| save.apply(st).then(|| old.map(|old| old.restore(st))))
                .map_err(|e| e.to_string())?;
            #[cfg(target_os = "linux")]
            if let Withdrawal::Pairing(c) = &*save {
                if Credential::of(&latest, &c.client_id).is_none() {
                    store.forget_consent(&c.client_id)?;
                }
            }
            Ok::<_, String>((turn, latest))
        }).await??;
        self.publish(latest, Some(&withdrawal)).await;
        if let Withdrawal::Pairing(c) = withdrawal.as_ref() {
            self.saves.replaced.lock().unwrap().retain(|r| r.by != *c);
            self.codes().removing.retain(|(_, id)| id != &c.client_id);
        }
        Ok(())
    }

    pub(crate) fn unsaved_revocations(&self, client_id: &str) -> Vec<Arc<Withdrawal>> {
        self.unsaved.lock().unwrap().iter()
            .filter(|w| matches!(w.as_ref(), Withdrawal::Pairing(c) if c.client_id == client_id))
            .cloned().collect()
    }

    // A check keeps the key locked across retries. Compare under the same
    // serial turn as writes, then let the core veto a concurrent withdrawal.
    pub(crate) async fn reconcile(&self, check: &deskpane_host_core::DiskCheck, id: &str) -> Result<(), String> {
        use deskpane_host_core::DiskResult;
        let turn = self.saves.turn.clone().lock_owned().await;
        let store = self.store.clone();
        let latest = self.saves.disk.run(move || store.read_current()).await?
            .map_err(|e| e.to_string())?;
        {
            let mut current = self.state.lock().await;
            let mut codes = self.codes();
            let same = codes.before_save.get(&check.key).is_some_and(|old|
                latest.paired_clients.contains(old) && self.unsaved_revocations(id).is_empty());
            if same && latest.control_enabled && current.control_enabled
                && codes.host.finish_disk_check(check, DiskResult::Restored).is_ok() {
                codes.before_save.remove(&check.key);
                codes.checking.remove(&check.key);
                drop(codes);
                self.publish_locked(&mut current, latest, None);
                return Ok(());
            }
        }
        drop(turn);
        self.revoke_client(id).await?;
        let mut codes = self.codes();
        codes.host.finish_disk_check(check, DiskResult::Removed).map_err(|_| "Disk check expired")?;
        codes.before_save.remove(&check.key);
        codes.checking.remove(&check.key);
        Ok(())
    }

    pub(crate) async fn include_saved_pairing(
        &self,
        id: &str,
        revocations: &mut Vec<Arc<Withdrawal>>,
    ) -> Result<(), String> {
        let _turn = self.saves.turn.lock().await;
        let store = self.store.clone();
        let latest = self.saves.disk.run(move || store.read_current()).await?
            .map_err(|e| e.to_string())?;
        if let Some(device) = Credential::of(&latest, id) {
            let revoke = Withdrawal::Pairing(device);
            if !revocations.iter().any(|w| **w == revoke) {
                let mut current = self.state.lock().await;
                revocations.push(self.withdraw(&mut current, revoke));
            }
        }
        self.publish(latest, None).await;
        Ok(())
    }

    pub(crate) fn pending_pairings(&self) -> Vec<Credential> {
        self.saves.grants.lock().unwrap().iter().filter_map(Weak::upgrade)
            .filter_map(|g| match &g.permission {
                Withdrawal::Pairing(c) if g.valid() => Some(c.clone()),
                _ => None,
            }).collect()
    }

    /// Called under the same state lock as code redemption and registration.
    pub(crate) fn slots_reserved(&self, state: &HostState, id: &str) -> bool {
        if !self.system_service { return false; }
        let mut ids: std::collections::HashSet<_> = state.paired_clients.iter()
            .map(|c| c.client_id.clone()).collect();
        // Even a cancelled request can still own a committed slot until
        // publication or rollback. Its transaction keeps the grant alive.
        for grant in self.saves.grants.lock().unwrap().iter().filter_map(Weak::upgrade) {
            if let Withdrawal::Pairing(c) = &grant.permission {
                ids.insert(c.client_id.clone());
            }
        }
        // Access ends immediately, but the slot is only free when the
        // removal reaches disk. Count replacements of the same ID once.
        ids.extend(self.unsaved.lock().unwrap().iter().filter_map(|w| match w.as_ref() {
            Withdrawal::Pairing(c) => Some(c.client_id.clone()),
            _ => None,
        }));
        if id.starts_with(deskpane_iroh::PREFIX) { ids.remove(id); }
        ids.len() >= crate::local::MAX_DEVICES
    }

    fn device_limit_reached(&self, state: &HostState, id: &str) -> bool {
        if !self.system_service || state.paired_clients.len() < crate::local::MAX_DEVICES {
            return false;
        }
        state.paired_clients.iter().filter(|c| c.client_id != id).count()
            >= crate::local::MAX_DEVICES
    }

    /// Saves a new pairing. One that replaces a saved credential needs the same
    /// lock as a revocation, and removes the old portal consent once it is
    /// accepted. Until then the old pairing stays valid on this Host, and it is
    /// put back on disk if the new one is refused after the save.
    /// Nearby only adds new devices and needs the lock even for a first save.
    pub(crate) async fn pair(
        self: &Arc<Self>,
        client: PairedClient,
        nearby: Nearby,
        generation: Arc<Grant>,
    ) -> Result<PairOutcome, String> {
        self.pair_inner(client, Some(nearby), generation, &mut None).await
    }

    /// Exercise save ordering and consent cleanup after the exchange has finished.
    #[cfg(test)]
    pub(crate) async fn save_test_pairing(self: &Arc<Self>, id: &str) -> Option<String> {
        let token = crate::pairing::generate_auth_token();
        let client = PairedClient {
            kind: Default::default(),
            client_id: id.into(),
            client_name: "Fixture".into(),
            auth_token: token.clone(),
            clipboard_enabled: false,
            gamepad_enabled: true,
            gamepad_revision: 0,
            terminal_enabled: true,
            file_transfer_enabled: true,
            paired_at_unix: 1,
        };
        let grant = self.saves.register(Withdrawal::Pairing(Credential {
            client_id: id.into(), auth_token: token.clone(),
        }), None);
        matches!(self.pair_inner(client, None, grant, &mut None).await, Ok(PairOutcome::Saved))
            .then_some(token)
    }

    pub(crate) async fn pair_inner(
        self: &Arc<Self>,
        client: PairedClient,
        nearby: Option<Nearby>,
        generation: Arc<Grant>,
        pending: &mut Option<(deskpane_host_core::SaveGuard, deskpane_host_core::Token)>,
    ) -> Result<PairOutcome, String> {
        let Withdrawal::Pairing(candidate) = &generation.permission else { unreachable!() };
        let turn = self.saves.turn.clone().lock_owned().await;
        if !self.state.lock().await.control_enabled {
            return Ok(PairOutcome::Failed);
        }
        let key = crate::short_id::key(&client.client_id);
        // The disk turn serializes all pairings. Exclude guest admission for
        // this key until publication or durable rollback, including on error.
        struct Writing<'a>(&'a HostRuntime, u64);
        impl Drop for Writing<'_> {
            fn drop(&mut self) {
                let mut codes = self.0.codes();
                if codes.writer_epoch == self.1 {
                    codes.writing = None;
                }
            }
        }
        let _writing = {
            let mut codes = self.codes();
            if codes.host.check_pairing(key).is_err() || codes.removing.iter().any(|(_,id)| id==&client.client_id) {
                return Ok(PairOutcome::Failed);
            }
            codes.writing = Some(key);
            codes.writer_epoch = codes.writer_epoch.wrapping_add(1);
            Writing(self, codes.writer_epoch)
        };
        let host = self.clone();
        let check = generation.clone();
        let route = nearby.as_ref().map(|lan| lan.check.clone());
        // The guard travels with the blocking write even if the async
        // receiver is cancelled. Only a returned error proves that the
        // final atomic rename did not happen.
        let writing = pending.take();
        // An exchange with a code proves the key of the device over either kind
        // of connection. QUIC always does, and matches_peer reserves its IDs.
        let guarded = writing.is_some();
        let (returned, result) = self.saves.disk.run(move || {
            let write = move || {
                #[cfg(target_os = "linux")]
                let lock = if route.is_some() { Ok(host.lock_pairings()?) } else { host.lock_pairings() };
                let changed = std::cell::Cell::new(false);
                let mut replaced = None;
                let id = client.client_id.clone();
                // A device whose revocation is not saved yet is no longer paired.
                let revoked = host.unsaved_revocations(&id);
                let failure = std::cell::OnceCell::<String>::new();
                let (latest, staged) = host.store.stage_if(|latest| {
                    // Recheck under the store lock. A new service credential must
                    // always fit in the panel and have an ID the pipe can revoke.
                    if !latest.control_enabled {
                        return None;
                    }
                    if !crate::local::valid_device_id(&id) || host.device_limit_reached(latest, &id) {
                        return None;
                    }
                    if Credential::of(latest, &id).is_some() {
                        #[cfg(target_os = "linux")]
                        if let Err(e) = &lock {
                            let _ = failure.set(e.clone());
                            return None;
                        }
                        for withdrawal in &revoked {
                            host.saves.take_back(withdrawal, latest);
                        }
                        if route.is_some() && Credential::of(latest, &id).is_some() {
                            return None;
                        }
                        replaced = Some(latest.only(&id));
                    }
                    if guarded {
                        let mut codes = host.codes();
                        codes.before_save.remove(&key);
                        if let Some(old) = latest.paired_clients.iter().find(|c| c.client_id == id) {
                            codes.before_save.insert(key, old.clone());
                        }
                    }
                    latest.paired_clients.retain(|c| c.client_id != id);
                    #[cfg(target_os = "linux")]
                    latest.device_clipboard_revisions.remove(&id);
                    latest.paired_clients.push(client);
                    Some(())
                }, || {
                    changed.set(route.as_ref().is_some_and(|valid| {
                        host.service_gate.as_ref().is_some_and(|g| !*g.borrow()) || !valid()
                    }));
                    // Without this a code withdrawn during the flush would
                    // still be saved, and only a second write would undo it.
                    !changed.get() && check.valid() && !(guarded && host.codes().host.save_withdrawn())
                }).map_err(|e| e.to_string())?;
                if let Some(e) = failure.into_inner() {
                    return Err(e);
                }
                #[cfg(target_os = "linux")]
                let lock = lock.ok().flatten();
                #[cfg(not(target_os = "linux"))]
                let lock = None;
                let failure = if changed.get() { PairOutcome::RouteChanged } else { PairOutcome::Failed };
                // Only the session knows whether a nearby request is still
                // there to be answered. Leave the last step to it.
                let staged = match staged {
                    Some(staged) if route.is_none() => {
                        staged.commit().map_err(|e| e.to_string())?;
                        Ok(None)
                    }
                    staged => staged.map(Some).ok_or(failure),
                };
                Ok::<_, String>((turn, lock, latest, staged, replaced))
            };
            (writing, write())
        }).await?;
        #[cfg(test)]
        if self.saves.lose_result.swap(false, Ordering::Relaxed) {
            drop(returned);
            return Err("injected lost commit result".into());
        }
        *pending = returned;
        let (turn, lock, latest, staged, replaced) = result?;
        let staged = match staged {
            Ok(staged) => staged,
            Err(failure) => {
                self.publish(latest, None).await;
                return Ok(failure);
            }
        };
        #[cfg(test)]
        pause_at(&self.saves.committed).await;
        #[cfg(target_os = "linux")]
        let outdated = replaced.is_some();
        // Every way to stop this pairing takes the state lock. Decide and
        // publish under it, so that a pairing by code is either accepted for
        // good or leaves the one it replaced.
        let mut current = self.state.lock().await;
        let accepted = {
            use deskpane_host_core::Outcome;
            let mut codes = self.codes();
            if let Some((guard, token)) = pending.take() {
                codes.before_save.remove(&key);
                let code = codes.host.pending_code();
                if generation.revoked() {
                    codes.host.withdraw_save();
                }
                match codes.host.saved(crate::directory::now(), guard, Some(token)) {
                    Ok(Outcome::Granted { .. }) => true,
                    Ok(Outcome::Withdraw { stop, .. }) => {
                        if let Some(id) = code {
                            codes.removing.push((id, candidate.client_id.clone()));
                        }
                        codes.stop(stop);
                        false
                    }
                    _ => false,
                }
            } else {
                // Nearby approval checks the route again before the handoff.
                codes.change(key, true)
            }
        };
        if !accepted {
            drop(staged);
            let withdrawal = self.refuse(&mut current, candidate, replaced);
            drop(current);
            #[cfg(test)]
            if self.codes().fail_rollback {
                self.store.fail_next_write();
            }
            if let Err(error) = self.persist_in_turn(withdrawal, turn, lock).await {
                let mut codes = self.codes();
                codes.removal_failed = codes.removing.iter()
                    .find(|(_, id)| id == &candidate.client_id).map(|(code, _)| *code);
                return Err(error);
            }
            return Ok(PairOutcome::Failed);
        }
        if let (Some(lan), Some(staged)) = (nearby, staged) {
            drop(current);
            // The session borrows the stream. Its cancellation drops the
            // receipt, leaving this task responsible for durable rollback.
            let (receipt, delivered) = tokio::sync::oneshot::channel();
            let _ = lan.ready.send(Handoff { staged, receipt });
            let outcome = delivered.await.unwrap_or(PairOutcome::Undelivered);
            #[cfg(test)]
            pause_at(&self.saves.answered).await;
            current = self.state.lock().await;
            if !matches!(outcome, PairOutcome::Saved) {
                let withdrawal = self.refuse(&mut current, candidate, replaced);
                drop(current);
                if let Err(e) = self.persist_in_turn(withdrawal, turn, lock).await {
                    tracing::error!("failed to persist pairing rollback: {e}");
                }
                self.retry_nearby(&candidate.client_id);
                return Ok(outcome);
            }
        }
        self.publish_locked(&mut current, latest, None);
        drop(current);
        #[cfg(test)]
        pause_at(&self.saves.accepted).await;
        #[cfg(target_os = "linux")]
        if outdated {
            self.forget_replaced_consent(candidate.client_id.clone(), turn, lock).await;
        }
        Ok(PairOutcome::Saved)
    }

    pub(crate) async fn synchronize(&self) -> Result<(), String> {
        let unsaved = self.unsaved.lock().unwrap().clone();
        let mut result = self.refresh_state().await;
        for withdrawal in unsaved {
            result = result.and(self.persist(withdrawal).await);
        }
        result
    }

    /// One failed write does not cost the others their attempt.
    pub(crate) async fn drain_saves(&self) -> Result<(), String> {
        loop {
            let pending = self.unsaved.lock().unwrap().clone();
            let mut result = Ok(());
            for w in pending {
                result = result.and(self.persist(w).await);
            }
            let _turn = self.saves.turn.lock().await;
            result.and(self.saves.disk.run(|| ()).await)?;
            // A pairing that held the turn until now can have left a removal.
            if self.unsaved.lock().unwrap().is_empty() {
                return Ok(());
            }
        }
    }

    /// Waits for the saves under way without starting one, so that a test sees
    /// a first attempt that failed or never ran. The limit only ends a deadlock.
    #[cfg(test)]
    pub(crate) async fn saves_idle(&self) {
        tokio::time::timeout(Duration::from_secs(60), async {
            let _turn = self.saves.turn.lock().await;
            self.saves.disk.run(|| ()).await.unwrap();
        }).await.expect("the saves are stuck");
    }

    /// Waits for the saves that have asked before the first poll of this, and
    /// holds back all later ones.
    #[cfg(test)]
    pub(crate) async fn hold_saves(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.saves.turn.clone().lock_owned().await
    }

    /// Acknowledged changes are already durable. Give outstanding session
    /// requests and any failed withdrawals a bounded time to finish. Whatever
    /// is still not saved then is back after the next start.
    pub(crate) async fn finish_saves(&self) {
        let mut error = None;
        let drain = async {
            while let Err(e) = self.drain_saves().await {
                error = Some(e);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(1), drain).await.is_err() {
            tracing::warn!("Host settings still pending at shutdown: {}",
                error.as_deref().unwrap_or("the disk is busy"));
        }
    }

    async fn modified(&self) -> Option<std::time::SystemTime> {
        let store = self.store.clone();
        self.saves.disk.run(move || store.modified()).await.ok().flatten()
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
    pub(crate) fn adopt(&self, current: &mut HostState, mut next: HostState) {
        // If someone pairs an identity during a visit, retire the guest
        // before any device-scoped settings of the pairing can apply.
        // A refresh that repeats the exact same credential must keep the
        // temporary restriction. Only a distinct pairing replaces it.
        next.temporary.retain(|guest| !next.paired_clients.iter().any(|c|
            c.client_id == guest.client_id && c.auth_token != guest.auth_token
        ));
        {
            use crate::short_id::key;
            let mut codes = self.codes();
            // `removing` hides nobody: a refused pairing is in no published
            // state, and the one it replaced stays valid.
            next.paired_clients.retain(|c| !codes.checking.contains(&key(&c.client_id)));
            if current.control_enabled != next.control_enabled {
                let stop = if self.service_gate.is_none() && !next.control_enabled {
                    codes.host.pause_input()
                } else {
                    codes.host.set_access(next.control_enabled)
                };
                codes.stop(stop);
                if !next.control_enabled { codes.guests.clear(); }
            }
            for old in &current.paired_clients {
                if !next.paired_clients.iter().any(|c| c.client_id == old.client_id) {
                    let k = key(&old.client_id);
                    if !codes.checking.contains(&k) {
                        codes.change(k, false);
                    }
                }
            }
            for old in &current.temporary {
                let k = key(&old.client_id);
                if !next.temporary.iter().any(|c| c.auth_token == old.auth_token) && codes.guests.remove(&k) {
                    let stop = codes.host.end_guest(k);
                    codes.stop(stop);
                }
            }
            for c in &next.paired_clients {
                let k = key(&c.client_id);
                // `pair_inner` already told the core about the one it accepts.
                // Any other replaces what the core keeps for a retry.
                if !self.saves.pairing(&c.client_id, &c.auth_token) && (!codes.host.is_paired(k)
                    || !current.paired_clients.iter().any(|old| old.client_id == c.client_id && old.auth_token == c.auth_token)) {
                    codes.change(k, true);
                }
            }
        }
        if current.control_enabled && !next.control_enabled {
            self.temporary.lock().unwrap().withdraw();
            next.temporary.clear();
            self.revoke_text_control();
        }
        let mut terminal_access_changed = false;
        for old in current.paired_clients.iter().chain(&current.temporary) {
            let kept = next
                .paired_clients
                .iter()
                .chain(&next.temporary)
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
                    self.remote_apps.close_client(&old.client_id);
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
                self.remote_apps.pause();
                self.file_clipboard_offers.clear_all();
                self.image_transfers.withdraw();
                if let Some(relay) = &self.service_clipboard {
                    relay.want_images(false);
                }
                // Keep the switch of a managed Host in step.
                if let Some(gate) = &self.service_gate {
                    gate.send_if_modified(std::mem::take);
                }
            } else {
                self.remote_apps.resume();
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
                if claimed && self.modified().await != seen {
                    break;
                }
            }
            // Before reading, so that a later change is noticed next time.
            seen = self.modified().await;
            let result = self.synchronize().await;
            #[cfg(target_os = "linux")]
            if result.is_ok() && sweep_at.is_some_and(|at| at <= Instant::now()) {
                let store = self.store.clone();
                let locked = self.on_demand.is_some() || self.pairing_lock.is_some();
                sweep_at = self.saves.disk.run(move || store.sweep_consent(locked)).await.and_then(|r| r).err().map(|e| {
                    tracing::debug!("portal consent is not cleaned up yet: {e}");
                    Instant::now() + SWEEP_RETRY
                });
            }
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

    #[tokio::test]
    async fn review_repeated_withdrawal_waits_for_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        let host = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None);
        let first = host.withdraw(&mut *host.state.lock().await, Withdrawal::Control);
        let _second = host.withdraw(&mut *host.state.lock().await, Withdrawal::Control);
        host.persist(first).await.unwrap();
        assert!(!host.store.read_current().unwrap().control_enabled);
    }

    fn paired_host(dir: &std::path::Path, ids: &[&str]) -> HostRuntime {
        let store = HostStore::new(dir).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients = ids.iter().map(|id| serde_json::from_value(serde_json::json!({
            "client_id": id, "client_name": id, "auth_token": id,
            "clipboard_enabled": false, "paired_at_unix": 1
        })).unwrap()).collect();
        store.save_state(&state).unwrap();
        HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None)
    }

    fn saved_ids(host: &HostRuntime) -> Vec<String> {
        host.store.read_current().unwrap().paired_clients.into_iter().map(|c| c.client_id).collect()
    }

    #[tokio::test]
    async fn a_confirmed_removal_is_already_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let host = paired_host(dir.path(), &["one", "two"]);
        let stall = host.store.stall_next_save();
        let removal = host.revoke_client("one");
        tokio::pin!(removal);
        let resume = tokio::select! {
            _ = &mut removal => panic!("confirmed before it was saved"),
            resume = stall => resume.unwrap(),
        };
        // Access ends at once. The confirmation has to wait.
        assert!(host.state.lock().await.paired_clients.iter().all(|c| c.client_id != "one"));
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut removal).await.is_err());
        drop(resume);
        assert!(removal.await.unwrap());
        assert_eq!(saved_ids(&host), ["two"]);
    }

    #[tokio::test]
    async fn the_running_host_retries_a_failed_removal_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let host = paired_host(dir.path(), &["one"]);
        host.store.fail_next_write();
        host.revoke_client("one").await.unwrap_err();
        host.saves_idle().await;
        assert_eq!(saved_ids(&host), ["one"]);
        assert_eq!(host.unsaved.lock().unwrap().len(), 1);
        assert!(host.state.lock().await.paired_clients.is_empty());
        // Only the watcher of the running Host may save it from here on.
        tokio::select! {
            () = host.watch_state() => unreachable!(),
            result = tokio::time::timeout(Duration::from_secs(60), async {
                while !host.unsaved.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }) => result.expect("nobody retried the removal"),
        }
        assert!(saved_ids(&host).is_empty());
    }

    #[tokio::test]
    async fn a_failed_write_at_shutdown_does_not_bring_other_removals_back() {
        let dir = tempfile::tempdir().unwrap();
        let host = paired_host(dir.path(), &["one", "two"]);
        for id in ["one", "two"] {
            let mut state = host.state.lock().await;
            let device = Credential::of(&state, id).unwrap();
            host.withdraw(&mut state, Withdrawal::Pairing(device));
        }
        host.store.fail_next_write();
        host.drain_saves().await.unwrap_err();
        assert_eq!(saved_ids(&host), ["one"]);
        host.drain_saves().await.unwrap();
        assert!(saved_ids(&host).is_empty());
    }

    #[tokio::test]
    async fn replacing_a_waiter_keeps_the_disk_queue_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        let host = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None);
        let stall = host.store.stall_next_save();
        let resume = tokio::select! {
            _ = host.select_display("DISPLAY2") => panic!("finished before commit"),
            resume = stall => resume.unwrap(),
        };
        // Replacing this selection must leave the next one cancellable
        // on the async side until the submitted transaction finishes.
        assert!(host.saves.turn.try_lock().is_err());
        drop(resume);
        host.refresh_state().await.unwrap();
    }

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
            let current = reader.state.lock().await;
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
            drop(current);
            reader.refresh_state().await.unwrap();
            let current = reader.state.lock().await;
            check(&current, true, 1);
            assert!(matches!(
                notices.try_recv().unwrap(),
                HostControlCommand::SetClipboardEnabled { client_id, enabled: true } if client_id == "one"
            ));
            drop(current);
            reader.synchronize().await.unwrap();
            let current = reader.state.lock().await;
            check(&current, true, 1);
            assert!(writer
                .set_clipboard_enabled("one", "a", true)
                .await
                .unwrap());
            drop(current);
            reader.refresh_state().await.unwrap();
            let current = reader.state.lock().await;
            check(&current, true, 1);
            writer
                .store
                .update_state(|state| {
                    state.host_name = "renamed".into();
                    Some(())
                })
                .unwrap();
            drop(current);
            reader.synchronize().await.unwrap();
            let current = reader.state.lock().await;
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
            let state = reader.state.lock().await;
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
            drop(state);
            reader.refresh_state().await.unwrap();
            let state = reader.state.lock().await;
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
                writer.synchronize().await.unwrap();
                let current = writer.state.lock().await;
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
            HostRuntime::new(store, state, desktop, None)
        };
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        for id in ["one", "two"] {
            state.paired_clients.push(PairedClient {
                kind: Default::default(),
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
            host.refresh_state().await.unwrap();
            let state = host.state.lock().await;
            assert!(state.paired_clients.iter().all(|c| c.gamepad_enabled));
            assert_eq!(host.gamepad.lock().unwrap().claimed(), claimed, "{id}");
        }
    }
}
