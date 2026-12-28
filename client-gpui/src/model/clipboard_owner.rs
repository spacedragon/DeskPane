//! Which session what the user copies on this computer goes to.
//!
//! Clipboard sync continues while the window of a session is in the
//! background. Several DeskPane processes can each have a session, and they
//! all see the same clipboard. A copy must not reach all their Hosts, and what
//! one Host copied must not reach another. So only one session uses the
//! clipboard. Each focus advances .order before permission is checked. A
//! view-only window blocks earlier waiters but leaves the current owner alone.
//!
//! The processes agree through files that belong to the clipboard, not to
//! their profiles. One has the random name of the current claim. No name is
//! ever used again, so that work from before another session had the clipboard
//! stays void after it came back. An eligible focus publishes its event ID
//! in .intent before updating .focus. Until those IDs agree no session can
//! start work, even if .focus is unavailable. Whoever takes the
//! clipboard, reads a copy to send it, or writes something of a Host holds the
//! lock meanwhile. In any doubt nobody owns the clipboard.
use std::{
    fs::{File, TryLockError},
    io::{self, ErrorKind, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};

/// How soon a session notices that it lost the clipboard. Nothing is read,
/// sent or written on the strength of an older look.
const FRESH: Duration = Duration::from_millis(100);
/// Others hold the lock only for moments. This runs on the UI thread.
const LOCK_LIMIT: Duration = Duration::from_millis(50);
/// Only expiry permits another attempt, so starts are at least a second apart.
const TAKE_LIMIT: Duration = Duration::from_secs(1);
const MAX_RETRIES: u8 = 2;
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// What a request and its polls are timed with. A test can stop it, so that
/// slow file access on a busy computer does not use up the limit.
#[derive(Clone, Copy, Debug, Default)]
struct Clock {
    #[cfg(test)]
    stopped: Option<Instant>,
}

impl Clock {
    fn now(self) -> Instant {
        #[cfg(test)]
        if let Some(at) = self.stopped {
            return at;
        }
        Instant::now()
    }

    fn since(self, at: Instant) -> Duration {
        self.now().saturating_duration_since(at)
    }
}

// Open without truncation. A path check alone cannot protect a later open,
// and even a regular file can be another name for an unrelated file.
#[cfg(unix)]
fn open_record(path: &Path, write: bool) -> io::Result<File> {
    use std::os::{fd::{AsRawFd, FromRawFd}, unix::{ffi::OsStrExt, fs::{MetadataExt, OpenOptionsExt}}};
    let denied = || io::Error::from(ErrorKind::PermissionDenied);
    let parent = path.parent().ok_or_else(denied)?;
    let name = std::ffi::CString::new(path.file_name().ok_or_else(denied)?.as_bytes())?;
    let dir = File::options().read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(parent)?;
    let meta = dir.metadata()?;
    // Existing profile directories can be readable, but only the user
    // may replace entries. New records and directories are private.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(denied());
    }
    let access = if write { libc::O_RDWR | libc::O_CREAT } else { libc::O_RDONLY };
    let flags = access | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: dir stays open, name is a single NUL-terminated component,
    // and a successful call gives us a new descriptor to own.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::c_int) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    verify_record(&file)?;
    Ok(file)
}

#[cfg(windows)]
fn open_record(path: &Path, write: bool) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows::Win32::Storage::FileSystem::*;
    // Pin the profile directory against replacement while opening the child.
    let dir = File::options().read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path.parent().ok_or(ErrorKind::PermissionDenied)?)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let file = File::options().read(true).write(write).create(write)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path)?;
    verify_record(&file)?;
    Ok(file)
}

