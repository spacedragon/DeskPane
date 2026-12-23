//! Unicode text clipboard for the interactive user.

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
            IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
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
        for attempt in 0..10 {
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

pub fn change_count() -> i64 {
    if let Some(path) = private() {
        return std::fs::metadata(path)
            .and_then(|file| file.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |age| age.as_millis() as i64);
    }
    i64::from(unsafe { GetClipboardSequenceNumber() })
}

pub fn read() -> Result<Option<String>, ()> {
    if let Some(path) = private() {
        return std::fs::read_to_string(path).map(Some).map_err(|_| ());
    }
    read_with(
        Open::new(),
        |format| unsafe { IsClipboardFormatAvailable(format).is_ok() },
        read_open_text,
    )
}

fn read_with<G>(
    open: Option<G>,
    available: impl Fn(u32) -> bool,
    text: impl FnOnce() -> Option<String>,
) -> Result<Option<String>, ()> {
    let _guard = open.ok_or(())?;
    // Only classify the format while we hold the clipboard. Explorer can
    // publish a text representation alongside the file list.
    if available(CF_HDROP_ID) || !available(CF_UNICODETEXT.0.into()) {
        return Ok(None);
    }
    text().map(Some).ok_or(())
}

fn read_open_text() -> Option<String> {
    unsafe {
        let memory = HGLOBAL(GetClipboardData(CF_UNICODETEXT.0.into()).ok()?.0);
        let units = (GlobalSize(memory) / 2).min(deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES + 1);
        if units == 0 {
            return None;
        }
        let start = GlobalLock(memory).cast::<u16>();
        if start.is_null() {
            return None;
        }
        let words = std::slice::from_raw_parts(start, units);
        let end = words.iter().position(|&c| c == 0).unwrap_or(units);
        let text = String::from_utf16_lossy(&words[..end]);
        let _ = GlobalUnlock(memory);
        Some(text)
    }
}

#[test]
fn clipboard_busy_and_unreadable_text_are_distinct_from_non_text() {
    let unicode = |format| format == u32::from(CF_UNICODETEXT.0);
    let no_read = || panic!("must not read text");
    assert_eq!(read_with(None::<()>, |_| panic!("not open"), no_read), Err(()));
    assert_eq!(read_with(Some(()), unicode, || None), Err(()));
    assert_eq!(read_with(Some(()), |_| false, no_read), Ok(None));
    assert_eq!(read_with(Some(()), |_| true, no_read), Ok(None));
    assert_eq!(
        read_with(Some(()), unicode, || Some("new".into())),
        Ok(Some("new".into()))
    );
}

pub fn write(text: &str) -> bool {
    if text.contains('\0') {
        return false;
    }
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

pub fn read_file_paths() -> Option<Vec<PathBuf>> {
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

pub fn write_file_paths(paths: &[PathBuf]) -> bool {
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
