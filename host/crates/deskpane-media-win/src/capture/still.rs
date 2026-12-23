//! One small still of a display, to be frosted for the device page of a paired
//! client, and whether the desktop may be shown there at all.
//!
//! Uses GDI only. A second Desktop Duplication of the same display could make
//! the stream of a session that starts meanwhile fail.
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::{
    Foundation::{BOOL, FALSE, HWND, LPARAM, TRUE},
    Graphics::Gdi::*,
    UI::WindowsAndMessaging::{
        EnumWindows, GetWindowDisplayAffinity, IsIconic, IsWindowVisible, WDA_MONITOR,
    },
};

use super::dxgi::{
    bound_desktop_id, current_desktop_id,
    snapshot::{Bitmap, Dc},
    BoundDesktop,
};
use super::first_image::{checked_snapshot, usable_bitmap};
use crate::preview::unlocked;

/// Top-down rows of `0x00RRGGBB`.
pub struct Still {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

/// Whether the ordinary desktop is shown, unlocked and without a window that
/// Windows blacks out in every capture. The lock cover is on the ordinary
/// desktop too, so the name of the desktop alone says nothing. Call on a thread
/// of its own: it is bound to the input desktop meanwhile.
pub fn presentable() -> bool {
    BoundDesktop::attach().is_ok_and(|desktop| shown(&desktop))
}

/// `desktop` must be bound to this thread.
fn shown(desktop: &BoundDesktop) -> bool {
    desktop.ordinary
        && unlocked()
        && !masked()
        && current_desktop_id().is_ok_and(|id| id == desktop.id)
        && bound_desktop_id() == Ok(desktop.id)
}

/// Call like `presentable`. Refuses what that refuses, also if it changes
/// during the copy, and a screen of a single color.
pub fn capture(display_id: &str, max_side: u32) -> Result<Still, String> {
    let desktop = BoundDesktop::attach()?;
    let still = checked_snapshot(|| shown(&desktop), || copy(display_id, max_side))
        .ok_or("the desktop is locked, masked or has changed")??;
    if !usable_bitmap(&still.pixels) {
        return Err("the screen is blank".into());
    }
    Ok(still)
}

/// Whether a visible window allows only the monitor to show its content.
/// Windows that are left out of captures altogether hide nothing.
fn masked() -> bool {
    unsafe extern "system" fn check(window: HWND, found: LPARAM) -> BOOL {
        let mut affinity = 0;
        if IsWindowVisible(window).as_bool()
            && !IsIconic(window).as_bool()
            && GetWindowDisplayAffinity(window, &mut affinity).is_ok()
            && affinity == WDA_MONITOR.0
        {
            *(found.0 as *mut bool) = true;
            return FALSE;
        }
        TRUE
    }
    let mut found = false;
    // Stopping early counts as an error.
    let ended = unsafe { EnumWindows(Some(check), LPARAM(&mut found as *mut bool as isize)) };
    found || ended.is_err()
}

fn copy(display_id: &str, max_side: u32) -> Result<Still, String> {
    let failed = |what: &str| format!("{what} failed for {display_id}");
    let name = display_id.trim_start_matches(r"\\.\");
    let name = HSTRING::from(format!(r"\\.\{name}"));
    unsafe {
        // The origin of this DC is the display itself. Never fall back to a
        // DC of the whole screen, which could show another display.
        let source = Dc(CreateDCW(PCWSTR(name.as_ptr()), PCWSTR(name.as_ptr()), None, None));
        if source.0.is_invalid() {
            return Err(failed("CreateDC"));
        }
        let (w, h) = (GetDeviceCaps(source.0, HORZRES), GetDeviceCaps(source.0, VERTRES));
        if !(2..=16384).contains(&w) || !(2..=16384).contains(&h) {
            return Err(failed("GetDeviceCaps"));
        }
        let side = w.max(h).max(max_side as i32);
        let fit = |n: i32| (n * max_side as i32 / side).max(1);
        let (width, height) = (fit(w), fit(h));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut data = std::ptr::null_mut();
        let bitmap = CreateDIBSection(source.0, &info, DIB_RGB_COLORS, &mut data, None, 0)
            .map(Bitmap)
            .map_err(|_| failed("CreateDIBSection"))?;
        let target = Dc(CreateCompatibleDC(source.0));
        if target.0.is_invalid() || data.is_null() {
            return Err(failed("CreateCompatibleDC"));
        }
        let len = width as usize * height as usize;
        // A driver may clip the copy.
        data.cast::<u32>().write_bytes(0, len);
        let old = SelectObject(target.0, bitmap.0);
        if old.is_invalid() {
            return Err(failed("SelectObject"));
        }
        // Averages the pixels, so that text stays readable.
        SetStretchBltMode(target.0, HALFTONE);
        let _ = SetBrushOrgEx(target.0, 0, 0, None);
        let copied = StretchBlt(target.0, 0, 0, width, height, source.0, 0, 0, w, h, SRCCOPY);
        SelectObject(target.0, old);
        if !GdiFlush().as_bool() || !copied.as_bool() {
            return Err(failed("StretchBlt"));
        }
        let pixels = std::slice::from_raw_parts(data.cast::<u32>(), len).to_vec();
        Ok(Still {
            width: width as u32,
            height: height as u32,
            pixels,
        })
    }
}
