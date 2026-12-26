//! Text, file and image clipboard for the interactive user.
//!
//! Desktop sync goes through a gate that follows `ClipboardAccess`. Only local
//! actions that the user starts, such as copying in a terminal tab, use the
//! clipboard directly. The Windows clipboard stays available to an unfocused
//! window, so `Paused` keeps syncing: people copy here and paste elsewhere,
//! or copy elsewhere while a remote copy is still arriving.

use std::{
    ffi::OsString,
    mem::size_of,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};
use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
            IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::CF_UNICODETEXT,
    },
};

/// Stands in for the clipboard where the user's own must stay untouched.
fn private() -> Option<PathBuf> {
    crate::platform::local_host::mock()
        .then(|| crate::platform::profile_dir().join("clipboard.txt"))
}

/// The window, if any, goes after the clipboard is closed.
struct Open(#[allow(dead_code)] Option<ReaderWindow>);
impl Open {
    /// For writing. The clipboard then belongs to no window.
    fn new(current: &dyn Fn() -> bool) -> Option<Self> {
        Self::with(None, current)
    }

    /// For reading. Without a window, any other program that reads a new copy
    /// at the same moment could close the clipboard under this one, which would
    /// look like a copy without text.
    fn read(current: &dyn Fn() -> bool) -> Option<Self> {
        Self::with(Some(ReaderWindow::new()), current)
    }

    /// Another process may hold the clipboard for a moment.
    fn with(window: Option<ReaderWindow>, current: &dyn Fn() -> bool) -> Option<Self> {
        let owner = window.as_ref().map(|window| HWND(window.handle()));
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(4));
            }
            if !current() {
                return None;
            }
            if unsafe { OpenClipboard(owner) }.is_ok() {
                let open = Self(window);
                return current().then_some(open);
            }
        }
        None
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

/// Clipboard sequence, or the mtime of the stand-in file. Zero when Windows
/// gives no answer, for example without access to the window station.
fn sequence() -> i64 {
    if let Some(path) = private() {
        return std::fs::metadata(path)
            .and_then(|file| file.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |age| age.as_millis() as i64);
    }
    i64::from(unsafe { GetClipboardSequenceNumber() })
}

/// `None` if another program holds the clipboard, `Some(None)` without text.
fn read(current: &dyn Fn() -> bool, sync: bool) -> Option<Option<String>> {
    if let Some(path) = private() {
        return current().then(|| std::fs::read_to_string(path).ok());
    }
    let _open = Open::read(current)?;
    if sync && deskpane_host::desktop::windows::pairing_clipboard() {
        return Some(None);
    }
    let text = read_open(current);
    current().then_some(text)
}

pub fn read_text() -> Option<String> {
    read(&|| true, false).flatten()
}

/// Delayed rendering may block inside GetClipboardData. The call cannot be
/// taken back, but a revoked operation must not start reading the result.
fn data_handle(format: u32, current: &dyn Fn() -> bool) -> Option<HGLOBAL> {
    if !current() {
        return None;
    }
    let memory = HGLOBAL(unsafe { GetClipboardData(format) }.ok()?.0);
    current().then_some(memory)
}

fn read_open(current: &dyn Fn() -> bool) -> Option<String> {
    unsafe {
        // Explorer can publish a text representation alongside the file list.
        if IsClipboardFormatAvailable(CF_HDROP_ID).is_ok() {
            return None;
        }
        let memory = data_handle(CF_UNICODETEXT.0.into(), current)?;
        let units = GlobalSize(memory) / 2;
        let start = GlobalLock(memory).cast::<u16>();
        if start.is_null() {
            return None;
        }
        let words = std::slice::from_raw_parts(start, units);
        let end = words.iter().position(|&c| c == 0).unwrap_or(units);
        let text = String::from_utf16(&words[..end]).ok();
        let _ = GlobalUnlock(memory);
        text
    }
}

pub fn write_text(text: &str) -> bool {
    write_text_while(text, &|| true)
}

fn write_text_while(text: &str, current: &dyn Fn() -> bool) -> bool {
    if let Some(path) = private() {
        return current() && std::fs::write(path, text).is_ok();
    }
    let bytes: Vec<_> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    let Some(_open) = Open::new(current) else { return false };
    unsafe { place(CF_UNICODETEXT.0.into(), &bytes, current) }
}

const CF_HDROP_ID: u32 = 15;

#[repr(C)]
struct DropFilesHeader {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

fn files_while_open(current: &dyn Fn() -> bool) -> Option<Vec<PathBuf>> {
    unsafe {
        let memory = data_handle(CF_HDROP_ID, current)?;
        let total = GlobalSize(memory);
        if total < size_of::<DropFilesHeader>() {
            return None;
        }
        let ptr = GlobalLock(memory).cast::<u8>();
        if ptr.is_null() {
            return None;
        }
        let paths = (|| {
            let hdr = std::ptr::read_unaligned(ptr.cast::<DropFilesHeader>());
            let offset = hdr.p_files as usize;
            if offset < size_of::<DropFilesHeader>() || offset >= total || hdr.f_wide == 0 {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr.add(offset), total - offset);
            let words: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let mut out = Vec::new();
            let mut cursor = 0usize;
            while cursor < words.len() {
                let Some(rel_end) = words[cursor..].iter().position(|&c| c == 0) else {
                    break;
                };
                if rel_end == 0 {
                    break;
                }
                out.push(PathBuf::from(OsString::from_wide(
                    &words[cursor..cursor + rel_end],
                )));
                cursor += rel_end + 1;
                if out.len() >= deskpane_protocol::FILE_CLIPBOARD_MAX_ITEMS {
                    break;
                }
            }
            (!out.is_empty()).then_some(out)
        })();
        let _ = GlobalUnlock(memory);
        paths
    }
}

fn write_files(paths: &[PathBuf], current: &dyn Fn() -> bool) -> bool {
    if private().is_some() || paths.is_empty() {
        return false;
    }
    let block = drop_files(paths);
    let Some(_open) = Open::new(current) else {
        return false;
    };
    unsafe { place(CF_HDROP_ID, &block, current) }
}

/// A `CF_HDROP` block with wide paths.
fn drop_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut wide: Vec<u16> = Vec::new();
    for path in paths {
        wide.extend(path.as_os_str().encode_wide());
        wide.push(0);
    }
    wide.push(0);
    let header = DropFilesHeader {
        p_files: size_of::<DropFilesHeader>() as u32,
        pt_x: 0,
        pt_y: 0,
        f_nc: 0,
        f_wide: 1,
    };
    let mut block = Vec::with_capacity(size_of::<DropFilesHeader>() + wide.len() * 2);
    block.extend_from_slice(unsafe {
        std::slice::from_raw_parts(
            std::ptr::from_ref(&header).cast::<u8>(),
            size_of::<DropFilesHeader>(),
        )
    });
    block.extend(wide.iter().flat_map(|unit| unit.to_le_bytes()));
    block
}

/// Empties the clipboard and puts `bytes` on it as `format`. Call only while
/// the clipboard is open.
unsafe fn place(format: u32, bytes: &[u8], current: &dyn Fn() -> bool) -> bool {
    unsafe { current() && EmptyClipboard().is_ok() && publish(format, bytes, current) }
}

/// A previous call may have reentered the session or waited. Do not start
/// another publication after cancellation, even if the clipboard is empty.
unsafe fn publish(format: u32, bytes: &[u8], current: &dyn Fn() -> bool) -> bool {
    if !current() {
        return false;
    }
    unsafe {
        let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) else {
            return false;
        };
        let dst = GlobalLock(memory).cast::<u8>();
        if !dst.is_null() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            let _ = GlobalUnlock(memory);
            // Ownership moves to the system only on success.
            if current() && SetClipboardData(format, Some(HANDLE(memory.0))).is_ok() {
                return true;
            }
        }
        let _ = GlobalFree(Some(memory));
        false
    }
}

/// Follows `ClipboardAccess` and turns the system sequence into the change
/// count that desktop sync sees. Only an unresolved write can require a
/// content check. The count moves for a copy made while the session has
/// access, focused or not, and for this side's own write. While access is
/// `Off` it stands still. When access returns it moves once if the sequence
/// differs from the last one accounted for, or if either is unknown: a copy
/// may have been made meanwhile. What is there then is a baseline, never
/// read or sent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Gate {
    access: ClipboardAccess,
    count: i64,
    /// Sequence of the last selection that was accounted for. Kept while
    /// access is `Off`. `None` while the system gives no sequence.
    seen: Option<i64>,
    /// The grant already advanced the count but its baseline is still unknown.
    awaiting_baseline: bool,
    /// Changes whenever access ends or starts, so that an image prepared
    /// under one grant is never written under the next.
    epoch: u64,
    /// Digest and first possible post-write sequence. A later sequence
    /// supersedes even a check that was busy or lacked a format grant.
    own: Option<(Own, Option<i64>)>,
    /// Keep reentrant polls from observing a partially published write.
    writing: bool,
    /// Existing selections must not be read under a replacement format grant.
    /// Zero waits for the first known sequence.
    files_at: Option<i64>,
    images_at: Option<i64>,
}

/// What this side put on the clipboard, to recognize it again without a
/// sequence. Only a digest is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Own {
    Text(u64),
    Files(u64),
    Image(u64),
}

impl Own {
    fn text(text: &str) -> Self {
        Self::Text(digest(text))
    }

    /// As many paths as reading gives back.
    fn files(paths: &[PathBuf]) -> Self {
        let paths = &paths[..paths.len().min(deskpane_protocol::FILE_CLIPBOARD_MAX_ITEMS)];
        Self::Files(digest(paths))
    }

    fn image(png: &[u8]) -> Self {
        Self::Image(digest(png))
    }
}

fn digest(value: impl std::hash::Hash) -> u64 {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    BuildHasherDefault::<DefaultHasher>::default().hash_one(value)
}

impl Gate {
    /// Repeating the current access, or moving between focused and
    /// unfocused, changes nothing.
    fn set(&mut self, access: ClipboardAccess, sequence: i64) {
        let before = std::mem::replace(&mut self.access, access);
        if (before == ClipboardAccess::Off) != (access == ClipboardAccess::Off) {
            // Once access ends, what is found later is a baseline, not news.
            self.own = None;
        }
        match (before == ClipboardAccess::Off, access == ClipboardAccess::Off) {
            // `seen` stays the last sequence accounted for, so that a copy
            // made after the last poll is not lost either.
            (false, true) => self.epoch += 1,
            (true, false) => {
                let now = (sequence != 0).then_some(sequence);
                if now.is_none() || now != self.seen {
                    self.count += 1;
                }
                self.awaiting_baseline = now.is_none();
                self.seen = now;
                self.epoch += 1;
            }
            _ => {}
        }
    }

    /// Forget only the affected dispute. A change of file permission must
    /// not swallow text or cancel a check of an image, and vice versa.
    fn reset_formats(&mut self, files: bool, images: bool, sequence: i64) {
        if !self.active() {
            return;
        }
        if self.own.is_some_and(|(own, _)| match own {
            Own::Files(_) => files,
            Own::Image(_) => images,
            Own::Text(_) => false,
        }) {
            // We cannot compare under the new grant. Let independent formats
            // see the possible copy, suppressing only the replaced formats below.
            self.own = None;
        }
        self.poll(sequence);
        if files {
            self.files_at = Some(sequence);
        }
        if images {
            self.images_at = Some(sequence);
        }
    }

    fn active(&self) -> bool {
        self.access != ClipboardAccess::Off
    }

    /// A different selection while active is news. So is any once the
    /// system answers again after it could not tell: a copy may have been
    /// made meanwhile.
    fn observe(&mut self, sequence: i64) {
        if self.seen == Some(sequence) {
            return;
        }
        if sequence == 0 {
            self.seen = None;
            return;
        }
        if !std::mem::take(&mut self.awaiting_baseline) {
            self.count += 1;
        }
        self.seen = Some(sequence);
    }

