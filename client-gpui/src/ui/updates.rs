//! Drives an update for the whole application, so that it continues without
//! the main window. The check runs by itself; everything else needs a click.
use crate::{
    transport::client::shared_runtime,
    update::{
        self, Error, Release, Source,
        install::{Installation, Staged, Started},
    },
};
use deskpane_i18n as tr;
use gpui_kit::*;
use std::{
    rc::Rc,
    time::{Duration, SystemTime},
};

const TICK: Duration = Duration::from_secs(300);
const DAY: Duration = Duration::from_secs(24 * 3600);
/// After an automatic check that failed, for example without a network.
const RETRY: Duration = Duration::from_secs(3600);

#[derive(Default)]
pub(super) enum Phase {
    #[default]
    Idle,
    Checking,
    Current,
    CheckFailed(Error),
    Available(Release),
    /// Bytes so far and in total.
    Downloading(Release, u64, Option<u64>),
    Verifying(Release),
    /// Waits for the user, because installing would end a session.
    Ready(Release, Staged),
    Installing(Release),
    Failed(Release, Error),
    /// This is the new version, right after an update.
    Updated,
}

impl Phase {
    /// The version to point out quietly, outside the settings page.
    pub(super) fn offer(&self) -> Option<&Release> {
        match self {
            Self::Available(release)
            | Self::Downloading(release, ..)
            | Self::Verifying(release)
            | Self::Ready(release, _)
            | Self::Installing(release)
            | Self::Failed(release, _) => Some(release),
            _ => None,
        }
    }

    fn working(&self) -> bool {
        matches!(
            self,
            Self::Checking
                | Self::Downloading(..)
                | Self::Verifying(_)
                | Self::Ready(..)
                | Self::Installing(_)
        )
    }
}

pub struct Updater {
    source: Source,
    pub(super) phase: Phase,
    /// Why a click cannot install, known before anything is downloaded.
    pub(super) blocked: Option<Error>,
    pub(super) loses_permissions: bool,
    automatic: bool,
    checked: Option<(SystemTime, bool)>,
    busy: Option<Rc<dyn Fn(&App) -> bool>>,
    installation: Option<update::remote::Exclusive>,
    work: Option<Task<()>>,
    _clock: Task<()>,
}

