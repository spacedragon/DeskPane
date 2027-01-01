//! Reaches the Host on this computer, wherever it runs.
//!
//! With the Windows service installed, the application is only its front end:
//! it speaks to the agent over authenticated pipes and leaves every grant to
//! the UAC helper. Without the service it can run a Host itself, limited to
//! the user's own rights and to its own lifetime.
//!
//! All methods block. Call them from a background thread.

use deskpane_i18n as tr;
use std::io;

use deskpane_host::local::{Device, ForegroundHost, Request, Snapshot};
use parking_lot::{Condvar, Mutex};

use crate::model::local_host::{HostOwner, Route, route};

/// Replaces desktop, video and audio with synthetic ones, so that a run can be
/// verified without showing or controlling the user's real desktop.
pub const MOCK_VAR: &str = "DESKPANE_MOCK_DESKTOP";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceTask {
    Install,
    Uninstall,
    Start,
    Stop,
    /// Replaces the installed program with this one and keeps the pairings.
    Upgrade,
}

impl ServiceTask {
    /// The role the elevated program runs for this task.
    pub fn role(self) -> deskpane_host::role::Role {
        use deskpane_host::role::Role;
        match self {
            Self::Install => Role::Install,
            // Never a fresh installation, should the service be gone by now.
            Self::Upgrade => Role::Upgrade,
            Self::Uninstall => Role::Uninstall,
            Self::Start => Role::Start,
            Self::Stop => Role::Stop,
        }
    }
}

#[derive(Clone)]
pub struct Status {
    pub owner: HostOwner,
    pub snapshot: Option<Snapshot>,
    /// The foreground switch stays on while waiting to bind.
    pub starting: bool,
    /// Paired devices read from disk while the foreground Host is turned off.
    pub saved_devices: Vec<Device>,
    /// Error reading the saved foreground Host state while it is turned off.
    pub state_error: Option<String>,
    /// The installed service runs another program than this one.
    pub upgrade: bool,
    /// Linux only. Devices that have to pair again, see `Earlier`.
    pub earlier: Option<Earlier>,
}

/// Devices that only the Host started from a terminal knows. It has its own
/// identity and pairings. They are never merged or removed, so the user has to
/// be told why these devices do not find this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earlier {
    pub dir: std::path::PathBuf,
    pub devices: Vec<Device>,
}

impl Earlier {
    /// What is left once the devices known now are taken away.
    fn unknown_to(&self, current: &[Device]) -> Option<Self> {
        let known = |device: &&Device| !current.iter().any(|d| d.id == device.id);
        let devices: Vec<_> = self.devices.iter().filter(known).cloned().collect();
        (!devices.is_empty()).then(|| Self {
            dir: self.dir.clone(),
            devices,
        })
    }

    pub fn names(&self) -> String {
        let names: Vec<_> = self.devices.iter().map(|d| d.name.as_str()).collect();
        names.join(", ")
    }
}

#[derive(Default)]
struct AutoStart {
    /// Bumped whenever the user turns remote access off, manages the service,
    /// or closes the panel so any retrying `start_by_default` exits at once.
    generation: u64,
    /// Active operations during which background auto-start is forbidden.
    suppressed: usize,
    pending: bool,
    port_busy: bool,
}

impl AutoStart {
    fn allows(&self, generation: u64) -> bool {
        self.suppressed == 0 && self.generation == generation
    }
}

struct AutoStartGuard<'a>(&'a LocalHostControl);

impl Drop for AutoStartGuard<'_> {
    fn drop(&mut self) {
        self.0.auto_start.lock().suppressed -= 1;
    }
}

pub struct LocalHostControl {
    application: Mutex<Option<ForegroundHost>>,
    #[cfg(test)]
    opens: std::sync::atomic::AtomicUsize,
    /// Held while the application starts its Host, which happens on its own
    /// and on the user's request.
    starting: Mutex<()>,
    auto_start: Mutex<AutoStart>,
    auto_wake: Condvar,
    closed: tokio::sync::watch::Sender<bool>,
    earlier: Mutex<Option<Earlier>>,
}

impl Default for LocalHostControl {
    fn default() -> Self {
        Self {
            application: Mutex::new(None),
            #[cfg(test)]
            opens: Default::default(),
            starting: Mutex::new(()),
            auto_start: Mutex::new(AutoStart::default()),
            auto_wake: Condvar::new(),
            closed: tokio::sync::watch::channel(false).0,
            earlier: Mutex::new(None),
        }
    }
}

impl LocalHostControl {
    /// A run with its own profile must never see or disturb the real service.
    fn isolated() -> bool {
        std::env::var_os(super::PROFILE_VAR).is_some()
    }

    fn owner(&self) -> HostOwner {
        if self.application.lock().is_some() {
            return HostOwner::Application(true);
        }
        #[cfg(windows)]
        if !Self::isolated()
            && let Ok(Some(running)) = deskpane_host::local::windows::service_running()
        {
            return HostOwner::Service(running);
        }
        if cfg!(any(windows, target_os = "linux", target_os = "macos")) || (Self::isolated() && mock()) {
            HostOwner::Application(false)
        } else {
            HostOwner::Unsupported
        }
    }