    fn poll(&mut self, sequence: i64) -> i64 {
        self.poll_with(sequence, None)
    }

    /// The write of this side that has to be recognized before `sequence`
    /// can be accounted for.
    fn doubt(&self, sequence: i64) -> Option<Own> {
        let (own, at) = self.own?;
        (self.active() && !self.writing && sequence != 0 && at.is_none_or(|s| s == sequence))
            .then_some(own)
    }

    /// `poll`, with whether the clipboard still holds `doubt` (`None` if
    /// that could not be read).
    ///
    /// After this side wrote without a sequence, the first sequence the
    /// system gives again is this side's write, or a copy made after it.
    /// The contents tell them apart: the same contents are taken for the
    /// write and not sent back, even if someone copied the same thing
    /// meanwhile. Until a verdict or a later sequence arrives, a paste waits.
    fn poll_with(&mut self, sequence: i64, verdict: Option<(Own, Option<bool>)>) -> i64 {
        if !self.active() || self.writing {
            return self.count;
        }
        if sequence != 0 {
            for baseline in [&mut self.files_at, &mut self.images_at] {
                if *baseline == Some(0) {
                    *baseline = Some(sequence);
                }
            }
        }
        let Some(own) = self.doubt(sequence) else {
            if sequence != 0 {
                self.own = None;
            }
            self.observe(sequence);
            return self.count;
        };
        match verdict {
            Some((of, Some(same))) if of == own => {
                self.own = None;
                if !same {
                    self.count += 1;
                }
                self.seen = Some(sequence);
            }
            _ => self.own = Some((own, Some(sequence))),
        }
        self.count
    }

    /// The count a copy will have once it can be read, while the platform
    /// cannot tell whether something was copied.
    fn pending(&self, sequence: i64) -> Option<i64> {
        (self.active() && (self.writing || sequence == 0 || self.seen.is_none()))
            .then_some(self.count + 1)
    }

    /// Whether desktop sync may read the clipboard now.
    fn reading(&self, sequence: i64) -> Reading {
        match (self.active(), sequence) {
            (false, _) => Reading::Off,
            (true, _) if self.awaiting_baseline || self.writing || sequence == 0 || self.own.is_some() => {
                Reading::Unknown
            }
            (true, _) => Reading::Known,
        }
    }

    /// This side put something on the clipboard.
    fn wrote(&mut self, sequence: i64, own: Own) -> i64 {
        self.awaiting_baseline = false;
        self.count += 1;
        self.seen = (sequence != 0).then_some(sequence);
        self.own = (sequence == 0).then_some((own, None));
        self.count
    }

    /// A change between the two samples can be the close itself or a
    /// new copy. No sequence delta identifies the writer.
    fn wrote_own(&mut self, inside: i64, after: i64, own: Own) -> i64 {
        if inside == after && inside != 0 {
            return self.wrote(inside, own);
        }
        let count = self.wrote(0, own);
        self.own = Some((own, (after != 0).then_some(after)));
        count
    }
}

/// A verdict belongs to one write, grant and sequence only. Never fall
/// through to observe an old sequence after ownership or access changed.
/// No system call or permission callback runs with the gate locked.
fn checked_count(
    gate: &Mutex<Gate>,
    sequence: impl Fn() -> i64,
    allowed: impl Fn(Own) -> bool,
    compare: impl FnOnce(Own, &dyn Fn() -> bool) -> Option<bool>,
) -> i64 {
    let start = *gate.lock();
    let before = sequence();
    let (snapshot, own) = {
        let mut gate = gate.lock();
        if *gate != start {
            return gate.count;
        }
        gate.poll(before);
        let Some(own) = gate.doubt(before) else { return gate.count };
        (*gate, own)
    };
    let current = || {
        if sequence() != before {
            return false;
        }
        let unchanged = *gate.lock() == snapshot;
        unchanged && allowed(own)
    };
    if !current() {
        return gate.lock().count;
    }
    let verdict = compare(own, &current);
    if !current() {
        return gate.lock().count;
    }
    let mut gate = gate.lock();
    if *gate != snapshot {
        return gate.count;
    }
    gate.poll_with(before, Some((own, verdict)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// No access: nothing is read.
    Off,
    /// Access, but the system gives no sequence to tell copies apart.
    Unknown,
    Known,
}

// Clipboard calls can reenter the UI. Keep the gate for bookkeeping only.
static GATE: Mutex<Gate> = Mutex::new(Gate {
    access: ClipboardAccess::Off,
    count: 0,
    seen: None,
    awaiting_baseline: false,
    epoch: 0,
    own: None,
    writing: false,
    files_at: None,
    images_at: None,
});

pub fn set_access(access: ClipboardAccess) {
    let sequence = sequence();
    GATE.lock().set(access, sequence);
}

pub fn reset_formats(files: bool, images: bool) {
    let now = sequence();
    GATE.lock().reset_formats(files, images, now);
}

/// A transport event may remember only what the UI already knows. Never
/// wait for a poll to establish a missing baseline on behalf of an offer.
fn cached_selection(gate: &Mutex<Gate>) -> Option<(u64, i64)> {
    let gate = gate.try_lock()?;
    (gate.reading(gate.seen?) == Reading::Known).then_some((gate.epoch, gate.count))
}

pub fn image_selection() -> Option<(u64, i64)> {
    cached_selection(&GATE)
}

/// The selection must already be accounted for, even at a click before
/// hold(). Never wait for a poll, advance a baseline or read contents here.
fn download_start(gate: &Mutex<Gate>, sequence: impl FnOnce() -> i64) -> Option<i64> {
    let snapshot = *gate.try_lock()?;
    let seen = snapshot.seen?;
    if snapshot.reading(seen) != Reading::Known || sequence() != seen || *gate.try_lock()? != snapshot {
        return None;
    }
    Some(snapshot.count)
}

pub fn download_count() -> Option<i64> {
    download_start(&GATE, sequence)
}

pub fn change_count() -> i64 {
    // Unheld probes never inspect contents, including disputed text.
    checked_count(&GATE, sequence, |_| false, still_own)
}

pub fn change_count_with_grants(grants: &crate::transport::client::ClipboardGrants) -> i64 {
    checked_count(
        &GATE,
        sequence,
        |own| match own {
            Own::Text(_) => grants.live(),
            Own::Files(_) => grants.files().is_some(),
            Own::Image(_) => grants.images().is_some(),
        },
        still_own,
    )
}

/// A failed read, including an unreadable advertised format, is not
/// evidence of a different copy. DIB bytes cannot verify a PNG digest.
fn still_own(own: Own, current: &dyn Fn() -> bool) -> Option<bool> {
    if let Some(path) = private() {
        if !matches!(own, Own::Text(_)) || !current() {
            return None;
        }
        return std::fs::read_to_string(path).ok().map(|text| Own::text(&text) == own);
    }
    let _open = Open::read(current)?;
    if !current() {
        return None;
    }
    let has = |format| unsafe { IsClipboardFormatAvailable(format) }.is_ok();
    match own {
        Own::Text(_) if has(CF_HDROP_ID) || !has(CF_UNICODETEXT.0.into()) => Some(false),
        Own::Text(_) => read_open(current).map(|text| Own::text(&text) == own),
        Own::Files(_) if !has(CF_HDROP_ID) => Some(false),
        Own::Files(_) => files_while_open(current).map(|paths| Own::files(&paths) == own),
        Own::Image(_) if has(CF_HDROP_ID) || has(CF_UNICODETEXT.0.into()) => Some(false),
        Own::Image(_) => {
            // Compare only the published PNG. An absent or unreadable PNG
            // can also mean that our write published DIBV5 alone.
            let format = png_formats()[0];
            if format == 0 || !has(format) || !current() {
                return None;
            }
            // SAFETY: the clipboard stays open and the memory stays locked
            // for the entire bounded slice, which never escapes this block.
            unsafe {
                let memory = data_handle(format, current)?;
                let len = GlobalSize(memory).min(clipboard_image_win32::MAX_ENCODED_BYTES);
                let start = GlobalLock(memory).cast::<u8>();
                if start.is_null() {
                    return None;
                }
                let bytes = std::slice::from_raw_parts(start, len);
                let same = clipboard_image_win32::png_extent(bytes)
                    .map(|end| Own::image(&bytes[..end]) == own);
                let _ = GlobalUnlock(memory);
                same
            }
        }
    }
}

/// See `NativeBridge::clipboard_pending`.
pub fn pending() -> Option<i64> {
    let sequence = sequence();
    GATE.lock().pending(sequence)
}

/// Accounts for this side's write, if access lasted until it was done.
fn note_write(
    current: &dyn Fn() -> bool,
    write: impl FnOnce(&dyn Fn() -> bool) -> bool,
    own: impl FnOnce() -> Own,
) -> bool {
    let start = *GATE.lock();
    let valid = || current() && *GATE.lock() == start;
    if !start.active() || start.writing || start.own.is_some() || !write(&valid) || !valid() {
        return false;
    }
    let sequence = sequence();
    let own = own();
    let mut gate = GATE.lock();
    if *gate != start {
        return false;
    }
    gate.wrote(sequence, own);
    true
}

pub fn sync_read_text(current: &dyn Fn() -> bool) -> ClipboardText {
    let snapshot = *GATE.lock();
    let valid = || current() && *GATE.lock() == snapshot;
    match snapshot.reading(sequence()) {
        Reading::Off => ClipboardText::None,
        Reading::Unknown => ClipboardText::Busy,
        Reading::Known => read(&valid, true).map_or(ClipboardText::Busy, ClipboardText::from_read),
    }
}

pub fn sync_write_text(text: &str, current: &dyn Fn() -> bool) -> bool {
    note_write(current, |valid| write_text_while(text, valid), || Own::text(text))
}

pub fn read_file_paths(current: &dyn Fn() -> bool) -> Option<Vec<PathBuf>> {
    let gate = *GATE.lock();
    if !gate.active() || gate.writing || gate.own.is_some() || gate.seen.is_none()
        || gate.seen == gate.files_at || private().is_some()
    {
        return None;
    }
    let valid = || current() && *GATE.lock() == gate;
    let _open = Open::read(&valid)?;
    let paths = files_while_open(&valid)?;
    valid().then_some(paths)
}

pub fn write_file_paths(paths: &[PathBuf], current: &dyn Fn() -> bool) -> bool {
    note_write(current, |valid| write_files(paths, valid), || Own::files(paths))
}

/// See `NativeBridge::clipboard_write_file_paths_if_unchanged`.
pub fn write_file_paths_if_unchanged(
    paths: &[PathBuf],
    expected: i64,
    current: &dyn Fn() -> bool,
) -> Option<i64> {
    if private().is_some() || paths.is_empty() {
        return None;
    }
    let mut files = Files { block: drop_files(paths), open: None };
    write_if_unchanged(&GATE, &mut files, expected, Own::files(paths), current)
}

/// What a conditional write needs of the system clipboard.
trait Exclusive {
    fn sequence(&self) -> i64;
    /// Nobody else can change the clipboard until `close`.
    fn open(&mut self, current: &dyn Fn() -> bool) -> bool;
    /// Empties the clipboard and puts the new contents on it.
    fn replace(&mut self, current: &dyn Fn() -> bool) -> bool;
    fn close(&mut self);
}

struct Files {
    block: Vec<u8>,
    open: Option<Open>,
}

impl Exclusive for Files {
    fn sequence(&self) -> i64 {
        sequence()
    }
    fn open(&mut self, current: &dyn Fn() -> bool) -> bool {
        self.open = Open::new(current);
        self.open.is_some()
    }
    fn replace(&mut self, current: &dyn Fn() -> bool) -> bool {
        self.open.is_some() && unsafe { place(CF_HDROP_ID, &self.block, current) }
    }
    fn close(&mut self) {
        self.open = None;
    }
}

/// Check again after opening, then reserve the write. A callback that
/// changes access during publication invalidates its result, even if the
/// clipboard was already emptied. Never charge it to the new grant.
fn write_if_unchanged(
    gate: &Mutex<Gate>,
    clipboard: &mut dyn Exclusive,
    expected: i64,
    own: Own,
    current: &dyn Fn() -> bool,
) -> Option<i64> {
    let start = *gate.lock();
    let before = clipboard.sequence();
    let snapshot = {
        let mut gate = gate.lock();
        if *gate != start
            || before == 0
            || !gate.active()
            || gate.writing
            || gate.poll(before) != expected
            || gate.seen != Some(before)
        {
            return None;
        }
        *gate
    };
    if !clipboard.open(&|| current() && *gate.lock() == snapshot) {
        return None;
    }
    let unchanged = clipboard.sequence() == before && current();
    {
        let mut state = gate.lock();
        if !unchanged || *state != snapshot {
            drop(state);
            clipboard.close();
            return None;
        }
        state.writing = true;
    }
    let reserved = Gate { writing: true, ..snapshot };
    let written = clipboard.replace(&|| current() && *gate.lock() == reserved);
    let inside = if written { clipboard.sequence() } else { 0 };
    clipboard.close();
    let after = if written { clipboard.sequence() } else { 0 };
    let authorized = current();
    let mut gate = gate.lock();
    gate.writing = false;
    if !written || !authorized || gate.epoch != snapshot.epoch || gate.count != expected {
        return None;
    }
    Some(gate.wrote_own(inside, after, own))
}

/// The stand-in file of the local test Host holds text only.
pub fn image_supported() -> bool {
    private().is_none()
}

/// Copies the image bytes; decoding happens in the returned closure.
pub fn read_image(current: &dyn Fn() -> bool) -> Result<Option<PendingImage>, Unreadable> {
    let gate = *GATE.lock();
    if !image_supported() || !gate.active() || gate.writing {
        return Ok(None);
    }
    if gate.own.is_some() || gate.seen.is_none() || !current() {
        return Err(Unreadable);
    }
    if gate.seen == gate.images_at {
        return Ok(None);
    }
    let valid = || current() && *GATE.lock() == gate;
    let formats = Formats(&valid);
    let offered = || clipboard_image_win32::offers_image(&formats, png_formats());
    if !offered() {
        return valid().then_some(None).ok_or(Unreadable);
    }
    let open = Open::read(&valid).ok_or(Unreadable)?;
    let read = clipboard_image_win32::take_raw_image(&formats, png_formats());
    drop(open);
    if !valid() {
        return Err(Unreadable);
    }
    let raw = image_read(Ok(read), offered)?;
    Ok(raw.map(|raw| {
        Box::new(move || clipboard_image_win32::decode_raw_image(raw)) as PendingImage
    }))
}

/// What a read of the clipboard image means for desktop sync.
fn image_read(
    read: Result<Option<RawImage>, String>,
    offered: impl FnOnce() -> bool,
) -> Result<Option<RawImage>, Unreadable> {
    match read {
        Ok(Some(raw)) => Ok(Some(raw)),
        // Nothing offered, or text or files that take precedence by now.
        Ok(None) if !offered() => Ok(None),
        // An image is offered but its bytes could not be taken, or the
        // clipboard could not be opened.
        Ok(None) | Err(_) => Err(Unreadable),
    }
}

/// Use the shared parser. Each PNG or bitmap fallback is a separate
/// native read and needs its own live check.
struct Formats<'a>(&'a dyn Fn() -> bool);

impl clipboard_image_win32::FormatSource for Formats<'_> {
    fn has(&self, format: u32) -> bool {
        (self.0)() && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
    }
    fn with_data(
        &self,
        format: u32,
        copy: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        let current = self.0;
        // SAFETY: the caller keeps the clipboard open. Only the owned
        // copy can leave the global lock.
        unsafe {
            let memory = data_handle(format, current)?;
            let len = GlobalSize(memory);
            let start = GlobalLock(memory).cast::<u8>();
            if start.is_null() {
                return None;
            }
            let result = copy(std::slice::from_raw_parts(start, len));
            let _ = GlobalUnlock(memory);
            result
        }
    }
}

