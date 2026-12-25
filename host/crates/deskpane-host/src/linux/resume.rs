//! Consent on demand, for one device selected at startup or for every device
//! with a local grant. Never retain a PipeWire fd or an input grant across
//! connections. Only the portal can decide whether to restore consent.
use super::*;
use crate::local::{DesktopSharing, SharingFailure, SharingUnavailable};
use crate::config::{sha256_hex, DesktopShare, FileLock, HostState, HostStore, PairedClient};
use deskpane_protocol::{Hello, SessionRequest};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub(crate) struct OnDemand {
    /// Chosen on the command line. Without it the grants of each pairing count.
    selected: Option<Selected>,
    /// Held for the lifetime of this Host. The desktop slot serializes
    /// connections within the Host, this lock excludes a second process.
    lock: Arc<FileLock>,
    /// Only a selected device is stopped for good. Grants can be given again.
    stopped: AtomicBool,
    cancelled: watch::Sender<()>,
    /// The device whose consent dialog may be open.
    asking: Mutex<Option<String>>,
    failure: Mutex<Option<SharingFailure>>,
    active: Mutex<Option<Arc<Portal>>>,
    /// Whether KDE shares without asking, as last seen.
    always: Arc<Mutex<always::Answer>>,
    /// One question to KDE at a time, so that no answer is outdated.
    kde_turn: Arc<tokio::sync::Mutex<()>>,
    /// The user wants to be asked again, but not every consent is removed yet.
    withdrawing: AtomicBool,
    /// Replaces the portal helper. Tests never touch the real desktop.
    #[cfg(test)]
    pub(super) helper: fn() -> Command,
    #[cfg(test)]
    pub(super) kde: fn(&str) -> Command,
}

struct Selected {
    client: String,
    options: Options,
    vault: Vault,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Options {
    input: bool,
    audio: bool,
    clipboard: bool,
}

/// The consent record of one device.
#[derive(Clone)]
struct Vault {
    directory: Arc<FileLock>,
    path: PathBuf,
    scope: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Saved {
    scope: String,
    token: String,
}

fn filename(dir: &Path, client: &str) -> PathBuf {
    dir.join("portal").join(sha256_hex(client.as_bytes()))
}

/// Exists while the user wants to be asked again but consent may be left over.
/// Beside the directory of the records, since that may be what cannot be written.
fn withdrawal(store: &HostStore) -> PathBuf {
    store.dir().join("portal_withdrawal")
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn is_record(name: &std::ffi::OsStr) -> bool {
    name.len() == 64 && name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
}

/// Removes the consent of every device, paired or not. Goes on after an error,
/// so that as little as possible is left. The caller holds the pairing lock.
fn remove_all(store: &HostStore) -> io::Result<()> {
    let dir = store.dir().join("portal");
    let mut result = Ok(());
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        // A directory of that name holds no consent.
        if is_record(&entry.file_name()) && !entry.file_type()?.is_dir() {
            result = result.and(fs::remove_file(entry.path()));
        }
    }
    sync_dir(&dir)?;
    result
}

fn private(meta: &fs::Metadata) -> bool {
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

/// What a saved consent belongs to. Changes with the pairing and the options.
fn scope(
    host_key: &str,
    host_id: &str,
    client: &PairedClient,
    input: bool,
    audio: bool,
) -> io::Result<String> {
    Ok(sha256_hex(&serde_json::to_vec(&(
        "kde-monitor-v1",
        host_key,
        host_id,
        &client.client_id,
        &client.auth_token,
        input,
        audio,
    ))?))
}

fn host_key(store: &HostStore) -> io::Result<String> {
    let key = deskpane_iroh::load_secret(&store.dir().join("host_iroh.key"))
        .map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(key.public().to_string())
}

/// Reads one consent record. Anything else in its place is an error.
fn record(path: &Path) -> io::Result<Saved> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || !private(&meta) || meta.nlink() != 1 || meta.len() > 8192 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(serde_json::from_reader(file.take(8192))?)
}

/// Removes every consent record that no saved pairing can use. The saved
/// pairings are therefore the record of any cleanup that was not finished, also
/// by a process that has exited. The caller holds the pairing lock, so the
/// pairings read here are current for every consent. Only verified records are
/// removed. An uncertain one is kept and reported, so the caller can try again.
fn sweep(store: &HostStore) -> io::Result<()> {
    let dir = store.dir().join("portal");
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || !private(&meta) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut records = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if is_record(&entry.file_name()) {
            records.push(entry.path());
        }
    }
    if records.is_empty() {
        return Ok(());
    }
    let state = store.read_current().map_err(io::Error::other)?;
    let key = host_key(store)?;
    let mut current = std::collections::HashSet::new();
    for client in &state.paired_clients {
        for (input, audio) in [(false, false), (true, false), (false, true), (true, true)] {
            current.insert((
                filename(store.dir(), &client.client_id),
                scope(&key, &state.host_id, client, input, audio)?,
            ));
        }
    }
    let mut result = Ok(());
    for path in records {
        let outdated = record(&path).map(|saved| !current.contains(&(path.clone(), saved.scope)));
        match outdated {
            Ok(true) => result = result.and(fs::remove_file(&path)),
            Ok(false) => (),
            Err(e) => result = Err(e),
        }
    }
    File::open(&dir)?.sync_all()?;
    result
}

/// Serializes on-demand startup with revocations from other processes. Always
/// creates the directory, so neither side can miss the other's first lock.
fn lock(state_dir: &Path) -> io::Result<FileLock> {
    let dir = state_dir.join("portal");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let directory = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&dir)?;
    Ok(FileLock::try_new(directory)?)
}

/// The lock on verified private storage, without which no consent is kept.
fn lock_private(store: &HostStore) -> io::Result<Arc<FileLock>> {
    let parent = store.dir().metadata()?;
    if parent.uid() != unsafe { libc::geteuid() } || parent.mode() & 0o022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let directory = lock(store.dir())?;
    if !private(&directory.metadata()?) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(Arc::new(directory))
}

impl Vault {
    fn open(
        directory: Arc<FileLock>,
        store: &HostStore,
        state: &HostState,
        client: &str,
        input: bool,
        audio: bool,
    ) -> io::Result<Self> {
        let paired = state
            .paired_clients
            .iter()
            .find(|p| p.client_id == client)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        Ok(Self {
            directory,
            path: filename(store.dir(), client),
            scope: scope(&host_key(store)?, &state.host_id, paired, input, audio)?,
        })
    }

    // The record stays until the portal has answered. An attempt that fails on
    // the way must not cost the consent. The portal itself accepts every
    // credential once and asks again for one that it no longer knows.
    fn load(&self) -> io::Result<Option<String>> {
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        let usable = private(&meta) && meta.is_file() && meta.nlink() == 1 && meta.len() <= 8192;
        let token = usable
            .then(|| serde_json::from_reader::<_, Saved>(file.take(8192)).ok())
            .flatten()
            .filter(|s| s.scope == self.scope && valid(&s.token))
            .map(|s| s.token);
        if token.is_none() {
            self.clear()?;
        }
        Ok(token)
    }

    fn clear(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => self.directory.sync_all(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn save(&self, token: String) -> io::Result<()> {
        if !valid(&token) {
            return self.clear();
        }
        let mut temp = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        serde_json::to_writer(
            &mut temp,
            &Saved {
                scope: self.scope.clone(),
                token,
            },
        )?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path).map_err(|e| e.error)?;
        self.directory.sync_all()
    }
}

fn valid(token: &str) -> bool {
    !token.is_empty() && token.len() <= 4096 && !token.contains('\0')
}

fn failure(category: &str) -> SharingFailure {
    match category {
        "portal_cancelled" | "portal_session_closed" | "portal_request_ended" => {
            SharingFailure::Denied
        }
        "portal_handshake_timeout" => SharingFailure::TimedOut,
        // Python ends without a packet if it cannot import GI.
        "portal_media_preflight_failed"
        | "portal_helper_spawn_failed"
        | "portal_helper_no_packet" => SharingFailure::Components,
        _ => SharingFailure::Other,
    }
}

/// Also ends when the visitor leaves and the request is dropped.
struct Asking<'a>(&'a OnDemand);
impl Drop for Asking<'_> {
    fn drop(&mut self) {
        *self.0.asking.lock().unwrap() = None;
    }
}