    pub fn status(&self) -> Status {
        let owner = self.owner();
        let upgrade = matches!(owner, HostOwner::Service(_)) && service_differs();
        let snapshot = matches!(
            owner,
            HostOwner::Application(true) | HostOwner::Service(true)
        )
        .then(|| {
            // Older services reject new request types. Never infer a desktop ID.
            let query = Request::AccessStatus {};
            #[cfg(windows)]
            let query = if matches!(owner, HostOwner::Service(_)) {
                deskpane_host::local::windows::panel_request()
            } else {
                query
            };
            // Only a negotiated access panel can enable code actions.
            self.direct(owner, query).ok().map(|mut snapshot| {
                // An older service rejects the question.
                if snapshot.access.is_none() && matches!(owner, HostOwner::Service(_)) && !upgrade {
                    let session = self.direct(owner, Request::SessionStatus {});
                    snapshot.temporary = session.ok().and_then(|s| s.temporary);
                }
                snapshot
            })
        })
        .flatten();
        let (starting, port_busy) = {
            let state = self.auto_start.lock();
            let starting = owner == HostOwner::Application(false) && state.pending;
            (starting, starting && state.port_busy)
        };
        let (saved_devices, earlier, state_error) =
            if owner == HostOwner::Application(false) && !starting {
                let saved = host_dir().and_then(|(dir, earlier)| {
                    let devices = deskpane_host::local::saved_devices(&dir)
                        .map_err(|err| io::Error::other(tr::host_state_unreadable(err)))?;
                    let earlier = earlier.and_then(|old| old.unknown_to(&devices));
                    Ok((devices, earlier))
                });
                match saved {
                    Ok((devices, earlier)) => (devices, earlier, None),
                    Err(err) => (Vec::new(), None, Some(err.to_string())),
                }
            } else {
                let earlier = snapshot
                    .as_ref()
                    .and_then(|s| self.earlier.lock().as_ref()?.unknown_to(&s.devices));
                (
                    Vec::new(),
                    earlier,
                    port_busy.then(|| tr::another_host_runs().into()),
                )
            };
        Status {
            earlier,
            owner,
            snapshot,
            starting,
            saved_devices,
            state_error,
            upgrade,
        }
    }

    pub fn disconnect(&self, target: deskpane_host::local::DisconnectTarget) -> io::Result<()> {
        let status = self.status();
        if let Some(request) = target.request(status.snapshot.as_ref()) {
            self.direct(status.owner, request)?;
        }
        Ok(())
    }

    /// Carries out a decision of the local user. A grant to the service opens
    /// the UAC helper and returns when that helper has closed.
    pub fn request(&self, request: Request) -> io::Result<()> {
        let owner = self.owner();
        match route(owner, &request) {
            Route::Direct => self.direct(owner, request).map(drop),
            Route::Elevate(role) => elevate(&role),
            Route::Refuse => Err(io::Error::other(tr::local_host_not_running())),
        }
    }

    /// Makes a key for one browser session. Returns it for the clipboard, or
    /// `None` if the UAC helper has already copied it.
    pub fn offer_session(&self, request: Request) -> io::Result<Option<String>> {
        let owner = self.owner();
        match route(owner, &request) {
            Route::Direct => {
                let answer = self.direct(owner, request)?;
                let key = answer.temporary.and_then(|t| t.key);
                key.map(Some).ok_or_else(|| io::ErrorKind::Unsupported.into())
            }
            Route::Elevate(role) => elevate(&role).map(|()| None),
            Route::Refuse => Err(io::Error::other(tr::local_host_not_running())),
        }
    }

