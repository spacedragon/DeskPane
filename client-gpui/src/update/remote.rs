//! Run the package updater on behalf of the current desktop controller.
//! This side chooses the repository, channel, version, platform and paths.
use super::{
    Error, Source,
    install::{Installation, Started},
};
use deskpane_host::update::{Outcome, Prepared, ResultOfCheck};
use deskpane_protocol::{HostUpdate, HostUpdateStatus as Status, UpdateFailure as Failure};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use tokio::sync::watch;

static REPLACED: AtomicBool = AtomicBool::new(false);
static WORKING: AtomicBool = AtomicBool::new(false);

pub(crate) fn replaced() -> bool {
    REPLACED.load(SeqCst)
}

/// Also held by the local updater, including while waiting for confirmation.
pub(crate) struct Exclusive;

impl Exclusive {
    pub(crate) fn acquire() -> Option<Self> {
        if WORKING.swap(true, SeqCst) {
            None
        } else {
            Some(Self)
        }
    }
}

impl Drop for Exclusive {
    fn drop(&mut self) {
        WORKING.store(false, SeqCst);
    }
}

fn failure(error: Error) -> Failure {
    match error {
        Error::Network => Failure::Network,
        Error::RateLimited(_) => Failure::RateLimited,
        Error::Release => Failure::Release,
        Error::NoPackage => Failure::NoPackage,
        Error::Checksum => Failure::Checksum,
        Error::Package(_) => Failure::Package,
        Error::NotInstalled => Failure::Unsupported,
        Error::ReadOnly(_) | Error::Translocated => Failure::Permission,
        Error::DiskFull => Failure::DiskFull,
        Error::RolledBack => Failure::RolledBack,
        Error::Other(_) => Failure::Install,
    }
}

pub fn register() {
    deskpane_host::update::register(|progress, request| {
        Box::pin(async move {
            if deskpane_iroh::loopback_only() || deskpane_host::released().is_none() {
                return Err(Failure::Unsupported);
            }
            let guard = Exclusive::acquire().ok_or(Failure::Busy)?;
            let installation = Installation::current().map_err(failure)?;
            prepare(Source::official(), installation, progress, request, guard).await
        })
    });
}

pub(super) async fn prepare(
    source: Source,
    installation: Installation,
    progress: watch::Sender<Status>,
    request: HostUpdate,
    guard: Exclusive,
) -> ResultOfCheck {
    let Some(release) = super::check(&source).await.map_err(failure)? else {
        return Ok(Outcome::Current);
    };
    release.package().ok_or(Failure::NoPackage)?;
    let version = release.version.to_string();
    if request == HostUpdate::Check {
        return Ok(Outcome::Available(version));
    }
    let dir = installation.remote_directory().map_err(failure)?;
    progress.send_replace(Status::Downloading {
        version: version.clone(),
        percent: None,
    });
    let package = super::download(&source, &release, dir.path(), |done, total| {
        let percent = total
            .filter(|n| *n > 0)
            .map(|n| (100 * done / n).min(100) as u8);
        progress.send_if_modified(|status| {
            if matches!(status, Status::Downloading { percent: old, .. } if *old == percent) {
                return false;
            }
            *status = Status::Downloading {
                version: version.clone(),
                percent,
            };
            true
        });
    })
    .await
    .map_err(failure)?;
    progress.send_replace(Status::Verifying {
        version: version.clone(),
    });
    tokio::task::spawn_blocking(move || {
        let staged = installation
            .stage(&package, &release, dir.path())
            .map_err(failure)?;
        Ok(Outcome::Ready(Prepared {
            version,
            install: Box::new(move || {
                // On the service path the staged file is inside this directory.
                match staged.install_remote(dir).map_err(failure)? {
                    Started::Replaced => REPLACED.store(true, SeqCst),
                    Started::HandedOver => {}
                }
                // Hold through process shutdown.
                std::mem::forget(guard);
                Ok(())
            }),
        }))
    })
    .await
    .map_err(|_| Failure::Install)?
}
