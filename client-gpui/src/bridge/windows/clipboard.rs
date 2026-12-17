//! Unicode text clipboard for the interactive user.

use std::{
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

pub fn read() -> Option<String> {
    if let Some(path) = private() {
        return std::fs::read_to_string(path).ok();
    }
    let _open = Open::new()?;
    unsafe {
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

pub fn write(text: &str) {
    if let Some(path) = private() {
        let _ = std::fs::write(path, text);
        return;
    }
    let words: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let Some(_open) = Open::new() else {
        tracing::warn!("clipboard is busy");
        return;
    };
    unsafe {
        if EmptyClipboard().is_err() {
            return;
        }
        let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, words.len() * 2) else {
            return;
        };
        let start = GlobalLock(memory).cast::<u16>();
        if !start.is_null() {
            std::ptr::copy_nonoverlapping(words.as_ptr(), start, words.len());
            let _ = GlobalUnlock(memory);
            // Ownership moves to the system only on success.
            if SetClipboardData(CF_UNICODETEXT.0.into(), Some(HANDLE(memory.0))).is_ok() {
                return;
            }
        }
        let _ = GlobalFree(Some(memory));
    }
}