    fn direct(&self, owner: HostOwner, request: Request) -> io::Result<Snapshot> {
        match owner {
            HostOwner::Application(_) => self
                .application
                .lock()
                .as_ref()
                .ok_or(io::ErrorKind::NotConnected)?
                .call(request),
            #[cfg(windows)]
            HostOwner::Service(_) => deskpane_host::local::windows::call(request),
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// Unpairs a device. When the foreground Host is turned off, revokes it
    /// directly in the state file without opening any listening port.
    pub fn revoke(&self, id: String) -> io::Result<()> {
        let _starting = self.starting.lock();
        if self.owner() == HostOwner::Application(false) {
            if !deskpane_host::local::revoke_offline(&host_dir()?.0, &id)? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            return Ok(());
        }
        self.request(Request::Revoke { id })
    }

    pub fn service(&self, task: ServiceTask) -> io::Result<()> {
        if Self::isolated() {
            return Err(io::Error::other(tr::isolated_no_service()));
        }
        self.service_with(task, elevate)
    }

    fn service_with(
        &self,
        task: ServiceTask,
        run: impl FnOnce(&str) -> io::Result<()>,
    ) -> io::Result<()> {
        // Both would answer for this computer under different identities.
        // Drain any start already in progress, but keep urgent actions available
        // during UAC. The guard blocks even a newly scheduled default start.
        let _guard = matches!(
            task,
            ServiceTask::Install | ServiceTask::Start | ServiceTask::Stop
        )
        .then(|| {
            let guard = self.suppress_auto_start();
            let _starting = self.starting.lock();
            if task != ServiceTask::Stop {
                self.stop_application();
            }
            guard
        });
        run(&task.role().argument())
    }

    /// The virtual display driver on this computer, or `None` where the
    /// application cannot offer it.
    pub fn display_driver(&self) -> Option<deskpane_host::display_driver::Detection> {
        #[cfg(windows)]
        if !Self::isolated() {
            return deskpane_host::display_driver::windows::detect().ok();
        }
        None
    }

    /// Whether this computer may get the driver: Windows for x64, read from
    /// the system rather than this process, which runs emulated on ARM.
    pub fn display_driver_support(&self) -> Result<(), deskpane_host::display_driver::Outcome> {
        #[cfg(windows)]
        return deskpane_host::display_driver::windows::platform();
        #[cfg(not(windows))]
        Ok(())
    }

    /// Downloads, checks and installs the pinned driver release. Opens the
    /// Windows prompts and returns when they are done.
    pub fn install_display_driver(
        &self,
        step: &mut dyn FnMut(deskpane_host::display_driver::fetch::Step),
        cancel: &std::sync::atomic::AtomicBool,
    ) -> deskpane_host::display_driver::Outcome {
        use deskpane_host::display_driver::Outcome;
        if Self::isolated() || !matches!(self.owner(), HostOwner::Service(_)) {
            return Outcome::ServiceRequired;
        }
        #[cfg(windows)]
        return deskpane_host::display_driver::windows::download_and_install(step, cancel);
        #[cfg(not(windows))]
        {
            let _ = (step, cancel);
            Outcome::Failed
        }
    }

    /// Records DeskPane's marked adapter again after the service lost the
    /// record. Changes no device, package or configuration.
    pub fn repair_display_driver(&self) -> deskpane_host::display_driver::Outcome {
        use deskpane_host::display_driver::Outcome;
        if Self::isolated() || !matches!(self.owner(), HostOwner::Service(_)) {
            return Outcome::ServiceRequired;
        }
        #[cfg(windows)]
        return deskpane_host::display_driver::windows::repair_installed();
        #[cfg(not(windows))]
        Outcome::Failed
    }

    /// Adds DeskPane's adapter on a driver another program installed.
    pub fn reuse_display_driver(&self) -> deskpane_host::display_driver::Outcome {
        use deskpane_host::display_driver::Outcome;
        if Self::isolated() || !matches!(self.owner(), HostOwner::Service(_)) {
            return Outcome::ServiceRequired;
        }
        #[cfg(windows)]
        return deskpane_host::display_driver::windows::reuse_installed();
        #[cfg(not(windows))]
        Outcome::Failed
    }

    fn suppress_auto_start(&self) -> AutoStartGuard<'_> {
        let mut state = self.auto_start.lock();
        state.generation = state.generation.wrapping_add(1);
        state.suppressed += 1;
        state.pending = false;
        self.auto_wake.notify_all();
        AutoStartGuard(self)
    }

    /// Remote access is on unless the user turned it off. Right after an
    /// update the previous version may still have the port.
    pub fn start_by_default(&self) -> io::Result<()> {
        self.retry_default_start(std::time::Duration::from_secs(2), |location| {
            self.start_locked(location)
        })
    }

    fn retry_default_start(
        &self,
        delay: std::time::Duration,
        start: impl FnMut(HostLocation) -> io::Result<()>,
    ) -> io::Result<()> {
        let generation = {
            let mut state = self.auto_start.lock();
            if state.suppressed > 0 || state.pending {
                return Ok(());
            }
            state.pending = true;
            state.port_busy = false;
            state.generation
        };
        let result = self.try_default_start(generation, delay, start);
        let mut state = self.auto_start.lock();
        if state.generation == generation {
            state.pending = false;
        }
        result
    }

    fn try_default_start(
        &self,
        generation: u64,
        delay: std::time::Duration,
        mut start: impl FnMut(HostLocation) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut retries = 10;
        loop {
            let starting = self.starting.lock();
            if *self.closed.borrow() || !self.auto_start.lock().allows(generation) {
                return Ok(());
            }
            if self.owner() != HostOwner::Application(false) {
                return Ok(());
            }
            // The state lock may have taken time. Recheck cancellation before binding.
            let location = host_dir()?;
            let off = deskpane_host::config::HostStore::turned_off(&location.0)
                .map_err(|err| io::Error::other(tr::host_state_unreadable(err)))?;
            if off || !self.auto_start.lock().allows(generation) {
                return Ok(());
            }
            let result = start(location);
            drop(starting);
            let mut state = self.auto_start.lock();
            if !state.allows(generation) {
                return Ok(());
            }
            match result {
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                    // Keep the switch available while another Host owns the port.
                    state.port_busy = true;
                    self.auto_wake.wait_for(&mut state, delay * 5);
                }
                Err(error) if retries > 0 => {
                    state.port_busy = false;
                    tracing::warn!("remote access has not started yet: {error}");
                    retries -= 1;
                    self.auto_wake.wait_for(&mut state, delay);
                }
                result => return result,
            }
        }
    }

    /// The one switch for remote access. The choice survives a restart.
    pub fn turn_on(&self) -> io::Result<()> {
        let _guard = self.suppress_auto_start();
        let starting = self.starting.lock();
        if self.owner() != HostOwner::Application(false) {
            drop(starting);
            return self.request(Request::Resume {});
        }
        let location = host_dir()?;
        #[cfg(target_os = "linux")]
        let selected = location.0.clone();
        self.start_locked(location)?;
        #[cfg(target_os = "linux")]
        if let Err(error) = pin_after_rollback(&selected) {
            self.stop_application();
            return Err(error);
        }
        let result = self
            .direct(HostOwner::Application(true), Request::Resume {})
            .map(drop);
        if result.is_err() {
            self.stop_application();
        }
        result
    }

    /// Ends every session first, whatever happens to the saved choice.
    pub fn turn_off(&self) -> io::Result<()> {
        let _guard = self.suppress_auto_start();
        let _starting = self.starting.lock();
        if self.owner() == HostOwner::Application(false) {
            return deskpane_host::config::HostStore::new(host_dir()?.0)
                .and_then(|store| store.turn_off_offline())
                .map_err(io::Error::other);
        }
        let saved = self.request(Request::Pause {});
        self.stop_application();
        saved
    }

    /// Makes this computer reachable while the application runs.
    pub fn start_application(&self) -> io::Result<()> {
        let _starting = self.starting.lock();
        self.start_locked(host_dir()?)
    }