fn verify_record(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    #[cfg(unix)]
    let safe = {
        use std::os::unix::fs::MetadataExt;
        meta.nlink() == 1 && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0
    };
    #[cfg(windows)]
    let safe = {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{Foundation::HANDLE, Storage::FileSystem::*};
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns the live handle and info is writable.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }?;
        info.nNumberOfLinks == 1 && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
    };
    if !meta.is_file() || !safe {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn read_record(path: &Path) -> io::Result<Vec<u8>> {
    read_open(&open_record(path, false)?)
}

/// A record that this process has locked. Closing it would not be enough to
/// unlock it: a process that is being started at this moment has a copy of it
/// until its own program runs, and the lock lasts as long as any copy.
#[derive(Debug)]
pub(crate) struct Locked(File);

#[cfg(test)]
pub(crate) fn hold_record(file: File) -> Locked {
    file.try_lock().unwrap();
    Locked(file)
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl std::ops::Deref for Locked {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl std::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

// On Windows an exclusive lock also denies reads through another handle.
// Only contention on the lock itself is retryable.
fn shared(file: &Path, extension: &str) -> Result<Locked, TryLockError> {
    let record = open_record(&file.with_extension(extension), false).map_err(TryLockError::Error)?;
    record.try_lock_shared()?;
    Ok(Locked(record))
}

fn read_open(file: &File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(37).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_claim(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match read_record(path) {
        Ok(name) => Ok(Some(name)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn replace_record(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    verify_record(file)?;
    file.set_len(0)?;
    file.write_all(bytes)
}

#[derive(Debug)]
pub struct Claim {
    file: PathBuf,
    id: uuid::Uuid,
    ended: AtomicBool,
    unreadable: AtomicBool,
}

/// Nobody else can take the clipboard while this exists. Do not ask for it
/// twice, even in the same process. It stays on its thread, so that nothing
/// slow, such as the network, is awaited with it.
#[derive(Debug)]
#[must_use]
pub struct Held {
    // Only for one nonblocking transport submission. Drop before the main lock.
    focus: Option<(Locked, Locked)>,
    lock: Locked,
    _stays_here: std::marker::PhantomData<*const ()>,
}

impl Claim {
    pub(crate) fn unreadable(&self) -> bool {
        self.unreadable.load(Ordering::Acquire)
    }

    fn matches(&self, name: &[u8], focus: &[u8]) -> bool {
        name == self.id.to_string().as_bytes() && focus.len() == 32 && focus.starts_with(self.id.as_bytes())
    }

    /// The claim is good at this moment, though it may end in the next.
    pub fn holds(&self) -> bool {
        self.verified_focus().is_ok()
    }

    fn failed(&self) -> Attempt {
        self.unreadable.store(true, Ordering::Release);
        self.ended.store(true, Ordering::Release);
        Attempt::Lost
    }

    // Lock order: clipboard (if needed), intent, focus. Never wait while
    // holding another lock. A transport writer keeps both shared handles
    // until its single nonblocking submission returns.
    fn verified_focus(&self) -> Result<(Locked, Locked), Attempt> {
        if self.ended.load(Ordering::Acquire) {
            return Err(Attempt::Lost);
        }
        let acquire = |extension| shared(&self.file, extension).map_err(|error| match error {
            TryLockError::WouldBlock => Attempt::Busy,
            TryLockError::Error(_) => self.failed(),
        });
        let intent = acquire("intent")?;
        let focus = acquire("focus")?;
        let Ok(event) = read_open(&intent) else { return Err(self.failed()) };
        if event.len() != 16 {
            return Err(self.failed());
        }
        match (read_record(&self.file), read_open(&focus)) {
            (Ok(name), Ok(bytes)) if name.len() == 36 && bytes.len() == 32 => {
                if bytes[16..] == event && self.matches(&name, &bytes) && !self.ended.load(Ordering::Acquire) {
                    return Ok((focus, intent));
                }
                self.ended.store(true, Ordering::Release);
                Err(Attempt::Lost)
            }
            _ => Err(self.failed()),
        }
    }

    /// Nothing if the claim ended, or if that cannot be told.
    pub fn hold(&self) -> Option<Held> {
        let mut held = self.checked(lock(&self.file, "lock")).held()?;
        // A board operation allows the next focus to register while it runs.
        held.focus = None;
        Some(held)
    }

    /// A single nonblocking write must also exclude focus registration.
    /// Take the locks in the same order as take(), never waiting for either.
    pub fn try_hold(&self) -> Attempt {
        self.checked(try_lock(&self.file, "lock"))
    }

    fn checked(&self, attempt: Attempt) -> Attempt {
        match attempt {
            Attempt::Held(mut held) => match self.verified_focus() {
                Ok(focus) => {
                    held.focus = Some(focus);
                    Attempt::Held(held)
                }
                Err(other) => other,
            },
            Attempt::Lost => self.failed(),
            Attempt::Busy => Attempt::Busy,
        }
    }

    fn take(
        file: &Path,
        turn: &Focus,
        pending: &mut Option<Request>,
        clock: Clock,
        first: bool,
        still_may_use: impl FnOnce() -> bool,
    ) -> Option<(Self, Held)> {
        // Input events can cause many checks in a single frame. Never wait
        // for a lock here, and space out polls after contention.
        let request = pending.as_mut()?;
        if request.poll_after.is_some_and(|at| clock.now() < at) {
            return None;
        }
        if !first {
            request.poll_after = Some(clock.now() + POLL_INTERVAL);
        }
        let held = try_lock(file, "lock").held()?;
        let intent = match shared(file, "intent") {
            Ok(intent) => intent,
            Err(TryLockError::WouldBlock) => return None,
            Err(_) => {
                *pending = None;
                return None;
            }
        };
        // Do not wait with the clipboard locked. Keep focus registration
        // and the check through the claim write mutually exclusive.
        let mut focus = match try_lock(file, "focus") {
            Attempt::Held(focus) => focus,
            Attempt::Busy => return None,
            Attempt::Lost => {
                *pending = None;
                return None;
            }
        };
        // A superseded or unverifiable request must never be retried.
        let mut request = pending.take()?;
        request.poll_after = None;
        let current = read_claim(file).ok()?;
        let latest = read_open(&focus.lock).ok()?;
        if !request.matches_focus(&latest)
            || current != request.before
            || !still_may_use()
        {
            return None;
        }
        let _order = turn.guard(file, &read_open(&intent).ok()?)?;
        if clock.since(request.at) >= TAKE_LIMIT {
            *pending = Some(request);
            return None;
        }
        if request.deferred || request.renewing {
            // The first successful retry completes registration only. The
            // next poll must still validate this event and take a new
            // baseline; never send a copy made during the gap.
            if request.renewing {
                request.id = uuid::Uuid::new_v4();
                request.renewing = false;
            }
            focus.lock.rewind().ok()?;
            replace_record(&mut focus.lock, &request.record()).ok()?;
            request.deferred = false;
            *pending = Some(request);
            return None;
        }
        let claim = Self { file: file.into(), id: request.id, ended: false.into(), unreadable: false.into() };
        // If this fails half way, nobody has the clipboard.
        let name = claim.id.to_string();
        replace_record(&mut open_record(file, true).ok()?, name.as_bytes()).ok()?;
        if clock.since(request.at) >= TAKE_LIMIT {
            request.before = Some(name.into_bytes());
            *pending = Some(request);
            return None;
        }
        Some((claim, held))
    }
}

#[derive(Debug)]
struct Request {
    at: Instant,
    event: uuid::Uuid,
    id: uuid::Uuid,
    before: Option<Vec<u8>>,
    deferred: bool,
    renewing: bool,
    poll_after: Option<Instant>,
}

#[derive(Debug)]
struct Focus {
    order: [u8; 24],
    intent: Vec<u8>,
    register_after: Option<Instant>,
}

impl Focus {
    fn start(file: &Path, acquire: fn(&Path, &str) -> Attempt) -> Option<Self> {
        let mut create = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
        create.recursive(true).create(file.parent()?).ok()?;
        let mut record = acquire(file, "order").held()?;
        let previous = read_open(&record.lock).ok()?;
        let number = match previous.len() {
            0 => 1,
            24 => u64::from_le_bytes(previous[..8].try_into().ok()?).checked_add(1)?,
            _ => return None,
        };
        // A recreated counter must never match an old window's ticket.
        let mut order = [0; 24];
        order[..8].copy_from_slice(&number.to_le_bytes());
        order[8..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        record.lock.rewind().ok()?;
        replace_record(&mut record.lock, &order).ok()?;
        drop(record);
        // Take the compatibility snapshot before checking eligibility.
        let intent = match shared(file, "intent") {
            Ok(intent) => read_open(&intent).ok()?,
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(TryLockError::WouldBlock) => read_open(&acquire(file, "intent").held()?.lock).ok()?,
            Err(_) => return None,
        };
        Some(Self { order, intent, register_after: None })
    }

    fn latest_order(&self, file: &Path) -> Option<Locked> {
        let order = shared(file, "order").ok()?;
        (read_open(&order).ok()? == self.order).then_some(order)
    }

    // Hold the order stable through publication. Older clients only write
    // .intent, so a change there must also invalidate our ticket.
    fn guard(&self, file: &Path, intent: &[u8]) -> Option<Locked> {
        self.latest_order(file).filter(|_| intent == self.intent)
    }
}

impl Request {
    // The first UUID authorizes a turn, the second identifies the event.
    fn record(&self) -> [u8; 32] {
        let mut record = [0; 32];
        record[..16].copy_from_slice(self.id.as_bytes());
        record[16..].copy_from_slice(self.event.as_bytes());
        record
    }

    fn matches_focus(&self, bytes: &[u8]) -> bool {
        if self.deferred { matches!(bytes.len(), 0 | 32) } else { bytes == self.record() }
    }

    fn register(
        file: &Path, clock: Clock, at: Instant, turn: &mut Focus, claim: Option<&Claim>,
        still_may_use: impl FnOnce() -> bool,
    ) -> Option<Self> {
        turn.register_after = None;
        let mut intent = match try_lock(file, "intent") {
            Attempt::Held(intent) => intent,
            Attempt::Busy => {
                // A send can hold the shared lock. Keep the original ticket
                // and snapshot until we can validate both under the lock.
                turn.latest_order(file)?;
                turn.register_after = Some(clock.now() + POLL_INTERVAL);
                return None;
            }
            Attempt::Lost => return None,
        };
        let current = read_open(&intent.lock).ok()?;
        if !still_may_use() {
            return None;
        }
        let _order = turn.guard(file, &current)?;
        let event = uuid::Uuid::from_slice(&turn.order[8..]).ok()?;
        if current != event.as_bytes() {
            intent.lock.rewind().ok()?;
            replace_record(&mut intent.lock, event.as_bytes()).ok()?;
            turn.intent = event.as_bytes().to_vec();
        }
        // A read error ends this request. The old turn stays invalid.
        let before = read_claim(file).ok()?;
        let mut request = Self {
            at, event, id: uuid::Uuid::new_v4(), before, deferred: true, renewing: false, poll_after: None,
        };
        // Even an expired check must fence off the old owner. The intent
        // alone never grants access. A new generation will finish the turn.
        if clock.since(at) >= TAKE_LIMIT {
            return Some(request);
        }
        let mut focus = match try_lock(file, "focus") {
            Attempt::Held(focus) => focus,
            Attempt::Busy => return Some(request),
            Attempt::Lost => return None,
        };
        let previous = read_open(&focus.lock).ok()?;
        if let Some(claim) = claim
            && !claim.ended.load(Ordering::Acquire)
            && request.before.as_ref().is_some_and(|name| claim.matches(name, &previous))
            && previous[16..] == current
        {
            verify_record(&focus.lock).ok()?;
            focus.lock.seek(io::SeekFrom::Start(16)).ok()?;
            focus.lock.write_all(event.as_bytes()).ok()?;
            return None;
        }
        request.deferred = false;
        focus.lock.rewind().ok()?;
        replace_record(&mut focus.lock, &request.record()).ok()?;
        Some(request)
    }
}

/// What `try_hold` found.
#[derive(Debug)]
pub enum Attempt {
    Held(Held),
    /// Someone else is at work. Ask again soon.
    Busy,
    /// The claim ended, or that cannot be told.
    Lost,
}

impl Attempt {
    fn held(self) -> Option<Held> {
        if let Self::Held(held) = self { Some(held) } else { None }
    }
}

fn try_lock(file: &Path, extension: &str) -> Attempt {
    let lock = open_record(&file.with_extension(extension), true);
    let Ok(lock) = lock else { return Attempt::Lost };
    match lock.try_lock() {
        Ok(()) => Attempt::Held(Held { focus: None, lock: Locked(lock), _stays_here: Default::default() }),
        Err(TryLockError::WouldBlock) => Attempt::Busy,
        Err(TryLockError::Error(_)) => Attempt::Lost,
    }
}

#[cfg(test)]
thread_local! {
    /// How often this thread has waited for a lock.
    static WAITS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn lock(file: &Path, extension: &str) -> Attempt {
    let began = Instant::now();
    loop {
        match try_lock(file, extension) {
            Attempt::Busy if began.elapsed() < LOCK_LIMIT => {
                #[cfg(test)]
                WAITS.set(WAITS.get() + 1);
                std::thread::sleep(Duration::from_millis(1));
            }
            result => return result,
        }
    }
}

#[derive(Debug)]
pub enum Turn {
    Ours,
    /// Ours from now on. Whatever is on the clipboard while `Held` exists was
    /// not copied for this session.
    Taken {
        held: Held,
        /// We had it before, and another session had it since.
        again: bool,
    },
    Theirs,
}

#[derive(Debug)]
pub struct ClipboardOwner {
    file: Option<PathBuf>,
    host: Option<String>,
    claim: Option<Arc<Claim>>,
    lost: bool,
    may_use: bool,
    focused: bool,
    turned: Option<Request>,
    focus: Option<Focus>,
    expired: Option<Request>,
    retries: u8,
    checked: Option<Instant>,
    clock: Clock,
}

impl ClipboardOwner {
    /// For the clipboard that this process uses.
    pub fn open_default() -> Self {
        // On a Mac this selects another pasteboard.
        let board = std::env::var("DESKPANE_PASTEBOARD").ok().filter(|_| cfg!(target_os = "macos"));
        let stand_in = cfg!(test) || cfg!(windows) && crate::platform::local_host::mock();
        let user = if stand_in { None } else { Some(crate::platform::user_dir()) };
        Self::new(place(crate::platform::profile_dir(), user, board.as_deref()))
    }

    /// Without a file this session never gets the clipboard.
    pub fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            host: None,
            claim: None,
            lost: false,
            may_use: false,
            focused: false,
            turned: None,
            focus: None,
            expired: None,
            retries: 0,
            checked: None,
            clock: Clock::default(),
        }
    }

    pub fn claim(&self) -> Option<&Arc<Claim>> {
        self.claim.as_ref()
    }

    /// Time stands still for this owner until `advance_to_next_poll`.
    #[cfg(test)]
    pub(crate) fn with_stopped_clock(mut self) -> Self {
        self.clock.stopped = Some(Instant::now());
        self
    }

    #[cfg(test)]
    pub(crate) fn advance_to_next_poll(&mut self) {
        *self.clock.stopped.as_mut().expect("the clock runs by itself") += POLL_INTERVAL;
    }

    /// A simulated window may poll only an outstanding, still eligible
    /// request. Turn::Theirs also covers denial and superseded focus.
    #[cfg(test)]
    pub(crate) fn pending_focus_ticket(&self) -> Option<[u8; 24]> {
        let focus = self.focus.as_ref()?;
        let pending = focus.register_after.is_some()
            || self.turned.as_ref().is_some_and(|request| self.clock.since(request.at) < TAKE_LIMIT);
        if !self.focused || !self.may_use || !pending || self.expired.is_some() || self.retries != 0 {
            return None;
        }
        let file = self.file.as_deref()?;
        let intent = shared(file, "intent").ok()?;
        focus.guard(file, &read_open(&intent).ok()?)?;
        Some(focus.order)
    }

    #[cfg(test)]
    pub(crate) fn diagnostics(&self) -> String {
        let state = match (&self.expired, &self.turned) {
            (Some(request), _) if request.deferred => "expired before focus registration".into(),
            (Some(_), _) => "expired after focus registration".into(),
            (_, Some(request)) => format!("pending {:?} deferred={}", self.clock.since(request.at), request.deferred),
            _ if self.focus.as_ref().is_some_and(|f| f.register_after.is_some()) => "waiting for intent".into(),
            _ if self.focused && self.focus.is_none() => "missing focus ticket".into(),
            _ if self.claim.is_some() => "claimed".into(),
            _ => "unclaimed".into(),
        };
        format!("{state} retries={}", self.retries)
    }

    /// Makes the next `check` look at the file.
    pub fn expire(&mut self) {
        self.checked = None;
    }

    /// Record the edge before any work that might stall on a grant or Host.
    pub(crate) fn window_focus(&mut self, focused: bool) {
        if self.focused == focused {
            return;
        }
        self.focused = focused;
        self.focus = if focused { self.file.as_deref().and_then(|file| Focus::start(file, lock)) } else { None };
        self.may_use = false;
        self.turned = None;
        self.expired = None;
        self.checked = None;
    }

    /// Only a new foreground press may replace a missed focus ticket.
    /// Never wait on the input path or supersede an existing ticket.
    pub(crate) fn on_input(&mut self) {
        if self.focused && self.focus.is_none() {
            self.focus = self.file.as_deref().and_then(|file| Focus::start(file, try_lock));
            self.may_use = false;
        } else {
            self.resume_expired();
        }
    }

    /// A local press or renewed permission can reopen an exhausted budget.
    /// The next check must still verify permission and the same focus event.
    pub(crate) fn resume_expired(&mut self) {
        if self.focused && self.may_use && self.retries == MAX_RETRIES
            && (self.expired.is_some() || self.turned.as_ref().is_some_and(|r| self.clock.since(r.at) >= TAKE_LIMIT))
        {
            self.retries = 0;
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_request(&mut self) {
        self.turned.as_mut().unwrap().at -= TAKE_LIMIT;
    }

    /// `may_use` tells whether this side and the Host both allow it. A session
    /// takes the clipboard only when the user turns to it, or when it gets
    /// permission while the user is there. Merely being in front is not
    /// enough, since the news that another window came forward can be late.
    pub fn check(&mut self, still_may_use: impl Fn() -> bool, host: Option<&str>, focused: bool) -> Turn {
        self.check_at(self.clock.now(), still_may_use, host, focused)
    }

    fn check_at(&mut self, at: Instant, still_may_use: impl Fn() -> bool, host: Option<&str>, focused: bool) -> Turn {
        let clock = self.clock;
        self.window_focus(focused);
        if self.host.as_deref() != host {
            // A Host change neither inherits ownership nor creates a focus.
            *self = Self {
                host: host.map(Into::into), focus: self.focus.take(), focused, clock, ..Self::new(self.file.take())
            };
        }
        let register = !self.may_use
            || self.focus.as_ref().and_then(|f| f.register_after).is_some_and(|due| at >= due);
        let mut may_use = still_may_use();
        if !(may_use && focused) {
            self.turned = None;
            self.expired = None;
        } else if register {
            self.retries = 0;
            self.turned = self.file.as_deref().and_then(|file| {
                Request::register(file, clock, at, self.focus.as_mut()?, self.claim.as_deref(), || {
                    may_use = still_may_use();
                    may_use
                })
            });
        } else if self.retries < MAX_RETRIES && let Some(mut request) = self.expired.take() {
            // Keep the old record for validation under the locks in take().
            // A retry never writes .intent or takes a new focus snapshot.
            self.retries += 1;
            request.at = at;
            request.renewing = true;
            request.poll_after = None;
            self.turned = Some(request);
        }
        let same = may_use == self.may_use;
        self.may_use = may_use;
        if !may_use {
            return Turn::Theirs;
        }
        let fresh = same && self.checked.is_some_and(|at| clock.since(at) < FRESH);
        if !fresh || self.claim.as_ref().is_some_and(|claim| claim.ended.load(Ordering::Acquire)) {
            self.checked = Some(clock.now());
            if let Some(claim) = &self.claim {
                match claim.verified_focus() {
                    Ok(_) => {}
                    Err(Attempt::Busy) => {
                        // Deny this check and revalidate on the next poll.
                        self.checked = None;
                        return Turn::Theirs;
                    }
                    Err(_) => {
                        self.claim = None;
                        self.lost = true;
                    }
                }
            }
        }
        if self.claim.is_some() {
            self.turned = None;
            self.expired = None;
            return Turn::Ours;
        }
        // Revalidate a renewed registration on the next poll, just like a
        // deferred registration. Only a fresh claim can start a new lease.
        if self.turned.as_ref().is_some_and(|request| clock.since(request.at) < TAKE_LIMIT)
            && let Some(file) = &self.file
            && let Some(turn) = &self.focus
            && let Some((claim, held)) = Claim::take(file, turn, &mut self.turned, clock, register, || {
                // Loss under the lock counts even if the next poll already
                // sees a new grant and the window never lost focus.
                self.may_use = still_may_use();
                self.may_use
            })
        {
            self.claim = Some(Arc::new(claim));
            return Turn::Taken { held, again: std::mem::take(&mut self.lost) };
        }
        if let Some(expired) = self.turned.take_if(|request| clock.since(request.at) >= TAKE_LIMIT) {
            self.expired = Some(expired);
        }
        Turn::Theirs
    }
}

/// All profiles share the clipboard of the user, if they use that one and not
/// a stand-in. Nothing if there is no folder for it.
fn place(profile: PathBuf, user: Option<Option<PathBuf>>, board: Option<&str>) -> Option<PathBuf> {
    let mut name = String::from("clipboard-owner");
    if let Some(board) = board.filter(|board| !board.is_empty()) {
        name.push('-');
        name.extend(board.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }));
    }
    Some(user.unwrap_or(Some(profile))?.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "ours", "taken", "again" or "theirs". Does not keep the lock.
    fn look(owner: &mut ClipboardOwner, may_use: bool, host: &str, focused: bool) -> &'static str {
        match owner.check(|| may_use, Some(host), focused) {
            Turn::Ours => "ours",
            Turn::Taken { again: false, .. } => "taken",
            Turn::Taken { again: true, .. } => "again",
            Turn::Theirs => "theirs",
        }
    }

    fn held(owner: &ClipboardOwner) -> bool {
        owner.claim().is_some_and(|claim| claim.hold().is_some())
    }

    fn two(file: &Path) -> (ClipboardOwner, ClipboardOwner) {
        (ClipboardOwner::new(Some(file.into())), ClipboardOwner::new(Some(file.into())))
    }

    #[test]
    fn the_session_that_the_user_turned_to_owns_the_clipboard() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        // The folder may not exist yet.
        let (mut a, mut b) = two(&dir.path().join("user/clipboard-owner"));
        assert_eq!(look(&mut a, true, "a", false), "theirs", "nobody has used it yet");
        assert_eq!(look(&mut a, true, "a", true), "taken");
        assert_eq!(look(&mut a, true, "a", false), "ours", "the user is in a local application");
        assert_eq!(look(&mut b, true, "b", false), "theirs");
        assert!(held(&a) && !held(&b));

        let old = a.claim().unwrap().clone();
        assert_eq!(look(&mut b, true, "b", true), "taken");
        // A has not looked again yet. It can do nothing all the same.
        assert!(!held(&a) && !old.holds());
        assert_eq!(look(&mut b, true, "b", false), "ours");
        assert_eq!(look(&mut a, true, "a", true), "again");
        assert!(held(&a) && !held(&b));
        assert!(!old.holds() && old.hold().is_none(), "work from before stays void");

        // Another Host does not inherit it, nor does this one get it back.
        assert_eq!(look(&mut a, true, "c", false), "theirs");
        assert_eq!(look(&mut a, true, "a", false), "theirs");
        assert_eq!(look(&mut a, true, "a", true), "taken");

        // Revocation after the final affirmative decision cannot undo work
        // already admitted. It cannot block the next eligible event either.
        let active = std::cell::Cell::new(true);
        let checks = std::cell::Cell::new(0);
        let grant = || {
            let allowed = active.get();
            if checks.replace(checks.get() + 1) == 2 {
                active.set(false);
            }
            allowed
        };
        assert_eq!(look(&mut b, false, "b", true), "theirs");
        let Turn::Taken { held: admitted, .. } = b.check(grant, Some("b"), true) else {
            panic!("the final decision was affirmative");
        };
        assert!(!active.get());
        drop(admitted);
        assert!(matches!(b.check(grant, Some("b"), true), Turn::Theirs));
        assert_eq!(look(&mut a, true, "a", false), "theirs");
        assert_eq!(look(&mut a, true, "a", true), "again");
        assert!(held(&a) && !held(&b));
    }

    #[test]
    fn an_expired_grant_check_recovers_without_refocusing() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let (mut a, mut b) = two(&dir.path().join("clipboard-owner"));
        assert_eq!(look(&mut a, true, "a", true), "taken");
        let old = a.claim().unwrap().clone();
        let first = std::cell::Cell::new(true);
        let delayed = || {
            if first.replace(false) {
                std::thread::sleep(Duration::from_millis(1075));
            }
            true
        };
        assert!(matches!(b.check(delayed, Some("b"), true), Turn::Theirs));
        assert!(!held(&a) && !held(&b), "only the intent was published");

        let began = Instant::now();
        while look(&mut b, true, "b", true) == "theirs" {
            assert!(began.elapsed() < Duration::from_secs(2), "still waiting for ownership");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(held(&b) && !old.holds());
    }

    #[test]
    fn late_registration_with_immediate_blur() {
        late_registration(true);
    }

    #[test]
    fn late_registration_with_delayed_blur() {
        late_registration(false);
    }

    fn late_registration(immediate: bool) {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let (mut a, mut b) = two(&dir.path().join("clipboard-owner"));
        assert_eq!(look(&mut a, true, "a", true), "taken");
        assert_eq!(look(&mut a, true, "a", false), "ours");
        // Both first permission checks are in flight. B started first and
        // finishes first, after A has already regained focus.
        let (started, wait) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let background = &mut b;
            scope.spawn(move || {
                let first = std::cell::Cell::new(true);
                background.check_at(Instant::now() - TAKE_LIMIT, || {
                    if first.replace(false) {
                        started.send(()).unwrap();
                        paused.recv().unwrap();
                    }
                    true
                }, Some("b"), true);
                if immediate {
                    look(background, true, "b", false);
                }
                finished.send(()).unwrap();
            });
            wait.recv().unwrap();
            let first = std::cell::Cell::new(true);
            a.check(|| {
                if first.replace(false) {
                    resume.send(()).unwrap();
                    done.recv().unwrap();
                }
                true
            }, Some("a"), true);
        });
        if !immediate {
            look(&mut b, true, "b", true);
            look(&mut b, true, "b", true);
            look(&mut b, true, "b", false);
        }
        for _ in 0..50 {
            a.expire();
            look(&mut a, true, "a", true);
        }
        assert_eq!((can_send(&a), can_send(&b)), (true, false));
    }

    fn can_send(owner: &ClipboardOwner) -> bool {
        owner.claim().is_some_and(|claim| matches!(claim.try_hold(), Attempt::Held(_)))
    }

    #[test]
    fn a_send_delays_but_does_not_drop_first_registration() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clipboard-owner");
        let (mut a, mut b) = two(&file);
        assert_eq!(look(&mut a, true, "a", true), "taken");
        assert_eq!(look(&mut a, true, "a", false), "ours");
        let sending = a.claim().unwrap().try_hold().held().unwrap();
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        let order = read_record(&file.with_extension("order")).unwrap();
        std::thread::sleep(Duration::from_millis(8));
        drop(sending);
        std::thread::sleep(POLL_INTERVAL);
        assert_eq!(look(&mut b, true, "b", true), "taken");
        assert_eq!(read_record(&file.with_extension("order")).unwrap(), order);
        assert_eq!((can_send(&a), can_send(&b)), (false, true));
    }

    #[test]
    fn only_foreground_input_can_recover_a_missed_focus_ticket() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clipboard-owner");
        let (mut a, mut b) = two(&file);
        let mut background = ClipboardOwner::new(Some(file.clone()));
        assert_eq!(look(&mut a, true, "a", true), "taken");
        let order = read_record(&file.with_extension("order")).unwrap();
        let busy = lock(&file, "order").held().unwrap();
        background.window_focus(true);
        background.window_focus(false);
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert!(b.focus.is_none());
        drop(busy);

        background.on_input();
        assert_eq!(look(&mut background, true, "background", false), "theirs");
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert_eq!(look(&mut b, false, "b", true), "theirs");
        b.resume_expired(); // grant renewal alone must not take a ticket
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert_eq!(read_record(&file.with_extension("order")).unwrap(), order);
        assert!(can_send(&a) && !can_send(&background));

        b.on_input();
        assert_eq!(look(&mut b, true, "b", true), "taken");
        assert!(can_send(&b) && !can_send(&a) && !can_send(&background));
    }

    #[test]
    fn input_recovery_does_not_wait_for_the_lock() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let (mut a, mut b) = two(&dir.path().join("clipboard-owner"));
        assert_eq!(look(&mut a, true, "a", true), "taken");
        let busy = a.claim().unwrap().hold().unwrap();
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        for _ in 0..=MAX_RETRIES {
            b.expire_request();
            look(&mut b, true, "b", true);
            look(&mut b, true, "b", true);
        }
        b.on_input();
        let waits = WAITS.get();
        for _ in 0..100 {
            assert_eq!(look(&mut b, true, "b", true), "theirs");
        }
        // Not a matter of time: a busy computer is slow without any lock.
        assert_eq!(WAITS.get(), waits);
        drop(busy);
        let start = Instant::now();
        while !can_send(&b) {
            assert!(start.elapsed() < TAKE_LIMIT);
            look(&mut b, true, "b", true);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_retry_cannot_supersede_a_focus_already_checking_permission() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        for before_registration in [false, true] {
            interleaved_focus(before_registration, false);
            interleaved_focus(before_registration, true);
        }
    }

    fn interleaved_focus(before_registration: bool, third: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (mut a, mut b) = two(&dir.path().join("clipboard-owner"));
        assert_eq!(look(&mut a, true, "a", true), "taken");
        assert_eq!(look(&mut a, true, "a", false), "ours");
        if before_registration {
            let expired = Instant::now() - TAKE_LIMIT;
            assert!(matches!(b.check_at(expired, || true, Some("b"), true), Turn::Theirs));
        } else {
            let busy = a.claim().unwrap().hold().unwrap();
            assert_eq!(look(&mut b, true, "b", true), "theirs");
            b.expire_request();
            drop(busy);
            assert_eq!(look(&mut b, true, "b", true), "theirs");
        }
        assert!(!held(&a) && !held(&b));

        let mut c = ClipboardOwner::new(a.file.clone());
        let (observed, wait) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (foreground, host) = if third { (&mut c, "c") } else { (&mut a, "a") };
            scope.spawn(move || {
                let first = std::cell::Cell::new(true);
                foreground.check(|| {
                    if first.replace(false) {
                        observed.send(()).unwrap();
                        paused.recv().unwrap();
                    }
                    true
                }, Some(host), true);
            });
            // A or C has focus but B has not heard about the blur yet.
            wait.recv().unwrap();
            look(&mut b, true, "b", true);
            look(&mut b, true, "b", true);
            look(&mut b, true, "b", false);
            let background_owned = held(&b);
            resume.send(()).unwrap();
            assert!(!background_owned, "the new focus already blocks B's retry");
        });
        let (foreground, host) = if third { (&mut c, "c") } else { (&mut a, "a") };
        for _ in 0..50 {
            foreground.expire();
            look(foreground, true, host, true);
        }
        assert_eq!((can_send(&a), can_send(&b), can_send(&c)), (!third, false, third));
    }

    #[test]
    fn view_only_focus_preserves_the_owner_but_blocks_earlier_waiters() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let (mut a, mut b) = two(&dir.path().join("clipboard-owner"));
        let mut c = ClipboardOwner::new(a.file.clone());
        assert_eq!(look(&mut a, true, "a", true), "taken");
        b.window_focus(true); // paused before checking permission
        assert_eq!(look(&mut c, false, "c", true), "theirs");
        for allowed in [true, false, true] {
            assert_eq!(look(&mut b, allowed, "b", true), "theirs");
            assert!(can_send(&a));
        }
        assert_eq!(look(&mut c, true, "c", true), "taken");
        assert!(!can_send(&a) && can_send(&c));

        // Even if the send is still in progress, a newer view-only focus
        // ends the earlier registration wait.
        let sending = c.claim().unwrap().try_hold().held().unwrap();
        b.window_focus(false);
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        let due = b.focus.as_ref().unwrap().register_after.unwrap();
        c.window_focus(false);
        assert_eq!(look(&mut c, false, "c", true), "theirs");
        assert!(matches!(b.check_at(due, || true, Some("b"), true), Turn::Theirs));
        assert!(b.focus.as_ref().unwrap().register_after.is_none());
        drop(sending);
        assert!(can_send(&c) && !can_send(&b));

        b.window_focus(false);
        b.check_at(Instant::now() - TAKE_LIMIT, || true, Some("b"), true);
        c.window_focus(false);
        look(&mut c, false, "c", true);
        for _ in 0..3 {
            b.resume_expired();
            assert_eq!(look(&mut b, true, "b", true), "theirs");
        }
        assert!(!can_send(&b));
    }

    #[test]
    fn older_clients_can_transfer_ownership_without_writing_order() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clipboard-owner");
        let (mut a, mut b) = two(&file);
        assert_eq!(look(&mut a, true, "a", true), "taken");
        let old = a.claim().unwrap().clone();
        // An older client uses one UUID for both halves and never touches
        // .order. Publish after B's focus but before its first grant.
        b.window_focus(true);
        let order = read_record(&file.with_extension("order")).unwrap();
        let id = uuid::Uuid::new_v4();
        let legacy = Claim { file: file.clone(), id, ended: false.into(), unreadable: false.into() };
        std::fs::write(file.with_extension("intent"), id.as_bytes()).unwrap();
        std::fs::write(file.with_extension("focus"), id.as_bytes().repeat(2)).unwrap();
        std::fs::write(&file, id.to_string()).unwrap();
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert_eq!(read_record(&file.with_extension("order")).unwrap(), order);
        assert!(!old.holds() && legacy.holds());
        assert_eq!(look(&mut b, true, "b", false), "theirs");
        assert_eq!(look(&mut b, true, "b", true), "taken");
        assert!(!legacy.holds() && can_send(&b));
    }

    #[test]
    fn randomized_focus_and_grant_interleavings() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let mut seed = 0x65ab_cdef_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize
        };
        for count in 2..=4 {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("clipboard-owner");
            let mut windows: Vec<_> = (0..count).map(|_| ClipboardOwner::new(Some(file.clone()))).collect();
            let mut focused = vec![false; count];
            let mut allowed = vec![true; count];
            let (mut latest, mut owner) = (None, None);
            for step in 0..400 {
                let i = next() % count;
                let window = &mut windows[i];
                let action = next() % 9;
                match action {
                    0 | 1 | 8 => {
                        // Delay blur notifications to all the other windows.
                        window.window_focus(false);
                        window.window_focus(true);
                        focused[i] = true;
                        latest = Some(i);
                    }
                    2 => focused[i] = false,
                    3 => allowed[i] = false,
                    4 => allowed[i] = true,
                    5 if window.turned.is_some() => window.expire_request(),
                    6 => window.on_input(),
                    _ => {}
                }
                // Pause one kind of focus before permission. Another can
                // finish its check late, followed by arbitrary other polls.
                if action != 0 {
                    // Contend after the focus snapshot, during registration.
                    let _busy = (action == 8).then(|| try_lock(&file, "intent").held().unwrap());
                    let at = if action == 5 { Instant::now() - TAKE_LIMIT } else { Instant::now() };
                    if let Turn::Taken { .. } = window.check_at(at, || allowed[i], Some("host"), focused[i]) {
                        assert!(allowed[i] && focused[i] && latest == Some(i), "{count}/{step}");
                        owner = Some(i);
                    }
                }
                for (j, w) in windows.iter().enumerate() {
                    if can_send(w) {
                        assert_eq!(owner, Some(j), "{count}/{step}");
                    }
                }
            }
        }
    }

    #[test]
    fn an_expired_request_can_only_renew_its_own_event() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        for change in ["none", "newer", "blur", "revoked", "exhausted", "superseded"] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("clipboard-owner");
            let (mut a, mut b) = two(&file);
            assert_eq!(look(&mut a, true, "a", true), "taken");
            let old = a.claim().unwrap().clone();
            let busy = old.hold().unwrap();
            assert_eq!(look(&mut b, true, "b", true), "theirs");
            let expired = b.turned.as_mut().unwrap();
            expired.at -= TAKE_LIMIT;
            let id = expired.id;
            drop(busy);
            assert_eq!(look(&mut b, true, "b", true), "theirs");
            assert!(!old.holds() && !held(&b));

            let mut c = ClipboardOwner::new(Some(file));
            if change == "newer" {
                assert_eq!(look(&mut c, true, "c", true), "taken");
            }
            if matches!(change, "exhausted" | "superseded") {
                for _ in 0..MAX_RETRIES {
                    assert_eq!(look(&mut b, true, "b", true), "theirs");
                    b.expire_request();
                    assert_eq!(look(&mut b, true, "b", true), "theirs");
                }
            }
            for _ in 0..4 {
                look(&mut b, change != "revoked", "b", change != "blur");
            }
            assert_eq!(held(&b), change == "none", "{change}");
            assert_eq!(held(&c), change == "newer", "{change}");
            if change == "none" {
                assert_ne!(b.claim().unwrap().id, id);
            }
            if change == "superseded" {
                assert_eq!(look(&mut c, true, "c", true), "taken");
                b.resume_expired();
                for allowed in [true, true, false, true, true] {
                    assert_eq!(look(&mut b, allowed, "b", true), "theirs");
                }
                assert!(held(&c));
            }
            if change == "exhausted" {
                b.resume_expired();
                assert_eq!(look(&mut b, true, "b", true), "theirs");
                assert_eq!(look(&mut b, true, "b", true), "taken");
            }
            assert!(!old.holds());
        }
    }

    #[test]
    fn being_in_front_is_not_enough() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let (mut a, mut b) = two(&dir.path().join("clipboard-owner"));
        look(&mut a, true, "a", true);
        look(&mut b, true, "b", true);
        // A has not heard yet that B is in front.
        for _ in 0..3 {
            a.expire();
            assert_eq!(look(&mut a, true, "a", true), "theirs");
        }
        assert!(held(&b));

        // Only looking on, and then permission while the user is there.
        assert_eq!(look(&mut a, false, "a", false), "theirs");
        assert_eq!(look(&mut a, false, "a", true), "theirs");
        assert!(held(&b));
        assert_eq!(look(&mut a, true, "a", true), "again");
        assert!(held(&a));

        // A to B to A while A is busy. The operation underway may finish,
        // but even A needs a fresh claim before starting another.
        let old = a.claim().unwrap().clone();
        let busy = a.claim().unwrap().hold().unwrap();
        assert_eq!(look(&mut a, true, "a", false), "ours");
        assert_eq!(look(&mut b, true, "b", false), "theirs");
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert_eq!(look(&mut a, true, "a", true), "theirs");
        drop(busy);
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert_eq!(look(&mut a, true, "a", true), "again");
        assert!(held(&a) && !old.holds());

        // Losing permission for a while gives nothing away.
        assert_eq!(look(&mut a, true, "a", false), "ours");
        assert_eq!(look(&mut a, false, "a", false), "theirs");
        assert_eq!(look(&mut a, true, "a", false), "ours");
        // Unless another session takes the clipboard meanwhile.
        assert_eq!(look(&mut a, false, "a", false), "theirs");
        look(&mut b, true, "b", false);
        assert_eq!(look(&mut b, true, "b", true), "again");
        assert_eq!(look(&mut a, true, "a", false), "theirs");
    }

    #[test]
    fn nobody_takes_over_in_the_middle_of_something() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clipboard-owner");
        let (mut a, mut b) = two(&file);
        look(&mut a, true, "a", true);
        let busy = a.claim().unwrap().hold().unwrap();
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert_eq!(read_record(&file).unwrap(), a.claim().unwrap().id.to_string().as_bytes());
        assert!(!a.claim().unwrap().holds());
        drop(busy);
        assert_eq!(look(&mut b, true, "b", true), "taken", "it tries again");

        // Without a readable owner nobody has the clipboard.
        std::fs::remove_file(&file).unwrap();
        assert!(!held(&b));
        std::fs::create_dir(&file).unwrap();
        let focus = file.with_extension("focus");
        let previous = read_record(&focus).unwrap();
        a.expire();
        look(&mut a, true, "a", false);
        assert_eq!(look(&mut a, true, "a", true), "theirs", "it cannot be claimed");
        std::fs::remove_dir(&file).unwrap();
        assert_eq!(look(&mut a, true, "a", true), "theirs", "read failure was not absence");
        assert_eq!(read_record(&focus).unwrap(), previous, "no publication on a failed read");
        assert_eq!(look(&mut a, true, "a", false), "theirs");
        assert_eq!(look(&mut a, true, "a", true), "again");
        assert_eq!(look(&mut ClipboardOwner::new(None), true, "a", true), "theirs");

        // Failure to record a focus cannot turn a later poll into a request.
        std::fs::remove_file(&focus).unwrap();
        std::fs::create_dir(&focus).unwrap();
        assert_eq!(look(&mut b, true, "b", false), "theirs");
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        std::fs::remove_dir(&focus).unwrap();
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert!(!held(&a));
        assert_eq!(look(&mut a, true, "a", false), "theirs");
        assert_eq!(look(&mut a, true, "a", true), "again");

        // Nor can a waiter rely on a partially written focus record.
        let busy = a.claim().unwrap().hold().unwrap();
        assert_eq!(look(&mut b, true, "b", false), "theirs");
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        let previous = std::fs::read(&focus).unwrap();
        std::fs::write(&focus, b"short").unwrap();
        drop(busy);
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        std::fs::write(&focus, previous).unwrap();
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert!(!held(&a));

        // A broken lock, unlike contention, permanently ends the claim.
        assert_eq!(look(&mut b, true, "b", false), "theirs");
        assert_eq!(look(&mut b, true, "b", true), "again");
        let lock = file.with_extension("lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert!(!held(&b));
        std::fs::remove_dir(&lock).unwrap();
        assert!(!held(&b));
    }

    #[test]
    fn a_session_that_waited_for_the_lock_does_not_take_back_a_newer_claim() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        // A real open error occurs before the pending request is taken.
        // Only a still-current request can proceed when the lock recovers.
        for change in ["none", "revoked", "owner", "focus", "host", "expired"] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("clipboard-owner");
            let lock = file.with_extension("lock");
            let focus = file.with_extension("focus");
            let (mut a, mut b) = two(&file);
            assert_eq!(look(&mut b, true, "b", true), "taken");
            std::fs::remove_file(&lock).unwrap();
            std::fs::create_dir(&lock).unwrap();
            assert!(matches!(try_lock(&file, "lock"), Attempt::Lost));
            assert_eq!(look(&mut a, true, "a", true), "theirs");
            let request = a.turned.as_ref().unwrap().record();
            assert_eq!(read_record(&focus).unwrap(), request);
            match change {
                "revoked" => {
                    assert_eq!(look(&mut a, false, "a", true), "theirs");
                    assert!(a.turned.is_none());
                }
                "owner" => std::fs::write(&file, uuid::Uuid::new_v4().to_string()).unwrap(),
                "focus" => {
                    let mut c = ClipboardOwner::new(Some(file.clone()));
                    assert_eq!(look(&mut c, true, "c", true), "theirs");
                    assert_ne!(read_record(&focus).unwrap(), request);
                }
                "expired" => a.turned.as_mut().unwrap().at -= TAKE_LIMIT,
                _ => {}
            }
            std::fs::remove_dir(&lock).unwrap();
            let host = if change == "host" { "another" } else { "a" };
            let answer = look(&mut a, true, host, true);
            match change {
                "none" => {
                    assert_eq!(answer, "taken");
                    assert_eq!(read_record(&focus).unwrap(), request);
                    assert!(held(&a));
                }
                "revoked" | "host" => {
                    assert_eq!(answer, "taken");
                    assert_ne!(read_record(&focus).unwrap(), request, "requires a new registration");
                    assert!(held(&a));
                }
                _ => {
                    assert_eq!(answer, "theirs", "{change}");
                    assert!(!held(&a));
                }
            }
        }

        // The earlier event is still checking permission when the next
        // session registers. Finishing the earlier check last changes nothing.
        let dir = tempfile::tempdir().unwrap();
        let (mut a, b) = two(&dir.path().join("clipboard-owner"));
        let mut c = ClipboardOwner::new(a.file.clone());
        assert_eq!(look(&mut c, true, "c", true), "taken");
        let busy = c.claim().unwrap().hold().unwrap();
        let b = std::cell::RefCell::new(b);
        let delayed = || {
            assert_eq!(look(&mut b.borrow_mut(), true, "b", true), "theirs");
            true
        };
        assert!(matches!(a.check(delayed, Some("a"), true), Turn::Theirs));
        drop(busy);
        assert_eq!(look(&mut a, true, "a", true), "theirs");
        let mut b = b.into_inner();
        b.turned.as_mut().unwrap().poll_after = None; // next polling interval
        assert_eq!(look(&mut b, true, "b", true), "taken");

        // A failed verification consumes a pending request. Restoring the
        // exact same bytes does not provide a new focus or grant.
        let file = dir.path().join("clipboard-owner");
        let saved = dir.path().join("saved");
        let busy = lock(&file, "lock").held().unwrap();
        assert_eq!(look(&mut a, true, "a", false), "theirs");
        assert_eq!(look(&mut a, true, "a", true), "theirs");
        drop(busy);
        std::fs::rename(&file, &saved).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(look(&mut a, true, "a", true), "theirs");
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&saved, &file).unwrap();
        assert_eq!(look(&mut a, true, "a", true), "theirs", "no retry after a read error");

        for newer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("clipboard-owner");
            let (mut a, mut b) = two(&file);
            let mut c = ClipboardOwner::new(Some(file.clone()));
            look(&mut c, true, "c", true);
            // The user turns to A while C is at work, and then to B. That A is
            // no longer in front is news that A does not have yet.
            let busy = c.claim().unwrap().hold().unwrap();
            assert_eq!(look(&mut a, true, "a", true), "theirs");
            drop(busy);
            if newer {
                assert_eq!(look(&mut b, true, "b", true), "taken");
            }
            let expected = if newer { "theirs" } else { "taken" };
            assert_eq!(look(&mut a, true, "a", true), expected, "newer={newer}");
            assert_eq!(held(&b), newer);
            // The user really comes back.
            look(&mut a, true, "a", false);
            assert_ne!(look(&mut a, true, "a", true), "theirs");
        }
    }

    #[test]
    fn permission_that_ends_while_waiting_for_the_lock_takes_nothing() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let (mut a, mut b) = two(&dir.path().join("clipboard-owner"));
        look(&mut b, true, "b", true);
        let asked = std::cell::Cell::new(0);
        let ends = || asked.replace(asked.get() + 1) == 0;
        assert!(matches!(a.check(ends, Some("a"), true), Turn::Theirs));
        assert_eq!(asked.get(), 2, "it checks permission before registering");
        assert!(held(&b) && a.claim().is_none());

        // No publication is possible while the intent lock itself is stuck.
        // The existing owner cannot observe an event that left no trace.
        let stuck = lock(b.file.as_ref().unwrap(), "intent").held().unwrap();
        let first = Instant::now();
        assert_eq!(look(&mut a, true, "a", true), "theirs");
        drop(stuck);
        assert!(matches!(a.check_at(first, || true, Some("a"), true), Turn::Theirs));
        assert!(held(&b));

        assert_eq!(look(&mut a, false, "a", true), "theirs");
        asked.set(0);
        let ends = || asked.replace(asked.get() + 1) < 2;
        assert!(matches!(a.check(ends, Some("a"), true), Turn::Theirs));
        assert_eq!(asked.get(), 3, "it checks permission again under the clipboard lock");
        assert!(!held(&b) && a.claim().is_none());
        assert!(a.turned.is_none(), "the revoked request cannot retry");
        assert_eq!(a.pending_focus_ticket(), None);
        let focus = dir.path().join("clipboard-owner.focus");
        let revoked = read_record(&focus).unwrap();
        assert!(!ends(), "the old grant stays dead");
        // Only now does a new grant arrive. No blur or intermediate poll.
        let new_grant = std::cell::Cell::new(true);
        assert!(matches!(a.check(|| new_grant.get(), Some("a"), true), Turn::Taken { .. }));
        assert_ne!(read_record(&focus).unwrap(), revoked, "a new registration is required");
        assert!(held(&a));

        // Even after the latest request expires or loses permission, an
        // earlier one cannot take its place. A new grant is a new event.
        for revoked in [false, true] {
            let (mut b, mut c) = two(&dir.path().join("clipboard-owner"));
            assert_eq!(look(&mut b, true, "b", true), "taken");
            let busy = b.claim().unwrap().hold().unwrap();
            assert_eq!(look(&mut a, true, "a", false), "theirs");
            assert_eq!(look(&mut a, true, "a", true), "theirs");
            assert_eq!(look(&mut c, false, "c", true), "theirs");
            assert_eq!(look(&mut c, true, "c", true), "theirs");
            if revoked {
                assert_eq!(look(&mut c, false, "c", true), "theirs");
            } else {
                c.turned.as_mut().unwrap().at -= TAKE_LIMIT;
            }
            drop(busy);
            assert_eq!(look(&mut a, true, "a", true), "theirs");
            assert_eq!(look(&mut c, !revoked, "c", true), "theirs");
            assert!(!held(&b), "expiry or revocation cannot revive a previous turn");
            if revoked {
                assert_eq!(look(&mut c, true, "c", true), "taken");
                assert!(!held(&b));
            }
        }
    }

    #[test]
    fn busy_focus_preserves_the_claim() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clipboard-owner");
        let (mut a, mut b) = two(&file);
        assert_eq!(look(&mut a, true, "a", true), "taken");
        let claim = a.claim().unwrap().clone();
        for record in ["focus", "intent"] {
            let busy = try_lock(&file, record).held().unwrap();
            assert!(!claim.holds());
            assert!(claim.hold().is_none());
            assert!(matches!(claim.try_hold(), Attempt::Busy));
            a.expire();
            assert_eq!(look(&mut a, true, "a", true), "theirs");
            assert_eq!(look(&mut a, true, "a", true), "theirs");
            assert!(!claim.unreadable());
            drop(busy);
            assert_eq!(look(&mut a, true, "a", true), "ours");
            assert!(Arc::ptr_eq(&claim, a.claim().unwrap()));
            assert!(claim.holds() && claim.hold().is_some());
            assert!(matches!(claim.try_hold(), Attempt::Held(_)));
        }

        // Neither record can change during a single transport submission.
        let Attempt::Held(write) = claim.try_hold() else { panic!("no claim") };
        for record in ["focus", "intent"] {
            assert!(matches!(try_lock(&file, record), Attempt::Busy));
        }
        drop(write);

        let busy = try_lock(&file, "focus").held().unwrap();
        let before = read_record(&file.with_extension("intent")).unwrap();
        assert_eq!(look(&mut b, false, "b", true), "theirs");
        assert_eq!(read_record(&file.with_extension("intent")).unwrap(), before);
        drop(busy);
        assert!(held(&a));

        assert_eq!(look(&mut b, true, "b", true), "taken");
        assert!(matches!(claim.try_hold(), Attempt::Lost));
        assert!(!claim.unreadable());
        assert_eq!(look(&mut a, true, "a", false), "theirs");
        assert_eq!(look(&mut a, true, "a", true), "again");
        assert!(!claim.holds());
    }

    /// A process that is being started has copies of all open files until its
    /// own program runs. Such a copy shares the lock with the original.
    #[test]
    fn a_lock_ends_with_its_owner_and_not_with_a_starting_process() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clipboard-owner");
        let (mut a, _) = two(&file);
        assert_eq!(look(&mut a, true, "a", true), "taken");
        let claim = a.claim().unwrap().clone();

        let Attempt::Held(write) = claim.try_hold() else { panic!("no claim") };
        let (focus, intent) = write.focus.as_ref().unwrap();
        let copies = [&write.lock, focus, intent].map(|record| record.try_clone().unwrap());
        for record in ["lock", "focus", "intent"] {
            assert!(matches!(try_lock(&file, record), Attempt::Busy), "{record}");
        }
        drop(write);
        for record in ["lock", "focus", "intent"] {
            assert!(matches!(try_lock(&file, record), Attempt::Held(_)), "{record}");
        }
        assert!(claim.holds() && claim.hold().is_some());
        drop(copies);
    }

    #[test]
    fn a_delayed_focus_cannot_replace_a_newer_event() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clipboard-owner");
        let (mut a, mut b) = two(&file);
        let mut c = ClipboardOwner::new(Some(file.clone()));
        assert_eq!(look(&mut a, true, "a", true), "taken");
        let busy = try_lock(&file, "focus").held().unwrap();
        assert!(matches!(shared(&file, "focus"), Err(TryLockError::WouldBlock)));
        let prior = read_record(&file.with_extension("intent")).unwrap();
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert_ne!(read_record(&file.with_extension("intent")).unwrap(), prior);
        assert!(b.pending_focus_ticket().is_some());
        drop(busy);
        assert!(!held(&a));
        assert_eq!(look(&mut c, true, "c", true), "taken");
        assert_eq!(b.pending_focus_ticket(), None);
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        assert!(held(&c));

        // Once registered, the request can retry against the same record.
        let main = c.claim().unwrap().hold().unwrap();
        assert_eq!(look(&mut b, true, "b", false), "theirs");
        assert_eq!(b.pending_focus_ticket(), None);
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        drop(main);
        let busy = try_lock(&file, "focus").held().unwrap();
        assert_eq!(look(&mut b, true, "b", true), "theirs");
        drop(busy);
        b.turned.as_mut().unwrap().poll_after = None; // next polling interval
        assert_eq!(look(&mut b, true, "b", true), "taken");
        assert!(held(&b));

        // B and its successor can both arrive before anyone can read focus.
        // An expired or cancelled event must never bring A's old claim back.
        for change in ["none", "return", "third", "late", "blur", "revoke", "expire", "host"] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("clipboard-owner");
            let (mut a, mut b) = two(&file);
            let mut c = ClipboardOwner::new(Some(file.clone()));
            assert_eq!(look(&mut a, true, "a", true), "taken");
            let old = a.claim().unwrap().clone();
            assert_eq!(look(&mut a, true, "a", false), "ours");
            let busy = try_lock(&file, "focus").held().unwrap();
            assert_eq!(look(&mut b, true, "b", true), "theirs");
            let event = b.turned.as_ref().unwrap().id;
            match change {
                "return" => assert_eq!(look(&mut a, true, "a", true), "theirs"),
                "third" => assert_eq!(look(&mut c, true, "c", true), "theirs"),
                "blur" => assert_eq!(look(&mut b, true, "b", false), "theirs"),
                "revoke" => assert_eq!(look(&mut b, false, "b", true), "theirs"),
                "expire" => b.turned.as_mut().unwrap().at -= TAKE_LIMIT,
                "host" => assert_eq!(look(&mut b, true, "other", false), "theirs"),
                _ => {}
            }
            assert_eq!(b.pending_focus_ticket().is_some(), matches!(change, "none" | "late"), "{change}");
            drop(busy);
            assert!(matches!(old.try_hold(), Attempt::Lost));
            assert!(old.hold().is_none());
            let host = if change == "host" { "other" } else { "b" };
            let retry = |b: &mut ClipboardOwner| {
                look(b, change != "revoke", host, !matches!(change, "blur" | "host"))
            };
            assert_eq!(retry(&mut b), "theirs");
            if change == "expire" {
                assert_eq!(b.pending_focus_ticket(), None);
            }
            if change == "late" {
                // C registers between B's deferred registration and takeover.
                assert_eq!(look(&mut c, true, "c", true), "taken");
            }
            if change == "none" {
                assert_eq!(retry(&mut b), "taken");
                assert_eq!(b.claim().unwrap().id, event);
            } else {
                assert_eq!(retry(&mut b), "theirs");
                assert!(!held(&b));
            }
            if change == "return" || change == "third" {
                let (winner, host, result) = if change == "return" {
                    (&mut a, "a", "again")
                } else {
                    (&mut c, "c", "taken")
                };
                assert_eq!(look(winner, true, host, true), "theirs");
                assert_eq!(look(winner, true, host, true), result);
                assert_eq!(retry(&mut b), "theirs");
                assert!(held(winner));
            }
            if change == "late" {
                assert!(held(&c));
            }
            assert!(!old.holds());
        }
    }

    #[test]
    fn each_board_has_its_own_owner() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        #[cfg(unix)]
        reject_linked_records();
        let place = |profile: &str, user: Option<&str>, board| {
            place(profile.into(), Some(user.map(Into::into)), board)
        };
        assert_eq!(place("a", Some("user"), None), place("b", Some("user"), Some("")));
        assert_ne!(place("a", Some("user"), None), place("a", Some("user"), Some("com.example")));
        assert_eq!(place("a", Some("user"), Some("../a/b")).unwrap().parent(), Some(Path::new("user")));
        // Not the profile instead, which others do not look at.
        assert_eq!(place("a", None, None), None);
        assert_eq!(super::place("a".into(), None, None), Some("a/clipboard-owner".into()));
    }

    #[cfg(unix)]
    fn reject_linked_records() {
        use std::os::unix::fs::{DirBuilderExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("sentinel");
        std::fs::write(&target, b"untouched").unwrap();
        for name in ["clipboard-owner", "clipboard-owner.lock", "clipboard-owner.focus", "clipboard-owner.intent", "clipboard-owner.order"] {
            for hard in [false, true] {
                let dir = root.path().join(format!("{name}-{hard}"));
                std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
                let path = dir.join(name);
                if hard {
                    std::fs::hard_link(&target, &path).unwrap();
                } else {
                    symlink(&target, &path).unwrap();
                }
                assert!(read_record(&path).is_err());
                assert!(open_record(&path, true).is_err());
                let mut owner = ClipboardOwner::new(Some(dir.join("clipboard-owner")));
                assert_eq!(look(&mut owner, true, "test", true), "theirs");
                assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
                std::fs::remove_file(path).unwrap();
            }
        }
        let alias = root.path().join("alias");
        symlink(root.path(), &alias).unwrap();
        assert!(open_record(&alias.join("sentinel"), true).is_err());
        let mut opened = open_record(&target, true).unwrap();
        std::fs::hard_link(&target, root.path().join("second-name")).unwrap();
        assert!(replace_record(&mut opened, b"changed").is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
    }

    const CHILD: &str = "DESKPANE_TEST_OWNER_USER";

    /// A session in a process with a profile of its own. All it touches is the
    /// folder that stands for the one of the user.
    struct Process {
        child: std::process::Child,
        answers: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
    }

    impl Process {
        fn start(root: &Path, profile: &str) -> Self {
            use std::{io::BufRead, process::{Command, Stdio}};
            let (user, profile) = (root.join("user"), root.join("profile").join(profile));
            for folder in [&user, &profile] {
                let mut create = std::fs::DirBuilder::new();
                #[cfg(unix)]
                std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
                create.recursive(true).create(folder).unwrap();
            }
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "model::clipboard_owner::tests::child", "--ignored", "--nocapture"])
                .env(CHILD, user)
                .env(crate::platform::PROFILE_VAR, profile)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let answers = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
            Self { child, answers }
        }

        fn ask(&mut self, what: &str) {
            use std::io::Write;
            writeln!(self.child.stdin.as_mut().unwrap(), "{what}").unwrap();
        }

        fn answer(&mut self) -> String {
            loop {
                let line = self.answers.next().expect("the process ended").unwrap();
                if let Some((_, answer)) = line.split_once("owner:") {
                    return answer.into();
                }
            }
        }

        #[track_caller]
        fn is(&mut self, what: &str, expected: &str) {
            self.ask(what);
            assert_eq!(self.answer(), expected, "{what}");
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "started by processes_never_share_the_clipboard"]
    fn child() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let Some(user) = std::env::var_os(CHILD) else { return };
        let user = PathBuf::from(user);
        let profile = crate::platform::profile_dir();
        let mut owner = ClipboardOwner::new(place(profile, Some(Some(user.clone())), None));
        let mut lock = None;
        for line in std::io::stdin().lines() {
            let answer = match line.unwrap().as_str() {
                "focus" => look(&mut owner, true, "host", true).into(),
                "background" => look(&mut owner, true, "host", false).into(),
                "view only" => look(&mut owner, false, "host", true).into(),
                // Without another look at who owns the clipboard.
                "act" => held(&owner).to_string(),
                "send" => matches!(owner.claim().unwrap().try_hold(), Attempt::Held(_)).to_string(),
                "hold" => {
                    lock = owner.claim().unwrap().hold();
                    lock.is_some().to_string()
                }
                "let go" => lock.take().is_some().to_string(),
                "race" => {
                    // Both write whenever they believe that they may.
                    let mut clashes = 0;
                    for _ in 0..200 {
                        look(&mut owner, true, "host", false);
                        look(&mut owner, true, "host", true);
                        if let Some(_held) = owner.claim().and_then(|claim| claim.hold()) {
                            let alone = File::create_new(user.join("alone"));
                            clashes += usize::from(alone.is_err());
                            let _ = std::fs::remove_file(user.join("alone"));
                        }
                    }
                    look(&mut owner, true, "host", false);
                    clashes.to_string()
                }
                other => panic!("{other}"),
            };
            println!("owner:{answer}");
        }
    }

    #[test]
    fn processes_never_share_the_clipboard() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        #[cfg(not(deskpane_isolated_tests))]
        let dir = tempfile::tempdir().unwrap();
        #[cfg(not(deskpane_isolated_tests))]
        let root = dir.path();
        #[cfg(deskpane_isolated_tests)]
        let root = &std::env::current_dir().unwrap();
        let file = root.join("user").join("clipboard-owner");
        let (mut a, mut b) = (Process::start(root, "a"), Process::start(root, "b"));
        a.is("focus", "taken");
        b.is("background", "theirs");
        b.is("view only", "theirs");
        a.is("background", "ours");
        a.is("act", "true");

        // A does not know yet, and may do nothing at once.
        b.is("focus", "taken");
        a.is("act", "false");
        b.is("act", "true");
        // A to B to A, faster than B looks.
        a.is("focus", "again");
        b.is("act", "false");
        a.is("act", "true");
        // B still believes that it is in front, and perhaps that it has the
        // clipboard. It does not take it, and can do nothing.
        b.ask("focus");
        assert!(["ours", "theirs"].contains(&b.answer().as_str()));
        b.is("act", "false");
        a.is("act", "true");
        b.is("background", "theirs");

        // B cannot get in while A is at work.
        a.is("hold", "true");
        b.is("focus", "theirs");
        a.is("let go", "true");
        // No retry yet. Neither an operation on the board nor a queued
        // send may start in this gap.
        a.ask("act");
        a.ask("send");
        assert_eq!((a.answer(), a.answer()), ("false".into(), "false".into()));
        b.is("focus", "again");
        a.is("act", "false");

        // An independent process can publish even without a focus snapshot.
        a.is("background", "theirs");
        b.is("background", "ours");
        let busy = try_lock(&file, "focus").held().unwrap();
        a.is("focus", "theirs");
        drop(busy);
        b.is("send", "false");
        b.is("act", "false");
        a.is("focus", "theirs");
        a.is("focus", "again");
        a.is("act", "true");

        // C is busy throughout both focus events. Neither child has seen
        // a blur yet. The last focus wins in either order of retries.
        for a_first in [false, true] {
            let mut c = ClipboardOwner::new(Some(file.clone()));
            assert_eq!(look(&mut c, true, "c", true), "taken");
            a.is("background", "theirs");
            b.is("background", "theirs");
            let busy = c.claim().unwrap().hold().unwrap();
            a.is("focus", "theirs");
            b.is("focus", "theirs");
            assert_eq!(read_record(&file).unwrap(), c.claim().unwrap().id.to_string().as_bytes());
            assert!(!c.claim().unwrap().holds());
            drop(busy);
            if a_first {
                a.is("focus", "theirs");
                assert!(!held(&c));
                b.is("focus", "again");
            } else {
                b.is("focus", "again");
                a.is("focus", "theirs");
            }
            a.is("act", "false");
            b.is("act", "true");
            assert!(!held(&c));
        }

        for process in [&mut a, &mut b] {
            process.ask("race");
        }
        assert_eq!((a.answer(), b.answer()), ("0".into(), "0".into()));
        let mut owners = 0;
        for process in [&mut a, &mut b] {
            process.ask("act");
            owners += usize::from(process.answer() == "true");
        }
        assert_eq!(owners, 1);

        // Nobody can read or replace the name.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        for process in [&mut a, &mut b] {
            process.is("focus", "theirs");
            process.is("act", "false");
            process.is("background", "theirs");
        }
        std::fs::remove_dir(&file).unwrap();

        // The process that had the lock is gone.
        b.ask("focus");
        assert_ne!(b.answer(), "theirs");
        b.is("hold", "true");
        drop(b);
        a.is("background", "theirs");
        a.ask("focus");
        assert_ne!(a.answer(), "theirs");
    }
}
