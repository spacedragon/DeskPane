//! One blurred still of a display, for the device page of a paired client.
//!
//! Uses GDI only. A second Desktop Duplication of the same display could make
//! the stream of a session that starts meanwhile fail. GDI also leaves out or
//! blacks out what Windows protects from capture, and nothing here undoes that.
use deskpane_protocol::FrostedPreview;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Graphics::Gdi::*;

use super::dxgi::{
    bound_desktop_id, current_desktop_id,
    snapshot::{Bitmap, Dc},
    BoundDesktop,
};
use super::first_image::{checked_snapshot, prepare_scaling, usable_bitmap};
use crate::preview::unlocked;

/// The picture is scaled to this before it is blurred. The blurred field has
/// the same shape for every display.
const WIDTH: i32 = 320;
const HEIGHT: i32 = 200;

/// Call on a thread of its own: it is bound to the input desktop meanwhile.
/// Fails unless the unlocked ordinary desktop is shown before and after the
/// copy, and for a screen of a single color.
pub fn frosted(display_id: &str) -> Result<FrostedPreview, String> {
    let desktop = BoundDesktop::attach()?;
    let shown = || {
        desktop.ordinary
            && unlocked()
            && current_desktop_id().is_ok_and(|id| id == desktop.id)
            && bound_desktop_id() == Ok(desktop.id)
    };
    checked_snapshot(shown, || copy(display_id)).ok_or("the desktop is locked or has changed")?
}

fn copy(display_id: &str) -> Result<FrostedPreview, String> {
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
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: WIDTH,
                biHeight: -HEIGHT,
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
        if !prepare_scaling(w, h, || {
            SetStretchBltMode(target.0, HALFTONE) != 0
                && SetBrushOrgEx(target.0, 0, 0, None).as_bool()
        }) {
            return Err(failed("preview scaling"));
        }
        let len = (WIDTH * HEIGHT) as usize;
        // A driver may clip the copy.
        data.cast::<u32>().write_bytes(0, len);
        let old = SelectObject(target.0, bitmap.0);
        if old.is_invalid() {
            return Err(failed("SelectObject"));
        }
        let copied = StretchBlt(target.0, 0, 0, WIDTH, HEIGHT, source.0, 0, 0, w, h, SRCCOPY);
        SelectObject(target.0, old);
        if !GdiFlush().as_bool() || !copied.as_bool() {
            return Err(failed("StretchBlt"));
        }
        // The bitmap outlives both views. Only the blurred field leaves here.
        if !usable_bitmap(std::slice::from_raw_parts(data.cast::<u32>(), len)) {
            return Err("the screen is blank".into());
        }
        let bgra = std::slice::from_raw_parts(data.cast::<u8>(), len * 4);
        FrostedPreview::from_bgra(WIDTH as u32, HEIGHT as u32, WIDTH as usize * 4, bgra)
            .ok_or_else(|| failed("blurring"))
    }
}