    fn start_locked(&self, (dir, earlier): HostLocation) -> io::Result<()> {
        match self.owner() {
            HostOwner::Application(false) => {
                if *self.closed.borrow() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                #[cfg(test)]
                self.opens
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let host = open(dir, self.closed.subscribe())?;
                let mut slot = self.application.lock();
                if *self.closed.borrow() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                *slot = Some(host);
                *self.earlier.lock() = earlier;
                Ok(())
            }
            HostOwner::Application(true) => Ok(()),
            HostOwner::Service(_) => Err(io::Error::other(tr::service_already_installed())),
            HostOwner::Unsupported => Err(io::Error::other(tr::host_unsupported())),
        }
    }

    /// Retire this panel permanently, including starts already in progress.
    pub fn close_panel(&self) {
        let _guard = self.suppress_auto_start();
        self.closed.send_replace(true);
        self.stop_application();
    }

    pub fn stop_application(&self) {
        // Ending every session can take a second. Do not hold the lock.
        let host = self.application.lock().take();
        drop(host);
    }
}

pub(crate) fn mock() -> bool {
    std::env::var_os(MOCK_VAR).is_some_and(|value| value == "1")
}

/// Whether the installed program differs from this one, including an
/// installation of an earlier version with a second program. The answer is
/// kept until the installed file changes, since comparing reads all of it.
#[cfg(windows)]
fn service_differs() -> bool {
    use deskpane_host::local::windows::{installed, legacy_application};
    use std::io::Read;
    static KNOWN: Mutex<Option<(u64, std::time::SystemTime, bool)>> = Mutex::new(None);
    let compare = || -> io::Result<(u64, std::time::SystemTime, bool)> {
        let (target, current) = (installed()?, std::env::current_exe()?);
        let mut installed = std::fs::File::open(&target)?;
        let meta = installed.metadata()?;
        let key = (meta.len(), meta.modified()?);
        if let Some((len, modified, differs)) = *KNOWN.lock()
            && (len, modified) == key
        {
            return Ok((len, modified, differs));
        }
        let mut differs = legacy_application()?.exists();
        let mut own = std::fs::File::open(current)?;
        if !differs && own.metadata()?.len() != meta.len() {
            differs = true;
        }
        let (mut a, mut b) = (vec![0; 1 << 16], vec![0; 1 << 16]);
        while !differs {
            let n = own.read(&mut a)?;
            if n == 0 {
                break;
            }
            installed.read_exact(&mut b[..n])?;
            differs = a[..n] != b[..n];
        }
        Ok((key.0, key.1, differs))
    };
    match compare() {
        Ok(known) => {
            *KNOWN.lock() = Some(known);
            known.2
        }
        Err(_) => false,
    }
}
#[cfg(not(windows))]
fn service_differs() -> bool {
    false
}

/// This program is also the service. Installing copies it, upgrading an
/// installed service replaces the installed copy with it.
#[cfg(windows)]
fn elevate(role: &str) -> io::Result<()> {
    let installer = std::env::current_exe()?;
    deskpane_host::local::windows::elevate(std::ptr::null_mut(), role, &installer)
}
#[cfg(not(windows))]
fn elevate(_role: &str) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

type HostLocation = (std::path::PathBuf, Option<Earlier>);

/// The state of the Host that this application runs itself.
fn host_dir() -> io::Result<HostLocation> {
    #[cfg(target_os = "linux")]
    if !LocalHostControl::isolated() && std::env::var_os("DESKPANE_STATE_DIR").is_none() {
        return known_host(deskpane_host::config::HostStore::default_state_dir());
    }
    Ok((super::profile_dir().join("Host"), None))
}

/// Resume clears the off bit that made us choose the application Host after
/// a rollback. Commit that identity atomically before clearing the bit.
#[cfg(target_os = "linux")]
fn pin_after_rollback(selected: &std::path::Path) -> io::Result<()> {
    use std::io::Write as _;
    if LocalHostControl::isolated()
        || std::env::var_os("DESKPANE_STATE_DIR").is_some()
        || selected != deskpane_host::config::HostStore::default_state_dir().join("Host")
    {
        return Ok(());
    }
    let marker = selected.join("application-host");
    match std::fs::read(&marker)?.as_slice() {
        b"application" => return Ok(()),
        b"legacy" => (),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    }
    let mut temp = tempfile::NamedTempFile::new_in(selected)?;
    temp.write_all(b"application")?;
    temp.as_file().sync_all()?;
    temp.persist(marker).map_err(|e| e.error)?;
    std::fs::File::open(selected)?.sync_all()
}