impl OnDemand {
    pub(super) fn new(
        store: &HostStore,
        state: &mut HostState,
        client: &str,
        input: bool,
        audio: bool,
    ) -> Result<Self, String> {
        let vault = lock_private(store)
            .and_then(|lock| Vault::open(lock, store, state, client, input, audio))
            .map_err(|_| "cannot lock private portal storage; check permissions and other Hosts")?;
        let saved = store
            .load_state()
            .map_err(|_| "cannot confirm current pairing")?;
        if !saved.control_enabled
            || saved.host_id != state.host_id
            || !saved.paired_clients.iter().any(|p| {
                p.client_id == client
                    && state
                        .paired_clients
                        .iter()
                        .any(|c| c.client_id == client && c.auth_token == p.auth_token)
            })
        {
            return Err("pairing changed during startup".into());
        }
        // Other devices may have changed too while this process had no lock.
        *state = saved;
        let lock = vault.directory.clone();
        let selected = Selected {
            client: client.into(),
            options: Options {
                input,
                audio,
                clipboard: false,
            },
            vault,
        };
        Ok(Self::with_lock(store, lock, Some(selected)))
    }

    /// Every device asks with its own grants, which may change at any time.
    pub(super) fn for_granted(store: &HostStore) -> Result<Self, SharingUnavailable> {
        let lock = lock_private(store).map_err(|e| {
            tracing::warn!("cannot lock private portal storage: {e}");
            match e.kind() {
                io::ErrorKind::WouldBlock => SharingUnavailable::InUse,
                _ => SharingUnavailable::Storage,
            }
        })?;
        Ok(Self::with_lock(store, lock, None))
    }

    fn with_lock(store: &HostStore, lock: Arc<FileLock>, selected: Option<Selected>) -> Self {
        if sweep(store).is_err() {
            tracing::warn!("outdated portal consent could not be removed");
        }
        Self {
            selected,
            lock,
            stopped: AtomicBool::new(false),
            cancelled: watch::channel(()).0,
            asking: Mutex::default(),
            failure: Mutex::default(),
            active: Mutex::default(),
            always: Arc::default(),
            kde_turn: Arc::default(),
            // Uncertain counts as unfinished.
            withdrawing: AtomicBool::new(withdrawal(store).try_exists().unwrap_or(true)),
            #[cfg(test)]
            helper,
            #[cfg(test)]
            kde: |_| Command::new("/nonexistent"),
        }
    }

    pub(super) fn by_grant(&self) -> bool {
        self.selected.is_none()
    }

    pub(super) fn allow_clipboard(&mut self, allowed: bool) {
        if let Some(selected) = &mut self.selected {
            selected.options.clipboard = allowed;
        }
    }

    /// `share` is what the pairing of this device grants.
    pub(crate) fn allows(&self, hello: &Hello, share: DesktopShare) -> bool {
        let granted = match &self.selected {
            Some(selected) => selected.client == hello.client_id && !self.stopped.load(Relaxed),
            None => share.view,
        };
        granted
            && hello.session == Some(SessionRequest::Desktop)
            && hello.capabilities.video_stream
    }

    /// What this connection may use now. The caller holds the state lock.
    fn permitted(&self, state: &mut HostState, hello: &Hello) -> Option<Options> {
        let control = state.control_enabled;
        let share = match &self.selected {
            Some(_) => DesktopShare::default(),
            None => crate::session::paired(state, hello)?.desktop_share,
        };
        (control && self.allows(hello, share)).then_some(match &self.selected {
            Some(selected) => selected.options,
            None => Options {
                input: share.input,
                audio: false,
                clipboard: false,
            },
        })
    }

    pub(crate) fn current(&self) -> Option<Arc<Portal>> {
        let active = self.active.lock().unwrap();
        active.clone()
    }

    pub(super) fn status(&self) -> DesktopSharing {
        let kde = *self.always.lock().unwrap();
        DesktopSharing {
            unavailable: None,
            waiting: self.asking.lock().unwrap().is_some(),
            failed: *self.failure.lock().unwrap(),
            always: kde.always,
            unidentified: kde.unidentified,
            withdrawing: self.withdrawing.load(Relaxed),
        }
    }

    fn kde_command(&self, action: &str) -> Command {
        #[cfg(not(test))]
        return always::command(action);
        #[cfg(test)]
        (self.kde)(action)
    }

    /// Reads or changes KDE's permission and remembers the answer.
    pub(super) async fn ask_kde(&self, action: &str) -> Result<always::Answer, String> {
        let _turn = self.kde_turn.lock().await;
        self.ask_kde_now(action).await
    }

    async fn ask_kde_now(&self, action: &str) -> Result<always::Answer, String> {
        let answer = always::run(self.kde_command(action)).await?;
        *self.always.lock().unwrap() = answer;
        Ok(answer)
    }

    /// The user can also change it in the system settings.
    pub(super) fn refresh_kde(&self) {
        if self.by_grant() {
            let (cmd, always) = (self.kde_command("status"), self.always.clone());
            let turn = self.kde_turn.clone();
            tokio::spawn(async move {
                let _turn = turn.lock().await;
                if let Ok(answer) = always::run(cmd).await {
                    *always.lock().unwrap() = answer;
                }
            });
        }
    }

    /// From now on nothing is shared until all earlier consent is removed, also
    /// after a restart. The caller holds the state lock.
    pub(super) fn begin_withdrawal(&self, store: &HostStore) {
        self.withdrawing.store(true, Relaxed);
        let noted = File::create(withdrawal(store))
            .and_then(|file| file.sync_all())
            .and_then(|()| sync_dir(store.dir()));
        if let Err(e) = noted {
            tracing::warn!("cannot note the withdrawal of consent: {e}");
        }
    }

    pub(super) async fn finish_withdrawal(&self, runtime: &HostRuntime) -> Result<(), String> {
        if !self.withdrawing.load(Relaxed) {
            return Ok(());
        }
        let _turn = self.kde_turn.lock().await;
        // Another attempt may have finished it meanwhile.
        if !self.withdrawing.load(Relaxed) {
            return Ok(());
        }
        let kde = self.ask_kde_now("deny").await;
        let _state = runtime.state.lock().await;
        // Whatever KDE says, remove as much as possible.
        remove_all(&runtime.store).map_err(|e| {
            tracing::warn!("cannot remove the saved portal consent: {e}");
            deskpane_i18n::withdrawal_unfinished()
        })?;
        if !kde.is_ok_and(|answer| answer.always != Some(true)) {
            return Err(deskpane_i18n::withdrawal_unfinished().into());
        }
        let note = withdrawal(&runtime.store);
        match fs::remove_file(&note).and_then(|()| sync_dir(runtime.store.dir())) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                tracing::warn!("cannot complete the withdrawal of consent: {e}");
                return Err(deskpane_i18n::withdrawal_unfinished().into());
            }
            _ => (),
        }
        self.withdrawing.store(false, Relaxed);
        *self.failure.lock().unwrap() = None;
        Ok(())
    }

    pub(super) fn stop(&self, client: Option<&str>) {
        let mut active = self.active.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|p| client.is_none_or(|id| p.client == id))
        {
            active.take().unwrap().close();
        }
    }

    /// Ends an open consent dialog too. The caller holds the state lock.
    fn disable(&self, client: Option<&str>) {
        let concerns = |id: &str| client.is_none_or(|c| c == id);
        match &self.selected {
            Some(selected) if concerns(&selected.client) => self.stopped.store(true, Relaxed),
            _ => (),
        }
        if self.asking.lock().unwrap().as_deref().is_some_and(concerns) {
            self.cancelled.send_replace(());
        }
    }

    // Caller holds the desktop slot. Withdrawals take the same state lock as
    // both credential transitions, including while the consent UI is open.
    pub(crate) async fn request(
        &self,
        runtime: &HostRuntime,
        hello: &Hello,
    ) -> Result<Arc<Portal>, String> {
        let mut cancelled = self.cancelled.subscribe();
        // Only a device that may ask is worth an attempt.
        self.permitted(&mut *runtime.state.lock().await, hello)
            .ok_or(CLOSED)?;
        self.finish_withdrawal(runtime).await?;
        let unreadable = |e: io::Error| {
            tracing::warn!("cannot use the saved portal consent: {e}");
            *self.failure.lock().unwrap() = Some(SharingFailure::Storage);
            "portal storage unavailable"
        };
        let (asking, options, vault, old) = {
            let mut state = runtime.state.lock().await;
            let options = self.permitted(&mut state, hello).ok_or(CLOSED)?;
            if self.withdrawing.load(Relaxed) {
                return Err(CLOSED.into());
            }
            let vault = match &self.selected {
                Some(selected) => selected.vault.clone(),
                None => Vault::open(
                    self.lock.clone(),
                    &runtime.store,
                    &state,
                    &hello.client_id,
                    options.input,
                    options.audio,
                )
                .map_err(unreadable)?,
            };
            let old = vault.load().map_err(unreadable)?;
            *self.asking.lock().unwrap() = Some(hello.client_id.clone());
            *self.failure.lock().unwrap() = None;
            (Asking(self), options, vault, old)
        };
        #[cfg(not(test))]
        let mut cmd = helper();
        #[cfg(test)]
        let mut cmd = (self.helper)();
        if options.input {
            cmd.arg("input");
        }
        if options.audio {
            cmd.arg("audio");
        }
        let (portal, replacement) = tokio::select! {
            biased;
            _ = cancelled.changed() => return Err(CLOSED.into()),
            result = Portal::launch(cmd, &hello.client_id, options.input, options.audio, Consent::Remember(old.as_deref())) => {
                result.inspect_err(|e| {
                    *self.failure.lock().unwrap() = Some(failure(e));
                    // Declined by hand. Everything else keeps the consent.
                    if e == "portal_cancelled" && vault.clear().is_err() {
                        tracing::warn!("declined portal consent could not be removed");
                    }
                })?
            }
        };
        self.refresh_kde();
        let mut state = runtime.state.lock().await;
        // Consent can take a while. A change saved meanwhile disables this, and
        // consent for other permissions than the current ones is not kept.
        let current = runtime.refresh_state(&mut state).is_ok();
        if !current
            || cancelled.has_changed().unwrap_or(true)
            || self.permitted(&mut state, hello) != Some(options)
            || !portal.live()
        {
            portal.close();
            return Err(CLOSED.into());
        }
        let saved = match replacement {
            Some(token) => vault.save(token),
            None => vault.clear(),
        };
        if saved.is_err() {
            tracing::warn!("portal consent could not be saved");
        }
        let portal = Arc::new(portal.with_clipboard(options.clipboard));
        *self.active.lock().unwrap() = Some(portal.clone());
        drop(asking);
        Ok(portal)
    }
}

