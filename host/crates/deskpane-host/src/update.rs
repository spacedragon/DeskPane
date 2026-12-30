//! Remote updates are scoped to one authenticated desktop. The packaged
//! application supplies its existing downloader and installer. A standalone
//! Host cannot accidentally launch the GUI or replace itself.
use deskpane_protocol::{
    HostUpdate, HostUpdateStatus as Status, Ping, Pong, UpdateFailure as Failure,
};
use std::{future::Future, pin::Pin, time::Duration};
use tokio::{
    sync::{oneshot, watch},
    time::Instant,
};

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
    Commit(Handoff),
}

// A pending read can mean either an idle stream or a fragmented command.
// Never hand off in the middle of a command. The session resets the flag
// when it has decoded the entire frame.
pub(crate) struct CommandReader<'a, R>(pub R, pub &'a std::sync::atomic::AtomicBool);

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for CommandReader<'_, R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.0).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.1.store(true, std::sync::atomic::Ordering::Release);
        }
        result
    }
}

// Reserve a worker before probing the peer. A saturated blocking pool must
// not queue an authorized installer that starts long after the visit ends.
// Until the synchronous send in commit, only the session owns the installer.
pub(crate) struct Handoff {
    pub(crate) prepared: Prepared,
    start: oneshot::Sender<Prepared>,
    task: tokio::task::JoinHandle<Result<(), Failure>>,
}

impl Handoff {
    pub(crate) async fn reserve(prepared: Prepared) -> Result<Self, Failure> {
        let (ready, waiting) = oneshot::channel();
        let (start, installer) = oneshot::channel::<Prepared>();
        let task = tokio::task::spawn_blocking(move || {
            ready.send(()).map_err(|_| Failure::Control)?;
            let prepared = installer.blocking_recv().map_err(|_| Failure::Control)?;
            (prepared.install)()
        });
        waiting.await.map_err(|_| Failure::Install)?;
        Ok(Self {
            prepared,
            start,
            task,
        })
    }
}

struct Probe {
    handoff: Handoff,
    ping: Ping,
    deadline: Instant,
    answered: bool,
}

struct Work {
    progress: watch::Receiver<Status>,
    task: tokio::task::JoinHandle<Result<Event, Failure>>,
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
    probe: Option<Probe>,
    installing: Option<tokio::task::JoinHandle<Result<(), Failure>>>,
    handed_off: bool,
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
        if self.work.is_some()
            || self.probe.is_some()
            || self.installing.is_some()
            || self.handed_off
        {
            return Status::Failed {
                reason: Failure::Busy,
            };
        }
        let (tx, progress) = watch::channel(Status::Checking);
        let task = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(900), async {
                Ok(match prepare(tx, request).await? {
                    Outcome::Current => Event::Report(Status::Current),
                    Outcome::Available(version) => Event::Report(Status::Available { version }),
                    // A check can never commit, even if the backend misbehaves.
                    Outcome::Ready(_) if request == HostUpdate::Check => {
                        return Err(Failure::Install)
                    }
                    Outcome::Ready(prepared) => Event::Commit(Handoff::reserve(prepared).await?),
                })
            })
            .await
            .map_err(|_| Failure::Network)?
        });
        self.work = Some(Work { progress, task });
        Status::Checking
    }

    pub(crate) fn cancel(&mut self) -> bool {
        self.work.take().is_some() || self.probe.take().is_some()
    }

    pub(crate) fn probe(&mut self, handoff: Handoff, timeout: Duration) -> Ping {
        let ping = Ping {
            seq: uuid::Uuid::new_v4().as_u64_pair().0,
            sent_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        };
        self.probe = Some(Probe {
            handoff,
            ping: ping.clone(),
            deadline: Instant::now() + timeout,
            answered: false,
        });
        ping
    }

    pub(crate) fn pong(&mut self, pong: Pong) {
        if let Some(probe) = &mut self.probe {
            probe.answered |=
                pong.seq == probe.ping.seq && pong.sent_at_ms == probe.ping.sent_at_ms;
        }
    }

    pub(crate) fn confirmed(&self) -> bool {
        self.probe.as_ref().is_some_and(|probe| probe.answered)
    }

    pub(crate) fn take_confirmed(&mut self) -> Option<Handoff> {
        self.probe
            .take()
            .filter(|probe| probe.answered && Instant::now() < probe.deadline)
            .map(|probe| probe.handoff)
    }

    pub(crate) async fn next(&mut self) -> Event {
        if let Some(probe) = &self.probe {
            let deadline = probe.deadline;
            tokio::time::sleep_until(deadline).await;
            self.probe = None;
            return Event::Report(Status::Failed {
                reason: Failure::Network,
            });
        }
        if let Some(task) = &mut self.installing {
            let result = task.await;
            self.installing = None;
            let reason = match result {
                Ok(Ok(())) => {
                    // The outgoing process can still accept commands until
                    // the replacement takes over. Never install twice.
                    self.handed_off = true;
                    return std::future::pending().await;
                }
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
        result.unwrap_or_else(|reason| Event::Report(Status::Failed { reason }))
    }

    pub(crate) fn commit(&mut self, handoff: Handoff) {
        // Disconnect after this send is expected. Dropping the JoinHandle
        // detaches the worker so it can finish replacement or roll back.
        let _ = handoff.start.send(handoff.prepared);
        self.installing = Some(handoff.task);
    }
}
