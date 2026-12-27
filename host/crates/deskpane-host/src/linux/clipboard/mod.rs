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
use tokio::sync::{broadcast, watch};

mod wayland;
mod x11;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const TIMEOUT: Duration = Duration::from_millis(350);

const PNG_LIMIT: usize = deskpane_protocol::CLIPBOARD_IMAGE_MAX_BYTES as usize;
const PNG_TIMEOUT: Duration = Duration::from_secs(4);

fn next_count() -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
enum Payload {
    Text(String),
    Png(Arc<[u8]>),
}

impl Payload {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Png(bytes) => bytes,
        }
    }
}

enum Change {
    Revoked,
    Other,
    PngOffer,
    Png(Vec<u8>),
    Unchanged,
    Clear,
    Busy,
    TooLarge(Option<TextPermission>),
    Text(Vec<u8>, Option<TextPermission>),
}

/// Closing the original channel permanently revokes this selection.
pub type TextPermission = watch::Receiver<()>;

fn permitted(permission: &Option<TextPermission>) -> bool {
    permission
        .as_ref()
        .is_none_or(|grant| grant.has_changed().is_ok())
}

/// Native I/O can outlive a single poll, especially on an incremental transfer.
#[derive(Clone, Default)]
struct Access {
    // Only the client has per-format grants. Pin one across focus changes,
    // retries and incremental transfers, even if the UI replaces it.
    grants: Option<watch::Receiver<TextPermission>>,
    text: Option<TextPermission>,
    live: Option<Arc<AtomicBool>>,
    closed: Option<tokio::sync::watch::Receiver<bool>>,
}

impl Access {
    fn new_selection(&mut self) {
        self.text = self.grants.as_ref().map(|grants| grants.borrow().clone());
    }

    fn text_allowed(&self) -> bool {
        self.grants.is_none() || self.text.is_some() && permitted(&self.text)
    }

    fn request_text(&self, request: impl FnOnce() -> Result<()>) -> Result<bool> {
        self.check()?;
        if !self.text_allowed() {
            return Ok(false);
        }
        request()?;
        Ok(true)
    }

    fn active(&self) -> bool {
        self.live.as_ref().is_none_or(|v| v.load(Ordering::Acquire))
            && self.closed.as_ref().is_none_or(|v| !*v.borrow())
    }

    fn check(&self) -> Result<()> {
        if self.active() {
            Ok(())
        } else {
            Err("clipboard permission ended".into())
        }
    }
}

trait Backend {
    fn bind_access(&mut self, access: Access);
    fn poll(&mut self, paused: bool) -> Result<Change>;
    fn pending(&self) -> bool;
    /// Native selection identity, stable through retries of the same offer.
    fn selection(&self) -> u64;
    fn sync(&mut self) -> Result<()>;
    fn request_png(&mut self) -> Result<()>;
    fn publish(&mut self, item: Payload) -> Result<()>;
    fn write(&mut self, text: String) -> Result<()> {
        self.publish(Payload::Text(text))
    }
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
    Refresh(mpsc::Sender<()>),
    Pause(bool, mpsc::Sender<()>),
    ReadPng(i64),
    WritePng {
        bytes: Arc<[u8]>,
        expected: i64,
        deadline: Instant,
        done: mpsc::Sender<i64>,
        ready: Option<mpsc::Sender<mpsc::SyncSender<()>>>,
    },
    Write(Write),
}

struct Write {
    text: String,
    deadline: Instant,
    done: mpsc::Sender<()>,
}

/// Result of reading the latest authorized selection. An incomplete transfer
/// never exposes the previous text or consumes a change count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TextRead {
    #[default]
    None,
    /// This selection had text, but its original permission ended.
    /// It cannot be retried or treated as an empty selection.
    Revoked,
    Busy,
    TooLarge,
    Text(String),
}

#[derive(Default)]
struct Snapshot {
    selection: u64,
    png_offered: bool,
    png: Option<Arc<[u8]>>,
    count: i64,
    text: TextRead,
    permission: Option<TextPermission>,
    pending: Option<(u64, i64)>,
}