fn png_formats() -> &'static [u32; 2] {
    static PNG: std::sync::OnceLock<[u32; 2]> = std::sync::OnceLock::new();
    PNG.get_or_init(|| {
        clipboard_image_win32::PNG_FORMAT_NAMES.map(|name| unsafe {
            RegisterClipboardFormatW(&windows::core::HSTRING::from(name))
        })
    })
}

/// A verified PNG and the bitmap that goes next to it on the clipboard.
pub struct PreparedImage {
    image: EncodedImage,
    dib: Vec<u8>,
    epoch: u64,
}

impl std::fmt::Debug for PreparedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PreparedImage({:?}, {} DIB bytes)", self.image, self.dib.len())
    }
}

/// Runs on a worker. The access epoch is taken first, so that a grant that
/// ends during the conversion voids the result.
pub fn prepare_image(image: EncodedImage) -> Result<PreparedImage, ImageError> {
    let epoch = GATE.lock().epoch;
    let dib = clipboard_image_win32::dibv5_for(&image)?;
    Ok(PreparedImage { image, dib, epoch })
}

/// Writes only if no copy was made since `expected`. The sequence is checked
/// again with the clipboard open, before it is emptied.
pub fn write_image(
    image: PreparedImage,
    expected: i64,
    current: &dyn Fn() -> bool,
) -> Option<i64> {
    if !image_supported() || !current() {
        return None;
    }
    let before = sequence();
    let snapshot = {
        let mut gate = GATE.lock();
        if before == 0 || !gate.active() || gate.writing || gate.epoch != image.epoch
            || gate.poll(before) != expected || gate.seen != Some(before)
        {
            return None;
        }
        *gate
    };
    let valid = || current() && *GATE.lock() == snapshot;
    let png = png_formats()[0];
    let open = Open::new(&valid)?;
    if sequence() != before || !valid() {
        return None;
    }
    // The Host helper checks once before emptying. A client withdrawal
    // must also stop each subsequent format publication.
    unsafe {
        if EmptyClipboard().is_err()
            || (png != 0 && !publish(png, image.image.png(), &valid))
            || !publish(clipboard_image_win32::CF_DIBV5, &image.dib, &valid)
        {
            return None;
        }
    }
    drop(open);
    let after = sequence();
    let own = Own::image(image.image.png());
    if !current() {
        return None;
    }
    let mut gate = GATE.lock();
    (*gate == snapshot).then(|| gate.wrote(after, own))
}

use crate::bridge::{ClipboardAccess, ClipboardText, PendingImage, Unreadable};
use deskpane_host::clipboard_image::{EncodedImage, ImageError};
use deskpane_host::desktop::windows::clipboard_image_win32::{self, RawImage};
use deskpane_host::desktop::windows::ReaderWindow;
use parking_lot::Mutex;

#[cfg(test)]
mod tests {
    use super::*;
    use ClipboardAccess::*;

    #[test]
    fn copies_count_only_while_access_lasts() {
        let mut gate = Gate::default();
        // Off: nothing moves and nothing is read, whatever happens.
        assert_eq!(gate.poll(5), 0);
        assert!(!gate.active());
        assert_eq!(gate.reading(5), Reading::Off);
        assert_eq!(gate.pending(5), None);
        // Nothing is known from before the first grant: once.
        gate.set(Active, 7);
        assert_eq!(gate.poll(7), 1);
        assert_eq!(gate.poll(8), 2);
        assert_eq!(gate.poll(8), 2);
    }

    #[test]
    fn unfocused_session_keeps_syncing() {
        let (mut gate, count) = granted(3);
        gate.set(Paused, 3);
        assert!(gate.active(), "remote copies still land while unfocused");
        assert_eq!(gate.poll(4), count + 1);
        gate.set(Active, 4);
        assert_eq!(gate.poll(4), count + 1, "regaining focus is not news");
        // Returning unfocused after access was off follows the same rule.
        gate.set(Off, 4);
        gate.set(Paused, 9);
        assert_eq!(gate.poll(9), count + 2);
        assert_eq!(gate.poll(10), count + 3);
    }

    #[test]
    fn permission_withdrawn_and_regained_starts_over() {
        let (mut gate, count) = granted(1);
        gate.set(Paused, 1);
        gate.set(Off, 1);
        // Copied while withdrawn: counted once, as a baseline only.
        gate.set(Paused, 2);
        gate.set(Active, 2);
        assert_eq!(gate.poll(2), count + 1);
        assert_eq!(gate.poll(3), count + 2);
    }

    #[test]
    fn every_end_or_start_of_access_is_a_new_epoch() {
        let mut gate = Gate::default();
        gate.set(Active, 1);
        let granted = gate.epoch;
        gate.set(Paused, 1);
        gate.set(Active, 1);
        assert_eq!(gate.epoch, granted, "focus alone keeps the grant");
        gate.set(Off, 1);
        let withdrawn = gate.epoch;
        assert_ne!(withdrawn, granted);
        gate.set(Active, 1);
        assert!(gate.epoch != granted && gate.epoch != withdrawn);
        gate.set(Active, 1);
        gate.set(Paused, 1);
        assert_eq!(gate.epoch, withdrawn + 1);
    }

    #[test]
    fn repeated_access_changes_are_harmless() {
        let mut gate = Gate::default();
        for _ in 0..3 {
            gate.set(Off, 1);
        }
        assert_eq!(gate.poll(1), 0);
        gate.set(Active, 1);
        let count = gate.poll(1);
        gate.set(Active, 2);
        assert_eq!(gate.poll(2), count + 1, "setting Active again does not rebase");
        gate.set(Paused, 2);
        gate.set(Paused, 3);
        assert_eq!(gate.poll(3), count + 2);
        gate.set(Off, 3);
        gate.set(Off, 4);
        assert_eq!(gate.poll(5), count + 2);
    }

    #[test]
    fn own_writes_move_the_count_once() {
        let (mut gate, count) = granted(1);
        assert_eq!(gate.wrote(4, Own::text("own")), count + 1);
        assert_eq!(gate.poll(4), count + 1, "own write is not reported again");
        assert_eq!(gate.poll(5), count + 2);
    }

    // The contract with desktop sync, on synthetic sequences only.

    /// A gate granted at `sequence` that has seen it, and its count.
    fn granted(sequence: i64) -> (Gate, i64) {
        let mut gate = Gate::default();
        gate.set(Active, sequence);
        let count = gate.poll(sequence);
        (gate, count)
    }

    #[test]
    fn nothing_copied_while_off_keeps_the_count() {
        let (mut gate, count) = granted(5);
        gate.set(Off, 5);
        assert_eq!(gate.poll(5), count);
        gate.set(Active, 5);
        assert_eq!(gate.poll(5), count);
        assert_eq!(gate.poll(6), count + 1, "the next copy is news");
    }

    #[test]
    fn copies_while_off_move_the_count_once_when_access_returns() {
        let (mut gate, count) = granted(5);
        gate.set(Off, 5);
        // Off: the count stands still and nothing is read.
        for sequence in [6, 7, 8] {
            assert_eq!(gate.poll(sequence), count);
            assert_eq!(gate.reading(sequence), Reading::Off);
        }
        gate.set(Active, 8);
        assert_eq!(gate.poll(8), count + 1, "once, however many copies");
        assert_eq!(gate.poll(8), count + 1, "the baseline is not news");
        assert_eq!(gate.poll(9), count + 2);
    }

    #[test]
    fn a_copy_after_the_last_poll_and_before_off_is_not_lost() {
        let (mut gate, count) = granted(5);
        // Copied, but access ended before the next poll.
        gate.set(Off, 6);
        gate.set(Active, 6);
        assert_eq!(gate.poll(6), count + 1);
    }