impl Updater {
    pub fn new(automatic: bool, cx: &mut Context<Self>) -> Self {
        let clock = cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async {
                    let found = Installation::current();
                    if let Ok(installation) = &found {
                        installation.sweep();
                    }
                    let loses = found.as_ref().is_ok_and(Installation::loses_permissions);
                    (found.err(), loses)
                })
                .await;
            let _ = this.update(cx, |this, _| (this.blocked, this.loses_permissions) = found);
            // Let the first window come up before using the network.
            let mut wait = Duration::from_secs(3);
            loop {
                cx.background_executor().timer(wait).await;
                if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                    return;
                }
                wait = TICK;
            }
        });
        Self {
            source: Source::default(),
            phase: Phase::Idle,
            blocked: None,
            loses_permissions: false,
            automatic,
            checked: None,
            busy: None,
            installation: None,
            work: None,
            _clock: clock,
        }
    }

    pub fn arrived(&mut self) {
        self.phase = Phase::Updated;
    }

    /// Tells whether installing now would interrupt anybody.
    pub(super) fn set_busy(&mut self, busy: impl Fn(&App) -> bool + 'static) {
        self.busy = Some(Rc::new(busy));
    }

    pub(super) fn automatic(&self) -> bool {
        self.automatic
    }

    pub(super) fn set_automatic(&mut self, on: bool, cx: &mut Context<Self>) {
        self.automatic = on;
        self.tick(cx);
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        // Wall time, so that a sleeping computer does not postpone the check.
        let due = self.checked.is_none_or(|(at, worked)| {
            let wait = if worked { DAY } else { RETRY };
            at.elapsed().map_or(true, |passed| passed >= wait)
        });
        // Isolated runs stay off the internet, and the version of a development
        // build says nothing about what is newer.
        let release = deskpane_host::released().is_some();
        if self.automatic && release && due && !(deskpane_iroh::loopback_only() && self.source.is_public()) {
            self.check(false, cx);
        }
    }

    pub(super) fn check(&mut self, asked: bool, cx: &mut Context<Self>) {
        if self.phase.working() {
            return;
        }
        let source = self.source.clone();
        let result = shared_runtime().spawn(async move { update::check(&source).await });
        let before = std::mem::replace(&mut self.phase, Phase::Checking);
        cx.notify();
        self.work = Some(cx.spawn(async move |this, cx| {
            let result = result.await.unwrap_or(Err(Error::Network));
            let _ = this.update(cx, |this, cx| {
                this.checked = Some((SystemTime::now(), result.is_ok()));
                this.phase = match result {
                    Ok(Some(release)) => Phase::Available(release),
                    // Keep what is more useful than "nothing new".
                    Ok(None) if !asked && matches!(before, Phase::Updated) => before,
                    Ok(None) => Phase::Current,
                    // Nobody asked, so nobody is bothered.
                    Err(_) if !asked => before,
                    Err(error) => Phase::CheckFailed(error),
                };
                cx.notify();
            });
        }));
    }

    /// The one click: download, check, replace and restart.
    pub(super) fn install(&mut self, cx: &mut Context<Self>) {
        let release = match &self.phase {
            Phase::Available(release) | Phase::Failed(release, _) => release.clone(),
            _ => return,
        };
        let Some(guard) = update::remote::Exclusive::acquire() else {
            self.fail(release, Error::Other(tr::host_update_busy().into()), cx);
            return;
        };
        self.installation = Some(guard);
        self.phase = Phase::Downloading(release.clone(), 0, None);
        cx.notify();
        let dir = update::downloads();
        let (source, wanted, folder) = (self.source.clone(), release.clone(), dir.clone());
        let (tx, rx) = async_channel::bounded(1);
        self.work = Some(cx.spawn(async move |this, cx| {
            // Dropping this task, as cancelling does, also ends the download.
            let download = AbortOnDrop(shared_runtime().spawn(async move {
                let installation = tokio::task::spawn_blocking(Installation::current)
                    .await
                    .map_err(|e| Error::Other(e.to_string()))??;
                let package = update::download(&source, &wanted, &folder, |done, total| {
                    let _ = tx.force_send((done, total));
                })
                .await?;
                Ok((installation, package))
            }));
            let mut download = download;
            while let Ok((done, total)) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    if let Phase::Downloading(_, d, t) = &mut this.phase {
                        (*d, *t) = (done, total);
                        cx.notify();
                    }
                });
            }
            let result: Result<_, Error> = (&mut download.0)
                .await
                .unwrap_or_else(|e| Err(Error::Other(e.to_string())));
            let staged = match result {
                Ok((installation, package)) => {
                    let verifying = release.clone();
                    let _ = this.update(cx, |this, cx| {
                        this.phase = Phase::Verifying(verifying);
                        cx.notify();
                    });
                    let release = release.clone();
                    cx.background_spawn(async move { installation.stage(&package, &release, &dir) })
                        .await
                }
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| match staged {
                Ok(staged) if this.busy.clone().is_some_and(|busy| busy(cx)) => {
                    this.phase = Phase::Ready(release, staged);
                    cx.notify();
                }
                Ok(staged) => this.replace(release, staged, cx),
                Err(error) => this.fail(release, error, cx),
            });
        }));
    }

    /// The user agreed to end what is running.
    pub(super) fn install_now(&mut self, cx: &mut Context<Self>) {
        match std::mem::take(&mut self.phase) {
            Phase::Ready(release, staged) => self.replace(release, staged, cx),
            other => self.phase = other,
        }
    }

    pub(super) fn cancel(&mut self, cx: &mut Context<Self>) {
        match std::mem::take(&mut self.phase) {
            Phase::Downloading(release, ..) | Phase::Ready(release, _) => {
                self.installation = None;
                self.work = None;
                self.phase = Phase::Available(release);
            }
            other => self.phase = other,
        }
        cx.notify();
    }

    fn replace(&mut self, release: Release, staged: Staged, cx: &mut Context<Self>) {
        self.phase = Phase::Installing(release.clone());
        cx.notify();
        // Detached: from here on it either finishes or puts everything back.
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { staged.install() }).await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(Started::Replaced | Started::HandedOver) => cx.dispatch_action(&super::controller::QuitApp),
                Err(error) => this.fail(release, error, cx),
            });
        })
        .detach();
    }

    fn fail(&mut self, release: Release, error: Error, cx: &mut Context<Self>) {
        tracing::warn!(?error, version = %release.version, "update failed");
        self.installation = None;
        self.phase = Phase::Failed(release, error);
        cx.notify();
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn explain(error: &Error) -> String {
    match error {
        Error::Network => tr::update_network().into(),
        Error::RateLimited(Some(at)) => {
            tr::update_rate_limited_until(super::theme::format_relative_time(*at))
        }
        Error::RateLimited(None) => tr::update_rate_limited().into(),
        Error::Release => tr::update_list_unusable().into(),
        Error::NoPackage => tr::update_no_package().into(),
        Error::Checksum => tr::update_checksum().into(),
        Error::Package(detail) => tr::update_package(detail),
        Error::NotInstalled => tr::update_not_installed().into(),
        Error::Translocated => tr::update_translocated().into(),
        Error::ReadOnly(path) => tr::update_read_only(path.display()),
        Error::DiskFull => tr::update_disk_full().into(),
        Error::RolledBack => tr::update_rolled_back().into(),
        Error::Other(detail) => tr::update_other(detail),
    }
}
