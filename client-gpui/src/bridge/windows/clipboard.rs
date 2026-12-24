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
    Foundation::{GlobalFree, HANDLE, HGLOBAL},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
            OpenClipboard, SetClipboardData,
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

struct Open;
impl Open {
    /// Another process may hold the clipboard for a moment.
    fn new() -> Option<Self> {
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(4));
            }
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Some(Self);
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
fn read() -> Option<Option<String>> {
    if let Some(path) = private() {
        return Some(std::fs::read_to_string(path).ok());
    }
    let _open = Open::new()?;
    Some(read_open())
}

pub fn read_text() -> Option<String> {
    read().flatten()
}

fn read_open() -> Option<String> {
    unsafe {
        // Explorer can publish a text representation alongside the file list.
        if GetClipboardData(CF_HDROP_ID).is_ok() {
            return None;
        }
        let memory = HGLOBAL(GetClipboardData(CF_UNICODETEXT.0.into()).ok()?.0);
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
    if let Some(path) = private() {
        return std::fs::write(path, text).is_ok();
    }
    let words: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let Some(_open) = Open::new() else {
        tracing::warn!("clipboard is busy");
        return false;
    };
    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, words.len() * 2) else {
            return false;
        };
        let start = GlobalLock(memory).cast::<u16>();
        if !start.is_null() {
            std::ptr::copy_nonoverlapping(words.as_ptr(), start, words.len());
            let _ = GlobalUnlock(memory);
            // Ownership moves to the system only on success.
            if SetClipboardData(CF_UNICODETEXT.0.into(), Some(HANDLE(memory.0))).is_ok() {
                return true;
            }
        }
        let _ = GlobalFree(Some(memory));
        false
    }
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

fn read_files() -> Option<Vec<PathBuf>> {
    if private().is_some() {
        return None;
    }
    let _open = Open::new()?;
    unsafe {
        let memory = HGLOBAL(GetClipboardData(CF_HDROP_ID).ok()?.0);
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

fn write_files(paths: &[PathBuf]) -> bool {
    if private().is_some() || paths.is_empty() {
        return false;
    }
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
    let total_bytes = size_of::<DropFilesHeader>() + wide.len() * 2;
    let Some(_open) = Open::new() else {
        return false;
    };
    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, total_bytes) else {
            return false;
        };
        let dst = GlobalLock(memory).cast::<u8>();
        if !dst.is_null() {
            std::ptr::copy_nonoverlapping(
                std::ptr::from_ref(&header).cast::<u8>(),
                dst,
                size_of::<DropFilesHeader>(),
            );
            std::ptr::copy_nonoverlapping(
                wide.as_ptr().cast::<u8>(),
                dst.add(size_of::<DropFilesHeader>()),
                wide.len() * 2,
            );
            let _ = GlobalUnlock(memory);
            if SetClipboardData(CF_HDROP_ID, Some(HANDLE(memory.0))).is_ok() {
                return true;
            }
        }
        let _ = GlobalFree(Some(memory));
        false
    }
}

/// Follows `ClipboardAccess` and turns the system sequence into the change
/// count that desktop sync sees. The count only moves for a copy made while
/// the session had access, or for this side's own write. Whatever was on the
/// clipboard before access started is a baseline, never news.
#[derive(Debug, Default)]
struct Gate {
    access: ClipboardAccess,
    count: i64,
    /// Sequence of the last selection that was accounted for. `None` until
    /// there is reliable evidence.
    seen: Option<i64>,
    /// Changes whenever access ends or starts, so that an image prepared
    /// under one grant is never written under the next.
    epoch: u64,
}

impl Gate {
    /// Repeating the current access, or moving between focused and
    /// unfocused, changes nothing.
    fn set(&mut self, access: ClipboardAccess, sequence: i64) {
        let before = std::mem::replace(&mut self.access, access);
        match (before == ClipboardAccess::Off, access == ClipboardAccess::Off) {
            // Forget the selection. What is there when access starts again
            // becomes the baseline.
            (false, true) => {
                self.seen = None;
                self.epoch += 1;
            }
            (true, false) => {
                self.seen = (sequence != 0).then_some(sequence);
                self.epoch += 1;
            }
            _ => {}
        }
    }

