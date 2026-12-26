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

use deskpane_host::local::{ForegroundHost, Request, Snapshot};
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
}

pub struct LocalHostControl {
    application: Mutex<Option<ForegroundHost>>,
    /// Held while the application starts its Host, which happens on its own
    /// and on the user's request.
    starting: Mutex<()>,
    closed: tokio::sync::watch::Sender<bool>,
}

impl Default for LocalHostControl {
    fn default() -> Self {
        Self {
            application: Mutex::new(None),
            starting: Mutex::new(()),
            closed: tokio::sync::watch::channel(false).0,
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
        Status {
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

    /// The state of the Host that this application runs itself.
    fn host_dir() -> std::path::PathBuf {
        super::profile_dir().join("Host")
    }

    /// Remote access is on unless the user turned it off. Right after an
    /// update the previous version may still have the port.
    pub fn start_by_default(&self) -> io::Result<()> {
        let mut attempts = 10;
        loop {
            if self.owner() != HostOwner::Application(false)
                || deskpane_host::config::HostStore::turned_off(Self::host_dir())
            {
                return Ok(());
            }
            match self.start_application() {
                Err(error) if attempts > 0 && !*self.closed.borrow() => {
                    tracing::warn!("remote access has not started yet: {error}");
                    attempts -= 1;
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
                result => return result,
            }
        }
    }

    /// The one switch for remote access. The choice survives a restart.
    pub fn turn_on(&self) -> io::Result<()> {
        if self.owner() == HostOwner::Application(false) {
            self.start_application()?;
        }
        self.request(Request::Resume {})
    }

    /// Ends every session first, whatever happens to the saved choice.
    pub fn turn_off(&self) -> io::Result<()> {
        let saved = self.request(Request::Pause {});
        self.stop_application();
        saved
    }

    /// Makes this computer reachable while the application runs.
    pub fn start_application(&self) -> io::Result<()> {
        let _starting = self.starting.lock();
        match self.owner() {
            HostOwner::Application(false) => {
                if *self.closed.borrow() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                let host = open(self.closed.subscribe())?;
                let mut slot = self.application.lock();
                if *self.closed.borrow() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                *slot = Some(host);
                Ok(())
            }
            HostOwner::Application(true) => Ok(()),
            HostOwner::Service(_) => Err(io::Error::other(tr::service_already_installed())),
            HostOwner::Unsupported => Err(io::Error::other(tr::host_unsupported())),
        }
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

fn open(closed: tokio::sync::watch::Receiver<bool>) -> io::Result<ForegroundHost> {
    use deskpane_host::local::ForegroundOptions;
    let listen = if deskpane_iroh::loopback_only() {
        ([127, 0, 0, 1], 0).into()
    } else {
        ([0, 0, 0, 0], deskpane_iroh::DEFAULT_QUIC_PORT).into()
    };
    let dir = LocalHostControl::host_dir();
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
            configure: Box::new(|_| ()),
        })
    }
    #[cfg(target_os = "linux")]
    {
        // Pairing and PTYs only. Desktop sharing still requires explicit
        // per-device consent through the Host CLI and the desktop portal.
        ForegroundHost::start(ForegroundOptions {
            dir,
            listen,
            desktop: deskpane_host::desktop::create_default_backend(false),
            input_error: Box::new(|| None),
            ordinary: || true,
            configure: Box::new(move |runtime| {
                runtime.panel_closed = Some(closed);
                runtime.terminal_only = true;
            }),
        })
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    Err(io::ErrorKind::Unsupported.into())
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
