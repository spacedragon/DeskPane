//! Remote updates are scoped to one authenticated desktop. The packaged
//! application supplies its existing downloader and installer. A standalone
//! Host cannot accidentally launch the GUI or replace itself.
use deskpane_protocol::{HostUpdate, HostUpdateStatus as Status, UpdateFailure as Failure};
use std::{future::Future, pin::Pin, time::Duration};
use tokio::sync::watch;

/// Preparation may only inspect and stage. Only the session can commit.
pub struct Prepared {
    pub version: String,
    pub install: Box<dyn FnOnce() -> Result<(), Failure> + Send>,
}

pub enum Outcome {
    Current,
    Available(String),
    Ready(Prepared),
}

pub type ResultOfCheck = Result<Outcome, Failure>;
pub type Prepare =
    fn(watch::Sender<Status>, HostUpdate) -> Pin<Box<dyn Future<Output = ResultOfCheck> + Send>>;

// Set to pending before the replacement opens any listening socket. A
// failed installation exits without publishing a positive confirmation.
static COMMITTED: std::sync::OnceLock<watch::Sender<bool>> = std::sync::OnceLock::new();

pub fn installation() -> &'static watch::Sender<bool> {
    COMMITTED.get_or_init(|| watch::channel(true).0)
}

static UPDATER: std::sync::OnceLock<Prepare> = std::sync::OnceLock::new();

pub fn register(prepare: Prepare) {
    let _ = UPDATER.set(prepare);
}

pub(crate) fn registered() -> Option<Prepare> {
    UPDATER.get().copied()
}

pub(crate) enum Event {
    Report(Status),
    Commit(Prepared),
}

struct Work {
    progress: watch::Receiver<Status>,
    task: tokio::task::JoinHandle<ResultOfCheck>,
}

impl Drop for Work {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
pub(crate) struct Visit {
    pub(crate) controlling: bool,
    work: Option<Work>,
    installing: Option<tokio::task::JoinHandle<Result<(), Failure>>>,
}

impl Visit {
    pub(crate) fn request(
        &mut self,
        prepare: Option<Prepare>,
        request: HostUpdate,
        allowed: bool,
    ) -> Status {
        if !allowed {
            return Status::Failed {
                reason: Failure::Control,
            };
        }
        let Some(prepare) = prepare else {
            return Status::Failed {
                reason: Failure::Unsupported,
            };
        };
        if self.work.is_some() || self.installing.is_some() {
            return Status::Failed {
                reason: Failure::Busy,
            };
        }
        let (tx, progress) = watch::channel(Status::Checking);
        let task = tokio::spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(900), prepare(tx, request))
                .await
                .map_err(|_| Failure::Network)?;
            // A check can never commit, even if the backend misbehaves.
            if request == HostUpdate::Check && matches!(result, Ok(Outcome::Ready(_))) {
                return Err(Failure::Install);
            }
            result
        });
        self.work = Some(Work { progress, task });
        Status::Checking
    }

    pub(crate) fn cancel(&mut self) -> bool {
        self.work.take().is_some()
    }

    pub(crate) async fn next(&mut self) -> Event {
        if let Some(task) = &mut self.installing {
            let result = task.await;
            self.installing = None;
            let reason = match result {
                Ok(Ok(())) => return std::future::pending().await,
                Ok(Err(reason)) => reason,
                Err(_) => Failure::Install,
            };
            return Event::Report(Status::Failed { reason });
        }
        let Some(work) = &mut self.work else {
            return std::future::pending().await;
        };
        if work.progress.changed().await.is_ok() {
            return Event::Report(work.progress.borrow_and_update().clone());
        }
        let result = (&mut work.task).await.unwrap_or(Err(Failure::Install));
        self.work = None;
        match result {
            Ok(Outcome::Ready(prepared)) => Event::Commit(prepared),
            Ok(Outcome::Current) => Event::Report(Status::Current),
            Ok(Outcome::Available(version)) => Event::Report(Status::Available { version }),
            Err(reason) => Event::Report(Status::Failed { reason }),
        }
    }

    pub(crate) fn commit(&mut self, prepared: Prepared) {
        // This step either hands over to a healthy replacement or rolls back.
        // Dropping the session must no longer abort it.
        self.installing = Some(tokio::task::spawn_blocking(prepared.install));
    }
}
