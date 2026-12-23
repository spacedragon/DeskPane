//! A single fresh BGRA upload for a stationary ordinary desktop. Only reached
//! after a successful Desktop Duplication bind, never after an access error.
use super::super::first_image::usable_bitmap;
use crate::pipeline::SnapshotResult;
use windows::core::PCWSTR;
use windows::Win32::Graphics::{
    Direct3D11::{ID3D11DeviceContext, ID3D11Texture2D},
    Dxgi::{Common::DXGI_MODE_ROTATION_IDENTITY, IDXGIOutput, DXGI_OUTPUT_DESC},
    Gdi::*,
};

pub(in crate::capture) struct Dc(pub(in crate::capture) HDC);
impl Drop for Dc {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}
pub(in crate::capture) struct Bitmap(pub(in crate::capture) HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0);
        }
    }
}

fn matches_output(d: &DXGI_OUTPUT_DESC, width: i32, height: i32) -> bool {
    let r = d.DesktopCoordinates;
    d.AttachedToDesktop.as_bool()
        && !d.Monitor.is_invalid()
        && d.Rotation == DXGI_MODE_ROTATION_IDENTITY
        && r.right - r.left == width
        && r.bottom - r.top == height
        && d.DeviceName[0] != 0
        && d.DeviceName.contains(&0)
}

pub(super) fn copy(
    output: &IDXGIOutput,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> SnapshotResult {
    use SnapshotResult::*;
    if !(2..=16384).contains(&width) || !(2..=16384).contains(&height) {
        return Unavailable;
    }
    let (w, h) = (width as i32, height as i32);
    unsafe {
        let Ok(desc) = output.GetDesc() else {
            return OutputChanged;
        };
        if !matches_output(&desc, w, h) {
            return Unavailable;
        }
        // A device-specific DC has its origin at this display, even on a
        // monitor left of the primary display. Never substitute a global DC.
        let name = PCWSTR(desc.DeviceName.as_ptr());
        let src = Dc(CreateDCW(name, name, None, None));
        if src.0.is_invalid()
            || GetDeviceCaps(src.0, HORZRES) != w
            || GetDeviceCaps(src.0, VERTRES) != h
        {
            return Unavailable;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut data = std::ptr::null_mut();
        let Ok(handle) = CreateDIBSection(src.0, &info, DIB_RGB_COLORS, &mut data, None, 0) else {
            return Unavailable;
        };
        let bitmap = Bitmap(handle);
        let dst = Dc(CreateCompatibleDC(src.0));
        if dst.0.is_invalid() || data.is_null() {
            return Unavailable;
        }
        // Do not expose uninitialized DIB bytes even if a driver clips the copy.
        data.cast::<u32>().write_bytes(0, w as usize * h as usize);
        let old = SelectObject(dst.0, bitmap.0);
        if old.is_invalid() {
            return Unavailable;
        }
        let copied = BitBlt(dst.0, 0, 0, w, h, src.0, 0, 0, SRCCOPY | CAPTUREBLT).is_ok();
        SelectObject(dst.0, old);
        if !GdiFlush().as_bool() || !copied {
            return Unavailable;
        }
        let Ok(after) = output.GetDesc() else {
            return OutputChanged;
        };
        if !matches_output(&after, w, h)
            || desc.Monitor != after.Monitor
            || desc.DeviceName != after.DeviceName
            || desc.DesktopCoordinates != after.DesktopCoordinates
        {
            return OutputChanged;
        }
        // BI_RGB/32bpp rows are DWORD aligned. DIB ownership lasts through
        // UpdateSubresource, which consumes the CPU bytes before returning.
        let pixels = std::slice::from_raw_parts(data.cast::<u32>(), w as usize * h as usize);
        if !usable_bitmap(pixels) {
            return Blank;
        }
        context.UpdateSubresource(texture, 0, None, data, width * 4, 0);
        Copied
    }
}