/// Pick the Host once, before listening or changing a pairing. The marker
/// lives in the application's directory, never in the old CLI state file.
#[cfg(target_os = "linux")]
fn known_host(root: std::path::PathBuf) -> io::Result<HostLocation> {
    use deskpane_host::config::HostStore;
    use std::io::Write as _;
    let own = root.join("Host");
    let marker = own.join("application-host");
    let unreadable = |dir: &std::path::Path, err: io::Error| {
        io::Error::other(tr::pairings_unreadable(dir.display(), err))
    };
    let own_devices = deskpane_host::local::saved_devices(&own).map_err(|e| unreadable(&own, e))?;
    let devices = deskpane_host::local::earlier_devices(&root).map_err(|e| unreadable(&root, e))?;
    let off = HostStore::turned_off(&own).map_err(|e| unreadable(&own, io::Error::other(e)))?;
    let select = || -> io::Result<bool> {
        loop {
            match std::fs::read(&marker) {
                Ok(choice) if choice == b"application" => return Ok(false),
                Ok(choice) if choice == b"legacy" => {
                    if !root.join("host_state.json").try_exists()? {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    return Ok(true);
                }
                Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            let legacy = own_devices.is_empty() && !off && !devices.is_empty();
            std::fs::create_dir_all(&own)?;
            let mut temp = tempfile::NamedTempFile::new_in(&own)?;
            temp.write_all(if legacy { b"legacy" } else { b"application" })?;
            temp.as_file().sync_all()?;
            match temp.persist_noclobber(&marker) {
                Ok(_) => return Ok(legacy),
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.error),
            }
        }
    };
    if select().map_err(|e| unreadable(&marker, e))? && !off {
        Ok((root, None))
    } else {
        let earlier = (!devices.is_empty()).then_some(Earlier { dir: root, devices });
        Ok((own, earlier))
    }
}

fn open(
    dir: std::path::PathBuf,
    closed: tokio::sync::watch::Receiver<bool>,
) -> io::Result<ForegroundHost> {
    use deskpane_host::local::ForegroundOptions;
    let listen = if deskpane_iroh::loopback_only() {
        ([127, 0, 0, 1], 0).into()
    } else {
        ([0, 0, 0, 0], deskpane_iroh::DEFAULT_QUIC_PORT).into()
    };
    if mock() {
        return ForegroundHost::start(ForegroundOptions {
            dir,
            listen,
            desktop: std::sync::Arc::new(
                deskpane_host::desktop::mock::MockDesktopBackend::default(),
            ),
            input_error: Box::new(|| None),
            ordinary: || true,
            configure: Box::new(move |runtime| {
                runtime.panel_closed = Some(closed);
                super::mock_media::install(runtime);
            }),
        });
    }
    #[cfg(windows)]
    {
        let desktop =
            std::sync::Arc::new(deskpane_host::desktop::windows::WindowsDesktopBackend::new());
        let errors = desktop.clone();
        ForegroundHost::start(ForegroundOptions {
            dir,
            listen,
            desktop,
            input_error: Box::new(move || errors.input_error()),
            ordinary: deskpane_host::local::windows::ordinary,
            configure: Box::new(move |runtime| runtime.panel_closed = Some(closed)),
        })
    }
    #[cfg(target_os = "linux")]
    {
        ForegroundHost::start(ForegroundOptions {
            dir,
            listen,
            desktop: deskpane_host::desktop::create_default_backend(false),
            input_error: Box::new(|| None),
            ordinary: || true,
            configure: Box::new(move |runtime| {
                runtime.panel_closed = Some(closed);
                runtime.enable_system_sharing();
            }),
        })
        .map_err(|error| {
            // The Host reports only text. Look again for the common reason.
            match std::net::TcpListener::bind(listen) {
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                    io::Error::new(e.kind(), tr::another_host_runs())
                }
                _ => error,
            }
        })
    }
    #[cfg(target_os = "macos")]
    {
        let desktop = deskpane_host::desktop::create_default_backend(false);
        let errors = desktop.clone();
        ForegroundHost::start(ForegroundOptions {
            dir,
            listen,
            desktop,
            input_error: Box::new(move || errors.permission_notice().map(str::to_string)),
            ordinary: || true,
            configure: Box::new(move |runtime| {
                runtime.panel_closed = Some(closed);
            }),
        })
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use deskpane_host::config::{HostStore, PairedClient};
    use std::path::Path;

    fn pair(dir: &Path, name: &str) {
        let mut state = HostStore::new(dir).unwrap().load_state().unwrap();
        state.paired_clients.push(PairedClient {
            kind: Default::default(),
            client_id: format!("iroh:{}", name.repeat(64)),
            client_name: name.into(),
            auth_token: "test".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
        HostStore::new(dir).unwrap().save_state(&state).unwrap();
    }

    // Each process sees a fresh home, including background Host threads.
    fn with_legacy_pairing(test: impl FnOnce(&Path)) {
        const CHILD: &str = "DESKPANE_LINUX_UPGRADE_TEST";
        let thread = std::thread::current();
        let name = thread.name().unwrap();
        if std::env::var(CHILD).as_deref() == Ok(name) {
            let root = HostStore::default_state_dir();
            pair(&root, "a");
            test(&root);
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env(CHILD, name)
            .env(deskpane_iroh::LOOPBACK_VAR, "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn confirm_still_off() {
        let restarted = LocalHostControl::default();
        restarted.start_by_default().unwrap();
        let status = restarted.status();
        assert_eq!(status.owner, HostOwner::Application(false));
        assert!(status.saved_devices.is_empty());
        assert_eq!(status.earlier.unwrap().names(), "App · a");
    }

    #[test]
    fn revoking_the_last_device_while_off_does_not_switch_hosts_on_restart() {
        with_legacy_pairing(|root| {
            let old = root.join("host_state.json");
            let before = std::fs::read(&old).unwrap();
            pair(&root.join("Host"), "b");
            let control = LocalHostControl::default();
            control.start_by_default().unwrap();
            control.turn_off().unwrap();
            let device = control.status().saved_devices.remove(0);
            assert_eq!(device.name, "App · b");
            control.revoke(device.id).unwrap();
            control.close_panel();
            confirm_still_off();
            assert_eq!(std::fs::read(old).unwrap(), before);
        });
    }

    #[test]
    fn a_legacy_host_stays_off_after_its_last_device_is_revoked() {
        with_legacy_pairing(|root| {
            let control = LocalHostControl::default();
            control.start_by_default().unwrap();
            control.turn_off().unwrap();
            let last = control.status().saved_devices.remove(0);
            control.revoke(last.id).unwrap();
            control.close_panel();
            let restarted = LocalHostControl::default();
            restarted.start_by_default().unwrap();
            assert_eq!(host_dir().unwrap().0, root);
            assert_eq!(restarted.owner(), HostOwner::Application(false));
            assert_eq!(
                restarted.opens.load(std::sync::atomic::Ordering::Relaxed),
                0
            );
        });
    }

    #[test]
    fn removing_the_last_app_pairing_never_restores_legacy_access() {
        with_legacy_pairing(|root| {
            pair(&root.join("Host"), "b");
            let control = LocalHostControl::default();
            control.start_by_default().unwrap();
            let online = control.status().snapshot.unwrap();
            control.revoke(online.devices[0].id.clone()).unwrap();
            control.close_panel();
            let restarted = LocalHostControl::default();
            restarted.start_by_default().unwrap();
            let status = restarted.status();
            let now = status.snapshot.unwrap();
            assert_eq!(now.fingerprint, online.fingerprint);
            assert!(now.devices.is_empty());
            assert_eq!(status.earlier.unwrap().names(), "App · a");
            restarted.close_panel();
        });
    }

    #[test]
    fn enabling_after_an_rc5_shutdown_pins_the_new_identity() {
        with_legacy_pairing(|root| {
            let first = LocalHostControl::default();
            first.start_by_default().unwrap();
            let legacy = first.status().snapshot.unwrap();
            assert_eq!(legacy.devices[0].name, "App · a");
            first.close_panel();
            let old = std::fs::read(root.join("host_state.json")).unwrap();

            // rc.5 only knows the application Host.
            let own = root.join("Host");
            HostStore::new(&own).unwrap().turn_off_offline().unwrap();
            let upgraded = LocalHostControl::default();
            upgraded.start_by_default().unwrap();
            assert_eq!(upgraded.owner(), HostOwner::Application(false));
            upgraded.turn_on().unwrap();
            pair(&own, "b");
            // The running Host picks up the new pairing on its state poll.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let online = loop {
                let snapshot = upgraded.status().snapshot.unwrap();
                if !snapshot.devices.is_empty() {
                    break snapshot;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(50));
            };
            assert_ne!(online.fingerprint, legacy.fingerprint);
            assert_eq!(online.devices.len(), 1);
            assert_eq!(online.devices[0].name, "App · b");
            upgraded.close_panel();

            let restarted = LocalHostControl::default();
            restarted.start_by_default().unwrap();
            let status = restarted.status();
            let now = status.snapshot.unwrap();
            assert_eq!(now.fingerprint, online.fingerprint);
            assert_eq!(now.devices, online.devices);
            assert_eq!(status.earlier.unwrap().names(), "App · a");
            assert_eq!(std::fs::read(root.join("host_state.json")).unwrap(), old);
            restarted.close_panel();
        });
    }

    #[test]
    fn an_explicit_off_choice_beats_an_enabled_legacy_host() {
        with_legacy_pairing(|root| {
            HostStore::new(root.join("Host"))
                .unwrap()
                .turn_off_offline()
                .unwrap();
            confirm_still_off();
        });
    }

    #[test]
    fn only_a_legacy_host_reuses_the_original_pairing() {
        with_legacy_pairing(|root| {
            let control = LocalHostControl::default();
            control.start_by_default().unwrap();
            let status = control.status();
            assert_eq!(status.snapshot.unwrap().devices[0].name, "App · a");
            assert!(status.earlier.is_none());
            assert!(!root.join("Host/host_state.json").exists());
            control.close_panel();
        });
    }

    #[test]
    fn a_corrupt_application_state_blocks_legacy_fallback() {
        with_legacy_pairing(|root| {
            let own = root.join("Host");
            std::fs::create_dir(&own).unwrap();
            std::fs::write(own.join("host_state.json"), "{").unwrap();
            let control = LocalHostControl::default();
            let err = control.start_by_default().unwrap_err();
            let status = control.status();
            assert_eq!(status.owner, HostOwner::Application(false));
            assert_eq!(status.state_error, Some(err.to_string()));
        });
    }

    #[test]
    fn paired_devices_find_the_same_host_again() {
        for (terminal, application, expected) in [
            (true, false, ""),
            (false, true, "Host"),
            (true, true, "Host"),
            (false, false, "Host"),
        ] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".deskpane");
            if terminal {
                pair(&root, "a");
            }
            if application {
                pair(&root.join("Host"), "b");
            }
            let (dir, left) = known_host(root.clone()).unwrap();
            assert_eq!(dir, root.join(expected), "{terminal} {application}");
            assert!(root.join("Host/application-host").is_file());
            assert_eq!(root.join("host_state.json").exists(), terminal);
            assert_eq!(root.join("Host/host_state.json").exists(), application);
            // Only with pairings in both places does anyone have to pair again,
            // and only until that has happened.
            assert_eq!(left.is_some(), terminal && application);
            if let Some(left) = left {
                assert_eq!(
                    (left.dir.as_path(), left.names().as_str()),
                    (root.as_path(), "App · a")
                );
                let mut snapshot = Snapshot::default();
                assert_eq!(left.unknown_to(&snapshot.devices), Some(left.clone()));
                snapshot.devices = left.devices.clone();
                assert_eq!(left.unknown_to(&snapshot.devices), None);
            }
        }
    }

    #[test]
    fn an_unreadable_state_never_starts_another_identity() {
        for broken in ["", "Host"] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join(broken);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("host_state.json"), "{").unwrap();
            assert!(known_host(root.path().into()).is_err());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    // Isolate the whole process, including threads started by the Host. No
    // test in the shared harness may see a changed profile or a mock desktop.
    pub(crate) fn isolated_test(test: impl FnOnce()) {
        const CHILD: &str = "DESKPANE_LOCAL_HOST_TEST";
        let thread = std::thread::current();
        let name = thread.name().unwrap();
        if std::env::var(CHILD).as_deref() == Ok(name) {
            test();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .env(crate::platform::PROFILE_VAR, dir.path())
            .env(MOCK_VAR, "1")
            .env(deskpane_iroh::LOOPBACK_VAR, "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn the_timer_retries_only_on_loopback_until_the_port_is_released() {
        isolated_test(|| {
            let control = LocalHostControl::default();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let mut held = Some(listener);
            let mut attempts = 0;
            let delay = Duration::from_millis(10);
            let start = std::time::Instant::now();
            control
                .retry_default_start(delay, |_| {
                    attempts += 1;
                    let result = std::net::TcpListener::bind(address);
                    if attempts == 1 {
                        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AddrInUse);
                        drop(held.take());
                        return Err(io::ErrorKind::AddrInUse.into());
                    }
                    assert!(control.status().starting);
                    assert_eq!(
                        control.status().state_error.as_deref(),
                        Some(tr::another_host_runs())
                    );
                    result.map(drop)
                })
                .unwrap();
            assert_eq!(attempts, 2);
            assert!(start.elapsed() >= delay);
            assert!(!control.status().starting);
        });
    }

    /// For tests of windows that need the panel but no Host.
    pub(crate) fn without_host(test: impl FnOnce(std::sync::Arc<LocalHostControl>)) {
        isolated_test(|| {
            let control = std::sync::Arc::new(LocalHostControl::default());
            control.auto_start.lock().suppressed += 1;
            test(control);
        });
    }

    pub(crate) fn with_busy_port(turn_off: impl FnOnce(std::sync::Arc<LocalHostControl>)) {
        isolated_test(|| {
            let control = std::sync::Arc::new(LocalHostControl::default());
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (attempted, first) = mpsc::channel();
            let retry = control.clone();
            let worker = std::thread::spawn(move || {
                retry
                    .retry_default_start(Duration::from_secs(30), |_| {
                        let result = std::net::TcpListener::bind(address);
                        assert_eq!(
                            result.as_ref().unwrap_err().kind(),
                            io::ErrorKind::AddrInUse
                        );
                        attempted.send(()).unwrap();
                        result.map(drop)
                    })
                    .unwrap();
            });
            first.recv_timeout(Duration::from_secs(5)).unwrap();
            turn_off(control.clone());
            drop(listener);
            worker.join().unwrap();
            assert!(first.try_recv().is_err());
            assert!(!control.status().starting);
            let restarted = LocalHostControl::default();
            restarted.start_by_default().unwrap();
            assert_eq!(restarted.owner(), HostOwner::Application(false));
        });
    }

    #[test]
    fn service_and_turn_off_cancel_default_retries() {
        isolated_test(|| {
            for task in [
                Some(ServiceTask::Install),
                Some(ServiceTask::Start),
                Some(ServiceTask::Stop),
                None,
            ] {
                let control = LocalHostControl::default();
                std::thread::scope(|scope| {
                    let (attempted, first) = mpsc::channel();
                    let (done, finished) = mpsc::channel();
                    let delay = Duration::from_secs(30);
                    let control = &control;
                    let worker = scope.spawn(move || {
                        let mut calls = 0;
                        control
                            .retry_default_start(delay, |_| {
                                calls += 1;
                                assert_eq!(calls, 1, "a cancelled start retried");
                                attempted.send(()).unwrap();
                                Err(io::ErrorKind::Interrupted.into())
                            })
                            .unwrap();
                        done.send(()).unwrap();
                    });
                    first.recv_timeout(Duration::from_secs(5)).unwrap();
                    if let Some(task) = task {
                        control
                            .service_with(task, |_| {
                                // UAC is still waiting. No fresh start may run here.
                                control
                                    .retry_default_start(delay, |_| panic!("started during UAC"))?;
                                finished.recv_timeout(Duration::from_secs(5)).unwrap();
                                Err(io::Error::from_raw_os_error(
                                    if task == ServiceTask::Start { 5 } else { 1223 },
                                ))
                            })
                            .unwrap_err();
                        let mut recovered = false;
                        control
                            .retry_default_start(delay, |_| {
                                recovered = true;
                                Ok(())
                            })
                            .unwrap();
                        assert!(recovered);
                    } else {
                        control.turn_off().unwrap();
                        finished.recv_timeout(Duration::from_secs(5)).unwrap();
                        assert!(
                            deskpane_host::config::HostStore::turned_off(host_dir().unwrap().0)
                                .unwrap()
                        );
                    }
                    worker.join().unwrap();
                });
                assert_eq!(control.owner(), HostOwner::Application(false));
            }
        });
    }

    #[test]
    fn corrupt_state_does_not_auto_start_and_reports_the_error() {
        isolated_test(|| {
            let dir = host_dir().unwrap().0;
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("host_state.json"), "{broken json").unwrap();
            let control = LocalHostControl::default();
            let err = control.start_by_default().unwrap_err();
            let status = control.status();
            assert_eq!(status.owner, HostOwner::Application(false));
            assert!(status.snapshot.is_none());
            assert_eq!(status.state_error, Some(err.to_string()));
        });
    }

    #[test]
    fn offline_foreground_host_lists_and_revokes_devices_without_listening() {
        isolated_test(|| {
            let store = deskpane_host::config::HostStore::new(host_dir().unwrap().0).unwrap();
            let mut state = store.load_state().unwrap();
            state.control_enabled = false;
            state
                .paired_clients
                .push(deskpane_host::config::PairedClient {
                    kind: Default::default(),
                    client_id: "legacy visitor/old".into(),
                    client_name: "Visitor".into(),
                    auth_token: "tok".into(),
                    clipboard_enabled: true,
                    terminal_enabled: true,
                    file_transfer_enabled: true,
                    gamepad_enabled: true,
                    gamepad_revision: 0,
                    paired_at_unix: 1,
                });
            let mut other = state.paired_clients[0].clone();
            other.client_id = "other".into();
            other.auth_token = "other-token".into();
            state.paired_clients.push(other.clone());
            for n in 2..=33 {
                state
                    .paired_clients
                    .push(deskpane_host::config::PairedClient {
                        kind: Default::default(),
                        client_id: format!("visitor-{n}"),
                        auth_token: format!("token-{n}"),
                        ..other.clone()
                    });
            }
            store.save_state(&state).unwrap();

            let control = LocalHostControl::default();
            control.start_by_default().unwrap();
            let before = control.status();
            assert_eq!(before.owner, HostOwner::Application(false));
            assert!(before.snapshot.is_none());
            assert!(before.state_error.is_none());
            assert_eq!(before.saved_devices[0].id, "legacy visitor/old");
            control.revoke(before.saved_devices[0].id.clone()).unwrap();
            let after = control.status();
            assert_eq!(after.owner, HostOwner::Application(false));
            assert!(after.snapshot.is_none());
            assert_eq!(after.saved_devices.len(), 33);
            assert_eq!(after.saved_devices[0].id, "other");
            assert!(!store.load_state().unwrap().control_enabled);
            assert_eq!(control.opens.load(std::sync::atomic::Ordering::Relaxed), 0);

            control.turn_on().unwrap();
            assert_eq!(control.opens.load(std::sync::atomic::Ordering::Relaxed), 1);
            let address = control.application.lock().as_ref().unwrap().address;
            let online = control.status().snapshot.unwrap();
            assert_eq!(online.devices[32].id, "visitor-33");
            control.revoke(online.devices[32].id.clone()).unwrap();
            assert_eq!(control.status().snapshot.unwrap().devices.len(), 32);
            let fingerprint = online.fingerprint;
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                use crate::transport::{HostTransport, TlsTcpTransport, TransportTarget};
                use deskpane_protocol::{
                    ErrorCode, Hello, MessageBody, WireMessage, read_message, write_message,
                };
                let target = TransportTarget::new(
                    address.ip().to_string(),
                    address.port(),
                    Some(fingerprint),
                );
                for client in state.paired_clients.into_iter().take(2) {
                    let mut stream = TlsTcpTransport.connect(&target).await.unwrap().stream;
                    let keep = client.client_id == "other";
                    let hello = Hello {
                        client_id: client.client_id,
                        client_name: client.client_name,
                        auth_token: client.auth_token,
                        capabilities: Default::default(),
                        session: None,
                    };
                    write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello)))
                        .await
                        .unwrap();
                    let reply =
                        tokio::time::timeout(Duration::from_secs(5), read_message(&mut stream))
                            .await
                            .unwrap()
                            .unwrap()
                            .unwrap();
                    match reply.body {
                        MessageBody::Welcome(w) if keep => assert!(w.control_enabled),
                        MessageBody::Error(e) if !keep => {
                            assert_eq!(e.code, ErrorCode::Unauthorized)
                        }
                        other => panic!("unexpected reply {other:?}"),
                    }
                }
            });
        });
    }

    #[cfg(unix)]
    #[test]
    fn turn_on_stops_only_the_new_host_when_saving_resume_fails() {
        isolated_test(|| {
            use std::os::unix::fs::PermissionsExt;
            let control = LocalHostControl::default();
            control.start_by_default().unwrap();
            control.turn_off().unwrap();
            let dir = host_dir().unwrap().0;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            // A privileged test runner may still be able to write.
            if tempfile::NamedTempFile::new_in(&dir).is_err() {
                // Loading the identity and starting a listener must still work.
                control.start_application().unwrap();
                control.turn_on().unwrap_err();
                assert_eq!(control.owner(), HostOwner::Application(true));
                control.stop_application();
                control.turn_on().unwrap_err();
                assert_eq!(control.owner(), HostOwner::Application(false));
            }
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        });
    }

    /// Every button reaches its elevated program: installing and updating
    /// run this program with the long setup timeout, the rest the installed
    /// one.
    #[cfg(windows)]
    #[test]
    fn every_service_task_can_be_elevated() {
        use deskpane_host::local::windows::{elevation, installed};
        let me = std::path::Path::new(r"C:\Downloads\DeskPane\deskpane.exe");
        for (task, exe) in [
            (ServiceTask::Install, me.to_path_buf()),
            (ServiceTask::Upgrade, me.to_path_buf()),
            (ServiceTask::Uninstall, installed().unwrap()),
            (ServiceTask::Start, installed().unwrap()),
            (ServiceTask::Stop, installed().unwrap()),
        ] {
            let argument = task.role().argument();
            let (program, timeout) = elevation(&argument, me).unwrap();
            assert_eq!(program, exe, "{argument}");
            let setup = matches!(task, ServiceTask::Install | ServiceTask::Upgrade);
            assert_eq!(timeout > 60_000, setup, "{argument}");
        }
    }
}