    #[test]
    fn an_unknown_sequence_on_either_side_of_off_moves_the_count() {
        // Unknown before.
        let mut gate = Gate::default();
        gate.set(Active, 0);
        let count = gate.poll(0);
        gate.set(Off, 0);
        gate.set(Active, 5);
        assert_eq!(gate.poll(5), count + 1);
        // Unknown when access returns.
        let (mut gate, count) = granted(5);
        gate.set(Off, 5);
        gate.set(Active, 0);
        assert_eq!(gate.poll(0), count + 1);
    }

    #[test]
    fn paused_keeps_counting() {
        let (mut gate, count) = granted(3);
        gate.set(Paused, 3);
        assert_eq!(gate.poll(3), count);
        assert_eq!(gate.poll(4), count + 1);
        gate.set(Active, 4);
        assert_eq!(gate.poll(4), count + 1);
    }

    #[test]
    fn an_unknown_sequence_while_granted_holds_a_paste() {
        let (mut gate, count) = granted(5);
        assert_eq!(gate.pending(5), None);
        assert_eq!(gate.reading(5), Reading::Known);
        // The system stops answering: a copy may be made unseen.
        assert_eq!(gate.poll(0), count);
        assert_eq!(gate.pending(0), Some(count + 1));
        assert_eq!(gate.reading(0), Reading::Unknown);
        // It answers again, with whatever sequence: what is there now is
        // read, at the count that was named.
        assert_eq!(gate.poll(5), count + 1);
        assert_eq!(gate.pending(5), None);
        assert_eq!(gate.reading(5), Reading::Known);
        // And the first copy after that is news as always.
        assert_eq!(gate.poll(6), count + 2);
        assert_eq!(gate.pending(6), None);
    }

    #[test]
    fn a_failed_read_is_not_the_same_as_no_image() {
        let raw = || Some(RawImage::Png(vec![1, 2, 3]));
        let never = || -> bool { panic!("asked only when nothing was read") };
        assert!(matches!(image_read(Ok(raw()), never), Ok(Some(RawImage::Png(_)))));
        assert!(matches!(image_read(Ok(None), || false), Ok(None)), "certainly none");
        // The clipboard could not be opened.
        assert!(matches!(image_read(Err("busy".into()), || true), Err(Unreadable)));
        assert!(matches!(image_read(Err("busy".into()), || false), Err(Unreadable)));
        // An image is offered, but its bytes could not be taken.
        assert!(matches!(image_read(Ok(None), || true), Err(Unreadable)));
    }

    /// The bridge as desktop sync sees it, over synthetic sequences. It says
    /// it counts while off, which the real one does not claim yet.
    struct Board {
        gate: Gate,
        sequence: i64,
        text: String,
        /// Another program holds the clipboard.
        busy: bool,
        reads: usize,
    }

    impl Board {
        fn new(sequence: i64, text: &str) -> Self {
            Self { gate: Gate::default(), sequence, text: text.into(), busy: false, reads: 0 }
        }

        /// This side writes `text`, at the sequence the system gives then.
        fn write(&mut self, text: &str) -> i64 {
            self.text = text.into();
            self.gate.wrote(self.sequence, Own::text(text))
        }
    }

    impl crate::model::clipboard::LocalClipboard for Board {
        fn pending(&mut self) -> Option<i64> {
            self.gate.pending(self.sequence)
        }
        fn change_count(&mut self) -> i64 {
            let verdict = self.gate.doubt(self.sequence).map(|own| {
                (own, (!self.busy).then(|| Own::text(&self.text) == own))
            });
            self.gate.poll_with(self.sequence, verdict)
        }
        fn read_text(&mut self) -> ClipboardText {
            match self.gate.reading(self.sequence) {
                Reading::Off => ClipboardText::None,
                Reading::Unknown => ClipboardText::Busy,
                Reading::Known if self.busy => ClipboardText::Busy,
                Reading::Known => {
                    self.reads += 1;
                    ClipboardText::Text(self.text.clone())
                }
            }
        }
        fn counts_while_off(&self) -> bool {
            true
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Copied {
        Never,
        WhileOff,
        BeforeOff,
    }

    /// Access is granted, ends and returns. Returns what a paste then does.
    fn paste_after_access_returned(copied: Copied) -> crate::model::paste::Paste {
        use crate::model::clipboard::{ClipboardSyncController, LocalClipboard};
        let mut board = Board::new(5, "A");
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        board.gate.set(Active, board.sequence);
        let count = board.change_count();
        clip.access_started(count, board.counts_while_off());
        assert!(clip.poll(&mut board).is_none());
        if let Copied::BeforeOff = copied {
            board.sequence = 6;
        }
        board.gate.set(Off, board.sequence);
        if let Copied::WhileOff = copied {
            board.sequence = 6;
        }
        board.gate.set(Active, board.sequence);
        let count = board.change_count();
        clip.access_started(count, board.counts_while_off());
        clip.paste.paste(1)
    }

    #[test]
    fn a_bridge_that_counts_while_off_lets_only_an_unchanged_paste_through() {
        use crate::model::paste::{Paste, Undelivered};
        assert_eq!(paste_after_access_returned(Copied::Never), Paste::Now);
        for copied in [Copied::WhileOff, Copied::BeforeOff] {
            assert_eq!(
                paste_after_access_returned(copied),
                Paste::Refuse(Undelivered::Failed),
                "{copied:?}"
            );
        }
    }

    #[test]
    fn unknown_on_access_does_not_send_the_first_reliable_selection() {
        use crate::model::clipboard::{ClipboardSyncController, LocalClipboard};
        use crate::model::paste::{Paste, Undelivered};
        for returning in [true, false] {
            let mut board = Board::new(5, "before");
            let mut clip = ClipboardSyncController::new("client".into(), 0);
            clip.set_session_connected(true, true, 0);
            if returning {
                board.gate.set(Active, 5);
                clip.access_started(board.change_count(), false);
                board.gate.set(Off, 5);
            }
            board.text = "old".into();
            for sequence in [6, 0, 0] {
                board.sequence = sequence;
                assert!(clip.poll(&mut board).is_none());
            }
            board.gate.set(Active, 0);
            clip.access_started(board.change_count(), false);
            for _ in 0..3 {
                board.gate.set(Paused, 0);
                if !returning {
                    board.gate.reset_formats(true, true, 0);
                }
                assert!(clip.poll(&mut board).is_none());
                assert_ne!(clip.paste.paste(1), Paste::Now);
            }
            board.sequence = 8;
            assert!(clip.poll(&mut board).is_none(), "old selection was sent");
            assert!(clip.poll(&mut board).is_none());
            assert_eq!(board.reads, 0);
            assert_eq!(clip.paste.paste(1), Paste::Refuse(Undelivered::Failed));
            board.sequence = 9;
            board.text = "new".into();
            assert_eq!(update_of(clip.poll(&mut board)).text, "new");
            assert!(clip.poll(&mut board).is_none());
            assert_eq!(board.reads, 1);
        }
    }

    #[test]
    fn rotating_images_after_a_zero_write_preserves_independent_text() {
        use crate::model::clipboard::{ClipboardSyncController, LocalClipboard};
        for reset in [0, 8] {
            let mut board = Board::new(5, "before");
            let mut clip = ClipboardSyncController::new("client".into(), 0);
            clip.set_session_connected(true, true, 0);
            board.gate.set(Active, 5);
            clip.access_started(board.change_count(), false);
            // The image helper returns only the post-close sample.
            let written = board.gate.wrote(0, Own::image(b"png"));
            clip.host_image_written(1, written);
            board.text = "new text".into();
            board.sequence = 8;
            board.gate.reset_formats(false, true, reset);
            assert_eq!(update_of(clip.poll(&mut board)).text, "new text");
            assert_eq!(board.gate.images_at, board.gate.seen);
            assert_eq!(board.gate.files_at, None);
            assert!(clip.poll(&mut board).is_none());
            assert_eq!(board.reads, 1);
        }
    }

    #[test]
    fn a_paste_waits_while_the_sequence_is_unknown() {
        use crate::model::clipboard::{ClipboardSyncController, LocalClipboard, News};
        use crate::model::paste::Paste;
        let mut board = Board::new(5, "A");
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        board.gate.set(Active, board.sequence);
        let count = board.change_count();
        clip.access_started(count, board.counts_while_off());
        assert!(clip.poll(&mut board).is_none());
        assert_eq!(clip.paste.paste(1), Paste::Now);
        // Unknown: maybe copied. The Host may have something older.
        board.sequence = 0;
        board.text = "B".into();
        assert!(clip.poll(&mut board).is_none());
        assert_eq!(clip.paste.paste(2), Paste::Wait);
        // Known again: what is there is sent, and the paste waits for it.
        board.sequence = 7;
        match clip.poll(&mut board) {
            Some(News::Text(Ok(message))) => match message.body {
                deskpane_protocol::MessageBody::ClipboardUpdate(update) => {
                    assert_eq!(update.text, "B")
                }
                other => panic!("{other:?}"),
            },
            _ => panic!("the copy was not read"),
        }
        assert_eq!(clip.paste.paste(3), Paste::Wait);
    }

    // This side's write while the system gave no sequence for it.

    fn update_of(news: Option<crate::model::clipboard::News>) -> deskpane_protocol::ClipboardUpdate {
        use crate::model::clipboard::News;
        match news {
            Some(News::Text(Ok(message))) => match message.body {
                deskpane_protocol::MessageBody::ClipboardUpdate(update) => update,
                other => panic!("{other:?}"),
            },
            Some(_) => panic!("not text"),
            None => panic!("nothing sent"),
        }
    }

    fn ack(update_id: &str, host_seq: u64) -> deskpane_protocol::ClipboardAck {
        deskpane_protocol::ClipboardAck {
            update_id: update_id.into(),
            host_seq,
            applied: true,
            reason: None,
        }
    }

    /// A session in which the Host's "H" was written here, and the system
    /// gave no sequence for that write.
    fn written_without_sequence() -> (Board, crate::model::clipboard::ClipboardSyncController) {
        use crate::model::clipboard::{ClipboardSyncController, LocalClipboard};
        let mut board = Board::new(5, "A");
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        board.gate.set(Active, board.sequence);
        let count = board.change_count();
        clip.access_started(count, board.counts_while_off());
        assert!(clip.poll(&mut board).is_none());
        let update = deskpane_protocol::ClipboardUpdate {
            update_id: "h".into(),
            source_device_id: "host".into(),
            host_seq: Some(1),
            text: "H".into(),
        };
        let answer = clip.handle_remote_update(&update, |text| {
            board.sequence = 0;
            Some(board.write(text))
        });
        assert!(answer.is_some(), "written and confirmed");
        // While the system gives no sequence, a paste waits.
        assert!(clip.poll(&mut board).is_none());
        assert_eq!(clip.paste.paste(1), crate::model::paste::Paste::Wait);
        (board, clip)
    }

    #[test]
    fn an_own_write_without_a_sequence_is_not_sent_back() {
        use crate::model::paste::{Paste, Undelivered};
        let (mut board, mut clip) = written_without_sequence();
        // The system answers again; the clipboard holds the Host's text.
        board.sequence = 9;
        assert!(clip.poll(&mut board).is_none(), "the Host's own text went back");
        assert_eq!(clip.paste.paste(2), Paste::Wait, "never released meanwhile");
        // Whether something was copied in between cannot be told apart from
        // the write: the paste is refused, not let through.
        assert!(clip.poll(&mut board).is_none());
        assert_eq!(clip.paste.paste(3), Paste::Refuse(Undelivered::Failed));
        // Pasting again changes nothing until there is a new copy.
        assert!(clip.poll(&mut board).is_none());
        assert_eq!(clip.paste.paste(4), Paste::Refuse(Undelivered::Failed));
        // A later copy is provably new: sent, and a paste waits for it.
        board.sequence = 10;
        board.text = "N".into();
        let next = update_of(clip.poll(&mut board));
        assert_eq!(next.text, "N");
        assert_eq!(clip.paste.paste(5), Paste::Wait);
        clip.handle_host_ack(&ack(&next.update_id, 2));
        assert_eq!(clip.paste.paste(6), Paste::Now);
    }

    #[test]
    fn a_copy_made_while_the_write_had_no_sequence_is_sent() {
        use crate::model::paste::Paste;
        let (mut board, mut clip) = written_without_sequence();
        board.text = "L".into();
        board.sequence = 9;
        assert_eq!(update_of(clip.poll(&mut board)).text, "L", "not the Host's text");
        assert_eq!(clip.paste.paste(2), Paste::Wait);
    }

    #[test]
    fn an_own_write_stays_in_doubt_while_the_clipboard_is_busy() {
        use crate::model::paste::Paste;
        let (mut board, mut clip) = written_without_sequence();
        board.sequence = 9;
        board.busy = true;
        for paste in 2..5 {
            assert!(clip.poll(&mut board).is_none());
            assert_eq!(clip.paste.paste(paste), Paste::Wait);
        }
        // Readable again, and still the Host's text: not sent back.
        board.busy = false;
        assert!(clip.poll(&mut board).is_none(), "the Host's own text went back");
        assert!(clip.poll(&mut board).is_none());
    }

    #[test]
    fn access_ending_after_an_own_write_without_a_sequence_starts_over() {
        use crate::model::clipboard::LocalClipboard;
        use crate::model::paste::{Paste, Undelivered};
        let (mut board, mut clip) = written_without_sequence();
        board.gate.set(Off, 0);
        board.sequence = 9;
        board.gate.set(Active, board.sequence);
        let count = board.change_count();
        clip.access_started(count, board.counts_while_off());
        assert!(clip.poll(&mut board).is_none(), "the baseline is not sent");
        assert_eq!(clip.paste.paste(2), Paste::Refuse(Undelivered::Failed));
        assert!(clip.poll(&mut board).is_none());
        board.sequence = 10;
        board.text = "N".into();
        assert_eq!(update_of(clip.poll(&mut board)).text, "N");
    }

    // The conditional write of files, on a synthetic clipboard.

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        Nothing,
        /// Another program copies after the count was checked.
        CopyBeforeOpen,
        RevokeBeforeOpen,
        /// Withdrawn and given again, with the same count and sequence.
        RegrantBeforeOpen,
        ReplaceFails,
        /// Another program copies right after the clipboard was closed.
        CopyAfterClose,
        CloseAddsNothing,
        /// Closing adds nothing, then an external copy adds one.
        AdjacentCopy,
        RegrantOnClose,
        UnknownAfterClose,
    }