impl HostRuntime {
    /// Keep the result until the changed pairings are saved. An on-demand Host
    /// already holds the lock. Anyone else must not report a revocation that a
    /// running on-demand Host has not seen.
    pub(crate) fn lock_pairings(&self) -> Result<Option<FileLock>, String> {
        if self.on_demand.is_some() || self.pairing_lock.is_some() {
            return Ok(None);
        }
        match lock(self.store.dir()) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(
                "another Host is sharing on demand from this state directory. Nothing was saved. \
                 Make the change in its console or stop it first"
                    .into(),
            ),
            Err(e) => Err(format!("could not lock the pairing state: {e}")),
        }
    }

    /// For one-shot commands. Locks first and then reads the pairings again, so
    /// a change saved by a Host that just exited is not overwritten.
    pub fn lock_offline(&mut self) -> Result<(), String> {
        self.pairing_lock = self.lock_pairings()?;
        *self.state.get_mut() = self.store.load_state().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The desktop that local commands refer to, including an on-demand share.
    pub fn current_desktop(&self) -> Arc<dyn DesktopBackend> {
        match self.on_demand.as_ref().and_then(OnDemand::current) {
            Some(portal) => portal,
            None => self.desktop.clone(),
        }
    }

    pub async fn stop_linux_desktop(&self, forget: bool) -> Result<(), String> {
        let _state = self.state.lock().await;
        self.disable_linux_share(None, forget)
    }

    pub(crate) fn disable_linux_share(
        &self,
        client: Option<&str>,
        forget: bool,
    ) -> Result<(), String> {
        self.end_linux_share(client);
        if let Some(policy) = &self.on_demand {
            policy.disable(client);
            // Without a name this can only mean the selected device.
            let client = client.or(policy.selected.as_ref().map(|s| s.client.as_str()));
            if forget {
                self.forget_consent(client.ok_or("forget requires a device")?)?;
            }
            return Ok(());
        }
        if forget {
            self.forget_consent(client.ok_or("forget requires an on-demand Host")?)?;
        }
        Ok(())
    }

    /// Finishes consent cleanup that an earlier process could not. Newer consent
    /// is kept. The caller holds the state lock, so none is being saved.
    pub(crate) fn sweep_consent(&self) -> Result<(), String> {
        let _lock = self.lock_pairings()?;
        sweep(&self.store).map_err(|e| e.to_string())
    }

    /// Finishes the cleanup for a device that is no longer paired. Another
    /// process may have paired it again since the caller looked.
    pub(crate) fn forget_unpaired(&self, client: &str) -> Result<(), String> {
        match filename(self.store.dir(), client).symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            _ => (),
        }
        let _lock = self.lock_pairings()?;
        let saved = self.store.read_current().map_err(|e| e.to_string())?;
        if saved.paired_clients.iter().any(|c| c.client_id == client) {
            return Err("this device was paired again. Try again to revoke it".into());
        }
        self.forget_consent(client)
    }

    /// Removes the saved consent of one device. The caller holds the pairing lock.
    pub(crate) fn forget_consent(&self, client: &str) -> Result<(), String> {
        let path = filename(self.store.dir(), client);
        let dir = path.parent().unwrap();
        match dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() && private(&meta) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            _ => return Err("cannot verify private portal directory".into()),
        }
        match fs::remove_file(&path) {
            Ok(()) => File::open(dir)
                .and_then(|f| f.sync_all())
                .map_err(|_| "could not sync portal directory".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("could not remove portal consent".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl OnDemand {
        fn vault(&self) -> &Vault {
            &self.selected.as_ref().unwrap().vault
        }
    }

    fn open_vault(
        store: &HostStore,
        state: &HostState,
        client: &str,
        input: bool,
        audio: bool,
    ) -> io::Result<Vault> {
        Vault::open(lock_private(store)?, store, state, client, input, audio)
    }
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn fixture() -> (tempfile::TempDir, HostRuntime) {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = HostState::default();
        for id in ["iroh:a", "iroh:b"] {
            state.paired_clients.push(PairedClient {
                client_id: id.into(),
                client_name: "fixture".into(),
                auth_token: "test".into(),
                paired_at_unix: 1,
                clipboard_enabled: false,
                gamepad_enabled: false,
                gamepad_revision: 0,
                desktop_share: Default::default(),
                terminal_enabled: false,
                file_transfer_enabled: false,
            });
        }
        store.save_state(&state).unwrap();
        (
            dir,
            HostRuntime::new(
                store,
                state,
                crate::desktop::create_default_backend(false),
                false,
                None,
            ),
        )
    }

    #[test]
    fn exclusive_use_rotation_and_restart() {
        let (_dir, rt) = fixture();
        let open = || {
            open_vault(
                &rt.store,
                &rt.store.load_state().unwrap(),
                "iroh:a",
                false,
                false,
            )
        };
        let vault = open().unwrap();
        assert!(open().is_err());
        assert!(vault.load().unwrap().is_none());
        vault.save("first".into()).unwrap();
        assert_eq!(vault.path.metadata().unwrap().mode() & 0o777, 0o600);
        drop(vault);
        let vault = open().unwrap();
        for _ in 0..2 {
            assert_eq!(vault.load().unwrap().as_deref(), Some("first"));
        }
        vault.save("next".into()).unwrap();
        assert_eq!(vault.load().unwrap().as_deref(), Some("next"));
        fs::write(&vault.path, b"broken").unwrap();
        assert!(vault.load().unwrap().is_none() && !vault.path.exists());
        vault.save("unsafe".into()).unwrap();
        fs::set_permissions(&vault.path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(vault.load().unwrap().is_none());
        symlink("other", &vault.path).unwrap();
        assert!(vault.load().is_err());
    }

    #[test]
    fn no_restore_across_devices_pairings_hosts_or_permissions() {
        let (_dir, mut rt) = fixture();
        let st = rt.state.get_mut();
        let save = || {
            open_vault(&rt.store, st, "iroh:a", false, false)
                .unwrap()
                .save("test".into())
                .unwrap()
        };
        save();
        assert!(open_vault(&rt.store, st, "iroh:b", false, false)
            .unwrap()
            .load()
            .unwrap()
            .is_none());
        for (input, audio) in [(true, false), (false, true)] {
            save();
            assert!(open_vault(&rt.store, st, "iroh:a", input, audio)
                .unwrap()
                .load()
                .unwrap()
                .is_none());
        }
        let mut replaced = st.clone();
        replaced.paired_clients[0].auth_token = "new".into();
        let mut other = st.clone();
        other.host_id = "other".into();
        for state in [other, replaced] {
            save();
            assert!(open_vault(&rt.store, &state, "iroh:a", false, false)
                .unwrap()
                .load()
                .unwrap()
                .is_none());
        }
    }

    #[tokio::test]
    async fn only_explicit_video_and_local_policy_can_request_consent() {
        for mode in ["stop", "forget", "revoke", "pause"] {
            let (_dir, mut rt) = fixture();
            rt.on_demand =
                Some(OnDemand::new(&rt.store, rt.state.get_mut(), "iroh:a", false, false).unwrap());
            let policy = rt.on_demand.as_ref().unwrap();
            let mut hello = Hello {
                client_id: "iroh:a".into(),
                client_name: String::new(),
                auth_token: "test".into(),
                capabilities: Default::default(),
                session: Some(SessionRequest::Desktop),
            };
            assert!(!policy.allows(&hello, DesktopShare::default()));
            hello.capabilities.video_stream = true;
            assert!(policy.allows(&hello, DesktopShare::default()));
            hello.session = None;
            assert!(!policy.allows(&hello, DesktopShare::default()));
            hello.session = Some(SessionRequest::Terminal {
                cols: 80,
                rows: 24,
                resume: None,
            });
            assert!(!policy.allows(&hello, DesktopShare::default()));
            hello.session = Some(SessionRequest::Desktop);
            hello.client_id = "iroh:b".into();
            assert!(!policy.allows(&hello, DesktopShare::default()));
            hello.client_id = "iroh:a".into();
            policy.vault().save("saved".into()).unwrap();
            match mode {
                "revoke" => assert!(rt.revoke_client("iroh:a").await.unwrap()),
                "pause" => rt.set_control_enabled(false).await.unwrap(),
                _ => rt.stop_linux_desktop(mode == "forget").await.unwrap(),
            }
            assert!(!policy.allows(&hello, DesktopShare::default()));
            assert_eq!(policy.vault().path.exists(), matches!(mode, "stop" | "pause"));
        }
    }

    #[tokio::test]
    async fn revocation_and_on_demand_startup_exclude_each_other() {
        // No portal directory exists yet in either order.
        let (_dir, rt) = fixture();
        let other = || {
            HostRuntime::new(
                HostStore::new(rt.store.dir()).unwrap(),
                rt.store.load_state().unwrap(),
                crate::desktop::create_default_backend(false),
                false,
                None,
            )
        };
        let paired = || {
            let saved = rt.store.load_state().unwrap();
            saved.paired_clients.iter().any(|c| c.client_id == "iroh:a")
        };
        let (blocked, mut winner) = (other(), other());
        let stale = rt.store.load_state().unwrap();
        let start = || OnDemand::new(&rt.store, &mut stale.clone(), "iroh:a", false, false);
        let running = start().unwrap();
        assert!(blocked.revoke_client("iroh:a").await.is_err());
        assert!(paired(), "a refused revocation must not look saved");
        drop(running);
        fs::remove_dir(rt.store.dir().join("portal")).unwrap();
        // Another process changes the pairings after this one has read them.
        assert!(other().revoke_client("iroh:b").await.unwrap());
        winner.lock_offline().unwrap();
        assert!(start().is_err());
        assert!(winner.revoke_client("iroh:a").await.unwrap());
        assert!(rt.store.load_state().unwrap().paired_clients.is_empty());
        drop(winner);
        assert!(start().is_err());
    }

    #[tokio::test]
    async fn an_unsaved_revocation_is_retried_with_its_lock_and_cleanup() {
        let (_dir, mut rt) = fixture();
        let ids = || -> Vec<String> {
            let saved = rt.store.load_state().unwrap();
            saved
                .paired_clients
                .into_iter()
                .map(|c| c.client_id)
                .collect()
        };
        let mut state = rt.store.load_state().unwrap();
        let running = OnDemand::new(&rt.store, &mut state, "iroh:a", false, false).unwrap();
        running.vault().save("consent".into()).unwrap();
        let consent = running.vault().path.clone();

        assert!(rt.revoke_client("iroh:a").await.is_err());
        // It holds on this Host, but no other change may save it, and neither
        // may a retry while the on-demand Host runs.
        rt.set_control_enabled(true).await.unwrap();
        assert!(rt.set_terminal_enabled("iroh:b", true).await.unwrap());
        assert!(!rt.set_terminal_enabled("iroh:a", true).await.unwrap());
        assert!(rt.revoke_client("iroh:a").await.is_err());
        assert_eq!(rt.state.lock().await.paired_clients.len(), 1);
        assert_eq!(ids(), ["iroh:a", "iroh:b"]);
        assert!(consent.exists());

        drop(running);
        // The same when writing fails while the lock is free.
        let path = rt.store.dir().join("host_state.json");
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        assert!(rt.revoke_client("iroh:a").await.is_err());
        fs::rename(&kept, &path).unwrap();
        // And when the state can be read but not written.
        let writable =
            |mode| fs::set_permissions(rt.store.dir(), fs::Permissions::from_mode(mode)).unwrap();
        writable(0o500);
        assert!(rt.revoke_client("iroh:a").await.is_err());
        writable(0o700);
        assert_eq!(ids(), ["iroh:a", "iroh:b"]);
        assert!(consent.exists());
        assert!(rt.revoke_client("iroh:a").await.unwrap());
        assert_eq!(ids(), ["iroh:b"]);
        assert!(!consent.exists());
        assert!(!rt.revoke_client("iroh:a").await.unwrap());
        assert!(rt.unsaved.get_mut().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_watcher_finishes_a_revocation_but_spares_a_new_pairing() {
        for paired_again in [false, true] {
            let (_dir, rt) = fixture();
            let mut state = rt.store.load_state().unwrap();
            let running = OnDemand::new(&rt.store, &mut state, "iroh:a", false, false).unwrap();
            running.vault().save("consent".into()).unwrap();
            let consent = running.vault().path.clone();
            assert!(rt.revoke_client("iroh:a").await.is_err());
            if paired_again {
                state.paired_clients[0].auth_token = "new".into();
                rt.store.save_state(&state).unwrap();
            }
            drop(running);
            if paired_again {
                let vault = open_vault(&rt.store, &state, "iroh:a", false, false).unwrap();
                vault.save("newer".into()).unwrap();
            }
            let done = async {
                while !rt.unsaved.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                () = rt.watch_state() => unreachable!(),
                result = tokio::time::timeout(Duration::from_secs(10), done) => result.unwrap(),
            }
            let saved = rt.store.load_state().unwrap().paired_clients;
            assert_eq!(saved.iter().any(|c| c.client_id == "iroh:a"), paired_again);
            assert_eq!(consent.exists(), paired_again);
        }
    }

    #[tokio::test]
    async fn unfinished_consent_cleanup_is_recovered_by_the_next_process() {
        let (_dir, rt) = fixture();
        let host = || {
            HostRuntime::new(
                HostStore::new(rt.store.dir()).unwrap(),
                rt.store.load_state().unwrap(),
                crate::desktop::create_default_backend(false),
                false,
                None,
            )
        };
        let consent = |id: &str, token: &str| {
            let state = rt.store.load_state().unwrap();
            let vault = open_vault(&rt.store, &state, id, true, false).unwrap();
            vault.save(token.into()).unwrap();
            vault.path.clone()
        };
        let removable = |yes: bool| {
            let mode = if yes { 0o700 } else { 0o500 };
            let dir = rt.store.dir().join("portal");
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap()
        };
        let paired = |id: &str| {
            let saved = rt.store.load_state().unwrap();
            saved.paired_clients.iter().any(|c| c.client_id == id)
        };
        let (a, b) = (consent("iroh:a", "a"), consent("iroh:b", "b"));

        // The revocation is saved, but this process exits before the cleanup.
        removable(false);
        let first = host();
        assert!(first.revoke_client("iroh:a").await.is_err());
        drop(first);
        assert!(!paired("iroh:a") && a.exists());
        // Repeating it elsewhere must not hide the failure.
        assert!(host().revoke_client("iroh:a").await.is_err());
        removable(true);
        assert!(!host().revoke_client("iroh:a").await.unwrap());
        assert!(!a.exists() && b.exists());

        // The same, left to the next Host, and the device has paired again.
        removable(false);
        assert!(host().revoke_client("iroh:b").await.is_err());
        let mut state = rt.store.load_state().unwrap();
        for id in ["iroh:a", "iroh:b"] {
            state.paired_clients.push(PairedClient {
                client_id: id.into(),
                client_name: "fixture".into(),
                auth_token: "newer".into(),
                paired_at_unix: 2,
                clipboard_enabled: false,
                gamepad_enabled: false,
                gamepad_revision: 0,
                desktop_share: Default::default(),
                terminal_enabled: false,
                file_transfer_enabled: false,
            });
        }
        rt.store.save_state(&state).unwrap();
        removable(true);
        let outdated = fs::read(&b).unwrap();
        let a = consent("iroh:a", "newer");
        let next = host();
        let swept = async {
            while b.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            () = next.watch_state() => unreachable!(),
            result = tokio::time::timeout(Duration::from_secs(10), swept) => result.unwrap(),
        }
        assert!(a.exists());

        // On-demand startup recovers as well and keeps its own consent.
        fs::write(&b, outdated).unwrap();
        fs::set_permissions(&b, fs::Permissions::from_mode(0o600)).unwrap();
        let mut state = rt.store.load_state().unwrap();
        let policy = OnDemand::new(&rt.store, &mut state, "iroh:a", true, false).unwrap();
        assert!(!b.exists());
        assert_eq!(policy.vault().load().unwrap().as_deref(), Some("newer"));
    }

    #[tokio::test]
    async fn consent_cleanup_keeps_newer_and_uncertain_files() {
        let (_dir, rt) = fixture();
        let vault = |id: &str| {
            let state = rt.store.load_state().unwrap();
            open_vault(&rt.store, &state, id, false, false).unwrap()
        };
        let mode = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
        };
        // Two revoked devices with consent left over.
        for id in ["iroh:a", "iroh:b"] {
            vault(id).save("outdated".into()).unwrap();
        }
        let path = |id: &str| filename(rt.store.dir(), id);
        let mut state = rt.store.load_state().unwrap();
        let devices = std::mem::take(&mut state.paired_clients);
        rt.store.save_state(&state).unwrap();
        rt.refresh_state(&mut *rt.state.lock().await).unwrap();

        // Another process pairs one again and gets its consent, while this one
        // still knows it as revoked. Neither cleanup may touch that.
        state.paired_clients.push(PairedClient {
            auth_token: "newer".into(),
            ..devices[0].clone()
        });
        rt.store.save_state(&state).unwrap();
        vault("iroh:a").save("newer".into()).unwrap();
        assert!(rt.state.lock().await.paired_clients.is_empty());
        assert!(rt.forget_unpaired("iroh:a").is_err());

        // Not records of this application, or not certain to be.
        let portal = rt.store.dir().join("portal");
        let name = |c: &str| portal.join(c.repeat(64));
        fs::write(portal.join("notes.txt"), "{}").unwrap();
        fs::create_dir(name("c")).unwrap();
        fs::write(name("d"), "unknown").unwrap();
        mode(&name("d"), 0o600);
        symlink(path("iroh:b"), name("e")).unwrap();
        // A read error is not a reason to remove it, but to try again.
        mode(&path("iroh:b"), 0o000);
        assert!(rt.sweep_consent().is_err());
        assert!(path("iroh:b").exists());
        mode(&path("iroh:b"), 0o600);
        assert!(rt.sweep_consent().is_err());
        assert!(!path("iroh:b").exists());
        for kept in [portal.join("notes.txt"), name("c"), name("d"), name("e")] {
            assert!(kept.symlink_metadata().is_ok(), "{kept:?}");
        }
        let running = vault("iroh:a");
        assert_eq!(running.load().unwrap().as_deref(), Some("newer"));

        // A cleanup that has to wait for the lock says so.
        fs::write(path("iroh:b"), "left over").unwrap();
        assert!(rt.revoke_client("iroh:b").await.is_err());
        assert!(!rt.revoke_client("iroh:unknown").await.unwrap());
        drop(running);
        assert!(!rt.revoke_client("iroh:b").await.unwrap());
        assert!(!path("iroh:b").exists());
    }

    /// Pairs over a connection, as a device does. Returns the new credential.
    async fn pair(rt: &Arc<HostRuntime>, id: &str) -> Option<String> {
        use deskpane_protocol::{read_message, write_message, MessageBody, WireMessage};
        let code = rt.start_pairing_window(None, Duration::from_secs(60)).await;
        let (mut client, server) = tokio::io::duplex(4096);
        let host = tokio::spawn(crate::session::handle_connection(server, rt.clone()));
        let request = MessageBody::PairRequest(deskpane_protocol::PairRequest {
            pairing_code: code,
            client_id: id.into(),
            client_name: "fixture".into(),
        });
        write_message(&mut client, &WireMessage::v1(request))
            .await
            .unwrap();
        let reply = read_message(&mut client).await.unwrap().unwrap().body;
        host.await.unwrap();
        let MessageBody::PairResponse(response) = reply else {
            panic!("expected a pairing response, got {reply:?}")
        };
        assert_eq!(response.approved, response.auth_token.is_some());
        response.auth_token
    }

    #[tokio::test]
    async fn pairing_again_replaces_the_saved_credential_and_its_consent() {
        let (_dir, mut rt) = fixture();
        rt.auto_approve_pairing = true;
        let rt = Arc::new(rt);
        // Paired by another process, which also revoked a device, after this
        // one had read the pairings.
        let mut saved = rt.store.load_state().unwrap();
        saved.paired_clients.remove(1);
        saved.paired_clients[0].client_id = "tls".into();
        rt.store.save_state(&saved).unwrap();
        let running = OnDemand::new(&rt.store, &mut saved, "tls", false, false).unwrap();
        running.vault().save("consent".into()).unwrap();
        let consent = running.vault().path.clone();
        let tokens = || -> Vec<(String, String)> {
            let saved = rt.store.load_state().unwrap();
            let clients = saved.paired_clients.into_iter();
            clients.map(|c| (c.client_id, c.auth_token)).collect()
        };
        let before = tokens();

        // Refused while an on-demand Host uses the pairing, unlike a new device.
        assert!(pair(&rt, "tls").await.is_none());
        assert!(tokens() == before && consent.exists());
        let new = pair(&rt, "new").await.unwrap();
        assert!(tokens()[1] == ("new".into(), new) && consent.exists());
        assert!(rt.revoke_client("new").await.is_err());
        drop(running);
        assert!(rt.revoke_client("new").await.unwrap());

        // Refused while the old consent cannot be removed.
        fs::remove_file(&consent).unwrap();
        fs::create_dir(&consent).unwrap();
        assert!(pair(&rt, "tls").await.is_none());
        assert_eq!(tokens(), before);
        fs::remove_dir(&consent).unwrap();
        fs::write(&consent, "consent").unwrap();

        let token = pair(&rt, "tls").await.unwrap();
        assert_ne!(token, before[0].1);
        assert_eq!(tokens(), [("tls".to_string(), token.clone())]);
        assert!(!consent.exists());

        // Consent given to the new pairing survives a later cleanup.
        let mut state = rt.store.load_state().unwrap();
        let running = OnDemand::new(&rt.store, &mut state, "tls", false, false).unwrap();
        running.vault().save("newer".into()).unwrap();
        drop(running);
        rt.refresh_state(&mut *rt.state.lock().await).unwrap();
        assert!(consent.exists() && rt.unsaved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn on_demand_startup_adopts_changes_to_other_devices() {
        let (_dir, mut rt) = fixture();
        assert!(rt.set_terminal_enabled("iroh:b", true).await.unwrap());
        // Another process revokes the other device after this one has read the
        // pairings, and is gone before this one takes the lock.
        let other = HostRuntime::new(
            HostStore::new(rt.store.dir()).unwrap(),
            rt.store.load_state().unwrap(),
            crate::desktop::create_default_backend(false),
            false,
            None,
        );
        assert!(other.revoke_client("iroh:b").await.unwrap());
        drop(other);
        let mut policy =
            OnDemand::new(&rt.store, rt.state.get_mut(), "iroh:a", false, false).unwrap();
        // A consented view-only share without a desktop.
        policy.helper = || {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                r"printf 'H\0\0\0\0\0\0\0\031[1280,800,1280,800,false]'
                  printf 'R\0\0\0\0\0\0\0\004null'
                  exec sleep 60",
            ]);
            cmd
        };
        rt.on_demand = Some(policy);
        let terminal = Hello {
            client_id: "iroh:b".into(),
            client_name: String::new(),
            auth_token: "test".into(),
            capabilities: deskpane_protocol::Capabilities {
                terminal: true,
                ..Default::default()
            },
            session: Some(SessionRequest::Terminal {
                cols: 80,
                rows: 24,
                resume: None,
            }),
        };
        let refused = |result: Result<(), crate::terminal::Rejection>| {
            assert_eq!(
                result.unwrap_err().0,
                deskpane_protocol::ErrorCode::Unauthorized
            )
        };
        refused(rt.authorize_terminal(&terminal).await);
        assert!(!rt.set_terminal_enabled("iroh:b", true).await.unwrap());

        let mut desktop = terminal.clone();
        desktop.client_id = "iroh:a".into();
        desktop.capabilities.video_stream = true;
        desktop.session = Some(SessionRequest::Desktop);
        let policy = rt.on_demand.as_ref().unwrap();
        policy.request(&rt, &desktop).await.unwrap();
        rt.select_display(DISPLAY).await.unwrap();
        let saved = rt.store.load_state().unwrap();
        assert_eq!(saved.selected_display_id.as_deref(), Some(DISPLAY));
        assert_eq!(saved.paired_clients.len(), 1);
        assert_eq!(saved.paired_clients[0].client_id, "iroh:a");
        refused(rt.authorize_terminal(&terminal).await);
    }

    #[tokio::test]
    async fn pending_consent_ends_on_revocation_or_disconnect() {
        let (_dir, mut rt) = fixture();
        let mut policy =
            OnDemand::new(&rt.store, rt.state.get_mut(), "iroh:a", false, false).unwrap();
        policy.helper = || {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "exec sleep 60"]);
            cmd
        };
        rt.on_demand = Some(policy);
        let policy = rt.on_demand.as_ref().unwrap();
        let hello = Hello {
            client_id: "iroh:a".into(),
            client_name: String::new(),
            auth_token: "test".into(),
            capabilities: deskpane_protocol::Capabilities {
                video_stream: true,
                ..Default::default()
            },
            session: Some(SessionRequest::Desktop),
        };
        let wait = Duration::from_millis(200);
        // A disconnect drops the request. The next one can still ask.
        policy.vault().save("saved".into()).unwrap();
        assert!(tokio::time::timeout(wait, policy.request(&rt, &hello))
            .await
            .is_err());
        assert!(policy.current().is_none() && policy.vault().path.exists());
        assert!(policy.allows(&hello, DesktopShare::default()));
        let (result, revoked) = tokio::join!(policy.request(&rt, &hello), async {
            tokio::time::sleep(wait).await;
            rt.revoke_client("iroh:a").await
        });
        assert!(result.is_err() && revoked.unwrap());
        assert!(policy.current().is_none() && !policy.allows(&hello, DesktopShare::default()));
        assert!(!policy.vault().path.exists());
    }

    fn consented() -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r"printf 'H\0\0\0\0\0\0\0\031[1280,800,1280,800,false]'
              printf 'R\0\0\0\0\0\0\0\006\042next\042'
              exec sleep 60",
        ]);
        cmd
    }

    fn unanswered() -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec sleep 60"]);
        cmd
    }

    fn desktop(id: &str) -> Hello {
        Hello {
            client_id: id.into(),
            client_name: String::new(),
            auth_token: "test".into(),
            capabilities: deskpane_protocol::Capabilities {
                video_stream: true,
                ..Default::default()
            },
            session: Some(SessionRequest::Desktop),
        }
    }

    /// The Host of the application, on a desktop that supports sharing.
    fn by_grant(helper: fn() -> Command) -> (tempfile::TempDir, HostRuntime) {
        let (dir, mut rt) = fixture();
        let mut policy = OnDemand::for_granted(&rt.store).unwrap();
        policy.helper = helper;
        rt.on_demand = Some(policy);
        (dir, rt)
    }

    async fn options(rt: &HostRuntime, id: &str) -> Option<Options> {
        let mut state = rt.state.lock().await;
        let policy = rt.on_demand.as_ref().unwrap();
        policy.permitted(&mut state, &desktop(id))
    }

    #[tokio::test]
    async fn only_a_granted_device_is_ever_asked_about() {
        let (_dir, mut rt) = by_grant(|| panic!("asked for a device without a grant"));
        for id in ["iroh:a", "iroh:b", "iroh:unknown"] {
            assert!(options(&rt, id).await.is_none());
            let policy = rt.on_demand.as_ref().unwrap();
            assert!(policy.request(&rt, &desktop(id)).await.is_err());
        }
        assert!(rt.set_desktop_view_enabled("iroh:a", true).await.unwrap());
        assert!(!rt.set_desktop_view_enabled("iroh:c", true).await.unwrap());
        assert!(rt.set_desktop_view_enabled("tls", true).await.is_err());
        let policy = rt.on_demand.as_ref().unwrap();
        assert!(policy.request(&rt, &desktop("iroh:b")).await.is_err());
        let mut stale = desktop("iroh:a");
        stale.auth_token = "old".into();
        assert!(policy.request(&rt, &stale).await.is_err());
        assert_eq!(policy.status(), DesktopSharing::default());

        rt.on_demand.as_mut().unwrap().helper = consented;
        let policy = rt.on_demand.as_ref().unwrap();
        let share = policy.request(&rt, &desktop("iroh:a")).await.unwrap();
        assert_eq!(share.client, "iroh:a");
        // Seeing the screen never includes keyboard and mouse, the reverse does.
        assert!(!options(&rt, "iroh:a").await.unwrap().input);
        assert!(rt.set_desktop_input_enabled("iroh:b", true).await.unwrap());
        assert!(options(&rt, "iroh:b").await.unwrap().input);
        let saved = rt.store.load_state().unwrap().paired_clients;
        let share = |view, input| DesktopShare { view, input };
        assert_eq!(saved[0].desktop_share, share(true, false));
        assert_eq!(saved[1].desktop_share, share(true, true));
        assert!(rt.set_desktop_input_enabled("iroh:b", false).await.unwrap());
        assert!(!options(&rt, "iroh:b").await.unwrap().input);
        assert!(rt.set_desktop_input_enabled("iroh:b", true).await.unwrap());
        assert!(rt.set_desktop_view_enabled("iroh:b", false).await.unwrap());
        let saved = rt.store.load_state().unwrap().paired_clients;
        assert_eq!(saved[1].desktop_share, share(false, false));
    }

    /// Only the command line can share the clipboard, whatever a pairing says.
    #[tokio::test]
    async fn a_grant_for_the_desktop_never_includes_the_clipboard() {
        let (_dir, mut rt) = by_grant(consented);
        for id in ["iroh:a", "iroh:b"] {
            assert!(rt.set_clipboard_enabled(id, "test", true).await.unwrap());
            assert!(rt.set_desktop_input_enabled(id, true).await.unwrap());
        }
        // No device was selected, so there is nobody to allow it for.
        rt.on_demand.as_mut().unwrap().allow_clipboard(true);
        let granted = options(&rt, "iroh:a").await.unwrap();
        assert!(granted.input && !granted.clipboard && !granted.audio);
        let policy = rt.on_demand.as_ref().unwrap();
        let share = policy.request(&rt, &desktop("iroh:a")).await.unwrap();
        assert!(!share.clipboard_supported() && !share.clipboard_image_supported());
        rt.on_demand = None;

        for allowed in [false, true] {
            let state = rt.state.get_mut();
            let mut policy = OnDemand::new(&rt.store, state, "iroh:a", true, false).unwrap();
            policy.allow_clipboard(allowed);
            rt.on_demand = Some(policy);
            assert_eq!(options(&rt, "iroh:a").await.unwrap().clipboard, allowed);
            assert!(options(&rt, "iroh:b").await.is_none());
            // The switch of the device applies on top and at once.
            assert_ne!(rt.current_clipboard_policy("iroh:a").await, 0);
            assert!(rt.set_clipboard_enabled("iroh:a", "test", false).await.unwrap());
            assert_eq!(rt.current_clipboard_policy("iroh:a").await, 0);
            assert_ne!(rt.current_clipboard_policy("iroh:b").await, 0);
            assert!(rt.set_clipboard_enabled("iroh:a", "test", true).await.unwrap());
            rt.on_demand = None;
        }
    }

    /// Takes something away from device a while device b keeps everything.
    async fn take_away(rt: &HostRuntime, how: &str) {
        match how {
            "input" => assert!(rt.set_desktop_input_enabled("iroh:a", false).await.unwrap()),
            "view" => assert!(rt.set_desktop_view_enabled("iroh:a", false).await.unwrap()),
            "revoke" => assert!(rt.revoke_client("iroh:a").await.unwrap()),
            "pause" => rt.set_control_enabled(false).await.unwrap(),
            "another process" => {
                let mut saved = rt.store.load_state().unwrap();
                saved.paired_clients[0].desktop_share.input = false;
                rt.store.save_state(&saved).unwrap();
                rt.refresh_state(&mut *rt.state.lock().await).unwrap();
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn less_permission_ends_waiting_and_active_shares_of_that_device() {
        for how in ["input", "view", "revoke", "pause", "another process"] {
            let (_dir, mut rt) = by_grant(unanswered);
            for id in ["iroh:a", "iroh:b"] {
                assert!(rt.set_desktop_input_enabled(id, true).await.unwrap());
            }
            let policy = rt.on_demand.as_ref().unwrap();
            let hello = desktop("iroh:a");
            let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(policy.request(&rt, &hello), async {
                    while !policy.status().waiting {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    // The other device is none of its business.
                    assert!(rt.set_desktop_input_enabled("iroh:b", false).await.unwrap());
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    assert!(policy.status().waiting);
                    take_away(&rt, how).await;
                })
            })
            .await
            .unwrap();
            assert!(result.is_err(), "{how}");
            assert_eq!(policy.status(), DesktopSharing::default(), "{how}");
            assert!(policy.current().is_none());

            let left = rt.store.load_state().unwrap();
            let again = left.paired_clients[0].client_id == "iroh:a"
                && (how == "pause" || left.paired_clients[0].desktop_share.view);
            assert_eq!(again, matches!(how, "input" | "pause" | "another process"));
            if how == "pause" {
                assert!(options(&rt, "iroh:a").await.is_none());
                rt.set_control_enabled(true).await.unwrap();
            }
            assert_eq!(options(&rt, "iroh:a").await.is_some(), again, "{how}");
            if how != "revoke" {
                assert!(rt.set_desktop_input_enabled("iroh:a", true).await.unwrap());
                rt.on_demand.as_mut().unwrap().helper = consented;
                let policy = rt.on_demand.as_ref().unwrap();
                let share = policy.request(&rt, &desktop("iroh:a")).await.unwrap();
                assert!(share.live() && policy.current().is_some());
                assert!(rt.set_desktop_view_enabled("iroh:b", false).await.unwrap());
                assert!(share.live(), "{how}");
                take_away(&rt, how).await;
                assert!(!share.live() && policy.current().is_none(), "{how}");
            }
        }
    }

    #[tokio::test]
    async fn a_failed_request_says_why_until_the_next_one() {
        let (_dir, mut rt) = by_grant(|| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", r"read -r token; printf 'E\0\0\0\0\0\0\0\011cancelled'"]);
            cmd
        });
        assert!(rt.set_desktop_view_enabled("iroh:a", true).await.unwrap());
        for (helper, failed) in [
            (None, SharingFailure::Denied),
            (Some((|| Command::new("/nonexistent")) as fn() -> Command), SharingFailure::Components),
        ] {
            if let Some(helper) = helper {
                rt.on_demand.as_mut().unwrap().helper = helper;
            }
            let policy = rt.on_demand.as_ref().unwrap();
            assert!(policy.request(&rt, &desktop("iroh:a")).await.is_err());
            assert_eq!(policy.status().failed, Some(failed));
            assert!(!policy.status().waiting);
        }
        // So does a record that cannot be used, without asking anybody.
        rt.on_demand.as_mut().unwrap().helper = || panic!("asked");
        let policy = rt.on_demand.as_ref().unwrap();
        let record = filename(rt.store.dir(), "iroh:a");
        symlink("other", &record).unwrap();
        assert!(policy.request(&rt, &desktop("iroh:a")).await.is_err());
        assert_eq!(policy.status().failed, Some(SharingFailure::Storage));
        fs::remove_file(&record).unwrap();
        rt.on_demand.as_mut().unwrap().helper = consented;
        let policy = rt.on_demand.as_ref().unwrap();
        policy.request(&rt, &desktop("iroh:a")).await.unwrap();
        assert_eq!(policy.status(), DesktopSharing::default());
    }

    #[tokio::test]
    async fn consent_from_the_command_line_is_restored_and_kept_per_device() {
        let (_dir, mut rt) = fixture();
        let state = rt.store.load_state().unwrap();
        for id in ["iroh:a", "iroh:b"] {
            let vault = open_vault(&rt.store, &state, id, true, false).unwrap();
            vault.save(id.into()).unwrap();
        }
        let mut policy = OnDemand::for_granted(&rt.store).unwrap();
        policy.helper = consented;
        let vault = |policy: &OnDemand, id: &str| {
            let state = rt.store.load_state().unwrap();
            Vault::open(policy.lock.clone(), &rt.store, &state, id, true, false).unwrap()
        };
        // The same permissions as before restore the same consent.
        let a = vault(&policy, "iroh:a");
        assert_eq!(a.load().unwrap().as_deref(), Some("iroh:a"));
        a.save("iroh:a".into()).unwrap();
        rt.on_demand = Some(policy);
        assert!(rt.set_desktop_input_enabled("iroh:a", true).await.unwrap());
        let policy = rt.on_demand.as_ref().unwrap();
        policy.request(&rt, &desktop("iroh:a")).await.unwrap();
        assert_eq!(a.load().unwrap().as_deref(), Some("next"));
        let b = vault(policy, "iroh:b");
        assert_eq!(b.load().unwrap().as_deref(), Some("iroh:b"));
    }

    #[tokio::test]
    async fn only_a_decline_or_an_answer_without_consent_forgets_it() {
        fn declined() -> Command {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", r"read -r token; printf 'E\0\0\0\0\0\0\0\011cancelled'"]);
            cmd
        }
        fn broken() -> Command {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "read -r token; exit 1"]);
            cmd
        }
        fn unsaved() -> Command {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                r"printf 'H\0\0\0\0\0\0\0\031[1280,800,1280,800,false]'
                  printf 'R\0\0\0\0\0\0\0\004null'
                  exec sleep 60",
            ]);
            cmd
        }
        let (_dir, mut rt) = by_grant(broken);
        assert!(rt.set_desktop_view_enabled("iroh:a", true).await.unwrap());
        let state = rt.store.load_state().unwrap();
        let lock = rt.on_demand.as_ref().unwrap().lock.clone();
        let vault = Vault::open(lock, &rt.store, &state, "iroh:a", false, false).unwrap();
        for (helper, kept) in [
            (broken as fn() -> Command, true),
            (consented, true),
            (declined, false),
            (unsaved, false),
        ] {
            vault.save("saved".into()).unwrap();
            rt.on_demand.as_mut().unwrap().helper = helper;
            let policy = rt.on_demand.as_ref().unwrap();
            let share = policy.request(&rt, &desktop("iroh:a")).await;
            assert_eq!(vault.load().unwrap().is_some(), kept);
            if let Ok(share) = share {
                // The helper ends by itself, as after a lost stream.
                share.closed.send_replace(true);
                policy.stop(None);
                assert_eq!(vault.load().unwrap().is_some(), kept);
            }
        }
    }

    #[tokio::test]
    async fn withdrawing_the_permission_of_kde_ends_shares_and_forgets_consent() {
        fn answer(action: &str) -> Command {
            let mut cmd = Command::new("/bin/sh");
            let allowed = action == "allow";
            let script = format!(r#"echo '{{"identity":"registered","allowed":{allowed}}}'"#);
            cmd.args(["-c", &script]);
            cmd
        }
        let (_dir, mut rt) = by_grant(consented);
        // Not offered until KDE has answered, and an error changes nothing.
        assert!(rt.set_portal_always(true).await.is_err());
        assert_eq!(rt.on_demand.as_ref().unwrap().status().always, None);
        rt.on_demand.as_mut().unwrap().kde = answer;
        rt.set_portal_always(true).await.unwrap();
        let policy = rt.on_demand.as_ref().unwrap();
        assert_eq!(policy.status().always, Some(true));
        // It replaces the question of KDE, never the grant of the device.
        assert!(policy.request(&rt, &desktop("iroh:a")).await.is_err());
        assert!(rt.set_desktop_input_enabled("iroh:a", true).await.unwrap());
        let share = policy.request(&rt, &desktop("iroh:a")).await.unwrap();
        let consent = filename(rt.store.dir(), "iroh:a");
        assert!(share.live() && consent.exists());
        rt.set_portal_always(false).await.unwrap();
        assert_eq!(policy.status().always, Some(false));
        assert!(!share.live() && !consent.exists());
        assert!(options(&rt, "iroh:a").await.is_some());
        // Even if KDE cannot be told, nothing keeps running.
        let share = policy.request(&rt, &desktop("iroh:a")).await.unwrap();
        rt.on_demand.as_mut().unwrap().kde = |_| Command::new("/nonexistent");
        assert!(rt.set_portal_always(false).await.is_err());
        assert!(!share.live() && !consent.exists());
    }

    fn shell(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    /// The Host of the application on the state of `rt`. Its portal agrees at once.
    fn granting(rt: &HostRuntime) -> HostRuntime {
        let mut state = rt.store.load_state().unwrap();
        state.paired_clients[0].desktop_share.view = true;
        rt.store.save_state(&state).unwrap();
        let store = HostStore::new(rt.store.dir()).unwrap();
        let mut policy = OnDemand::for_granted(&store).unwrap();
        policy.helper = consented;
        let desktop = crate::desktop::create_default_backend(false);
        let mut host = HostRuntime::new(store, state, desktop, false, None);
        host.on_demand = Some(policy);
        host
    }

    const ASKS: &str = r#"echo '{"identity":"registered","allowed":false}'"#;

    #[tokio::test]
    async fn asking_again_ends_the_session_before_kde_answers() {
        let (_dir, rt) = fixture();
        let mut host = granting(&rt);
        host.on_demand.as_mut().unwrap().kde = |_| shell("exec sleep 60");
        let policy = host.on_demand.as_ref().unwrap();
        let share = policy.request(&host, &desktop("iroh:a")).await.unwrap();
        assert!(share.live());
        let slow = tokio::time::timeout(Duration::from_secs(1), host.set_portal_always(false));
        assert!(slow.await.is_err(), "KDE has not answered");
        assert!(!share.live() && policy.current().is_none());
        // Whoever comes back now is not let in by what may be left over.
        assert!(policy.status().withdrawing);
        let hello = desktop("iroh:a");
        let back = policy.request(&host, &hello);
        let back = tokio::time::timeout(Duration::from_secs(1), back).await;
        assert!(!matches!(back, Ok(Ok(_))) && policy.current().is_none());
    }

    #[tokio::test]
    async fn an_incomplete_withdrawal_stays_visible_and_shares_nothing() {
        let (_dir, rt) = fixture();
        let mut host = granting(&rt);
        host.on_demand.as_mut().unwrap().kde = |_| shell(ASKS);
        let state = rt.store.load_state().unwrap();
        let records = ["iroh:a", "iroh:b"].map(|id| {
            let lock = host.on_demand.as_ref().unwrap().lock.clone();
            let vault = Vault::open(lock, &rt.store, &state, id, false, false).unwrap();
            vault.save("saved".into()).unwrap();
            vault.path
        });
        let removable = |yes: bool| {
            let mode = if yes { 0o700 } else { 0o500 };
            let dir = rt.store.dir().join("portal");
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap()
        };
        let refused = async |host: &HostRuntime| {
            let policy = host.on_demand.as_ref().unwrap();
            assert!(policy.request(host, &desktop("iroh:a")).await.is_err());
            assert!(policy.status().withdrawing && policy.current().is_none());
        };
        // KDE has complied, but the records of paired devices are still there.
        removable(false);
        let unfinished = Err(deskpane_i18n::withdrawal_unfinished().to_string());
        assert_eq!(host.set_portal_always(false).await, unfinished);
        refused(&host).await;
        // Trying again does not claim success either, nor does a new start.
        assert_eq!(host.set_portal_always(false).await, unfinished);
        drop(host);
        let mut host = granting(&rt);
        host.on_demand.as_mut().unwrap().kde = |_| shell(ASKS);
        refused(&host).await;
        // The other way round: KDE does not answer, or has not complied.
        removable(true);
        host.on_demand.as_mut().unwrap().kde = |_| shell("exit 1");
        assert_eq!(host.set_portal_always(false).await, unfinished);
        assert!(records.iter().all(|path| !path.exists()));
        refused(&host).await;
        host.on_demand.as_mut().unwrap().kde =
            |_| shell(r#"echo '{"identity":"registered","allowed":true}'"#);
        assert_eq!(host.set_portal_always(false).await, unfinished);
        refused(&host).await;
        // Once both are done a device can ask again.
        host.on_demand.as_mut().unwrap().kde = |_| shell(ASKS);
        assert_eq!(host.set_portal_always(false).await, Ok(()));
        let policy = host.on_demand.as_ref().unwrap();
        assert!(!policy.status().withdrawing && !withdrawal(&rt.store).exists());
        assert!(policy.request(&host, &desktop("iroh:a")).await.is_ok());
    }

    #[tokio::test]
    async fn the_watcher_completes_a_withdrawal() {
        let (_dir, rt) = fixture();
        let mut host = granting(&rt);
        host.on_demand.as_mut().unwrap().kde = |_| shell("exit 1");
        assert!(host.set_portal_always(false).await.is_err());
        drop(host);
        let mut host = granting(&rt);
        host.on_demand.as_mut().unwrap().kde = |_| shell(ASKS);
        let done = async {
            while host.on_demand.as_ref().unwrap().status().withdrawing {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            () = host.watch_state() => unreachable!(),
            result = tokio::time::timeout(Duration::from_secs(10), done) => result.unwrap(),
        }
    }

    /// The umask belongs to the process, so this runs in one of its own.
    #[test]
    fn a_shared_umask_does_not_prevent_sharing() {
        const CHILD: &str = "DESKPANE_UMASK_TEST";
        let mode = |path: &Path| path.metadata().unwrap().mode() & 0o777;
        let shares = |dir: &Path| OnDemand::for_granted(&HostStore::new(dir).unwrap()).is_ok();
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "linux::resume::tests::a_shared_umask_does_not_prevent_sharing"])
                .env(CHILD, "1")
                .env("HOME", home.path());
            unsafe {
                std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
                    libc::umask(0o002);
                    Ok(())
                });
            }
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let own = home.join(".deskpane");
        let earlier = own.join("Host");
        assert!(shares(&own) && shares(&earlier));
        assert_eq!((mode(&own), mode(&earlier)), (0o700, 0o700));
        let new = home.join("new/state");
        assert!(shares(&new));
        assert_eq!(mode(&new), 0o700);
        // Directories of earlier versions, as this umask left them.
        for dir in [&own, &earlier] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o775)).unwrap();
        }
        assert!(shares(&earlier));
        assert_eq!((mode(&own), mode(&earlier)), (0o700, 0o700));
        // Nothing to repair, so nothing changes.
        fs::set_permissions(&own, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(shares(&own));
        assert_eq!(mode(&own), 0o755);
        // Any other place was chosen by the user, also behind a link.
        let chosen = home.join("chosen");
        fs::create_dir(&chosen).unwrap();
        assert_eq!(mode(&chosen), 0o775);
        assert!(!shares(&chosen));
        fs::remove_dir_all(&earlier).unwrap();
        symlink(&chosen, &earlier).unwrap();
        assert!(!shares(&earlier));
        assert_eq!(mode(&chosen), 0o775);
        // Nor anything below a link in place of the first directory.
        let moved = home.join("moved");
        fs::remove_dir_all(&own).unwrap();
        fs::create_dir_all(moved.join("Host")).unwrap();
        symlink(&moved, &own).unwrap();
        assert!(!shares(&earlier));
        assert_eq!((mode(&moved), mode(&moved.join("Host"))), (0o775, 0o775));
    }

    #[test]
    fn storage_problems_are_told_apart() {
        let (dir, rt) = fixture();
        let running = OnDemand::for_granted(&rt.store).unwrap();
        let reason = || OnDemand::for_granted(&rt.store).err().unwrap();
        assert_eq!(reason(), SharingUnavailable::InUse);
        drop(running);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(reason(), SharingUnavailable::Storage);
    }
}
