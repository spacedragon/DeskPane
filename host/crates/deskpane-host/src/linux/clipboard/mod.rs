//! One native CLIPBOARD subscription per authorized interval. A new connection
//! starts with no text. Dropping it invalidates pending transfers and writes.
use deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES as LIMIT;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

mod wayland;
mod x11;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const TIMEOUT: Duration = Duration::from_millis(350);

enum Change {
    Unchanged,
    Clear,
    Text(Vec<u8>),
}

trait Backend {
    fn poll(&mut self, paused: bool) -> Result<Change>;
    fn pending(&self) -> bool;
    fn write(&mut self, text: String) -> Result<()>;
}

fn connect(listen: bool) -> Result<Box<dyn Backend>> {
    let present = |name| std::env::var_os(name).is_some_and(|s| !s.is_empty());
    // Never consume a single-use WAYLAND_SOCKET intended for the GUI, or
    // bypass Wayland policy by silently trying an unrelated X server.
    if present("WAYLAND_SOCKET") {
        return Err("no independent Wayland connection".into());
    }
    if present("WAYLAND_DISPLAY") {
        return wayland::open(listen);
    }
    if present("DISPLAY") && std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland") {
        return x11::open(listen);
    }
    Err("no desktop".into())
}

enum Request {
    Pause(bool, mpsc::Sender<()>),
    Write(Write),
}

struct Write {
    text: String,
    deadline: Instant,
    done: mpsc::Sender<()>,
}

#[derive(Default)]
struct Snapshot {
    count: i64,
    text: Option<String>,
}

pub struct Clipboard {
    live: Arc<AtomicBool>,
    latest: Arc<Mutex<Snapshot>>,
    changes: broadcast::Sender<String>,
    requests: mpsc::SyncSender<Request>,
    paused: bool,
}

fn valid(text: &str) -> bool {
    text.len() <= LIMIT && !text.contains('\0')
}

impl Clipboard {
    /// Probe only the server extensions, without subscribing to selections.
    pub fn supported() -> bool {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = tx.send(connect(false).is_ok());
        });
        rx.recv_timeout(TIMEOUT).unwrap_or(false)
    }

    pub fn open() -> Option<Self> {
        Self::open_with_pause(false)
    }

    pub fn open_with_pause(initially_paused: bool) -> Option<Self> {
        let (requests, rx) = mpsc::sync_channel(1);
        let (ready, started) = mpsc::channel();
        let clipboard = Self {
            live: Arc::new(AtomicBool::new(true)),
            latest: Arc::default(),
            changes: broadcast::channel(8).0,
            requests,
            paused: initially_paused,
        };
        let live = clipboard.live.clone();
        let latest = clipboard.latest.clone();
        let changes = clipboard.changes.clone();
        std::thread::Builder::new()
            .name("linux-clipboard".into())
            .spawn(move || {
                let run = || -> Result<()> {
                    let mut backend = connect(true)?;
                    let mut paused = initially_paused;
                    let mut transition: Option<(Instant, mpsc::Sender<()>)> = None;
                    ready.send(())?;
                    while live.load(Ordering::Acquire) {
                        match backend.poll(paused)? {
                            Change::Unchanged => (),
                            Change::Clear => latest.lock().unwrap().text = None,
                            Change::Text(bytes) if !paused && live.load(Ordering::Acquire) => {
                                let mut snapshot = latest.lock().unwrap();
                                snapshot.text = String::from_utf8(bytes).ok().filter(|s| valid(s));
                                if let Some(text) = snapshot.text.clone() {
                                    static NEXT: AtomicI64 = AtomicI64::new(1);
                                    snapshot.count = NEXT.fetch_add(1, Ordering::Relaxed);
                                    let _ = changes.send(text);
                                }
                            }
                            Change::Text(_) => (),
                        }
                        // Give a deferred copy a short chance to finish before the
                        // first Ctrl+V after refocus. Never wait on an unresponsive owner.
                        if let Some((since, done)) = transition.take() {
                            if !paused
                                && backend.pending()
                                && since.elapsed() < Duration::from_millis(65)
                            {
                                transition = Some((since, done));
                            } else {
                                let _ = done.send(());
                            }
                        }
                        let wait = if transition.is_some() { 2 } else { 10 };
                        match rx.recv_timeout(Duration::from_millis(wait)) {
                            Ok(Request::Pause(next, done)) => {
                                paused = next;
                                latest.lock().unwrap().text = None;
                                transition = Some((Instant::now(), done));
                            }
                            Ok(Request::Write(write))
                                if !paused
                                    && live.load(Ordering::Acquire)
                                    && Instant::now() < write.deadline =>
                            {
                                backend.write(write.text)?;
                                latest.lock().unwrap().text = None;
                                let _ = write.done.send(());
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            _ => (),
                        }
                    }
                    Ok(())
                };
                let _ = run();
                live.store(false, Ordering::Release);
            })
            .ok()?;
        started.recv_timeout(TIMEOUT).ok()?;
        Some(clipboard)
    }

    /// Keep only the selection identity while the authorized window is blurred.
    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        self.paused = paused;
        let (done, rx) = mpsc::channel();
        if self
            .requests
            .try_send(Request::Pause(paused, done))
            .is_err()
            || rx.recv_timeout(TIMEOUT).is_err()
        {
            self.live.store(false, Ordering::Release);
        }
    }

    pub fn live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.changes.subscribe()
    }

    pub fn count(&self) -> i64 {
        self.latest.lock().unwrap().count
    }

    pub fn read(&self) -> Option<String> {
        (!self.paused && self.live()).then(|| self.latest.lock().unwrap().text.clone())?
    }

    pub fn write(&self, text: &str) -> bool {
        self.queue_write(text).is_some_and(|finish| finish())
    }

    // Never hold the portal routes lock while waiting for a desktop reply.
    // An intervening lock notification can then invalidate the queued write.
    pub(super) fn queue_write(&self, text: &str) -> Option<impl FnOnce() -> bool + 'static> {
        if self.paused || !self.live() || !valid(text) {
            return None;
        }
        let live = self.live.clone();
        let (done, rx) = mpsc::channel();
        self.requests
            .try_send(Request::Write(Write {
                text: text.into(),
                deadline: Instant::now() + TIMEOUT,
                done,
            }))
            .ok()?;
        Some(move || rx.recv_timeout(TIMEOUT).is_ok() && live.load(Ordering::Acquire))
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests;