    struct Sim<'a> {
        gate: &'a Mutex<Gate>,
        sequence: i64,
        event: Event,
        opened: bool,
        replaced: bool,
        closed: bool,
    }

    impl Exclusive for Sim<'_> {
        fn sequence(&self) -> i64 {
            assert!(self.gate.try_lock().is_some(), "sequence under the gate");
            if self.closed && self.event == Event::UnknownAfterClose { 0 } else { self.sequence }
        }
        fn open(&mut self, current: &dyn Fn() -> bool) -> bool {
            assert!(current());
            match self.event {
                Event::CopyBeforeOpen => self.sequence += 1,
                Event::RevokeBeforeOpen => self.gate.lock().set(Off, self.sequence),
                Event::RegrantBeforeOpen => {
                    self.gate.lock().set(Off, self.sequence);
                    self.gate.lock().set(Active, self.sequence);
                }
                _ => {}
            }
            self.opened = true;
            true
        }
        fn replace(&mut self, current: &dyn Fn() -> bool) -> bool {
            assert!(current());
            assert!(self.gate.try_lock().is_some(), "replace under the gate");
            if self.event == Event::ReplaceFails {
                return false;
            }
            // Emptied and set.
            self.sequence += 2;
            self.replaced = true;
            true
        }
        fn close(&mut self) {
            assert!(self.gate.try_lock().is_some(), "close under the gate");
            self.closed = true;
            if self.replaced {
                if matches!(self.event, Event::Nothing | Event::AdjacentCopy) {
                    assert_eq!(self.sequence, 7);
                }
                if !matches!(self.event, Event::CloseAddsNothing | Event::AdjacentCopy) {
                    self.sequence += 1;
                }
                if self.event == Event::AdjacentCopy {
                    self.sequence += 1;
                }
                if self.event == Event::RegrantOnClose {
                    self.gate.lock().set(Off, self.sequence);
                    self.gate.lock().set(Active, self.sequence);
                }
            }
            if self.event == Event::CopyAfterClose {
                self.sequence += 2;
            }
        }
    }

    const FILES: Own = Own::Files(7);

    impl crate::model::clipboard::LocalClipboard for Sim<'_> {
        fn pending(&mut self) -> Option<i64> {
            self.gate.lock().pending(self.sequence)
        }
        fn change_count(&mut self) -> i64 {
            self.gate.lock().poll(self.sequence)
        }
        fn download_count(&mut self) -> Option<i64> {
            download_start(self.gate, || self.sequence())
        }
        fn read_text(&mut self) -> ClipboardText {
            panic!("baseline read")
        }
        fn write_fetched_files(
            &mut self, _: &[PathBuf], expected: i64,
            grant: &crate::model::file_clipboard::FileGrant, current: &dyn Fn() -> bool,
        ) -> Option<i64> {
            write_if_unchanged(self.gate, self, expected, FILES, &|| grant.is_live() && current())
        }
    }

    #[test]
    fn unknown_download_start_preserves_the_offer_until_an_explicit_retry() {
        use crate::model::{
            clipboard::{ClipboardLease, ClipboardSyncController, LocalClipboard},
            clipboard_owner::{ClipboardOwner, Turn},
            file_clipboard::{FileClipboardController, FileSource},
        };

        let dir = tempfile::tempdir().unwrap();
        let mut owner = ClipboardOwner::new(Some(dir.path().join("owner")));
        let Turn::Taken { held, .. } = owner.check(|| true, Some("host"), true) else { panic!() };
        let claim = owner.claim().unwrap();
        let mut lease = ClipboardLease::default();
        lease.update(true, true);
        let source = FileSource::new();
        let (state, count) = granted(0);
        let gate = Mutex::new(state);
        let mut sim = Sim {
            gate: &gate, sequence: 0, event: Event::CloseAddsNothing,
            opened: false, replaced: false, closed: false,
        };
        let mut files = FileClipboardController::new("client".into(), count);
        files.confirm(source.subscribe(), count);
        files.handle_remote_update(&deskpane_protocol::FileClipboardUpdate {
            update_id: "original".into(), source_device_id: "host".into(), host_seq: Some(1),
            items: vec![], total_bytes: 0,
        }).unwrap();
        let mut clip = ClipboardSyncController::new("client".into(), count);
        clip.set_session_connected(true, true, count);
        clip.access_started(count, false);
        // After the paste timeout the ordinary image policy alone would admit a job.
        for _ in 0..64 {
            assert!(clip.poll(&mut sim).is_none());
        }
        assert!(clip.wants_host_image(Some(1)));
        let start = sim.download_count();
        assert_eq!(start, None);
        assert_eq!(clip.host_image_download_count(Some(1), start, &mut sim), None);
        let clicked = (lease.generation(), start);
        let queued = cached_selection(&gate);
        assert_eq!(queued, None);
        assert!(files.fetch_for_clipboard(&lease, claim, &mut sim, clicked).is_none());

        // A local copy becomes the first reliable selection. It is neither
        // sent nor writable by the earlier click, even at the same count.
        sim.sequence = 5;
        assert_eq!(sim.download_count(), None);
        // Access::hold checks pending writes before either download probe.
        assert_eq!(checked_count(&gate, || sim.sequence(), |_| true, |_, _| panic!("read")), count);
        assert!(files.fetch_for_clipboard(&lease, claim, &mut sim, clicked).is_none());
        assert_eq!(cached_selection(&gate), Some((state.epoch, count)));
        assert!(clip.poll(&mut sim).is_none());
        assert_eq!(sim.change_count(), count);
        assert_eq!(clip.host_image_download_count(Some(1), start, &mut sim), None);
        let retry = sim.download_count();
        assert_eq!(clip.host_image_download_count(Some(1), retry, &mut sim), Some(count));
        assert!(files.poll_local_files(count, || panic!("baseline sent")).is_none());
        assert!(!sim.opened && !sim.replaced);
        assert_eq!(files.remote_offer.as_ref().unwrap().update_id, "original");
        let click = (lease.generation(), retry);
        let stale = files.fetch_for_clipboard(&lease, claim, &mut sim, click).unwrap();
        gate.lock().set(lease.update(false, true).unwrap(), 5);
        assert!(files.fetch_for_clipboard(&lease, claim, &mut sim, click).is_none());
        gate.lock().set(lease.update(true, true).unwrap(), 5);
        assert_eq!(sim.download_count(), Some(count));
        assert!(!files.finish_fetch(&stale, &["old".into()], &lease, &mut sim, &held));
        assert!(!sim.opened && !sim.replaced);

        assert!(files.fetch_for_clipboard(&lease, claim, &mut sim, click).is_none());
        let retry = (lease.generation(), sim.download_count());
        let fetch = files.fetch_for_clipboard(&lease, claim, &mut sim, retry).unwrap();
        assert_eq!(fetch.offer.update_id, "original");
        assert!(files.finish_fetch(&fetch, &["file".into()], &lease, &mut sim, &held));
        assert!(sim.replaced && files.remote_offer.is_none());
        assert_eq!(sim.change_count(), count + 1);
        assert!(files.poll_local_files(count + 1, || panic!("echo")).is_none());
    }

    #[test]
    fn a_download_requires_a_stable_selection_and_rechecks_it_at_placement() {
        let (state, count) = granted(5);
        let gate = Mutex::new(state);
        assert_eq!(download_start(&gate, || 0), None);
        assert_eq!(download_start(&gate, || 6), None);
        let queued = cached_selection(&gate).unwrap();
        {
            let _busy = gate.lock();
            assert_eq!(cached_selection(&gate), None);
            assert_eq!(download_start(&gate, || panic!("busy")), None);
        }
        gate.lock().writing = true;
        assert_eq!(download_start(&gate, || panic!("writing")), None);
        assert_eq!(cached_selection(&gate), None);
        gate.lock().writing = false;
        // The same sequence and count after a regrant cannot validate an old probe.
        assert_eq!(download_start(&gate, || {
            gate.lock().set(Off, 5);
            gate.lock().set(Active, 5);
            5
        }), None);
        assert_ne!(cached_selection(&gate), Some(queued));
        let expected = download_start(&gate, || 5).unwrap();
        assert_eq!(expected, count);
        let mut sim = Sim {
            gate: &gate, sequence: 6, event: Event::Nothing,
            opened: false, replaced: false, closed: false,
        };
        assert_eq!(write_if_unchanged(&gate, &mut sim, expected, FILES, &|| true), None);
        assert!(!sim.opened && !sim.replaced);
        gate.lock().set(Off, 6);
        assert_eq!(download_start(&gate, || panic!("off")), None);
        assert_eq!(cached_selection(&gate), None);
        gate.lock().set(Active, 0);
        assert_eq!(download_start(&gate, || 6), None);
        assert_eq!(gate.lock().poll(6), count + 2);
        assert_eq!(download_start(&gate, || 6), Some(count + 2));
    }

    /// Granted at sequence 5. Returns the result, the count before, the
    /// clipboard and the gate.
    fn conditional(event: Event, offset: i64) -> (Option<i64>, i64, bool, bool, i64, Gate) {
        let gate = Mutex::new(Gate::default());
        gate.lock().set(Active, 5);
        let count = gate.lock().poll(5);
        let mut sim =
            Sim { gate: &gate, sequence: 5, event, opened: false, replaced: false, closed: false };
        let written = write_if_unchanged(&gate, &mut sim, count + offset, FILES, &|| true);
        let (opened, replaced, sequence) = (sim.opened, sim.replaced, sim.sequence);
        (written, count, opened, replaced, sequence, gate.into_inner())
    }

    #[test]
    fn a_replacement_channel_cannot_complete_an_open_in_progress() {
        use crate::model::file_clipboard::FileSource;
        struct Waiting {
            original: FileSource,
            closed: bool,
        }
        impl Exclusive for Waiting {
            fn sequence(&self) -> i64 { 5 }
            fn open(&mut self, current: &dyn Fn() -> bool) -> bool {
                assert!(current());
                self.original = FileSource::new();
                true
            }
            fn replace(&mut self, _: &dyn Fn() -> bool) -> bool {
                panic!("replaced after withdrawal")
            }
            fn close(&mut self) { self.closed = true; }
        }

        let mut board = Waiting { original: FileSource::new(), closed: false };
        let grant = board.original.subscribe();
        // Keep the watch open so only the source's closing flag can stop the write.
        let _sender = board.original.signal.clone();
        let (state, count) = granted(5);
        let gate = Mutex::new(state);
        let written = write_if_unchanged(&gate, &mut board, count, FILES, &|| grant.is_live());
        assert!(board.closed);
        assert!(grant.has_changed().is_ok() && !grant.is_live());
        assert_eq!(written, None);
        assert_eq!(gate.into_inner(), state);
    }

    #[test]
    fn a_disputed_text_read_requires_the_original_general_grant() {
        let (mut state, _) = granted(5);
        let written = state.wrote(0, Own::text("prior"));
        let gate = Mutex::new(state);
        let (sender, grant) = tokio::sync::watch::channel(());
        let allowed = |_: Own| grant.has_changed().is_ok();
        let count = checked_count(&gate, || 8, allowed, |_, current| {
            assert!(current());
            drop(sender);
            assert!(!current());
            Some(false)
        });
        assert_eq!(count, written);
        assert_eq!(checked_count(&gate, || 8, allowed, |_, _| panic!("stale read")), written);
        assert_eq!(gate.lock().poll(9), written + 1);
    }

    #[test]
    fn files_are_written_only_while_nothing_changed() {
        let (written, count, _, replaced, sequence, mut gate) = conditional(Event::Nothing, 0);
        assert_eq!(written, Some(count + 1));
        assert!(replaced);
        assert_eq!(gate.poll(sequence), count + 1, "own write is not news");
        // Closing need not advance the sequence.
        let (written, count, _, _, sequence, mut gate) =
            conditional(Event::CloseAddsNothing, 0);
        assert_eq!(written, Some(count + 1));
        assert_eq!(gate.poll(sequence), count + 1);
    }

    #[test]
    fn files_are_not_written_over_anything_newer() {
        // The count moved before the call.
        let (written, _, opened, _, _, _) = conditional(Event::Nothing, -1);
        assert_eq!((written, opened), (None, false));
        // A copy after the check and before the clipboard was open.
        let (written, count, opened, replaced, sequence, mut gate) =
            conditional(Event::CopyBeforeOpen, 0);
        assert_eq!((written, opened, replaced), (None, true, false), "not emptied");
        assert_eq!(gate.poll(sequence), count + 1, "that copy is news");
    }

    #[test]
    fn files_are_not_written_once_the_grant_ended() {
        for event in [Event::RevokeBeforeOpen, Event::RegrantBeforeOpen] {
            let (written, _, _, replaced, _, _) = conditional(event, 0);
            assert_eq!((written, replaced), (None, false), "{event:?}");
        }
        // Without access, or without a sequence, the clipboard is not opened.
        let gate = Mutex::new(Gate::default());
        let mut sim = Sim {
            gate: &gate,
            sequence: 5,
            event: Event::Nothing,
            opened: false,
            replaced: false,
            closed: false,
        };
        assert_eq!(write_if_unchanged(&gate, &mut sim, 0, FILES, &|| true), None);
        gate.lock().set(Active, 5);
        let count = gate.lock().poll(5);
        sim.sequence = 0;
        assert_eq!(write_if_unchanged(&gate, &mut sim, count, FILES, &|| true), None);
        assert!(!sim.opened);
    }

    #[test]
    fn a_failed_write_is_not_counted() {
        let (written, count, _, replaced, sequence, mut gate) =
            conditional(Event::ReplaceFails, 0);
        assert_eq!((written, replaced), (None, false));
        assert_eq!(gate.poll(sequence), count);
    }

    #[test]
    fn a_copy_right_after_the_write_is_news() {
        let (written, count, _, _, sequence, mut gate) = conditional(Event::CopyAfterClose, 0);
        assert_eq!(written, Some(count + 1));
        assert_eq!(gate.pending(sequence), Some(count + 2));
        gate.poll_with(sequence, Some((FILES, Some(false))));
        assert_eq!(gate.poll(sequence), count + 2, "taken for this side's own");
    }

    /// Two histories have identical before/inside/after samples. Only a
    /// read under the file grant distinguishes them.
    fn disputed_close(event: Event, contents: &str, news: bool) {
        let gate = Mutex::new(Gate::default());
        gate.lock().set(Active, 5);
        let mut sim =
            Sim { gate: &gate, sequence: 5, event, opened: false, replaced: false, closed: false };
        let own = Own::files(&[PathBuf::from("original")]);
        assert_eq!(write_if_unchanged(&gate, &mut sim, 1, own, &|| true), Some(2));
        assert_eq!(sim.sequence(), 8);
        assert_eq!(gate.lock().pending(8), Some(3));
        assert_eq!(gate.lock().reading(8), Reading::Unknown);
        assert_eq!(gate.lock().poll(8), 2, "a poll cannot guess");
        let count = checked_count(&gate, || sim.sequence(), |own| matches!(own, Own::Files(_)), |expected, current| {
            assert!(current());
            assert_eq!(expected, own);
            Some(Own::files(&[PathBuf::from(contents)]) == expected)
        });
        assert_eq!(count, if news { 3 } else { 2 });
        assert_eq!(gate.lock().pending(8), None);
        assert_eq!(gate.lock().poll(8), count);
        assert_eq!(gate.lock().poll(9), count + 1);
        assert_eq!(gate.lock().poll(9), count + 1);
    }

    #[test]
    fn close_only_is_not_echoed() {
        disputed_close(Event::Nothing, "original", false);
    }

    #[test]
    fn adjacent_copy_must_be_news() {
        disputed_close(Event::AdjacentCopy, "different", true);
    }

    #[test]
    fn identical_adjacent_copy_is_indistinguishable() {
        disputed_close(Event::AdjacentCopy, "original", false);
    }

    #[test]
    fn busy_or_zero_does_not_settle_a_disputed_close() {
        let gate = Mutex::new(conditional(Event::Nothing, 0).5);
        let never = |_: Own, _: &dyn Fn() -> bool| panic!("read without a sequence");
        assert_eq!(checked_count(&gate, || 0, |_| true, never), 2);
        assert_eq!(download_start(&gate, || 0), None);
        assert_eq!(checked_count(&gate, || 8, |own| matches!(own, Own::Files(_)), |_, _| None), 2);
        assert_eq!(download_start(&gate, || 8), None);
        assert_eq!(cached_selection(&gate), None);
        assert_eq!(gate.lock().pending(8), Some(3));
        let mut sim = Sim {
            gate: &gate, sequence: 8, event: Event::Nothing,
            opened: false, replaced: false, closed: false,
        };
        assert_eq!(write_if_unchanged(&gate, &mut sim, 2, FILES, &|| true), None);
        assert!(!sim.opened);
        assert_eq!(checked_count(&gate, || 8, |own| matches!(own, Own::Files(_)), |_, _| Some(false)), 3);
        assert_eq!(gate.lock().poll(8), 3);
    }

    #[test]
    fn a_later_copy_supersedes_an_unreadable_write_even_across_wrap() {
        let max = i64::from(u32::MAX);
        for (inside, after, first) in [(max, 0, 1), (max, 1, 1), (0, 1, 1), (7, 8, 8)] {
            let (mut gate, count) = granted(5);
            gate.wrote_own(inside, after, FILES);
            assert_eq!(gate.poll(first), count + 1);
            assert_eq!(gate.pending(first), Some(count + 2));
            assert_eq!(gate.poll(0), count + 1);
            assert_eq!(gate.poll(first + 1), count + 2);
            assert_eq!(gate.poll(first + 1), count + 2);
            assert_eq!(gate.pending(first + 1), None);
        }
    }

    #[test]
    fn replacement_grants_drop_only_their_own_dispute_and_start_at_the_current_selection() {
        for own in [FILES, Own::image(b"image")] {
            for now in [0, 8] {
                let file = own == FILES;
                let (mut gate, _) = granted(5);
                gate.wrote_own(7, 8, own);
                gate.reset_formats(!file, file, 8);
                assert_eq!(gate.doubt(8), Some(own), "other permission changed");
                gate.reset_formats(file, !file, now);
                assert_eq!(gate.doubt(8), None);
                let gate = Mutex::new(gate);
                let count = checked_count(&gate, || 8, |_| true, |_, _| panic!("old write"));
                let mut gate = gate.into_inner();
                assert_eq!(gate.pending(8), None);
                let baseline = if file { gate.files_at } else { gate.images_at };
                assert_eq!(baseline, Some(8));
                assert_eq!(gate.seen, baseline);
                assert_eq!(gate.poll(9), count + 1);
                assert_ne!(gate.seen, baseline);
                assert_eq!(gate.poll(9), count + 1);
            }
        }
    }

    #[test]
    fn the_other_format_never_authorizes_a_read() {
        for own in [FILES, Own::image(b"image")] {
            let file = own == FILES;
            let (mut state, _) = granted(5);
            state.wrote_own(7, 8, own);
            let gate = Mutex::new(state);
            let count = checked_count(&gate, || 8, |own| matches!(own, Own::Image(_)) == file, |_, _| panic!("wrong grant"));
            assert_eq!(count, 2);
            assert_eq!(gate.lock().pending(8), Some(3));
            let live = std::cell::Cell::new(true);
            let count = checked_count(&gate, || 8, |own| matches!(own, Own::Files(_)) == file && live.get(), |_, current| {
                assert!(current());
                live.set(false);
                assert!(!current());
                Some(false)
            });
            assert_eq!(count, 2, "withdrawn during the read");
            assert_eq!(gate.lock().pending(8), Some(3));
            assert_eq!(gate.lock().poll(9), 3, "later copy survives withdrawal");
        }
    }

    #[test]
    fn a_late_comparison_cannot_charge_another_epoch_or_write() {
        for regrant in [false, true] {
            let gate = Mutex::new(conditional(Event::Nothing, 0).5);
            let count = checked_count(&gate, || 8, |own| matches!(own, Own::Files(_)), |_, current| {
                assert!(current());
                {
                    let mut gate = gate.try_lock().expect("unlocked during comparison");
                    if regrant {
                        gate.set(Off, 8);
                        gate.set(Active, 8);
                    }
                    gate.wrote_own(7, 8, FILES);
                }
                assert!(!current());
                Some(false)
            });
            assert_eq!(count, if regrant { 4 } else { 3 });
            assert_eq!(gate.lock().doubt(8), Some(FILES));
            assert_eq!(gate.lock().poll(9), count + 1);
        }
    }

    #[test]
    fn a_late_verdict_cannot_reopen_a_settled_write_or_rebase_a_new_grant() {
        for regrant in [false, true] {
            let gate = Mutex::new(conditional(Event::Nothing, 0).5);
            let count = checked_count(&gate, || 8, |own| matches!(own, Own::Files(_)), |_, current| {
                let mut state = gate.lock();
                if regrant {
                    state.set(Off, 8);
                    state.set(Active, 9);
                } else {
                    state.poll_with(8, Some((FILES, Some(true))));
                }
                drop(state);
                assert!(!current());
                Some(false)
            });
            assert_eq!(count, if regrant { 3 } else { 2 });
            assert_eq!(gate.lock().poll(9), 3);
            assert_eq!(gate.lock().pending(9), None);
        }
    }

    #[test]
    fn a_moving_sequence_discards_the_verdict_without_double_counting() {
        for settled in [false, true] {
            let gate = Mutex::new(conditional(Event::Nothing, 0).5);
            let seq = std::cell::Cell::new(8);
            let count = checked_count(&gate, || seq.get(), |own| matches!(own, Own::Files(_)), |_, current| {
                seq.set(9);
                assert!(!current());
                if settled {
                    assert_eq!(gate.lock().poll(9), 3);
                }
                Some(false)
            });
            assert_eq!(count, if settled { 3 } else { 2 });
            assert_eq!(gate.lock().poll(9), 3);
            assert_eq!(gate.lock().poll(9), 3);
            assert_eq!(gate.lock().poll(10), 4);
        }
    }

    #[test]
    fn a_close_callback_cannot_commit_into_a_replacement_grant() {
        let (written, _, _, replaced, sequence, mut gate) = conditional(Event::RegrantOnClose, 0);
        assert!(replaced);
        assert_eq!(written, None);
        assert_eq!(gate.poll(sequence), 2, "only the new baseline");
        assert_eq!(gate.pending(sequence), None);
        assert_eq!(gate.poll(sequence + 1), 3);
    }

    #[test]
    fn a_write_with_no_sequence_after_it_is_recognized_by_its_contents() {
        let (written, count, _, _, sequence, gate) =
            conditional(Event::UnknownAfterClose, 0);
        assert_eq!(written, Some(count + 1));
        assert_eq!(gate.pending(0), Some(count + 2), "a paste waits");
        assert_eq!(gate.doubt(sequence), Some(FILES));
        // Nothing is written over a sequence still in doubt.
        let shared = Mutex::new(gate);
        let mut sim = Sim {
            gate: &shared,
            sequence,
            event: Event::Nothing,
            opened: false,
            replaced: false,
            closed: false,
        };
        assert_eq!(write_if_unchanged(&shared, &mut sim, count + 1, FILES, &|| true), None);
        assert!(!sim.opened);
        let mut gate = shared.into_inner();
        assert_eq!(gate.poll_with(sequence, Some((FILES, None))), count + 1, "unread");
        assert_eq!(gate.poll_with(sequence, Some((FILES, Some(true)))), count + 1);
        assert_eq!(gate.doubt(sequence), None);
        assert_eq!(gate.poll(sequence + 1), count + 2);
    }
}