impl Snapshot {
    fn read_text(&self) -> TextRead {
        if permitted(&self.permission) {
            self.text.clone()
        } else {
            TextRead::Revoked
        }
    }

    fn signal_ready(latest: &Mutex<Self>, selection: u64, ready: mpsc::Sender<()>) -> Result<()> {
        latest.lock().unwrap().selection = selection;
        ready.send(())?;
        Ok(())
    }

    fn apply(
        &mut self,
        selection: u64,
        change: Change,
        changes: &broadcast::Sender<String>,
        images: &broadcast::Sender<()>,
    ) {
        match change {
            Change::Unchanged => return,
            Change::Png(bytes) => {
                if self.png_offered && self.selection == selection {
                    self.png = Some(bytes.into());
                }
                return;
            }
            _ => (),
        }
        self.selection = selection;
        self.png = None;
        self.png_offered = matches!(change, Change::PngOffer);
        self.permission = match &change {
            Change::Text(_, grant) | Change::TooLarge(grant) => grant.clone(),
            _ => None,
        };
        let change = if permitted(&self.permission) {
            change
        } else {
            Change::Revoked
        };
        let non_text = matches!(change, Change::Other | Change::PngOffer);
        self.text = match change {
            Change::Unchanged | Change::Png(_) => unreachable!(),
            Change::Other | Change::PngOffer => TextRead::None,
            Change::Clear => TextRead::None,
            Change::Revoked => TextRead::Revoked,
            Change::Busy => TextRead::Busy,
            Change::TooLarge(_) => TextRead::TooLarge,
            Change::Text(bytes, _) if bytes.len() > LIMIT => TextRead::TooLarge,
            Change::Text(bytes, _) => match String::from_utf8(bytes) {
                Ok(text) if valid(&text) => TextRead::Text(text),
                _ => TextRead::Busy,
            },
        };
        // A timed-out or superseded transfer never advances count. Reserve
        // a unique number while unread so a waiting paste follows only the
        // original selection, even if its replacement arrives in this poll.
        let reserved = self.pending.take().filter(|(id, _)| *id == selection);
        let number = || reserved.map_or_else(next_count, |(_, n)| n);
        match self.text {
            TextRead::Busy => self.pending = Some((selection, number())),
            TextRead::Text(_) | TextRead::TooLarge | TextRead::Revoked => self.count = number(),
            TextRead::None if non_text => self.count = number(),
            TextRead::None => (),
        }
        if self.png_offered {
            let _ = images.send(());
        }
        if let TextRead::Text(text) = &self.text {
            let _ = changes.send(text.clone());
        }
    }
}

#[derive(Debug)]
pub struct PngUnavailable;

/// Exists only during the loop iteration that opens a portal reader.
/// Carry a notification cursor, never a snapshot or image bytes.
pub(crate) struct InitialImages {
    generation: u64,
    listener: Option<(Arc<AtomicBool>, broadcast::Receiver<()>)>,
}

impl InitialImages {
    pub(crate) fn new(negotiated: bool, current: u64, policy: u64) -> Option<Self> {
        (negotiated && current != 0 && current == policy).then_some(Self {
            generation: current,
            listener: None,
        })
    }

    fn listen(&mut self, clipboard: &Clipboard) {
        self.listener = Some((clipboard.live.clone(), clipboard.subscribe_images()));
    }

    pub(crate) fn receiver(
        self,
        generation: u64,
        route: Option<&Arc<AtomicBool>>,
    ) -> Option<broadcast::Receiver<()>> {
        let (live, rx) = self.listener?;
        (self.generation == generation && Arc::ptr_eq(&live, route?) && live.load(Ordering::Acquire))
            .then_some(rx)
    }
}

