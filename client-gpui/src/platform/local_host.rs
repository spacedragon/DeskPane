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
use parking_lot::Mutex;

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
    /// The installed service runs another program than this one.
    pub upgrade: bool,
    /// Linux only. Devices that have to pair again, see `Earlier`.
    pub earlier: Option<Earlier>,
}

/// Devices that only the Host of an earlier version knows. Its pairings are in
/// a directory of their own and belong to another identity. They are never
/// merged or removed, so the user has to be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earlier {
    pub dir: std::path::PathBuf,
    pub devices: Vec<Device>,
}

impl Earlier {
    /// What is left once the devices known now are taken away.
    fn unknown_to(&self, snapshot: &Snapshot) -> Option<Self> {
        let known = |device: &&Device| !snapshot.devices.iter().any(|d| d.id == device.id);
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

pub struct LocalHostControl {
    application: Mutex<Option<ForegroundHost>>,
    closed: tokio::sync::watch::Sender<bool>,
    earlier: Mutex<Option<Earlier>>,
}

impl Default for LocalHostControl {
    fn default() -> Self {
        Self {
            application: Mutex::new(None),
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
        if cfg!(any(windows, target_os = "linux")) || (Self::isolated() && mock()) {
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
            let query = if upgrade {
                Request::Status {}
            } else {
                Request::TrayStatus {}
            };
            self.direct(owner, query).ok()
        })
        .flatten();
        let earlier = snapshot
            .as_ref()
            .and_then(|snapshot| self.earlier.lock().as_ref()?.unknown_to(snapshot));
        Status {
            earlier,
            owner,
            snapshot,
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
            // Pausing says as much as turning it off: stay off after a restart.
            Route::Direct if matches!(request, Request::Pause {}) => {
                let saved = self.remember(false);
                self.direct(owner, request)?;
                saved
            }
            Route::Direct if matches!(request, Request::Resume {}) => {
                self.direct(owner, request)?;
                self.remember(true)
            }
            Route::Direct => self.direct(owner, request).map(drop),
            Route::Elevate(role) => elevate(&role),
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

    pub fn service(&self, task: ServiceTask) -> io::Result<()> {
        if Self::isolated() {
            return Err(io::Error::other(tr::isolated_no_service()));
        }
        // Both would answer for this computer under different identities.
        if matches!(task, ServiceTask::Install | ServiceTask::Start) {
            self.stop_application();
        }
        elevate(&task.role().argument())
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

    /// Makes this computer reachable while the application runs.
    pub fn start_application(&self) -> io::Result<()> {
        match self.owner() {
            HostOwner::Application(false) => {
                if *self.closed.borrow() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                let (host, earlier) = open(self.closed.subscribe())?;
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

    /// Linux has no service that keeps the Host running. Its application turns
    /// remote access on again if the user had left it on. Kept apart from the
    /// preferences, which another part of the application writes as a whole.
    fn marker() -> std::path::PathBuf {
        super::profile_dir().join("remote_access_on")
    }

    pub fn remembered(&self) -> bool {
        cfg!(target_os = "linux") && Self::marker().exists()
    }

    /// Only for a choice of the user. Quitting is none.
    fn remember(&self, on: bool) -> io::Result<()> {
        if !cfg!(target_os = "linux") {
            return Ok(());
        }
        let marker = Self::marker();
        // The Host may keep its state elsewhere, so nothing created this yet.
        let saved = if on {
            deskpane_iroh::private_dir(&super::profile_dir())
                .and_then(|()| std::fs::write(marker, ""))
        } else {
            match std::fs::remove_file(marker) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            }
        };
        saved.map_err(|e| {
            tracing::warn!("cannot remember the state of remote access: {e}");
            io::Error::other(tr::remote_access_not_saved())
        })
    }

    /// The user turns remote access on, also if it was paused before.
    pub fn turn_on(&self) -> io::Result<()> {
        self.start_application()?;
        if cfg!(target_os = "linux") {
            self.direct(self.owner(), Request::Resume {})?;
        }
        self.remember(true)
    }

    /// The user turns remote access off. Sessions end whatever can be saved.
    pub fn turn_off(&self) -> io::Result<()> {
        let saved = self.remember(false);
        self.stop_application();
        saved
    }

    /// Turns remote access on as the user left it. Tries once: another program
    /// that holds the port does not give it up by itself. Only `updated`, the
    /// first start after an update, waits for the previous version to quit.
    pub fn restore(&self, updated: bool) -> io::Result<()> {
        if updated {
            wait_for_port(listen_addr(), std::time::Duration::from_secs(20));
        }
        self.start_application()?;
        let paused = |s: Snapshot| !s.enabled;
        if self.status().snapshot.is_some_and(paused) {
            // Paused elsewhere, for example on the command line. A paused Host
            // must not hold the port and the state directory.
            return self.turn_off();
        }
        Ok(())
    }

    /// Retire this panel permanently, including starts already in progress.
    pub fn close_panel(&self) {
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

fn listen_addr() -> std::net::SocketAddr {
    if deskpane_iroh::loopback_only() {
        ([127, 0, 0, 1], 0).into()
    } else {
        ([0, 0, 0, 0], deskpane_iroh::DEFAULT_QUIC_PORT).into()
    }
}

/// Only looks at the port. Starting a whole Host would disturb the one that
/// still runs.
fn wait_for_port(addr: std::net::SocketAddr, limit: std::time::Duration) {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline
        && matches!(std::net::TcpListener::bind(addr), Err(e) if e.kind() == io::ErrorKind::AddrInUse)
    {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn open(
    closed: tokio::sync::watch::Receiver<bool>,
) -> io::Result<(ForegroundHost, Option<Earlier>)> {
    use deskpane_host::local::ForegroundOptions;
    let listen = listen_addr();
    #[cfg(target_os = "linux")]
    let (dir, earlier) = host_dir(
        LocalHostControl::isolated().then(super::profile_dir),
        std::env::var_os("DESKPANE_STATE_DIR").map(Into::into),
        deskpane_host::config::HostStore::default_state_dir(),
    )?;
    #[cfg(not(target_os = "linux"))]
    let (dir, earlier) = (super::profile_dir().join("Host"), None);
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
        })
        .map(|host| (host, earlier));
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
            configure: Box::new(|_| ()),
        })
        .map(|host| (host, earlier))
    }
    #[cfg(target_os = "linux")]
    {
        // Pairing alone never includes the desktop. It takes a local grant for
        // the device and then the consent of the desktop portal.
        ForegroundHost::start(ForegroundOptions {
            dir,
            listen,
            desktop: deskpane_host::desktop::create_default_backend(false),
            input_error: Box::new(|| None),
            ordinary: || true,
            configure: Box::new(move |runtime| {
                runtime.panel_closed = Some(closed);
                runtime.enable_desktop_sharing();
            }),
        })
        .map(|host| (host, earlier))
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
    #[cfg(not(any(windows, target_os = "linux")))]
    Err(io::ErrorKind::Unsupported.into())
}

/// Where the identity and the pairings of this computer are. The Host started
/// from a terminal uses `root`, earlier versions of the application used `Host`
/// below it. Devices that are already paired must find the same Host again.
#[cfg(target_os = "linux")]
fn host_dir(
    isolated: Option<std::path::PathBuf>,
    chosen: Option<std::path::PathBuf>,
    root: std::path::PathBuf,
) -> io::Result<(std::path::PathBuf, Option<Earlier>)> {
    if let Some(profile) = isolated {
        return Ok((profile.join("Host"), None));
    }
    if let Some(dir) = chosen {
        return Ok((dir, None));
    }
    // An unreadable state is an error, never a reason for a new identity.
    let paired = |dir: &std::path::Path| {
        deskpane_host::local::paired_devices(dir)
            .map_err(|e| io::Error::other(tr::host_state_unreadable(dir.display(), e)))
    };
    let earlier = root.join("Host");
    let (now, before) = (paired(&root)?, paired(&earlier)?);
    if before.is_empty() {
        Ok((root, None))
    } else if now.is_empty() {
        Ok((earlier, None))
    } else {
        let left = Earlier {
            dir: earlier,
            devices: before,
        };
        Ok((root, Some(left)))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use deskpane_host::config::{HostState, HostStore, PairedClient};
    use std::path::Path;

    fn id(name: &str) -> String {
        format!("iroh:{}", name.repeat(64))
    }

    fn pair(dir: &Path, name: &str) {
        let mut state = HostState::default();
        state.paired_clients.push(PairedClient {
            client_id: id(name),
            client_name: name.into(),
            auth_token: "test".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            desktop_share: Default::default(),
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
        HostStore::new(dir).unwrap().save_state(&state).unwrap();
    }

    #[test]
    fn paired_devices_find_the_same_host_again() {
        for (at_root, earlier, expected) in [
            (true, false, ""),
            (false, true, "Host"),
            (true, true, ""),
            (false, false, ""),
        ] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".deskpane");
            if at_root {
                pair(&root, "a");
            }
            if earlier {
                pair(&root.join("Host"), "b");
            }
            let (dir, left) = host_dir(None, None, root.clone()).unwrap();
            assert_eq!(dir, root.join(expected), "{at_root} {earlier}");
            assert_eq!(root.exists(), at_root || earlier, "looking creates nothing");
            // Only with pairings in both places does anyone have to pair again,
            // and only until that has happened.
            assert_eq!(left.is_some(), at_root && earlier);
            if let Some(left) = left {
                assert_eq!(left.dir, root.join("Host"));
                assert_eq!(left.names(), "b");
                let mut snapshot = Snapshot::default();
                assert_eq!(left.unknown_to(&snapshot), Some(left.clone()));
                snapshot.devices = left.devices.clone();
                assert_eq!(left.unknown_to(&snapshot), None);
            }
        }
    }

    #[test]
    fn an_update_waits_for_the_port_but_not_forever() {
        use std::time::{Duration, Instant};
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap();
        let start = Instant::now();
        wait_for_port(addr, Duration::from_millis(300));
        assert!(start.elapsed() >= Duration::from_millis(300));
        let previous = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let start = Instant::now();
        wait_for_port(addr, Duration::from_secs(20));
        assert!(start.elapsed() < Duration::from_secs(10));
        previous.join().unwrap();
    }

    #[test]
    fn an_unreadable_state_never_starts_another_identity() {
        for broken in ["", "Host"] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join(broken);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("host_state.json"), "{").unwrap();
            assert!(host_dir(None, None, root.path().into()).is_err());
            // Unless the directory was chosen, which leaves nothing to guess.
            let profile = Some("/profile".into());
            assert_eq!(
                host_dir(profile, Some("/state".into()), root.path().into()).unwrap().0,
                Path::new("/profile/Host")
            );
            assert_eq!(
                host_dir(None, Some("/state".into()), root.path().into()).unwrap().0,
                Path::new("/state")
            );
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Every button reaches its elevated program: installing and updating
    /// run this program with the long setup timeout, the rest the installed
    /// one.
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