/// Real clipboard calls, made only in a child test process that first moves
/// into a non-interactive window station. Each station has its own clipboard,
/// so the user's is never read or changed.
#[cfg(test)]
mod private_station_tests {
    use super::*;
    use deskpane_host::clipboard_image::ClipboardImage;
    use std::ffi::c_void;
    use ClipboardAccess::*;

    const CHILD: &str = "DESKPANE_TEST_PRIVATE_WINDOW_STATION";
    const WINSTA_ALL_ACCESS: u32 = 0x037F;
    const DESKTOP_ACCESS: u32 = 0x0001 | 0x0002 | 0x0080;
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateWindowStationW(name: *const u16, flags: u32, access: u32, sa: *const c_void) -> isize;
        fn SetProcessWindowStation(station: isize) -> i32;
        fn GetProcessWindowStation() -> isize;
        fn CreateDesktopW(
            name: *const u16,
            device: *const u16,
            mode: *const c_void,
            flags: u32,
            access: u32,
            sa: *const c_void,
        ) -> isize;
        fn SetThreadDesktop(desktop: isize) -> i32;
        fn CreateWindowExW(
            ex_style: u32,
            class: *const u16,
            name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *const c_void,
        ) -> isize;
        fn DestroyWindow(window: isize) -> i32;
        fn GetUserObjectInformationW(
            object: isize,
            index: i32,
            info: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
    }