pub struct Clipboard {
    pub(super) live: Arc<AtomicBool>,
    pub(super) images: broadcast::Sender<()>,
    latest: Arc<Mutex<Snapshot>>,
    changes: broadcast::Sender<String>,
    initial_changes: Option<broadcast::Receiver<String>>,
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
        Self::start(initially_paused, 0, None, None, None)
    }

    /// A session cannot tell what was copied while access was off. Make each
    /// grant distinct even when it saw no previous selection.
    pub fn session(initially_paused: bool) -> Option<Self> {
        Self::start(initially_paused, next_count(), None, None, None)
    }

    /// Grant replacements apply only to future native selections.
    pub fn client_session(
        initially_paused: bool,
        grants: watch::Receiver<TextPermission>,
    ) -> Option<Self> {
        Self::start(initially_paused, next_count(), None, None, Some(grants))
    }

    pub(super) fn portal(
        closed: tokio::sync::watch::Receiver<bool>,
        initial: Option<&mut InitialImages>,
    ) -> Option<Self> {
        Self::start(false, next_count(), Some(closed), initial, None)
    }

    fn prepare(
        initially_paused: bool,
        baseline: i64,
        requests: mpsc::SyncSender<Request>,
    ) -> Self {
        // A portal worker can publish before start returns from its ready wait.
        let (changes, initial_changes) = broadcast::channel(8);
        Self {
            live: Arc::new(AtomicBool::new(true)),
            latest: Arc::new(Mutex::new(Snapshot {
                count: baseline,
                ..Snapshot::default()
            })),
            images: broadcast::channel(1).0,
            changes,
            initial_changes: Some(initial_changes),
            requests,
            paused: initially_paused,
        }
    }

    fn start(
        initially_paused: bool,
        baseline: i64,
        closed: Option<tokio::sync::watch::Receiver<bool>>,
        initial: Option<&mut InitialImages>,
        grants: Option<watch::Receiver<TextPermission>>,
    ) -> Option<Self> {
        let (requests, rx) = mpsc::sync_channel(1);
        let (ready, started) = mpsc::channel();
        let mut clipboard = Self::prepare(initially_paused, baseline, requests);
        if closed.is_none() {
            clipboard.initial_changes = None;
        } else if let Some(initial) = initial {
            initial.listen(&clipboard);
        }
        let live = clipboard.live.clone();
        let latest = clipboard.latest.clone();
        let changes = clipboard.changes.clone();
        let images = clipboard.images.clone();
        std::thread::Builder::new()
            .name("linux-clipboard".into())
            .spawn(move || {
                let run = || -> Result<()> {
                    let mut backend = connect(true)?;
                    backend.bind_access(Access {
                        live: Some(live.clone()),
                        closed,
                        grants,
                        text: None,
                    });
                    let mut paused = initially_paused;
                    let mut transition: Option<(Instant, mpsc::Sender<()>)> = None;
                    let mut refresh: Option<mpsc::Sender<()>> = None;
                    Snapshot::signal_ready(&latest, backend.selection(), ready)?;
                    while live.load(Ordering::Acquire) {
                        let change = backend.poll(paused)?;
                        if !paused
                            && live.load(Ordering::Acquire)
                            && !matches!(change, Change::Unchanged)
                        {
                            latest.lock().unwrap().apply(
                                backend.selection(),
                                change,
                                &changes,
                                &images,
                            );
                        }
                        if let Some(done) = refresh.take() {
                            let _ = done.send(());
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
                            Ok(Request::Refresh(done)) => refresh = Some(done),
                            Ok(Request::Pause(next, done)) => {
                                paused = next;
                                let mut snapshot = latest.lock().unwrap();
                                if snapshot.text != TextRead::Revoked {
                                    snapshot.text = TextRead::None;
                                }
                                snapshot.pending = None;
                                snapshot.png = None;
                                snapshot.png_offered = false;
                                transition = Some((Instant::now(), done));
                            }
                            Ok(Request::ReadPng(expected))
                                if !paused && live.load(Ordering::Acquire) =>
                            {
                                backend.sync()?;
                                let change = backend.poll(false)?;
                                let mut snapshot = latest.lock().unwrap();
                                snapshot.apply(backend.selection(), change, &changes, &images);
                                if snapshot.count == expected
                                    && snapshot.png_offered
                                    && snapshot.png.is_none()
                                    && snapshot.selection == backend.selection()
                                {
                                    drop(snapshot);
                                    backend.request_png()?;
                                }
                            }
                            Ok(Request::WritePng {
                                bytes,
                                expected,
                                deadline,
                                ready,
                                done,
                            }) if !paused => {
                                let mut unchanged = || -> Result<bool> {
                                    backend.sync()?;
                                    let change = backend.poll(false)?;
                                    let mut snapshot = latest.lock().unwrap();
                                    snapshot.apply(backend.selection(), change, &changes, &images);
                                    Ok(snapshot.count == expected
                                        && snapshot.pending.is_none()
                                        && snapshot.selection == backend.selection()
                                        && !backend.pending()
                                        && live.load(Ordering::Acquire)
                                        && Instant::now() < deadline)
                                };
                                if unchanged()? {
                                    if let Some(ready) = ready {
                                        let (permit, wait) = mpsc::sync_channel(0);
                                        let remaining =
                                            deadline.saturating_duration_since(Instant::now());
                                        // Ownership can change while the writer is deciding.
                                        if ready.send(permit).is_err()
                                            || wait.recv_timeout(remaining).is_err()
                                            || !unchanged()?
                                        {
                                            continue;
                                        }
                                    }
                                    backend.publish(Payload::Png(bytes))?;
                                    let count = next_count();
                                    *latest.lock().unwrap() = Snapshot {
                                        selection: backend.selection(),
                                        count,
                                        ..Snapshot::default()
                                    };
                                    let _ = done.send(count);
                                }
                            }
                            Ok(Request::Write(write))
                                if !paused
                                    && live.load(Ordering::Acquire)
                                    && Instant::now() < write.deadline =>
                            {
                                backend.write(write.text)?;
                                let mut snapshot = latest.lock().unwrap();
                                snapshot.text = TextRead::None;
                                snapshot.permission = None;
                                snapshot.pending = None;
                                snapshot.png_offered = false;
                                snapshot.png = None;
                                snapshot.selection = backend.selection();
                                if baseline != 0 {
                                    snapshot.count = next_count();
                                }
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

    pub(super) fn subscribe_images(&self) -> broadcast::Receiver<()> {
        self.images.subscribe()
    }

    pub fn live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub(super) fn take_initial_changes(&mut self) -> broadcast::Receiver<String> {
        self.initial_changes.take().unwrap_or_else(|| self.subscribe())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.changes.subscribe()
    }

    pub fn count(&self) -> i64 {
        self.latest.lock().unwrap().count
    }

    // A shortcut can beat the worker's next scheduled poll. Drain queued
    // events, never waiting for an owner to produce the selection bytes.
    fn refresh(&self) -> bool {
        let (done, rx) = mpsc::channel();
        self.requests.try_send(Request::Refresh(done)).is_ok()
            && rx.recv_timeout(Duration::from_millis(3)).is_ok()
            && self.live()
    }

    /// The eventual count of an unread offer. A disconnected or stalled
    /// worker cannot establish freshness, so never release a paste through it.
    pub fn pending_count(&self) -> Option<i64> {
        if self.paused {
            return None;
        }
        if !self.live() || !self.refresh() {
            return Some(i64::MIN);
        }
        self.latest
            .try_lock()
            .map_or(Some(i64::MIN), |s| s.pending.map(|(_, count)| count))
    }

    pub fn read_text(&self) -> TextRead {
        if self.paused || !self.live() || !self.refresh() {
            return TextRead::Busy;
        }
        self.latest
            .try_lock()
            .map_or(TextRead::Busy, |s| s.read_text())
    }

    pub fn read(&self) -> Option<String> {
        if self.paused || !self.live() {
            return None;
        }
        match self.latest.lock().unwrap().read_text() {
            TextRead::Text(text) => Some(text),
            _ => None,
        }
    }

    /// Never request image bytes during capability detection or text polling.
    /// The caller must hold the image grant. An unfinished offer is unreadable.
    pub fn png(&self) -> std::result::Result<Option<Arc<[u8]>>, PngUnavailable> {
        if self.paused || !self.refresh() {
            return Err(PngUnavailable);
        }
        let snapshot = self.latest.try_lock().map_err(|_| PngUnavailable)?;
        if snapshot.pending.is_some() {
            return Err(PngUnavailable);
        }
        if !snapshot.png_offered {
            return Ok(None);
        }
        if let Some(bytes) = &snapshot.png {
            return Ok(Some(bytes.clone()));
        }
        let _ = self.requests.try_send(Request::ReadPng(snapshot.count));
        Err(PngUnavailable)
    }

    pub fn write_png(
        &self,
        image: &crate::clipboard_image::EncodedImage,
        expected: i64,
    ) -> Option<i64> {
        if self.paused || !self.live() || self.count() != expected {
            return None;
        }
        let (done, rx) = mpsc::channel();
        self.requests
            .try_send(Request::WritePng {
                bytes: image.png().clone(),
                expected,
                ready: None,
                deadline: Instant::now() + TIMEOUT,
                done,
            })
            .ok()?;
        rx.recv_timeout(TIMEOUT).ok().filter(|_| self.live())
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

/// A snapshot belongs to one native connection. Clones cannot keep its
/// permission alive when the Portal drops the owning Clipboard.
#[derive(Clone)]
pub struct Selection {
    live: Arc<AtomicBool>,
    closed: tokio::sync::watch::Receiver<bool>,
    latest: Arc<Mutex<Snapshot>>,
    requests: mpsc::SyncSender<Request>,
    expected: i64,
}

impl Selection {
    pub(crate) fn current(&self) -> bool {
        let s = self.latest.lock().unwrap();
        self.live.load(Ordering::Acquire)
            && !*self.closed.borrow()
            && s.count == self.expected
            && s.pending.is_none()
    }

    pub(crate) fn read(
        &self,
        active: &std::sync::Weak<()>,
    ) -> std::result::Result<Option<crate::clipboard_image::ClipboardImage>, String> {
        let until = Instant::now() + PNG_TIMEOUT;
        let mut requested = false;
        while active.strong_count() > 0 && self.current() && Instant::now() < until {
            let s = self.latest.lock().unwrap();
            if s.count != self.expected || !s.png_offered {
                return Ok(None);
            }
            let data = s.png.clone();
            drop(s);
            if let Some(bytes) = data {
                let pixels = crate::clipboard_image::ClipboardImage::from_png(&bytes)
                    .map_err(|e| e.to_string())?;
                if active.strong_count() > 0 && self.current() {
                    return Ok(Some(pixels));
                }
                break;
            }
            if !requested {
                requested = self
                    .requests
                    .try_send(Request::ReadPng(self.expected))
                    .is_ok();
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        Err("Linux clipboard selection unavailable".into())
    }

    pub(crate) fn write(
        &self,
        image: &crate::clipboard_image::EncodedImage,
        current: &(dyn Fn() -> bool + Sync),
    ) -> std::result::Result<(), String> {
        let failed = || "Linux clipboard image was not applied".to_owned();
        image.decode().map_err(|e| e.to_string())?;
        if !self.current() {
            return Err(failed());
        }
        // ImageWriter lends its one-shot commit check to this worker. Rendezvous
        // after draining native events so waiting in the queue stays cancellable.
        let (ready, wait) = mpsc::channel();
        let (done, result) = mpsc::channel();
        self.requests
            .try_send(Request::WritePng {
                bytes: image.png().clone(),
                expected: self.expected,
                deadline: Instant::now() + TIMEOUT,
                done,
                ready: Some(ready),
            })
            .map_err(|_| failed())?;
        let permit = wait.recv_timeout(TIMEOUT).map_err(|_| failed())?;
        if !self.current() || !current() {
            return Err(failed());
        }
        permit.send(()).map_err(|_| failed())?;
        result.recv_timeout(TIMEOUT).map_err(|_| failed())?;
        Ok(())
    }
}

impl Clipboard {
    pub(super) fn selection(
        &self,
        closed: tokio::sync::watch::Receiver<bool>,
    ) -> Option<Selection> {
        let s = self.latest.lock().unwrap();
        (self.live() && s.pending.is_none()).then(|| Selection {
            closed,
            expected: s.count,
            live: self.live.clone(),
            latest: self.latest.clone(),
            requests: self.requests.clone(),
        })
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod synthetic;