    fn active(&self) -> bool {
        self.access != ClipboardAccess::Off
    }

    /// A different selection while active is news, unless there was no
    /// baseline to compare with.
    fn observe(&mut self, sequence: i64) {
        if sequence == 0 || self.seen == Some(sequence) {
            return;
        }
        if self.seen.is_some() {
            self.count += 1;
        }
        self.seen = Some(sequence);
    }

    fn poll(&mut self, sequence: i64) -> i64 {
        if self.active() {
            self.observe(sequence);
        }
        self.count
    }

    /// This side put something on the clipboard.
    fn wrote(&mut self, sequence: i64) -> i64 {
        self.count += 1;
        self.seen = (sequence != 0).then_some(sequence);
        self.count
    }
}

// Only the UI thread calls these. The lock is never held across clipboard
// calls that can block on another application.
static GATE: Mutex<Gate> = Mutex::new(Gate {
    access: ClipboardAccess::Off,
    count: 0,
    seen: None,
    epoch: 0,
});

pub fn set_access(access: ClipboardAccess) {
    let sequence = sequence();
    GATE.lock().set(access, sequence);
}

pub fn change_count() -> i64 {
    let sequence = sequence();
    GATE.lock().poll(sequence)
}

fn active() -> bool {
    GATE.lock().active()
}

/// Accounts for this side's write, if access lasted until it was done.
fn note_write(written: bool) -> bool {
    if written {
        let sequence = sequence();
        GATE.lock().wrote(sequence);
    }
    written
}

pub fn sync_read_text() -> ClipboardText {
    if !active() {
        return ClipboardText::None;
    }
    read().map_or(ClipboardText::Busy, ClipboardText::from_read)
}

pub fn sync_write_text(text: &str) -> bool {
    active() && note_write(write_text(text))
}

pub fn read_file_paths() -> Option<Vec<PathBuf>> {
    active().then(read_files).flatten()
}

pub fn write_file_paths(paths: &[PathBuf]) -> bool {
    active() && note_write(write_files(paths))
}

/// The stand-in file of the local test Host holds text only.
pub fn image_supported() -> bool {
    private().is_none()
}