    fn station_name() -> String {
        let mut buf = [0u16; 256];
        let mut needed = 0;
        let ok = unsafe {
            GetUserObjectInformationW(
                GetProcessWindowStation(),
                UOI_NAME,
                buf.as_mut_ptr().cast(),
                (buf.len() * 2) as u32,
                &mut needed,
            )
        };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// Panics before any clipboard call could reach the interactive WinSta0.
    fn enter_private_station() -> isize {
        let original = station_name();
        let desktop = unsafe {
            // Windows names the station; named ones need more rights.
            let station = CreateWindowStationW(std::ptr::null(), 0, WINSTA_ALL_ACCESS, std::ptr::null());
            assert_ne!(station, 0, "{}", std::io::Error::last_os_error());
            assert_ne!(SetProcessWindowStation(station), 0, "{}", std::io::Error::last_os_error());
            let name: Vec<u16> = "Default".encode_utf16().chain([0]).collect();
            let desktop = CreateDesktopW(
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                DESKTOP_ACCESS,
                std::ptr::null(),
            );
            assert_ne!(desktop, 0, "{}", std::io::Error::last_os_error());
            assert_ne!(SetThreadDesktop(desktop), 0, "{}", std::io::Error::last_os_error());
            desktop
        };
        let name = station_name();
        assert!(
            name != original && name.starts_with("Service-0x") && !name.eq_ignore_ascii_case("WinSta0"),
            "{original} -> {name}"
        );
        assert!(private().is_none());
        desktop
    }

    /// Another program that keeps the clipboard open until dropped. It opens
    /// with its own window, or like many programs without one.
    struct Holder(Option<std::sync::mpsc::Sender<()>>, Option<std::thread::JoinHandle<()>>);
    impl Holder {
        fn new(desktop: isize) -> Self {
            Self::with(desktop, true)
        }

        fn with(desktop: isize, named: bool) -> Self {
            let (opened_tx, opened) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let thread = std::thread::spawn(move || unsafe {
                assert_ne!(SetThreadDesktop(desktop), 0, "{}", std::io::Error::last_os_error());
                const HWND_MESSAGE: isize = -3;
                let class: Vec<u16> = "STATIC".encode_utf16().chain([0]).collect();
                let window = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    std::ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    0,
                    0,
                    std::ptr::null(),
                );
                assert_ne!(window, 0, "{}", std::io::Error::last_os_error());
                OpenClipboard(named.then_some(HWND(window as _))).unwrap();
                opened_tx.send(()).unwrap();
                let _ = released.recv();
                // Fails if someone else closed it.
                CloseClipboard().unwrap();
                DestroyWindow(window);
            });
            opened.recv().unwrap();
            Self(Some(release), Some(thread))
        }
    }
    impl Drop for Holder {
        fn drop(&mut self) {
            drop(self.0.take());
            self.1.take().unwrap().join().unwrap();
        }
    }

    fn empty() {
        let _open = Open::new(&|| true).unwrap();
        unsafe { EmptyClipboard().unwrap() };
    }

    fn sample() -> (ClipboardImage, EncodedImage) {
        let rgba = (0..29u32 * 7)
            .flat_map(|i| [i as u8, (i * 3) as u8, 200, (i * 9) as u8])
            .collect();
        let image = ClipboardImage::new(29, 7, rgba).unwrap();
        let encoded = EncodedImage::encode(&image).unwrap();
        (image, encoded)
    }

    /// Converts on another thread, as the controller does.
    fn prepare(encoded: &EncodedImage) -> PreparedImage {
        let encoded = encoded.clone();
        std::thread::spawn(move || prepare_image(encoded).unwrap()).join().unwrap()
    }

    #[test]
    fn clipboard_gate_in_private_window_station() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bridge::windows::clipboard::private_station_tests::child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env_remove(crate::platform::local_host::MOCK_VAR)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    #[test]
    #[ignore = "started by clipboard_gate_in_private_window_station"]
    fn child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let desktop = enter_private_station();
        empty();
        let (image, encoded) = sample();
        let file = [PathBuf::from(r"C:\DeskPane\test.txt")];

        // No session: sync is refused, local copy and paste still work.
        set_access(Off);
        assert!(image_supported());
        assert!(!sync_write_text("sync", &|| true));
        assert_eq!(read_text(), None);
        assert!(write_text("local"));
        assert_eq!(read_text().as_deref(), Some("local"));
        assert_eq!(sync_read_text(&|| true), ClipboardText::None);
        assert!(!write_file_paths(&file, &|| true));
        assert_eq!(read_file_paths(&|| true), None);
        assert!(matches!(read_image(&|| true), Ok(None)));
        assert_eq!(write_image(prepare(&encoded), change_count(), &|| true), None);
        assert_eq!(read_text().as_deref(), Some("local"));

        // Nothing is known from before the first grant: the count moves
        // once, and what was copied is only a baseline.
        let start = change_count() + 1;
        set_access(Active);
        assert_eq!(change_count(), start);
        assert_eq!(change_count(), start);
        assert_eq!(sync_read_text(&|| true), ClipboardText::Text("local".into()));

        // Unfocused: a copy in another program syncs at once.
        set_access(Paused);
        assert!(write_text("elsewhere"));
        assert_eq!(change_count(), start + 1);
        assert_eq!(sync_read_text(&|| true), ClipboardText::Text("elsewhere".into()));

        deskpane_host::desktop::windows::copy_pairing_text("482913").unwrap();
        assert_eq!(read_text().as_deref(), Some("482913"));
        assert_eq!(sync_read_text(&|| true), ClipboardText::None);
        assert!(write_text("ordinary"));
        assert_eq!(sync_read_text(&|| true), ClipboardText::Text("ordinary".into()));

        // A remote image arrives late, after a newer local copy: refused.
        let late = prepare(&encoded);
        let expected = change_count();
        assert!(write_text("newer"));
        assert_eq!(write_image(late, expected, &|| true), None);
        assert_eq!(read_text().as_deref(), Some("newer"));

        // Still unfocused, with nothing newer: written and not echoed.
        let expected = change_count();
        let written = write_image(prepare(&encoded), expected, &|| true).unwrap();
        assert_eq!(written, expected + 1);
        assert_eq!(change_count(), written);
        assert_eq!(sync_read_text(&|| true), ClipboardText::None);
        let pending = read_image(&|| true).unwrap().expect("image on the clipboard");
        let decoded = std::thread::spawn(pending).join().unwrap().unwrap();
        assert_eq!(decoded, image);

        // Prepared under one grant, written after it was withdrawn and given
        // again with the same count: refused, and the clipboard is kept.
        let stale = prepare(&encoded);
        let expected = change_count();
        set_access(Off);
        set_access(Active);
        assert_eq!(change_count(), expected);
        assert!(write_text("after regrant"));
        let expected = change_count();
        assert_eq!(write_image(stale, expected, &|| true), None);
        assert_eq!(read_text().as_deref(), Some("after regrant"));
        // A copy made while withdrawn moves the count once when the grant
        // returns, as a baseline that desktop sync never sends.
        set_access(Off);
        assert!(write_text("private"));
        assert_eq!(change_count(), expected);
        set_access(Active);
        let expected = expected + 1;
        assert_eq!(change_count(), expected);
        assert_eq!(change_count(), expected);

        // Text and files win over an image.
        assert!(matches!(read_image(&|| true), Ok(None)));
        assert!(write_file_paths(&file, &|| true));
        let after_files = change_count();
        assert_eq!(after_files, expected + 1, "own file write counted once");
        assert!(matches!(read_image(&|| true), Ok(None)));
        assert_eq!(read_file_paths(&|| true).as_deref(), Some(&file[..]));

        // Too much text is not the same as no text.
        let huge = "\u{4e2d}".repeat(deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES / 3 + 1);
        assert!(write_text(&huge));
        assert_eq!(change_count(), after_files + 1);
        assert_eq!(sync_read_text(&|| true), ClipboardText::TooLarge);
        assert_eq!(read_text().as_deref(), Some(&huge[..]), "local paste has no limit");
        let after_files = change_count();

        // Synced text from the Host is this side's own write.
        assert!(sync_write_text("from host", &|| true));
        assert_eq!(change_count(), after_files + 1);
        assert_eq!(change_count(), after_files + 1);

        escaped_text_at_the_frame_limit();
        busy_clipboard(desktop);
        read_beside_another_reader(desktop, &encoded);
        paste_waits_for_the_newest_copy();
        empty();
    }

    /// Another reader of the same copy costs a moment, not the copy, and is
    /// not cut short.
    fn read_beside_another_reader(desktop: isize, image: &EncodedImage) {
        assert!(write_text("copy"));
        change_count();
        let rival = Holder::with(desktop, false);
        assert_eq!(read(&|| true, false), None, "busy, not empty");
        assert_eq!(sync_read_text(&|| true), ClipboardText::Busy);
        drop(rival);
        assert_eq!(sync_read_text(&|| true), ClipboardText::Text("copy".into()));

        assert!(write_file_paths(&[PathBuf::from(r"C:\DeskPane\test.txt")], &|| true));
        let rival = Holder::with(desktop, false);
        assert_eq!(read_file_paths(&|| true), None);
        drop(rival);
        assert!(read_file_paths(&|| true).is_some());

        let dib = deskpane_host::desktop::windows::clipboard_image_win32::dibv5_for(image).unwrap();
        let before = sequence() as u32;
        deskpane_host::desktop::windows::write_win32_clipboard_image(image.png(), &dib, before, &|| true)
            .unwrap();
        change_count();
        let rival = Holder::with(desktop, false);
        assert!(read_image(&|| true).is_err());
        drop(rival);
        assert!(matches!(read_image(&|| true), Ok(Some(_))));
    }

    /// Text within its own limit whose finished message is exactly `size`
    /// bytes once JSON escapes every control character.
    fn escaped_text(size: usize) -> String {
        use deskpane_protocol::{ClipboardUpdate, MessageBody, WireMessage};
        let envelope = serde_json::to_vec(&WireMessage::v1(MessageBody::ClipboardUpdate(
            ClipboardUpdate {
                update_id: uuid::Uuid::nil().to_string(),
                source_device_id: "client".into(),
                host_seq: None,
                text: String::new(),
            },
        )))
        .unwrap();
        let left = size - envelope.len();
        let text = "\u{1}".repeat(left / 6) + &"x".repeat(left % 6);
        assert!(text.len() < deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES);
        text
    }

    /// A controller connected at the current clipboard, with sync on.
    fn connected() -> crate::model::clipboard::ClipboardSyncController {
        let mut clip = crate::model::clipboard::ClipboardSyncController::new("client".into(), 0);
        set_access(Active);
        clip.set_session_connected(true, true, change_count());
        clip
    }

    /// The clipboard of the private station, read like the desktop's.
    struct Station;
    impl crate::model::clipboard::LocalClipboard for Station {
        fn pending(&mut self) -> Option<i64> {
            None
        }
        fn change_count(&mut self) -> i64 {
            change_count()
        }
        fn read_text(&mut self) -> ClipboardText {
            sync_read_text(&|| true)
        }
    }

    /// One look, the way the controller looks on a tick or a paste.
    fn poll(
        clip: &mut crate::model::clipboard::ClipboardSyncController,
    ) -> Option<Result<deskpane_protocol::WireMessage, crate::model::clipboard::TextTooLarge>> {
        text(clip.poll(&mut Station))
    }

    fn text(
        news: Option<crate::model::clipboard::News>,
    ) -> Option<Result<deskpane_protocol::WireMessage, crate::model::clipboard::TextTooLarge>> {
        news.map(|news| match news {
            crate::model::clipboard::News::Text(text) => text,
            crate::model::clipboard::News::Image { .. } => panic!("the station has no images"),
        })
    }

    fn sent(
        message: Option<Result<deskpane_protocol::WireMessage, crate::model::clipboard::TextTooLarge>>,
    ) -> deskpane_protocol::ClipboardUpdate {
        match message {
            Some(Ok(deskpane_protocol::WireMessage {
                body: deskpane_protocol::MessageBody::ClipboardUpdate(update),
                ..
            })) => update,
            other => panic!("expected an update, got {other:?}"),
        }
    }

    fn ack(update_id: &str, host_seq: u64, applied: bool) -> deskpane_protocol::ClipboardAck {
        deskpane_protocol::ClipboardAck {
            update_id: update_id.into(),
            host_seq,
            applied,
            reason: None,
        }
    }

    /// Copies from a real Win32 clipboard, through the gate, into desktop
    /// sync. Only the limit itself: what fits and what is one byte over.
    fn escaped_text_at_the_frame_limit() {
        use crate::model::{clipboard::TextTooLarge, paste::{Paste, Undelivered}};
        use deskpane_protocol::{MAX_FRAME_BYTES, framing::encode_frame};
        let mut clip = connected();

        // Exactly at the limit once escaped: goes out whole.
        let largest = escaped_text(MAX_FRAME_BYTES);
        assert!(write_text(&largest));
        let Some(Ok(message)) = poll(&mut clip) else { panic!("largest text not sent") };
        assert_eq!(serde_json::to_vec(&message).unwrap().len(), MAX_FRAME_BYTES);
        assert!(encode_frame(&message).unwrap().len() > MAX_FRAME_BYTES);
        let first = sent(Some(Ok(message)));
        assert_eq!(first.text, largest);
        assert_eq!(clip.paste.paste(1), Paste::Wait, "not confirmed yet");

        // One byte more: only this copy is refused, and the local clipboard
        // keeps it.
        let over = escaped_text(MAX_FRAME_BYTES + 1);
        assert!(write_text(&over));
        assert_eq!(poll(&mut clip), Some(Err(TextTooLarge)));
        assert_eq!(clip.paste.paste(1), Paste::Refuse(Undelivered::TooLarge));
        assert_eq!(read_text().as_deref(), Some(over.as_str()));
        // Pasting again finds nothing new, and nothing older is sent.
        assert!(poll(&mut clip).is_none());
        assert!(poll(&mut clip).is_none());
        assert_eq!(clip.paste.paste(1), Paste::Refuse(Undelivered::TooLarge));
        // The late confirmation is about the earlier text.
        clip.handle_host_ack(&ack(&first.update_id, 1, true));
        assert_eq!(clip.paste.paste(1), Paste::Refuse(Undelivered::TooLarge));
        assert_eq!(clip.last_confirmed_host_seq, 1);
        // Losing focus changes nothing about it.
        set_access(Paused);
        assert!(poll(&mut clip).is_none());
        assert_eq!(clip.paste.paste(1), Paste::Refuse(Undelivered::TooLarge));
        set_access(Active);

        // The next copy that fits goes out; a paste waits for its answer.
        assert!(write_text("next"));
        let next = sent(poll(&mut clip));
        assert_eq!(next.text, "next");
        assert_ne!(next.update_id, first.update_id);
        assert_eq!(clip.paste.paste(1), Paste::Wait);
        clip.handle_host_ack(&ack(&next.update_id, 2, true));
        assert_eq!(clip.paste.paste(1), Paste::Now);
    }

    /// Another program holds the clipboard: reading is retried at the same
    /// copy, writing fails without moving anything, and a paste never goes
    /// ahead with what the Host had before.
    fn busy_clipboard(desktop: isize) {
        use crate::model::paste::{Paste, Undelivered};
        use deskpane_protocol::ClipboardUpdate;
        let mut clip = connected();

        // A copy, then the other program keeps the clipboard open.
        assert!(write_text("copied while busy"));
        let count = change_count();
        let holder = Holder::new(desktop);
        assert_eq!(sync_read_text(&|| true), ClipboardText::Busy);
        assert_eq!(read_text(), None);
        assert!(poll(&mut clip).is_none());
        assert!(poll(&mut clip).is_none());
        assert_eq!(clip.paste.paste(1), Paste::Wait, "unread copy holds the paste");

        // Writing fails and leaves both the count and the controller alone.
        assert!(!sync_write_text("lost", &|| true));
        assert!(!write_text("lost"));
        assert_eq!(change_count(), count);
        let remote = ClipboardUpdate {
            update_id: "remote-1".into(),
            source_device_id: "host".into(),
            host_seq: Some(7),
            text: "from host".into(),
        };
        let answer = clip.handle_remote_update(&remote, |text| {
            sync_write_text(text, &|| true).then(change_count)
        });
        assert!(answer.is_none(), "a failed write is never confirmed");
        assert_eq!(clip.last_confirmed_host_seq, 0);
        assert_eq!(clip.paste.paste(1), Paste::Wait);

        // Released: the same copy is read and sent, not skipped.
        drop(holder);
        assert_eq!(change_count(), count);
        let update = sent(poll(&mut clip));
        assert_eq!(update.text, "copied while busy");
        assert_eq!(clip.paste.paste(1), Paste::Wait);
        clip.handle_host_ack(&ack(&update.update_id, 8, false));
        assert_eq!(clip.paste.paste(1), Paste::Refuse(Undelivered::Failed), "Host did not take it");

        // Busy for good: given up after a while, and the paste is refused.
        assert!(write_text("never readable"));
        let holder = Holder::new(desktop);
        let mut looks = 0;
        while clip.paste.is_unread() || looks == 0 {
            assert!(poll(&mut clip).is_none());
            looks += 1;
            assert!(looks < 100, "never gave up");
        }
        assert_eq!(clip.paste.paste(1), Paste::Refuse(Undelivered::Failed));
        drop(holder);
        assert!(poll(&mut clip).is_none(), "the abandoned copy is not sent later");

        // The next copy is news again.
        assert!(write_text("after busy"));
        assert_eq!(sent(poll(&mut clip)).text, "after busy");
    }

    /// A paste waits until the Host confirms the newest copy. A confirmation
    /// of the copy before must not let it through.
    fn paste_waits_for_the_newest_copy() {
        use crate::model::{
            clipboard::ClipboardLease,
            input::InputSessionController,
            paste::{Paste, Settled, Undelivered, settle},
        };
        use deskpane_protocol::KeyCode;
        let mut clip = connected();

        assert!(write_text("A"));
        let a = sent(poll(&mut clip));
        assert_eq!(clip.paste.paste(1), Paste::Wait);

        // B is polled before A's answer: A's answer releases nothing.
        assert!(write_text("B"));
        let b = sent(poll(&mut clip));
        clip.handle_host_ack(&ack(&a.update_id, 1, true));
        assert_eq!(clip.paste.outcome(), None, "the paste was for A, not B");
        assert_eq!(clip.paste.paste(1), Paste::Wait);
        clip.handle_host_ack(&ack(&b.update_id, 2, true));
        assert_eq!(clip.paste.paste(1), Paste::Now);

        // The user pastes while C is on its way, then copies D, and C's answer
        // arrives before the next poll. Looking first finds D and drops the
        // paste, which was not for D.
        assert!(write_text("C"));
        let c = sent(poll(&mut clip));
        let mut lease = ClipboardLease::default();
        lease.update(true, true);
        let mut input = InputSessionController::default();
        input.set_video_signal_active(true);
        input.set_user_control_enabled(true);
        input.set_window_focused(true);
        input.set_host_state(true, true);
        input.handle_key(KeyCode::ControlLeft, true, false);
        let (mut keys, is_paste) = input.handle_key(KeyCode::KeyV, true, false);
        assert!(is_paste);
        assert_eq!(clip.paste.paste(lease.generation()), Paste::Wait);
        input.withhold_paste(&mut keys, true);
        assert!(write_text("D"));
        clip.handle_host_ack(&ack(&c.update_id, 3, true));
        let (news, settled) =
            settle(&mut input, &mut clip, &mut Station, &lease, std::time::Instant::now());
        assert_eq!(settled, Some(Settled::Refuse(Undelivered::Failed)));
        let d = sent(text(news));
        assert_eq!(d.text, "D");
        assert_eq!(clip.paste.paste(1), Paste::Wait);
        clip.handle_host_ack(&ack(&d.update_id, 4, true));
        assert_eq!(clip.paste.paste(1), Paste::Now);
    }
}