/// Copies the image bytes; decoding happens in the returned closure.
pub fn read_image() -> Option<PendingImage> {
    if !image_supported() || !active() {
        return None;
    }
    let raw = win32::read_win32_clipboard_image().ok()??;
    Some(Box::new(move || clipboard_image_win32::decode_raw_image(raw)))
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
pub fn write_image(image: PreparedImage, expected: i64) -> Option<i64> {
    if !image_supported() {
        return None;
    }
    let sequence = {
        let mut gate = GATE.lock();
        let sequence = u32::try_from(sequence()).ok().filter(|&s| s != 0)?;
        if !gate.active() || gate.epoch != image.epoch || gate.poll(i64::from(sequence)) != expected
        {
            return None;
        }
        sequence
    };
    let written =
        win32::write_win32_clipboard_image(image.image.png(), &image.dib, sequence, &active);
    match written {
        Ok(after) => Some(GATE.lock().wrote(i64::from(after))),
        Err(error) => {
            tracing::debug!("clipboard image not written: {error}");
            None
        }
    }
}

use crate::bridge::{ClipboardAccess, ClipboardText, PendingImage};
use deskpane_host::clipboard_image::{EncodedImage, ImageError};
use deskpane_host::desktop::windows::{self as win32, clipboard_image_win32};
use parking_lot::Mutex;

#[cfg(test)]
mod tests {
    use super::*;
    use ClipboardAccess::*;

    #[test]
    fn copies_count_only_while_access_lasts() {
        let mut gate = Gate::default();
        // Off: nothing moves, whatever happens to the clipboard.
        assert_eq!(gate.poll(5), 0);
        assert!(!gate.active());
        // Activation takes the clipboard as it is, never as news.
        gate.set(Active, 7);
        assert_eq!(gate.poll(7), 0);
        assert_eq!(gate.poll(8), 1);
        assert_eq!(gate.poll(8), 1);
        // A copy made while off is the next baseline.
        gate.set(Off, 8);
        assert!(!gate.active());
        assert_eq!(gate.poll(9), 1);
        gate.set(Active, 10);
        assert_eq!(gate.poll(10), 1);
    }

    #[test]
    fn unfocused_session_keeps_syncing() {
        let mut gate = Gate::default();
        gate.set(Active, 3);
        gate.set(Paused, 3);
        assert!(gate.active(), "remote copies still land while unfocused");
        // A new copy in another program while unfocused is news at once.
        assert_eq!(gate.poll(4), 1);
        gate.set(Active, 4);
        assert_eq!(gate.poll(4), 1, "regaining focus is not news");
        // Starting unfocused is still a fresh baseline.
        gate.set(Off, 4);
        gate.set(Paused, 9);
        assert_eq!(gate.poll(9), 1);
        assert_eq!(gate.poll(10), 2);
    }

    #[test]
    fn permission_withdrawn_and_regained_starts_over() {
        let mut gate = Gate::default();
        gate.set(Active, 1);
        gate.set(Paused, 1);
        gate.set(Off, 1);
        // Copied while withdrawn: must not be sent later.
        gate.set(Paused, 2);
        gate.set(Active, 2);
        assert_eq!(gate.poll(2), 0);
        assert_eq!(gate.poll(3), 1);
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
        gate.set(Active, 1);
        gate.set(Active, 2);
        assert_eq!(gate.poll(2), 1, "setting Active again does not rebase");
        gate.set(Paused, 2);
        gate.set(Paused, 3);
        assert_eq!(gate.poll(3), 2);
        gate.set(Off, 3);
        gate.set(Off, 4);
        assert_eq!(gate.poll(5), 2);
    }

    #[test]
    fn no_evidence_never_counts_as_a_copy() {
        let mut gate = Gate::default();
        gate.set(Active, 0);
        assert_eq!(gate.poll(0), 0);
        assert_eq!(gate.poll(6), 0, "first reliable sequence is a baseline");
        assert_eq!(gate.poll(7), 1);
        gate.set(Off, 7);
        gate.set(Active, 0);
        assert_eq!(gate.poll(0), 1);
        assert_eq!(gate.poll(8), 1, "baseline after an unreadable start");
    }

    #[test]
    fn own_writes_move_the_count_once() {
        let mut gate = Gate::default();
        gate.set(Active, 1);
        assert_eq!(gate.wrote(4), 1);
        assert_eq!(gate.poll(4), 1, "own write is not reported again");
        assert_eq!(gate.poll(5), 2);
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
    /// with its own window: opens without one share a single lock.
    struct Holder(Option<std::sync::mpsc::Sender<()>>, Option<std::thread::JoinHandle<()>>);
    impl Holder {
        fn new(desktop: isize) -> Self {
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
                OpenClipboard(Some(windows::Win32::Foundation::HWND(window as _))).unwrap();
                opened_tx.send(()).unwrap();
                let _ = released.recv();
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
        let _open = Open::new().unwrap();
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
        assert!(!sync_write_text("sync"));
        assert_eq!(read_text(), None);
        assert!(write_text("local"));
        assert_eq!(read_text().as_deref(), Some("local"));
        assert_eq!(sync_read_text(), ClipboardText::None);
        assert!(!write_file_paths(&file));
        assert_eq!(read_file_paths(), None);
        assert!(read_image().is_none());
        assert_eq!(write_image(prepare(&encoded), change_count()), None);
        assert_eq!(read_text().as_deref(), Some("local"));

        // What was copied before access is a baseline.
        let start = change_count();
        set_access(Active);
        assert_eq!(change_count(), start);
        assert_eq!(sync_read_text(), ClipboardText::Text("local".into()));

        // Unfocused: a copy in another program syncs at once.
        set_access(Paused);
        assert!(write_text("elsewhere"));
        assert_eq!(change_count(), start + 1);
        assert_eq!(sync_read_text(), ClipboardText::Text("elsewhere".into()));

        // A remote image arrives late, after a newer local copy: refused.
        let late = prepare(&encoded);
        let expected = change_count();
        assert!(write_text("newer"));
        assert_eq!(write_image(late, expected), None);
        assert_eq!(read_text().as_deref(), Some("newer"));

        // Still unfocused, with nothing newer: written and not echoed.
        let expected = change_count();
        let written = write_image(prepare(&encoded), expected).unwrap();
        assert_eq!(written, expected + 1);
        assert_eq!(change_count(), written);
        assert_eq!(sync_read_text(), ClipboardText::None);
        let pending = read_image().expect("image on the clipboard");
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
        assert_eq!(write_image(stale, expected), None);
        assert_eq!(read_text().as_deref(), Some("after regrant"));
        // A copy made while withdrawn is not news after the grant returns.
        set_access(Off);
        assert!(write_text("private"));
        set_access(Active);
        assert_eq!(change_count(), expected);

        // Text and files win over an image.
        assert!(read_image().is_none());
        assert!(write_file_paths(&file));
        let after_files = change_count();
        assert_eq!(after_files, expected + 1, "own file write counted once");
        assert!(read_image().is_none());
        assert_eq!(read_file_paths().as_deref(), Some(&file[..]));

        // Too much text is not the same as no text.
        let huge = "\u{4e2d}".repeat(deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES / 3 + 1);
        assert!(write_text(&huge));
        assert_eq!(change_count(), after_files + 1);
        assert_eq!(sync_read_text(), ClipboardText::TooLarge);
        assert_eq!(read_text().as_deref(), Some(&huge[..]), "local paste has no limit");
        let after_files = change_count();

        // Synced text from the Host is this side's own write.
        assert!(sync_write_text("from host"));
        assert_eq!(change_count(), after_files + 1);
        assert_eq!(change_count(), after_files + 1);

        escaped_text_at_the_frame_limit();
        busy_clipboard(desktop);
        paste_waits_for_the_newest_copy();
        empty();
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
            sync_read_text()
        }
    }

    /// One look, the way the controller looks on a tick or a paste.
    fn poll(
        clip: &mut crate::model::clipboard::ClipboardSyncController,
    ) -> Option<Result<deskpane_protocol::WireMessage, crate::model::clipboard::TextTooLarge>> {
        clip.poll(&mut Station)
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
        assert_eq!(sync_read_text(), ClipboardText::Busy);
        assert_eq!(read_text(), None);
        assert!(poll(&mut clip).is_none());
        assert!(poll(&mut clip).is_none());
        assert_eq!(clip.paste.paste(1), Paste::Wait, "unread copy holds the paste");

        // Writing fails and leaves both the count and the controller alone.
        assert!(!sync_write_text("lost"));
        assert!(!write_text("lost"));
        assert_eq!(change_count(), count);
        let remote = ClipboardUpdate {
            update_id: "remote-1".into(),
            source_device_id: "host".into(),
            host_seq: Some(7),
            text: "from host".into(),
        };
        let answer = clip.handle_remote_update(&remote, |text| {
            sync_write_text(text).then(change_count)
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
        let d = sent(news);
        assert_eq!(d.text, "D");
        assert_eq!(clip.paste.paste(1), Paste::Wait);
        clip.handle_host_ack(&ack(&d.update_id, 4, true));
        assert_eq!(clip.paste.paste(1), Paste::Now);
    }
}
