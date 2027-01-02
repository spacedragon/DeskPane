use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use deskpane_protocol::{DisplayInfo, KeyCode, MouseButton, VirtualPoint};
use tokio::sync::broadcast;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, BOOL, ERROR_ACCESS_DENIED, HANDLE, HGLOBAL, HWND,
    LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, KillTimer, RegisterClassW,
    SetTimer, TranslateMessage, HWND_MESSAGE, MSG, WM_CLIPBOARDUPDATE, WM_TIMER, WNDCLASSW,
};

use crate::elevation::{is_process_elevated, UipiWarnRateLimiter};

use super::DesktopBackend;
use crate::clipboard_image::{ClipboardImage, EncodedImage};

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const MONITORINFOF_PRIMARY: u32 = 1;
const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;
const UIPI_PROBE_INTERVAL: Duration = Duration::from_millis(500);
const UIPI_WARN_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) mod selection;
#[cfg(test)]
mod selection_tests;
use selection::{Notices, Selection};
use super::text_samples::{TextSample, TextSamples};

static CLIPBOARD_TX: OnceLock<Notices<String>> = OnceLock::new();
static CLIPBOARD_SAMPLES_TX: OnceLock<broadcast::Sender<TextSample>> = OnceLock::new();
static CLIPBOARD_FILES_TX: OnceLock<broadcast::Sender<Vec<PathBuf>>> = OnceLock::new();

pub struct WindowsDesktopBackend {
    managed_session: Option<u32>,
    input_failure: Mutex<Option<String>>,
    clipboard_tx: broadcast::Sender<String>,
    clipboard_files_tx: broadcast::Sender<Vec<PathBuf>>,
    clipboard_image_tx: broadcast::Sender<()>,
    is_elevated: bool,
    uipi_limiter: Mutex<UipiWarnRateLimiter>,
}

impl Default for WindowsDesktopBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsDesktopBackend {
    pub fn new() -> Self {
        let files_tx = CLIPBOARD_FILES_TX
            .get_or_init(|| broadcast::channel(32).0)
            .clone();
        // Before the listener starts below.
        let image_tx = CLIPBOARD_IMAGE_TX
            .get_or_init(|| Notices::new(8))
            .tx.clone();
        CLIPBOARD_SAMPLES_TX.get_or_init(|| broadcast::channel(64).0);
        let tx = CLIPBOARD_TX
            .get_or_init(|| {
                let notices = Notices::new(64);
                spawn_clipboard_listener_thread();
                notices
            })
            .tx.clone();
        let is_elevated = is_process_elevated().unwrap_or(false);
        Self {
            managed_session: None,
            input_failure: Mutex::default(),
            clipboard_tx: tx,
            clipboard_files_tx: files_tx,
            clipboard_image_tx: image_tx,
            is_elevated,
            uipi_limiter: Mutex::new(UipiWarnRateLimiter::new(
                UIPI_PROBE_INTERVAL,
                UIPI_WARN_INTERVAL,
            )),
        }
    }

    /// No windows (including hidden clipboard listeners) in the SYSTEM agent.
    pub fn for_console(session: u32) -> Self {
        Self {
            managed_session: Some(session),
            input_failure: Mutex::default(),
            clipboard_tx: broadcast::channel(1).0,
            clipboard_files_tx: broadcast::channel(1).0,
            clipboard_image_tx: broadcast::channel(1).0,
            is_elevated: true,
            uipi_limiter: Mutex::new(UipiWarnRateLimiter::new(UIPI_PROBE_INTERVAL, UIPI_WARN_INTERVAL)),
        }
    }

    pub fn input_error(&self) -> Option<String> {
        self.input_failure
            .lock()
            .unwrap()
            .as_ref()
            .map(|_| deskpane_i18n::WINDOWS_INPUT_UNAVAILABLE.into())
    }

    fn warn_if_uipi_blocks_foreground(&self) {
        if self.is_elevated {
            return;
        }
        let now = Instant::now();
        let should_probe = self
            .uipi_limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_probe(now);
        if !should_probe {
            return;
        }

        if let Some(pid) = foreground_window_elevated_pid() {
            let should_warn = self
                .uipi_limiter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .should_warn_for_pid(pid, now);
            if should_warn {
                tracing::warn!(
                    pid,
                    "Windows UIPI: foreground window belongs to an elevated/protected process while deskpane-host is running without Administrator privileges; input injection into this window will be blocked by Windows. Restart deskpane-host as Administrator (remove --no-elevate)."
                );
            }
        } else {
            self.uipi_limiter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear_elevated_foreground();
        }
    }

    fn send_input(&self, input: INPUT) -> Result<(), String> {
        if let Some(session) = self.managed_session {
            let result = send_to_console(session, input);
            *self.input_failure.lock().unwrap() = result.as_ref().err().cloned();
            return result;
        }
        self.warn_if_uipi_blocks_foreground();
        send_single_input(input)
    }
}

impl DesktopBackend for WindowsDesktopBackend {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        let mut displays: Vec<DisplayInfo> = Vec::new();
        let ptr = (&mut displays as *mut Vec<DisplayInfo>) as LPARAM;
        let ok = unsafe { EnumDisplayMonitors(null_mut(), null(), Some(enum_monitor_proc), ptr) };
        if ok == 0 {
            return Err("EnumDisplayMonitors failed".to_string());
        }
        Ok(displays)
    }

    fn preview_supported(&self) -> bool {
        true
    }

    fn preview(&self, display_id: &str) -> Result<deskpane_protocol::FrostedPreview, String> {
        deskpane_media_win::capture::still::frosted(display_id)
    }

    fn preview_snapshot(
        &self,
        display_id: &str,
    ) -> Result<deskpane_protocol::DesktopSnapshot, String> {
        let frame = deskpane_media_win::capture::still::capture(display_id)?;
        crate::preview::desktop_snapshot_from_bgra(
            frame.width,
            frame.height,
            frame.width as usize * 4,
            &frame.bgra,
        )
        .ok_or_else(|| format!("blurring failed for {display_id}"))
    }

    fn wake_displays(&self) {
        // The pointer moves by one pixel and back.
        for dx in [1, -1] {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            if let Err(e) = self.send_input(input) {
                tracing::debug!("cannot wake the displays: {e}");
            }
        }
    }

    fn inject_key(&self, key: KeyCode, pressed: bool, _repeat: bool) -> Result<(), String> {
        let mut flags = 0u32;
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        if key.is_win32_extended() {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }

        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key.to_win32_vk(),
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };

        self.send_input(input)
    }

    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String> {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: point.win32_abs_x,
                    dy: point.win32_abs_y,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        self.send_input(input)
    }

    fn cursor_position(&self) -> Result<Option<(i32, i32)>, String> {
        let mut pt = POINT { x: 0, y: 0 };
        let ok = unsafe { GetCursorPos(&mut pt) };
        if ok == 0 {
            return Err("GetCursorPos failed".into());
        }
        Ok(Some((pt.x, pt.y)))
    }

    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
        let (flags, data) = match (button, pressed) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
            (MouseButton::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1),
            (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
            (MouseButton::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2),
        };

        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        self.send_input(input)
    }

    fn inject_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), String> {
        if delta_y != 0 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: delta_y as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            self.send_input(input)?;
        }
        if delta_x != 0 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: delta_x as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            self.send_input(input)?;
        }
        Ok(())
    }

    fn set_clipboard_text(&self, text: &str) -> Result<(), String> {
        if self.managed_session.is_some() {
            return Err("clipboard unavailable in service mode".into());
        }
        set_win32_clipboard_text(text)
    }

    fn get_clipboard_text(&self) -> Result<Option<String>, String> {
        if self.managed_session.is_some() {
            return Ok(None);
        }
        get_win32_clipboard_text()
    }

    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String> {
        self.clipboard_tx.subscribe()
    }

    fn subscribe_text_samples(&self) -> Option<TextSamples> {
        if self.managed_session.is_some() {
            return None;
        }
        Some(TextSamples::new(CLIPBOARD_SAMPLES_TX.get()?.subscribe(), clipboard_sequence))
    }

    fn get_clipboard_files(&self) -> Result<Option<Vec<PathBuf>>, String> {
        if self.managed_session.is_some() {
            return Ok(None);
        }
        get_win32_clipboard_files()
    }

    fn set_clipboard_files(&self, paths: &[PathBuf]) -> Result<(), String> {
        if self.managed_session.is_some() {
            return Err("clipboard unavailable in service mode".into());
        }
        set_win32_clipboard_files(paths)
    }

    fn subscribe_clipboard_file_changes(&self) -> Option<broadcast::Receiver<Vec<PathBuf>>> {
        if self.managed_session.is_some() {
            return None;
        }
        Some(self.clipboard_files_tx.subscribe())
    }

    /// The SYSTEM agent never touches images itself. Its session passes them
    /// to the user's tray through the relay.
    fn clipboard_image_supported(&self) -> bool {
        true
    }

    fn subscribe_clipboard_image_changes(&self) -> Option<broadcast::Receiver<()>> {
        self.managed_session.is_none()
            .then(|| self.clipboard_image_tx.subscribe())
    }

    fn read_clipboard_image(&self) -> Result<Option<ClipboardImage>, String> {
        if self.managed_session.is_some() {
            return Ok(None);
        }
        // The clipboard is only open while bytes are copied.
        let Some(raw) = read_copied_image()? else {
            return Ok(None);
        };
        clipboard_image_win32::decode_raw_image(raw)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    fn set_clipboard_image(
        &self,
        image: &EncodedImage,
        current: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), String> {
        if self.managed_session.is_some() {
            return Err("clipboard unavailable in service mode".into());
        }
        // A copy made while converting wins over this older image.
        let expected = clipboard_sequence();
        let dib = clipboard_image_win32::dibv5_for(image).map_err(|error| error.to_string())?;
        write_host_clipboard_image(image.png(), &dib, expected, current).map(drop)
    }
}

thread_local! {
    static CAPTURED_DESKTOP: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

// Scoped to synchronous injection only. Key-up cleanup runs outside this scope.
pub(crate) struct InputScope(Option<u64>);
impl InputScope {
    pub fn new(id: Option<u64>) -> Self {
        Self(CAPTURED_DESKTOP.replace(id))
    }
}
impl Drop for InputScope {
    fn drop(&mut self) {
        CAPTURED_DESKTOP.set(self.0);
    }
}

/// Stay on the OS-selected input desktop. Never switch the visible desktop,
/// change its DACL, synthesize SAS or make a consent decision.
fn send_to_console(session: u32, input: INPUT) -> Result<(), String> {
    use windows_sys::Win32::System::{
        RemoteDesktop::WTSGetActiveConsoleSessionId, StationsAndDesktops::*,
        Threading::GetCurrentThreadId,
    };
    unsafe {
        if session == 0 || session != WTSGetActiveConsoleSessionId() {
            return Err("console detached".into());
        }
        let original = GetThreadDesktop(GetCurrentThreadId());
        if original.is_null() {
            return Err(format!(
                "GetThreadDesktop: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SendInput needs playback access on this handle. No hooks, ACL
        // changes, DESKTOP_SWITCHDESKTOP or desktop creation are required.
        let target = OpenInputDesktop(
            0,
            0,
            DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_JOURNALPLAYBACK,
        );
        if target.is_null() {
            return Err(format!(
                "OpenInputDesktop: {}",
                std::io::Error::last_os_error()
            ));
        }
        if SetThreadDesktop(target) == 0 {
            let err = format!("SetThreadDesktop: {}", std::io::Error::last_os_error());
            CloseDesktop(target);
            return Err(err);
        }
        let result = send_single_input(input);
        if SetThreadDesktop(original) == 0 {
            // Don't return an attached worker thread to the async pool.
            std::process::abort();
        }
        CloseDesktop(target);
        result
    }
}

fn send_single_input(input: INPUT) -> Result<(), String> {
    if let Some(expected) = CAPTURED_DESKTOP.get() {
        use deskpane_media_win::capture::dxgi::{bound_desktop_id, current_desktop_id};
        if bound_desktop_id()? != expected || current_desktop_id()? != expected {
            return Err("input desktop changed during dispatch".into());
        }
    }
    let sent = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    if sent != 1 {
        return Err(format!("SendInput: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Returns `Some(pid)` if the current foreground window belongs to an elevated or higher-integrity
/// process that a standard-privilege DeskPane Host cannot inject input into due to Windows UIPI.
fn foreground_window_elevated_pid() -> Option<u32> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid == std::process::id() {
            return None;
        }

        let proc_handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc_handle.is_null() {
            if GetLastError() == ERROR_ACCESS_DENIED {
                return Some(pid);
            }
            return None;
        }

        let mut token: HANDLE = null_mut();
        let token_ok = OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token);
        let token_err = if token_ok == 0 {
            Some(GetLastError())
        } else {
            None
        };
        CloseHandle(proc_handle);

        if let Some(err) = token_err {
            if err == ERROR_ACCESS_DENIED {
                return Some(pid);
            }
            return None;
        }

        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut return_len: u32 = 0;
        let info_ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut return_len,
        );
        CloseHandle(token);

        if info_ok != 0 && elevation.TokenIsElevated != 0 {
            Some(pid)
        } else {
            None
        }
    }
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let displays = &mut *(lparam as *mut Vec<DisplayInfo>);
    let mut info: MONITORINFOEXW = std::mem::zeroed();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

    if GetMonitorInfoW(hmonitor, &mut info.monitorInfo) != 0 {
        let rc = info.monitorInfo.rcMonitor;
        let width = (rc.right - rc.left).max(0) as u32;
        let height = (rc.bottom - rc.top).max(0) as u32;
        let nul_pos = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let dev_name = OsString::from_wide(&info.szDevice[..nul_pos])
            .to_string_lossy()
            .into_owned();
        let clean_id = dev_name.trim_start_matches(r"\\.\").to_string();
        let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

        displays.push(DisplayInfo {
            id: clean_id.clone(),
            name: if is_primary {
                format!("{clean_id} (Primary)")
            } else {
                clean_id
            },
            x: rc.left,
            y: rc.top,
            width,
            height,
            dpi_scale: 1.0,
            is_primary,
        });
    }
    1
}

pub(crate) fn set_win32_clipboard_text(text: &str) -> Result<(), String> {
    let mut wide: Vec<u16> = OsString::from(text).encode_wide().collect();
    wide.push(0);
    let byte_len = wide.len() * size_of::<u16>();

    // EmptyClipboard assigns this owner. Unlike a post-close sequence
    // sample, it cannot mislabel a rapid copy from another application.
    let owner = LISTENER_WINDOW.load(Ordering::SeqCst) as HWND;
    unsafe {
        if OpenClipboard(owner) == 0 {
            return Err("OpenClipboard failed".to_string());
        }
        let result = (|| {
            if EmptyClipboard() == 0 {
                return Err("EmptyClipboard failed".to_string());
            }
            let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hmem.is_null() {
                return Err("GlobalAlloc failed".to_string());
            }
            let locked = GlobalLock(hmem) as *mut u16;
            if locked.is_null() {
                return Err("GlobalLock failed".to_string());
            }
            copy_nonoverlapping(wide.as_ptr(), locked, wide.len());
            GlobalUnlock(hmem);

            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                return Err("SetClipboardData failed".to_string());
            }
            if !owner.is_null() && GetClipboardOwner() != owner {
                return Err("clipboard owner could not be confirmed".into());
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

// Registered names are common to all processes on the window station.
// Publish the opt-outs *before* the secret under the same OpenClipboard.
fn pairing_formats() -> [u32; 3] {
    static FORMATS: OnceLock<[u32; 3]> = OnceLock::new();
    *FORMATS.get_or_init(|| {
        [
            "DeskPane.PrivatePairing.v1",
            "CanIncludeInClipboardHistory",
            "CanUploadToCloudClipboard",
        ].map(|name| {
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
        })
    })
}

/// Called with the clipboard open, before reading synchronized text or images.
/// Presence alone is enough, even if the marker data cannot be read.
pub fn pairing_clipboard() -> bool {
    let marker = pairing_formats()[0];
    if marker == 0 {
        return true;
    }
    // Distinguish a missing marker from a failed lookup. Only a complete
    // enumeration without the marker permits sharing this copy.
    unsafe {
        use windows_sys::Win32::{Foundation::SetLastError, System::DataExchange::EnumClipboardFormats};
        let mut format = 0;
        loop {
            SetLastError(0);
            format = EnumClipboardFormats(format);
            if format == 0 {
                return GetLastError() != 0;
            }
            if format == marker {
                return true;
            }
        }
    }
}

pub(crate) unsafe fn mark_pairing_clipboard() -> Result<(), String> {
    for format in pairing_formats() {
        if format == 0 {
            return Err("RegisterClipboardFormatW failed".into());
        }
        set_clipboard_bytes(format, &0u32.to_le_bytes())?;
    }
    Ok(())
}

/// The application may not have a running listener. Supply a real owner
/// and never fall back to an unmarked copy on error.
pub fn copy_pairing_text(text: &str) -> Result<(), String> {
    let owner = ReaderWindow::new();
    let bytes: Vec<_> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    unsafe {
        if owner.handle().is_null() || OpenClipboard(owner.handle()) == 0 {
            return Err("OpenClipboard failed".into());
        }
        let result = if EmptyClipboard() == 0 {
            Err("EmptyClipboard failed".into())
        } else {
            mark_pairing_clipboard().and_then(|()| set_clipboard_bytes(CF_UNICODETEXT, &bytes))
        };
        CloseClipboard();
        result
    }
}

pub(crate) fn get_win32_clipboard_text() -> Result<Option<String>, String> {
    let _open = OpenClipboardGuard::try_read().ok_or("OpenClipboard failed")?;
    Ok(read_open_text())
}

// The caller holds the clipboard open for the entire copy.
fn read_open_text() -> Option<String> {
    if pairing_clipboard() {
        return None;
    }
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            return None;
        }
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = OsString::from_wide(slice).to_string_lossy().into_owned();
        GlobalUnlock(handle);
        Some(text)
    }
}

fn spawn_clipboard_listener_thread() {
    std::thread::Builder::new()
        .name("deskpane-win32-clipboard".to_string())
        .spawn(|| unsafe {
            let class_name: Vec<u16> = "DeskPaneClipboardListener\0".encode_utf16().collect();
            let hinstance = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(clipboard_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                tracing::error!("Failed to create Win32 message-only window for clipboard");
                return;
            }
            LISTENER_WINDOW.store(hwnd as isize, Ordering::SeqCst);
            if AddClipboardFormatListener(hwnd) == 0 {
                tracing::error!("AddClipboardFormatListener failed");
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .expect("spawn Win32 clipboard thread");
}

/// Another program that watches the clipboard reads a new copy at the same
/// moment as the listener. The listener then looks again, for this long.
const COPY_RETRY_TIMER: usize = 1;
const COPY_RETRY_MS: u32 = 10;
const COPY_RETRIES: u32 = 30;
/// Looks left for the copy that could not be read yet.
static COPY_RETRIES_LEFT: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        // Only a notice: the image is read on demand, and the Host's own
        // write is not reported back.
        let before = Selection::current(selection::Kind::Image);
        if before != 0 && win32_clipboard_offers_image() {
            if let Some(tx) = CLIPBOARD_IMAGE_TX.get() {
                tx.send(Selection::stable(before, clipboard_sequence()), ());
            }
        }
        // A newer copy replaces one that was still waiting. Never sleep on
        // this thread: a timer looks again.
        let retries = if report_copy(true) { 0 } else { COPY_RETRIES };
        COPY_RETRIES_LEFT.store(retries, Ordering::SeqCst);
        if !hwnd.is_null() {
            if retries == 0 {
                KillTimer(hwnd, COPY_RETRY_TIMER);
            } else {
                SetTimer(hwnd, COPY_RETRY_TIMER, COPY_RETRY_MS, None);
            }
        }
        return 0;
    }
    if msg == WM_TIMER && wparam == COPY_RETRY_TIMER {
        // Zero for a timer message from before the timer was stopped.
        let mut left = COPY_RETRIES_LEFT.load(Ordering::SeqCst);
        if left != 0 {
            left = if report_copy(false) { 0 } else { left - 1 };
            COPY_RETRIES_LEFT.store(left, Ordering::SeqCst);
        }
        if left == 0 {
            KillTimer(hwnd, COPY_RETRY_TIMER);
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Passes on the files or the text on the clipboard. False if they are there
/// but another program holds the clipboard, or the owner has not rendered
/// the text yet. `first` for the first look at a copy.
unsafe fn report_copy(first: bool) -> bool {
    // Include file precedence and CloseClipboard in the sample. A switch
    // during either operation cannot give old text a new sequence.
    let before = clipboard_sequence();
    match get_win32_clipboard_files() {
        Ok(Some(files)) => {
            if let Some(tx) = CLIPBOARD_FILES_TX.get() {
                let _ = tx.send(files);
            }
            return true;
        }
        // Text beside files does not count, so there is nothing else to read.
        Err(_) if IsClipboardFormatAvailable(CF_HDROP) != 0 => return false,
        _ => (),
    }
    let Some(tx) = CLIPBOARD_TX.get() else { return true };
    let text = get_win32_clipboard_text();
    // Reading the files can fail while they are still offered.
    let files = IsClipboardFormatAvailable(CF_HDROP) != 0;
    let stamp = if files {
        0
    } else {
        Selection::stable(before, clipboard_sequence())
    };
    match text {
        Ok(Some(value)) => {
            // The number from before the read, not `stamp`. Reading can
            // itself render the text and advance the number, which must
            // not cost a new copy, nor make an old one look new.
            if let Some(samples) = CLIPBOARD_SAMPLES_TX.get() {
                let selection = if files { 0 } else { before };
                let _ = samples.send(TextSample { text: value.clone(), selection });
            }
            tx.send(stamp, value);
            true
        }
        // The format is offered but the text is not there yet: either
        // OpenClipboard failed, or the owner renders on demand and returned
        // a null handle. Look again, as for a busy clipboard, instead of
        // dropping the copy. A clipboard with no text format ends here.
        Ok(None) | Err(_) if IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 => {
            // The foreground relay reads on its own from this hint.
            if first {
                selection::text_busy(stamp);
            }
            false
        }
        _ => true,
    }
}

#[repr(C)]
struct DropFilesHeader {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

pub(crate) fn get_win32_clipboard_files() -> Result<Option<Vec<PathBuf>>, String> {
    use windows_sys::Win32::UI::Shell::{DragQueryFileW, HDROP};
    let _open = OpenClipboardGuard::try_read().ok_or("OpenClipboard failed")?;
    unsafe {
        let handle = GetClipboardData(CF_HDROP);
        if handle.is_null() {
            return Ok(None);
        }
        let hdrop = handle as HDROP;
        let count = DragQueryFileW(hdrop, u32::MAX, null_mut(), 0);
        if count == 0 {
            return Ok(None);
        }
        let max_items = count.min(deskpane_protocol::FILE_CLIPBOARD_MAX_ITEMS as u32);
        let mut paths = Vec::with_capacity(max_items as usize);
        for i in 0..max_items {
            let len = DragQueryFileW(hdrop, i, null_mut(), 0);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let copied = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), len + 1);
            if copied > 0 {
                let path = PathBuf::from(OsString::from_wide(&buf[..copied as usize]));
                paths.push(path);
            }
        }
        Ok((!paths.is_empty()).then_some(paths))
    }
}

pub(crate) fn set_win32_clipboard_files(paths: &[PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Err("no files to place on clipboard".into());
    }
    let mut wide_paths: Vec<u16> = Vec::new();
    for path in paths {
        wide_paths.extend(path.as_os_str().encode_wide());
        wide_paths.push(0);
    }
    wide_paths.push(0); // Double-NUL terminator required by CF_HDROP.

    let header = DropFilesHeader {
        p_files: size_of::<DropFilesHeader>() as u32,
        pt_x: 0,
        pt_y: 0,
        f_nc: 0,
        f_wide: 1,
    };
    let total_bytes = size_of::<DropFilesHeader>() + wide_paths.len() * 2;
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return Err("OpenClipboard failed".to_string());
        }
        let result = (|| {
            if EmptyClipboard() == 0 {
                return Err("EmptyClipboard failed".to_string());
            }
            let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, total_bytes);
            if hmem.is_null() {
                return Err("GlobalAlloc failed".to_string());
            }
            let locked = GlobalLock(hmem) as *mut u8;
            if locked.is_null() {
                GlobalFree(hmem);
                return Err("GlobalLock failed".to_string());
            }
            copy_nonoverlapping(
                std::ptr::from_ref(&header).cast::<u8>(),
                locked,
                size_of::<DropFilesHeader>(),
            );
            copy_nonoverlapping(
                wide_paths.as_ptr().cast::<u8>(),
                locked.add(size_of::<DropFilesHeader>()),
                wide_paths.len() * 2,
            );
            GlobalUnlock(hmem);
            if SetClipboardData(CF_HDROP, hmem).is_null() {
                GlobalFree(hmem);
                return Err("SetClipboardData(CF_HDROP) failed".to_string());
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

#[test]
fn the_service_agent_has_no_text_samples() {
    assert!(WindowsDesktopBackend::for_console(1).subscribe_text_samples().is_none());
}

#[test]
fn service_input_error_is_readable_by_standalone_clients() {
    use crate::local::Snapshot;

    let desktop = WindowsDesktopBackend::for_console(1);
    assert_eq!(desktop.input_error(), None);
    *desktop.input_failure.lock().unwrap() = Some("console detached".into());
    let snapshot = Snapshot {
        input_error: desktop.input_error(),
        ..Snapshot::default()
    };
    let bytes = serde_json::to_vec(&snapshot).unwrap();
    // v0.2.0 displays the raw string without looking up a diagnostic ID.
    let legacy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        legacy["input_error"],
        "Windows input is unavailable on the current desktop"
    );
    let decoded: Snapshot = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        deskpane_i18n::peer_message(decoded.input_error.as_deref().unwrap()),
        deskpane_i18n::input_unavailable()
    );
}

static CLIPBOARD_IMAGE_TX: OnceLock<Notices<()>> = OnceLock::new();
/// The listener's window owns the clipboard after the Host's image or text write,
/// so the write is not reported back.
static LISTENER_WINDOW: AtomicIsize = AtomicIsize::new(0);

/// Registered PNG formats, or zero where registration failed.
fn png_clipboard_formats() -> [u32; 2] {
    static FORMATS: OnceLock<[u32; 2]> = OnceLock::new();
    *FORMATS.get_or_init(|| {
        clipboard_image_win32::PNG_FORMAT_NAMES.map(|name| {
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
        })
    })
}

/// A window to open the clipboard with.
///
/// Programs that open it without naming a window all share one open clipboard:
/// each of them succeeds, and the first to close it closes it for the others,
/// who then find no data although it is offered. With a window of its own a
/// program has the clipboard to itself, or learns that it is busy.
pub struct ReaderWindow(HWND);

impl ReaderWindow {
    pub fn new() -> Self {
        const STATIC: [u16; 7] = [83, 84, 65, 84, 73, 67, 0];
        // Null if Windows refuses one. The clipboard then opens as shared.
        Self(unsafe {
            CreateWindowExW(
                0, STATIC.as_ptr(), null(), 0, 0, 0, 0, 0,
                HWND_MESSAGE, null_mut(), GetModuleHandleW(null()), null(),
            )
        })
    }

    pub fn handle(&self) -> HWND {
        self.0
    }
}

impl Default for ReaderWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ReaderWindow {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DestroyWindow(self.0) };
        }
    }
}

/// The clipboard stays open until this is dropped. The window goes after it.
struct OpenClipboardGuard(#[allow(dead_code)] Option<ReaderWindow>);

impl OpenClipboardGuard {
    /// One attempt to open the clipboard for reading.
    fn try_read() -> Option<Self> {
        let window = ReaderWindow::new();
        (unsafe { OpenClipboard(window.handle()) } != 0).then(|| Self(Some(window)))
    }

    /// For reading. Another program may hold the clipboard for a moment.
    fn read(attempts: u32, pause_ms: u32) -> Result<Self, String> {
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(pause_ms.into()));
            }
            if let Some(open) = Self::try_read() {
                return Ok(open);
            }
        }
        Err("clipboard is busy".into())
    }

    #[cfg(test)]
    fn open() -> Result<Self, String> {
        Self::open_as(null_mut(), 5, 4, &|| true)
    }

    /// For writing without staying the owner.
    fn write(attempts: u32, pause_ms: u32, wait: &dyn Fn() -> bool) -> Result<Self, String> {
        let window = ReaderWindow::new();
        let mut open = Self::open_as(window.handle(), attempts, pause_ms, wait)?;
        open.0 = Some(window);
        Ok(open)
    }

    /// `owner` becomes the clipboard owner if the clipboard is emptied.
    /// `wait` tells before each further attempt whether it is still worth it.
    fn open_as(
        owner: HWND, attempts: u32, pause_ms: u32, wait: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(pause_ms.into()));
                if !wait() {
                    return Err("the write is no longer wanted".into());
                }
            }
            if unsafe { OpenClipboard(owner) } != 0 {
                return Ok(Self(None));
            }
        }
        Err("clipboard is busy".into())
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

/// Formats of the process's window station. Data access needs the clipboard
/// to be open.
struct Win32ClipboardFormats;

impl clipboard_image_win32::FormatSource for Win32ClipboardFormats {
    fn has(&self, format: u32) -> bool {
        unsafe { IsClipboardFormatAvailable(format) != 0 }
    }

    fn with_data(
        &self,
        format: u32,
        f: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        unsafe {
            let handle = GetClipboardData(format);
            if handle.is_null() {
                return None;
            }
            let size = GlobalSize(handle);
            let ptr = GlobalLock(handle) as *const u8;
            if ptr.is_null() || size == 0 {
                if !ptr.is_null() {
                    GlobalUnlock(handle);
                }
                return None;
            }
            let result = f(std::slice::from_raw_parts(ptr, size));
            GlobalUnlock(handle);
            result
        }
    }
}

/// Whether the clipboard holds an image and no files or text, without
/// opening it.
fn win32_clipboard_offers_image() -> bool {
    clipboard_image_win32::offers_image(&Win32ClipboardFormats, &png_clipboard_formats())
}

pub fn clipboard_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Copies the preferred image representation off the clipboard. Decoding
/// happens later, away from the clipboard lock.
pub fn read_win32_clipboard_image() -> Result<Option<clipboard_image_win32::RawImage>, String> {
    read_image_within(5, 4)
}

/// For a worker that hears of a copy only once. Another program can take a
/// while over a large image, so this waits as long as the listener for text.
fn read_copied_image() -> Result<Option<clipboard_image_win32::RawImage>, String> {
    read_image_within(COPY_RETRIES + 1, COPY_RETRY_MS)
}

fn read_image_within(
    attempts: u32,
    pause_ms: u32,
) -> Result<Option<clipboard_image_win32::RawImage>, String> {
    if !win32_clipboard_offers_image() {
        return Ok(None);
    }
    let _open = OpenClipboardGuard::read(attempts, pause_ms)?;
    if pairing_clipboard() {
        return Ok(None);
    }
    Ok(clipboard_image_win32::take_raw_image(
        &Win32ClipboardFormats,
        &png_clipboard_formats(),
    ))
}

unsafe fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<(), String> {
    let memory: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
    if memory.is_null() {
        return Err("GlobalAlloc failed".into());
    }
    let locked = GlobalLock(memory) as *mut u8;
    if locked.is_null() {
        GlobalFree(memory);
        return Err("GlobalLock failed".into());
    }
    copy_nonoverlapping(bytes.as_ptr(), locked, bytes.len());
    GlobalUnlock(memory);
    // Ownership moves to the system only on success.
    if SetClipboardData(format, memory).is_null() {
        GlobalFree(memory);
        return Err("SetClipboardData failed".into());
    }
    Ok(())
}

/// Places an already converted image, unless the clipboard changed since
/// `expected` was read or the write stopped being `current`. Both are checked
/// with the clipboard open, before anything is emptied. Returns the new
/// sequence number.
///
/// For the Windows client. A Host in the same process still reports this
/// write to its own visitors, as any other application's copy.
pub fn write_win32_clipboard_image(
    png: &[u8],
    dibv5: &[u8],
    expected: u32,
    current: &(dyn Fn() -> bool + Sync),
) -> Result<u32, String> {
    place_clipboard_image(png, dibv5, expected, &|| true, current, false, (5, 4))
}

/// For the tray of the service, which writes on a worker and reports its own
/// writes to nobody. Unlike `current`, `wait` may be asked again and again
/// while another program has the clipboard.
pub(crate) fn write_relayed_clipboard_image(
    png: &[u8],
    dibv5: &[u8],
    expected: u32,
    wait: &dyn Fn() -> bool,
    current: &(dyn Fn() -> bool + Sync),
) -> Result<u32, String> {
    place_clipboard_image(png, dibv5, expected, wait, current, false, PATIENT)
}

/// The Host's own write, which its listener does not report back.
fn write_host_clipboard_image(
    png: &[u8],
    dibv5: &[u8],
    expected: u32,
    current: &(dyn Fn() -> bool + Sync),
) -> Result<u32, String> {
    // A Host without a relay can run where the desktop never counts as the
    // ordinary one. Only losing it ends the wait.
    let ordinary = crate::local::windows::ordinary;
    let lasts = !ordinary();
    place_clipboard_image(png, dibv5, expected, &|| lasts || ordinary(), current, true, PATIENT)
}

/// Attempts and the pause between them in milliseconds, for a worker. As long
/// as a read waits for another program.
const PATIENT: (u32, u32) = (COPY_RETRIES + 1, COPY_RETRY_MS);

fn place_clipboard_image(
    png: &[u8],
    dibv5: &[u8],
    expected: u32,
    wait: &dyn Fn() -> bool,
    current: &(dyn Fn() -> bool + Sync),
    own: bool,
    (attempts, pause_ms): (u32, u32),
) -> Result<u32, String> {
    let png_format = png_clipboard_formats()[0];
    let owner = if own { LISTENER_WINDOW.load(Ordering::SeqCst) } else { 0 };
    // `current` can only be asked once, right before the write.
    let wait = || clipboard_sequence() == expected && wait();
    let open = if own {
        OpenClipboardGuard::open_as(owner as HWND, attempts, pause_ms, &wait)?
    } else {
        OpenClipboardGuard::write(attempts, pause_ms, &wait)?
    };
    if !current() {
        return Err("clipboard image is no longer current".into());
    }
    if clipboard_sequence() != expected {
        return Err("clipboard changed before the image was written".into());
    }
    unsafe {
        if EmptyClipboard() == 0 {
            return Err("EmptyClipboard failed".into());
        }
        let result = (|| {
            if png_format != 0 {
                set_clipboard_bytes(png_format, png)?;
            }
            set_clipboard_bytes(clipboard_image_win32::CF_DIBV5, dibv5)
        })();
        result?;
        if own {
            return Ok(selection::IMAGE_ECHO.finish(
                expected, owner, clipboard_sequence, || GetClipboardOwner() as isize, || drop(open),
            ));
        }
        drop(open);
        Ok(clipboard_sequence())
    }
}

/// Win32 clipboard image formats without any clipboard access, so the Host and
/// the Windows client parse untrusted `CF_DIB`, `CF_DIBV5` and registered PNG
/// blocks the same way. Pixels are straight-alpha RGBA8, top row first.
pub mod clipboard_image_win32 {
    use crate::clipboard_image::{ClipboardImage, EncodedImage, ImageError};
    use deskpane_protocol::{
        CLIPBOARD_IMAGE_MAX_BYTES, CLIPBOARD_IMAGE_MAX_PIXELS, CLIPBOARD_IMAGE_MAX_SIDE,
    };

    pub const MAX_SIDE: u32 = CLIPBOARD_IMAGE_MAX_SIDE;
    pub const MAX_PIXELS: u64 = CLIPBOARD_IMAGE_MAX_PIXELS;
    pub const MAX_ENCODED_BYTES: usize = CLIPBOARD_IMAGE_MAX_BYTES as usize;

    pub const CF_TEXT: u32 = 1;
    pub const CF_BITMAP: u32 = 2;
    pub const CF_DIB: u32 = 8;
    pub const CF_UNICODETEXT: u32 = 13;
    pub const CF_HDROP: u32 = 15;
    pub const CF_DIBV5: u32 = 17;
    /// Registered names of the PNG format, most common first.
    pub const PNG_FORMAT_NAMES: [&str; 2] = ["PNG", "image/png"];

    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    const BI_ALPHABITFIELDS: u32 = 6;
    const V5_HEADER: usize = 124;
    const LCS_SRGB: u32 = 0x7352_4742;
    const LCS_GM_IMAGES: u32 = 4;
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DibError {
        Truncated,
        Header,
        Dimensions,
        TooLarge,
        Unsupported,
        Masks,
        Palette,
    }

    impl std::fmt::Display for DibError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let text = match self {
                Self::Truncated => "clipboard bitmap is truncated",
                Self::Header => "clipboard bitmap header is invalid",
                Self::Dimensions => "clipboard bitmap dimensions are invalid",
                Self::TooLarge => "clipboard image is too large",
                Self::Unsupported => "clipboard bitmap format is unsupported",
                Self::Masks => "clipboard bitmap color masks are invalid",
                Self::Palette => "clipboard bitmap palette is invalid",
            };
            f.write_str(text)
        }
    }

    impl std::error::Error for DibError {}

    /// Straight-alpha RGBA8 pixels, top row first.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Rgba {
        pub width: u32,
        pub height: u32,
        pub pixels: Vec<u8>,
    }

    /// The image bytes copied from the clipboard, still to be decoded.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum RawImage {
        Png(Vec<u8>),
        Dib(Vec<u8>),
    }

    /// Clipboard formats as seen while the clipboard is open.
    pub trait FormatSource {
        fn has(&self, format: u32) -> bool;
        /// Calls `f` with the whole global memory block of `format`, which may
        /// be longer than the data in it.
        fn with_data(&self, format: u32, f: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>)
            -> Option<Vec<u8>>;
    }

    /// Copies only the bytes of the preferred image representation. Files and
    /// text win over images, so a spreadsheet selection stays text.
    pub fn take_raw_image(source: &dyn FormatSource, png_formats: &[u32]) -> Option<RawImage> {
        if [CF_HDROP, CF_UNICODETEXT, CF_TEXT]
            .iter()
            .any(|&format| source.has(format))
        {
            return None;
        }
        for &format in png_formats.iter().filter(|&&format| format != 0) {
            if !source.has(format) {
                continue;
            }
            let png = source.with_data(format, &mut |block| {
                let end = png_extent(block)?;
                (end <= MAX_ENCODED_BYTES).then(|| block[..end].to_vec())
            });
            if let Some(png) = png {
                return Some(RawImage::Png(png));
            }
        }
        for format in [CF_DIBV5, CF_DIB] {
            if !source.has(format) {
                continue;
            }
            let dib = source.with_data(format, &mut |block| {
                let end = Layout::parse(block).ok()?.extent;
                Some(block[..end].to_vec())
            });
            if let Some(dib) = dib {
                return Some(RawImage::Dib(dib));
            }
        }
        None
    }

    /// Whether the clipboard offers an image and nothing that takes precedence.
    pub fn offers_image(source: &dyn FormatSource, png_formats: &[u32]) -> bool {
        ![CF_HDROP, CF_UNICODETEXT, CF_TEXT]
            .iter()
            .any(|&format| source.has(format))
            && png_formats
                .iter()
                .filter(|&&format| format != 0)
                .chain(&[CF_DIBV5, CF_DIB, CF_BITMAP])
                .any(|&format| source.has(format))
    }

    /// Length of a PNG stream up to the end of its `IEND` chunk. Chunk CRCs
    /// and contents are left to the decoder.
    pub fn png_extent(bytes: &[u8]) -> Option<usize> {
        if !bytes.starts_with(&PNG_SIGNATURE) {
            return None;
        }
        let mut at = PNG_SIGNATURE.len();
        let mut first = true;
        loop {
            let header = bytes.get(at..at.checked_add(8)?)?;
            let len = u32::from_be_bytes(header[..4].try_into().ok()?);
            if len > i32::MAX as u32 {
                return None;
            }
            let kind = &header[4..8];
            if first && kind != b"IHDR" {
                return None;
            }
            first = false;
            let end = at.checked_add(12)?.checked_add(len as usize)?;
            if end > bytes.len() {
                return None;
            }
            if kind == b"IEND" {
                return (len == 0).then_some(end);
            }
            at = end;
        }
    }

    /// Width and height from a PNG `IHDR`, checked against the limits before
    /// any decoding.
    pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
        png_extent(bytes)?;
        let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
        let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
        check_dimensions(width, height).ok()?;
        Some((width, height))
    }

    pub fn check_dimensions(width: u32, height: u32) -> Result<(), DibError> {
        if width == 0 || height == 0 {
            return Err(DibError::Dimensions);
        }
        if width > MAX_SIDE || height > MAX_SIDE || u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(DibError::TooLarge);
        }
        Ok(())
    }

    #[derive(Debug, Clone, Copy)]
    struct Mask {
        mask: u32,
        shift: u32,
        max: u32,
    }

    impl Mask {
        fn new(mask: u32, bits: u32) -> Result<Option<Self>, DibError> {
            if mask == 0 {
                return Ok(None);
            }
            let shift = mask.trailing_zeros();
            let max = mask >> shift;
            // Contiguous and within the pixel.
            if max & max.wrapping_add(1) != 0 || (bits < 32 && mask >> bits != 0) {
                return Err(DibError::Masks);
            }
            Ok(Some(Self { mask, shift, max }))
        }

        fn get(self, pixel: u32) -> u8 {
            let value = (pixel & self.mask) >> self.shift;
            ((u64::from(value) * 255 + u64::from(self.max) / 2) / u64::from(self.max)) as u8
        }
    }

    #[derive(Debug)]
    struct Layout {
        width: usize,
        height: usize,
        top_down: bool,
        bits: u32,
        stride: usize,
        palette: usize,
        pixels: usize,
        extent: usize,
        masks: Option<[Option<Mask>; 4]>,
    }

    fn u16_at(bytes: &[u8], at: usize) -> Result<u16, DibError> {
        bytes
            .get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .ok_or(DibError::Truncated)
    }

    fn u32_at(bytes: &[u8], at: usize) -> Result<u32, DibError> {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or(DibError::Truncated)
    }

    impl Layout {
        /// Validates a packed DIB header against the bytes that are actually
        /// there. Every size comes from untrusted data and is checked.
        fn parse(bytes: &[u8]) -> Result<Self, DibError> {
            let header = u32_at(bytes, 0)? as usize;
            if !matches!(header, 40 | 52 | 56 | 108 | 124) {
                return Err(DibError::Header);
            }
            if bytes.len() < header {
                return Err(DibError::Truncated);
            }
            let width = u32_at(bytes, 4)? as i32;
            let height = u32_at(bytes, 8)? as i32;
            let planes = u16_at(bytes, 12)?;
            let bits = u32::from(u16_at(bytes, 14)?);
            let compression = u32_at(bytes, 16)?;
            let colors_used = u32_at(bytes, 32)?;
            if planes != 1 {
                return Err(DibError::Header);
            }
            if width <= 0 || height == 0 || height == i32::MIN {
                return Err(DibError::Dimensions);
            }
            let (w, h) = (width as u32, height.unsigned_abs());
            check_dimensions(w, h)?;
            let mut mask_bytes = 0usize;
            let masks = match compression {
                BI_RGB => {
                    if !matches!(bits, 1 | 4 | 8 | 16 | 24 | 32) {
                        return Err(DibError::Unsupported);
                    }
                    None
                }
                BI_BITFIELDS | BI_ALPHABITFIELDS => {
                    if !matches!(bits, 16 | 32) {
                        return Err(DibError::Unsupported);
                    }
                    let count = if compression == BI_ALPHABITFIELDS { 4 } else { 3 };
                    // Masks follow a plain info header, or are part of a larger one.
                    let has_alpha = match header {
                        40 => {
                            mask_bytes = count * 4;
                            count == 4
                        }
                        52 if count == 4 => return Err(DibError::Header),
                        _ => header >= 56,
                    };
                    let red = u32_at(bytes, 40)?;
                    let green = u32_at(bytes, 44)?;
                    let blue = u32_at(bytes, 48)?;
                    let alpha = if has_alpha {
                        u32_at(bytes, 52)?
                    } else {
                        0
                    };
                    let all = [
                        Mask::new(red, bits)?,
                        Mask::new(green, bits)?,
                        Mask::new(blue, bits)?,
                        Mask::new(alpha, bits)?,
                    ];
                    if all[..3].iter().any(Option::is_none) {
                        return Err(DibError::Masks);
                    }
                    let set = [red, green, blue, alpha];
                    for i in 0..4 {
                        for j in i + 1..4 {
                            if set[i] & set[j] != 0 {
                                return Err(DibError::Masks);
                            }
                        }
                    }
                    Some(all)
                }
                _ => return Err(DibError::Unsupported),
            };
            let palette = if bits <= 8 {
                let full = 1u32 << bits;
                match colors_used {
                    0 => full,
                    n if n <= full => n,
                    _ => return Err(DibError::Palette),
                }
            } else if colors_used <= 256 {
                // An optional optimization palette sits before the pixels.
                colors_used
            } else {
                return Err(DibError::Palette);
            } as usize;
            let stride = (u64::from(w) * u64::from(bits)).div_ceil(32) * 4;
            let pixels = header + mask_bytes + palette * 4;
            let extent = u64::try_from(pixels)
                .ok()
                .and_then(|p| p.checked_add(stride.checked_mul(u64::from(h))?))
                .and_then(|e| usize::try_from(e).ok())
                .ok_or(DibError::TooLarge)?;
            if bytes.len() < extent {
                return Err(DibError::Truncated);
            }
            Ok(Self {
                width: w as usize,
                height: h as usize,
                top_down: height < 0,
                bits,
                stride: stride as usize,
                palette,
                pixels,
                extent,
                masks,
            })
        }
    }

    /// The number of bytes a packed DIB occupies, from its header. Clipboard
    /// blocks are often rounded up, and anything after the pixels is ignored.
    pub fn dib_extent(bytes: &[u8]) -> Result<usize, DibError> {
        Layout::parse(bytes).map(|layout| layout.extent)
    }

    /// Converts a packed DIB to straight-alpha RGBA.
    ///
    /// Windows does not say whether 32-bit alpha is premultiplied. Fully
    /// transparent data is treated as an opaque `BI_RGB` image whose reserved
    /// byte was left zero. Otherwise, as in browsers, alpha that no color
    /// exceeds is taken as premultiplied.
    pub fn dib_to_rgba(bytes: &[u8]) -> Result<Rgba, DibError> {
        let layout = Layout::parse(bytes)?;
        let palette: Vec<[u8; 3]> = bytes[layout.pixels - layout.palette * 4..layout.pixels]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| [c[2], c[1], c[0]])
            .collect();
        let (w, h) = (layout.width, layout.height);
        let mut out = vec![0u8; w * h * 4];
        let mut has_alpha = false;
        let mut any_alpha = false;
        let mut straight = false;
        for row in 0..h {
            let source_row = if layout.top_down { row } else { h - 1 - row };
            let start = layout.pixels + source_row * layout.stride;
            let src = &bytes[start..start + layout.stride];
            let dst = &mut out[row * w * 4..(row + 1) * w * 4];
            for x in 0..w {
                let rgba: [u8; 4] = match (layout.bits, layout.masks) {
                    (1 | 4 | 8, _) => {
                        let bits = layout.bits as usize;
                        let bit = x * bits;
                        let byte = src[bit / 8];
                        let index = (byte >> (8 - bits - bit % 8)) & ((1u16 << bits) - 1) as u8;
                        let [r, g, b] = *palette.get(index as usize).ok_or(DibError::Palette)?;
                        [r, g, b, 255]
                    }
                    (24, _) => [src[x * 3 + 2], src[x * 3 + 1], src[x * 3], 255],
                    (16, None) => {
                        let p = u32::from(u16::from_le_bytes([src[x * 2], src[x * 2 + 1]]));
                        let five = |v: u32| (((v & 31) * 255 + 15) / 31) as u8;
                        [five(p >> 10), five(p >> 5), five(p), 255]
                    }
                    (32, None) => {
                        let p = &src[x * 4..x * 4 + 4];
                        has_alpha = true;
                        [p[2], p[1], p[0], p[3]]
                    }
                    (bits, Some([r, g, b, a])) => {
                        let p = if bits == 16 {
                            u32::from(u16::from_le_bytes([src[x * 2], src[x * 2 + 1]]))
                        } else {
                            u32::from_le_bytes(src[x * 4..x * 4 + 4].try_into().unwrap())
                        };
                        let alpha = match a {
                            Some(a) => {
                                has_alpha = true;
                                a.get(p)
                            }
                            None => 255,
                        };
                        [r.unwrap().get(p), g.unwrap().get(p), b.unwrap().get(p), alpha]
                    }
                    _ => return Err(DibError::Unsupported),
                };
                if has_alpha {
                    any_alpha |= rgba[3] != 0;
                    straight |= rgba[0] > rgba[3] || rgba[1] > rgba[3] || rgba[2] > rgba[3];
                }
                dst[x * 4..x * 4 + 4].copy_from_slice(&rgba);
            }
        }
        if has_alpha && !any_alpha {
            out.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p[3] = 255);
        } else if has_alpha && !straight {
            for p in out.as_chunks_mut::<4>().0 {
                let a = u16::from(p[3]);
                if a == 0 {
                    p[..3].fill(0);
                } else if a < 255 {
                    for c in &mut p[..3] {
                        *c = ((u16::from(*c) * 255 + a / 2) / a).min(255) as u8;
                    }
                }
            }
        }
        Ok(Rgba {
            width: w as u32,
            height: h as u32,
            pixels: out,
        })
    }

    /// Decodes what `take_raw_image` copied. Slow, so call it from a worker.
    pub fn decode_raw_image(raw: RawImage) -> Result<ClipboardImage, ImageError> {
        match raw {
            RawImage::Png(png) => ClipboardImage::from_png(&png),
            RawImage::Dib(dib) => {
                let image = dib_to_rgba(&dib).map_err(|error| match error {
                    DibError::TooLarge => ImageError::TooLarge,
                    other => ImageError::Invalid(other.to_string()),
                })?;
                ClipboardImage::new(image.width, image.height, image.pixels)
            }
        }
    }

    /// Verifies every pixel of a received PNG and builds the `CF_DIBV5` that
    /// goes next to it. Slow, so call it from a worker.
    pub fn dibv5_for(image: &EncodedImage) -> Result<Vec<u8>, ImageError> {
        let pixels = image.decode()?;
        rgba_to_dibv5(pixels.width(), pixels.height(), pixels.rgba()).map_err(|error| match error {
            DibError::TooLarge => ImageError::TooLarge,
            other => ImageError::Invalid(other.to_string()),
        })
    }

    /// A bottom-up 32-bit `CF_DIBV5` with an sRGB color space and premultiplied
    /// alpha, which is what most Windows applications read. Windows derives
    /// `CF_DIB` and `CF_BITMAP` from it.
    pub fn rgba_to_dibv5(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, DibError> {
        check_dimensions(width, height)?;
        let (w, h) = (width as usize, height as usize);
        let size = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(4))
            .ok_or(DibError::TooLarge)?;
        if rgba.len() != size {
            return Err(DibError::Truncated);
        }
        let mut out = Vec::new();
        out.try_reserve_exact(V5_HEADER + size)
            .map_err(|_| DibError::TooLarge)?;
        let mut header = [0u8; V5_HEADER];
        let mut put = |at: usize, value: u32| header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        put(0, V5_HEADER as u32);
        put(4, width);
        put(8, height);
        put(12, 1 | (32 << 16)); // planes, bit count
        put(16, BI_BITFIELDS);
        put(20, size as u32);
        put(24, 2835); // 72 dpi
        put(28, 2835);
        put(40, 0x00FF_0000);
        put(44, 0x0000_FF00);
        put(48, 0x0000_00FF);
        put(52, 0xFF00_0000);
        put(56, LCS_SRGB);
        put(108, LCS_GM_IMAGES);
        out.extend_from_slice(&header);
        for row in rgba.chunks_exact(w * 4).rev() {
            out.extend(row.as_chunks::<4>().0.iter().flat_map(|p| {
                let a = u16::from(p[3]);
                let pre = |c: u8| ((u16::from(c) * a + 127) / 255) as u8;
                [pre(p[2]), pre(p[1]), pre(p[0]), p[3]]
            }));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod clipboard_image_win32_tests {
    use super::clipboard_image_win32::*;
    use std::collections::HashMap;

    fn info_header(width: i32, height: i32, bits: u16, compression: u32, colors: u32) -> Vec<u8> {
        let mut h = Vec::with_capacity(40);
        h.extend(40u32.to_le_bytes());
        h.extend(width.to_le_bytes());
        h.extend(height.to_le_bytes());
        h.extend(1u16.to_le_bytes());
        h.extend(bits.to_le_bytes());
        h.extend(compression.to_le_bytes());
        h.extend([0u8; 12]);
        h.extend(colors.to_le_bytes());
        h.extend(0u32.to_le_bytes());
        h
    }

    fn dib32(width: i32, height: i32, bgra_rows_top_first: &[&[[u8; 4]]]) -> Vec<u8> {
        let mut dib = info_header(width, height, 32, 0, 0);
        let rows: Vec<_> = if height < 0 {
            bgra_rows_top_first.to_vec()
        } else {
            bgra_rows_top_first.iter().rev().copied().collect()
        };
        for row in rows {
            dib.extend(row.iter().flatten());
        }
        dib
    }

    fn px(image: &Rgba, x: usize, y: usize) -> [u8; 4] {
        let at = (y * image.width as usize + x) * 4;
        image.pixels[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn dibv5_round_trip_keeps_transparency_and_orientation() {
        let (w, h) = (3u32, 2u32);
        let rgba: Vec<u8> = [
            [255, 0, 0, 255],
            [0, 255, 0, 128],
            [0, 0, 255, 0],
            [10, 20, 30, 1],
            [200, 100, 50, 64],
            [255, 255, 255, 255],
        ]
        .concat();
        let dib = rgba_to_dibv5(w, h, &rgba).unwrap();
        assert_eq!(dib.len(), 124 + 24);
        assert_eq!(dib_extent(&dib), Ok(dib.len()));
        // Bottom-up: the first stored row is the last image row.
        assert_eq!(&dib[124..132], &[0, 0, 0, 1, 13, 25, 50, 64]);
        let back = dib_to_rgba(&dib).unwrap();
        assert_eq!((back.width, back.height), (w, h));
        assert_eq!(px(&back, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&back, 2, 0), [0, 0, 0, 0]);
        assert_eq!(px(&back, 2, 1), [255, 255, 255, 255]);
        let half = px(&back, 1, 0);
        assert_eq!((half[0], half[2], half[3]), (0, 0, 128));
        assert!(half[1].abs_diff(255) <= 1);
        assert_eq!(px(&back, 0, 1), [0, 0, 0, 1]);
        let quarter = px(&back, 1, 1);
        assert_eq!(quarter[3], 64);
        for (got, want) in quarter[..3].iter().zip([200u8, 100, 50]) {
            assert!(got.abs_diff(want) <= 4, "{quarter:?}");
        }
    }

    #[test]
    fn top_down_and_bottom_up_dibs_agree_with_row_padding() {
        // 3 pixels of 24 bits leave 3 bytes of padding per row.
        let rows = [[1u8, 2, 3, 4, 5, 6, 7, 8, 9], [11, 12, 13, 14, 15, 16, 17, 18, 19]];
        let build = |height: i32| {
            let mut dib = info_header(3, height, 24, 0, 0);
            let order: Vec<_> = if height < 0 { vec![0, 1] } else { vec![1, 0] };
            for i in order {
                dib.extend(rows[i]);
                dib.extend([0xEE; 3]);
            }
            dib
        };
        let up = dib_to_rgba(&build(2)).unwrap();
        let down = dib_to_rgba(&build(-2)).unwrap();
        assert_eq!(up, down);
        assert_eq!(px(&up, 0, 0), [3, 2, 1, 255]);
        assert_eq!(px(&up, 2, 1), [19, 18, 17, 255]);
    }

    #[test]
    fn thirty_two_bit_alpha_rules() {
        // Reserved byte left zero: opaque.
        let zero = dib32(2, 1, &[&[[1, 2, 3, 0], [4, 5, 6, 0]]]);
        assert_eq!(dib_to_rgba(&zero).unwrap().pixels, [3, 2, 1, 255, 6, 5, 4, 255]);
        // A color above its alpha proves straight alpha.
        let straight = dib32(2, 1, &[&[[200, 0, 0, 100], [0, 0, 0, 0]]]);
        assert_eq!(dib_to_rgba(&straight).unwrap().pixels, [0, 0, 200, 100, 0, 0, 0, 0]);
        // Otherwise alpha is premultiplied.
        let pre = dib32(1, -1, &[&[[50, 0, 100, 100]]]);
        assert_eq!(dib_to_rgba(&pre).unwrap().pixels, [255, 0, 128, 100]);
    }

    #[test]
    fn sixteen_bit_and_bitfield_formats() {
        let mut rgb555 = info_header(1, 1, 16, 0, 0);
        rgb555.extend((0b0_11111_00000_10000u16).to_le_bytes());
        rgb555.extend([0, 0]);
        assert_eq!(dib_to_rgba(&rgb555).unwrap().pixels, [255, 0, 132, 255]);

        let mut rgb565 = info_header(1, 1, 16, 3, 0);
        for mask in [0xF800u32, 0x07E0, 0x001F] {
            rgb565.extend(mask.to_le_bytes());
        }
        rgb565.extend((0b0000_0111_1110_0000_u16).to_le_bytes());
        rgb565.extend([0, 0]);
        assert_eq!(dib_extent(&rgb565), Ok(40 + 12 + 4));
        assert_eq!(dib_to_rgba(&rgb565).unwrap().pixels, [0, 255, 0, 255]);

        // 32-bit masks without alpha are opaque whatever the spare byte holds.
        let mut bgr = info_header(1, 1, 32, 3, 0);
        for mask in [0xFFu32, 0xFF00, 0xFF_0000] {
            bgr.extend(mask.to_le_bytes());
        }
        bgr.extend([9, 8, 7, 0]);
        assert_eq!(dib_to_rgba(&bgr).unwrap().pixels, [9, 8, 7, 255]);

        // BI_ALPHABITFIELDS with 10-bit color.
        let mut deep = info_header(1, 1, 32, 6, 0);
        for mask in [0x3FF0_0000u32, 0x000F_FC00, 0x0000_03FF, 0xC000_0000] {
            deep.extend(mask.to_le_bytes());
        }
        deep.extend((0xC000_0000u32 | 0x3FF0_0000).to_le_bytes());
        assert_eq!(dib_to_rgba(&deep).unwrap().pixels, [255, 0, 0, 255]);
    }

    #[test]
    fn palette_formats() {
        for (bits, packed, colors) in [(1u16, 0b1000_0000u8, 2u32), (4, 0x10, 0), (8, 1, 2)] {
            let mut dib = info_header(2, 1, bits, 0, colors);
            let entries = if colors == 0 { 1usize << bits } else { colors as usize };
            for i in 0..entries {
                dib.extend(if i == 1 { [30, 20, 10, 0] } else { [0, 0, 0, 0] });
            }
            dib.extend([packed, 0, 0, 0]);
            let image = dib_to_rgba(&dib).unwrap();
            assert_eq!(image.pixels, [10, 20, 30, 255, 0, 0, 0, 255], "{bits} bits");
        }
        // An index past a short palette.
        let mut dib = info_header(1, 1, 8, 0, 2);
        dib.extend([0u8; 8]);
        dib.extend([5, 0, 0, 0]);
        assert_eq!(dib_to_rgba(&dib), Err(DibError::Palette));
        // More colors than the bit depth allows.
        let mut dib = info_header(1, 1, 1, 0, 3);
        dib.extend([0u8; 16]);
        assert_eq!(dib_extent(&dib), Err(DibError::Palette));
        // An optimization palette before true-color pixels is skipped.
        let mut dib = info_header(1, 1, 24, 0, 1);
        dib.extend([0xAA; 4]);
        dib.extend([1, 2, 3, 0]);
        assert_eq!(dib_to_rgba(&dib).unwrap().pixels, [3, 2, 1, 255]);
        let mut dib = info_header(1, 1, 32, 0, 257);
        dib.extend(vec![0u8; 257 * 4 + 4]);
        assert_eq!(dib_extent(&dib), Err(DibError::Palette));
    }

    #[test]
    fn rejects_untrusted_headers() {
        let good = dib32(1, 1, &[&[[0, 0, 0, 255]]]);
        assert!(dib_to_rgba(&good).is_ok());
        let patch = |at: usize, value: &[u8]| {
            let mut dib = good.clone();
            dib[at..at + value.len()].copy_from_slice(value);
            dib
        };
        let cases = [
            (patch(0, &12u32.to_le_bytes()), DibError::Header),
            (patch(0, &64u32.to_le_bytes()), DibError::Header),
            (patch(12, &2u16.to_le_bytes()), DibError::Header),
            (patch(4, &0i32.to_le_bytes()), DibError::Dimensions),
            (patch(4, &(-1i32).to_le_bytes()), DibError::Dimensions),
            (patch(8, &0i32.to_le_bytes()), DibError::Dimensions),
            (patch(8, &i32::MIN.to_le_bytes()), DibError::Dimensions),
            (patch(4, &16_385i32.to_le_bytes()), DibError::TooLarge),
            (patch(8, &(-16_385i32).to_le_bytes()), DibError::TooLarge),
            (patch(14, &2u16.to_le_bytes()), DibError::Unsupported),
            (patch(14, &0u16.to_le_bytes()), DibError::Unsupported),
            (patch(16, &1u32.to_le_bytes()), DibError::Unsupported), // RLE8
            (patch(16, &4u32.to_le_bytes()), DibError::Unsupported), // JPEG
            (patch(16, &5u32.to_le_bytes()), DibError::Unsupported), // PNG
            (patch(4, &2i32.to_le_bytes()), DibError::Truncated),
        ];
        for (dib, error) in cases {
            assert_eq!(dib_to_rgba(&dib), Err(error), "{:?}", &dib[..20]);
        }
        let mut big = good.clone();
        big[4..8].copy_from_slice(&16_384i32.to_le_bytes());
        big[8..12].copy_from_slice(&16_384i32.to_le_bytes());
        assert_eq!(dib_extent(&big), Err(DibError::TooLarge));
        // The largest allowed image only needs its header to be judged short.
        big[4..8].copy_from_slice(&7680i32.to_le_bytes());
        big[8..12].copy_from_slice(&4320i32.to_le_bytes());
        assert_eq!(dib_extent(&big), Err(DibError::Truncated));
        assert_eq!(dib_extent(&good[..30]), Err(DibError::Truncated));
        assert_eq!(dib_extent(&[]), Err(DibError::Truncated));
        // Trailing bytes from a rounded-up allocation are not part of the image.
        let mut padded = good.clone();
        padded.extend([0xCC; 16]);
        assert_eq!(dib_extent(&padded), Ok(good.len()));
    }

    #[test]
    fn rejects_invalid_masks() {
        let with = |masks: &[u32], bits: u16| {
            let mut dib = info_header(1, 1, bits, if masks.len() == 4 { 6 } else { 3 }, 0);
            for mask in masks {
                dib.extend(mask.to_le_bytes());
            }
            dib.extend([0u8; 4]);
            dib_extent(&dib)
        };
        assert_eq!(with(&[0xFF0000, 0xFF00, 0xFF], 32), Ok(40 + 12 + 4));
        assert_eq!(with(&[0xFF0000, 0xFF00, 0], 32), Err(DibError::Masks));
        assert_eq!(with(&[0xFF0000, 0xFF0000, 0xFF], 32), Err(DibError::Masks));
        assert_eq!(with(&[0xF0F000, 0xFF00, 0xFF], 32), Err(DibError::Masks));
        assert_eq!(with(&[0x1F_0000, 0x07E0, 0x1F], 16), Err(DibError::Masks));
        assert_eq!(with(&[0xFF0000, 0xFF00, 0xFF, 0x1FF_0000], 32), Err(DibError::Masks));
        assert_eq!(with(&[0xFF0000, 0xFF00, 0xFF], 24), Err(DibError::Unsupported));
        // BITMAPV2INFOHEADER has no room for an alpha mask.
        let mut v2 = info_header(1, 1, 32, 6, 0);
        v2[0..4].copy_from_slice(&52u32.to_le_bytes());
        v2.extend([0u8; 16]);
        assert_eq!(dib_extent(&v2), Err(DibError::Header));
    }

    #[test]
    fn dibv5_writer_checks_its_input() {
        assert_eq!(rgba_to_dibv5(2, 2, &[0; 15]), Err(DibError::Truncated));
        assert_eq!(rgba_to_dibv5(0, 2, &[]), Err(DibError::Dimensions));
        assert_eq!(rgba_to_dibv5(16_385, 1, &[]), Err(DibError::TooLarge));
        assert_eq!(rgba_to_dibv5(8000, 8000, &[]), Err(DibError::TooLarge));
        let dib = rgba_to_dibv5(1, 1, &[1, 2, 3, 255]).unwrap();
        assert_eq!(u32::from_le_bytes(dib[56..60].try_into().unwrap()), 0x7352_4742);
        assert_eq!(&dib[124..], &[3, 2, 1, 255]);
    }

    fn png(width: u32, height: u32, idat: usize) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut chunk = |kind: &[u8], data: &[u8]| {
            png.extend((data.len() as u32).to_be_bytes());
            png.extend(kind);
            png.extend(data);
            png.extend([0u8; 4]);
        };
        let mut ihdr = Vec::new();
        ihdr.extend(width.to_be_bytes());
        ihdr.extend(height.to_be_bytes());
        ihdr.extend([8, 6, 0, 0, 0]);
        chunk(b"IHDR", &ihdr);
        chunk(b"IDAT", &vec![0u8; idat]);
        chunk(b"IEND", &[]);
        png
    }

    #[test]
    fn png_structure_checks() {
        let good = png(4, 3, 10);
        let mut padded = good.clone();
        padded.extend([0u8; 13]);
        assert_eq!(png_extent(&padded), Some(good.len()));
        assert_eq!(png_dimensions(&good), Some((4, 3)));
        assert_eq!(png_extent(&good[..good.len() - 1]), None);
        assert_eq!(png_extent(&good[1..]), None);
        let mut no_ihdr = good.clone();
        no_ihdr[12..16].copy_from_slice(b"IHDX");
        assert_eq!(png_extent(&no_ihdr), None);
        let mut huge = good.clone();
        huge[33..37].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(png_extent(&huge), None);
        assert_eq!(png_dimensions(&png(0, 3, 1)), None);
        assert_eq!(png_dimensions(&png(16_385, 1, 1)), None);
        assert_eq!(png_dimensions(&png(7681, 4320, 1)), None);
        assert_eq!(png_dimensions(&png(7680, 4320, 1)), Some((7680, 4320)));
    }

    #[derive(Default)]
    struct Fake(HashMap<u32, Vec<u8>>);

    impl FormatSource for Fake {
        fn has(&self, format: u32) -> bool {
            self.0.contains_key(&format)
        }
        fn with_data(
            &self,
            format: u32,
            f: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>,
        ) -> Option<Vec<u8>> {
            f(self.0.get(&format)?)
        }
    }

    const PNG_ID: u32 = 0xC123;
    const MIME_PNG_ID: u32 = 0xC124;

    #[test]
    fn format_priority() {
        let png_bytes = png(1, 1, 4);
        let v5 = rgba_to_dibv5(1, 1, &[1, 2, 3, 4]).unwrap();
        let dib = dib32(1, 1, &[&[[9, 9, 9, 255]]]);
        let formats = [PNG_ID, MIME_PNG_ID];
        let mut fake = Fake::default();
        assert_eq!(take_raw_image(&fake, &formats), None);
        assert!(!offers_image(&fake, &formats));
        fake.0.insert(CF_BITMAP, vec![]);
        assert!(offers_image(&fake, &formats));
        assert_eq!(take_raw_image(&fake, &formats), None);
        fake.0.insert(CF_DIB, [dib.clone(), vec![0; 8]].concat());
        assert_eq!(take_raw_image(&fake, &formats), Some(RawImage::Dib(dib.clone())));
        fake.0.insert(CF_DIBV5, v5.clone());
        assert_eq!(take_raw_image(&fake, &formats), Some(RawImage::Dib(v5.clone())));
        fake.0.insert(MIME_PNG_ID, [png_bytes.clone(), vec![1; 5]].concat());
        assert_eq!(take_raw_image(&fake, &formats), Some(RawImage::Png(png_bytes.clone())));
        // A broken PNG falls back to the next representation.
        fake.0.insert(PNG_ID, b"\x89PNG broken".to_vec());
        assert_eq!(take_raw_image(&fake, &formats), Some(RawImage::Png(png_bytes.clone())));
        fake.0.remove(&MIME_PNG_ID);
        assert_eq!(take_raw_image(&fake, &formats), Some(RawImage::Dib(v5.clone())));
        fake.0.insert(CF_DIBV5, v5[..100].to_vec());
        assert_eq!(take_raw_image(&fake, &formats), Some(RawImage::Dib(dib.clone())));
        // An unregistered PNG format is never looked up.
        assert_eq!(take_raw_image(&fake, &[0, 0]), Some(RawImage::Dib(dib)));
        // Text and files win, as with a spreadsheet selection or Explorer.
        for format in [CF_UNICODETEXT, CF_TEXT, CF_HDROP] {
            let mut with = Fake(fake.0.clone());
            with.0.insert(format, vec![0, 0]);
            assert_eq!(take_raw_image(&with, &formats), None);
            assert!(!offers_image(&with, &formats));
        }
    }

    #[test]
    fn oversized_png_is_skipped() {
        let large = png(1, 1, MAX_ENCODED_BYTES);
        assert!(png_extent(&large).is_some());
        let dib = dib32(1, 1, &[&[[0, 0, 0, 255]]]);
        let fake = Fake(HashMap::from([(PNG_ID, large), (CF_DIB, dib.clone())]));
        assert_eq!(take_raw_image(&fake, &[PNG_ID]), Some(RawImage::Dib(dib)));
    }
}

/// Real Win32 clipboard calls, made only in a child test process that first
/// moves into a window station of its own. Each window station has its own
/// clipboard, so the user's clipboard is never read or changed.
#[cfg(test)]
pub(crate) mod clipboard_image_private_station_tests {
    use super::clipboard_image_win32::*;
    use super::*;
    use windows_sys::Win32::System::StationsAndDesktops::{
        CreateDesktopW, CreateWindowStationW, GetProcessWindowStation, GetUserObjectInformationW,
        SetProcessWindowStation, SetThreadDesktop, DESKTOP_CREATEWINDOW, DESKTOP_READOBJECTS,
        DESKTOP_WRITEOBJECTS, UOI_NAME,
    };

    pub(crate) const CHILD: &str = "DESKPANE_TEST_PRIVATE_WINDOW_STATION";
    const WINSTA_ALL_ACCESS: u32 = 0x037F;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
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

    /// Moves this process into a new window station, or panics before any
    /// clipboard call can reach the user's. Returns the desktop that every
    /// other thread must also be set to.
    pub(crate) fn enter_private_station() -> usize {
        let original = station_name();
        let desktop = unsafe {
            // Windows names the station, as for a browser sandbox. Named
            // stations need rights an ordinary user does not have.
            let station = CreateWindowStationW(null(), 0, WINSTA_ALL_ACCESS, null());
            assert!(!station.is_null(), "{}", std::io::Error::last_os_error());
            assert_ne!(
                SetProcessWindowStation(station),
                0,
                "{}",
                std::io::Error::last_os_error()
            );
            let desktop = CreateDesktopW(
                wide("Default").as_ptr(),
                null(),
                null(),
                0,
                DESKTOP_CREATEWINDOW | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS,
                null(),
            );
            assert!(!desktop.is_null(), "{}", std::io::Error::last_os_error());
            assert_ne!(SetThreadDesktop(desktop), 0, "{}", std::io::Error::last_os_error());
            desktop as usize
        };
        // A non-interactive station named after the logon session, never
        // the interactive WinSta0 whose clipboard the user works with.
        let name = station_name();
        assert!(
            name != original && name.starts_with("Service-0x") && !name.eq_ignore_ascii_case("WinSta0"),
            "{original} -> {name}"
        );
        desktop
    }

    pub(crate) fn copy_png(png: &[u8], private: bool) {
        let _open = OpenClipboardGuard::write(5, 4, &|| true).unwrap();
        unsafe {
            assert_ne!(EmptyClipboard(), 0);
            if private {
                // Even an incomplete marker without the usual DWORD is private.
                let marker = pairing_formats()[0];
                assert_ne!(marker, 0);
                set_clipboard_bytes(marker, &[1]).unwrap();
            }
            set_clipboard_bytes(png_clipboard_formats()[0], png).unwrap();
        }
    }

    fn structural_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        for (kind, data) in [
            (&b"IHDR"[..], [width.to_be_bytes(), height.to_be_bytes()].concat()),
            (b"IDAT", vec![7; 5]),
            (b"IEND", vec![]),
        ] {
            png.extend((data.len() as u32).to_be_bytes());
            png.extend(kind);
            png.extend(data);
            png.extend([0u8; 4]);
        }
        png
    }

    fn raw_format(format: u32) -> Option<Vec<u8>> {
        let _open = OpenClipboardGuard::open().unwrap();
        Win32ClipboardFormats.with_data(format, &mut |block| Some(block.to_vec()))
    }

    /// Through `DesktopBackend`, with real PNG encoding. The backend is built
    /// by hand: `new` would start a listener thread outside this station.
    fn backend_round_trip() {
        use crate::clipboard_image::{ClipboardImage, EncodedImage};
        let backend = WindowsDesktopBackend {
            managed_session: None,
            input_failure: Mutex::default(),
            clipboard_tx: broadcast::channel(1).0,
            clipboard_files_tx: broadcast::channel(1).0,
            clipboard_image_tx: CLIPBOARD_IMAGE_TX.get().unwrap().tx.clone(),
            is_elevated: false,
            uipi_limiter: Mutex::new(UipiWarnRateLimiter::new(UIPI_PROBE_INTERVAL, UIPI_WARN_INTERVAL)),
        };
        assert!(backend.clipboard_image_supported());
        let mut notices = backend.subscribe_clipboard_image_changes().unwrap();
        let (w, h) = (37u32, 11u32);
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| [i as u8, (i * 3) as u8, (i * 7) as u8, (i * 5) as u8])
            .collect();
        let image = ClipboardImage::new(w, h, rgba).unwrap();
        let encoded = EncodedImage::encode(&image).unwrap();

        assert!(backend.set_clipboard_image(&encoded, &|| false).is_err());
        let before = clipboard_sequence();
        backend.set_clipboard_image(&encoded, &|| true).unwrap();
        assert_ne!(clipboard_sequence(), before);
        unsafe { clipboard_wnd_proc(null_mut(), WM_CLIPBOARDUPDATE, 0, 0) };
        assert!(notices.try_recv().is_err(), "own write reported back");
        // Lossless through PNG.
        assert_eq!(backend.read_clipboard_image().unwrap(), Some(image.clone()));

        // An application that offers only a bitmap: premultiplied, so close.
        let dib = rgba_to_dibv5(w, h, image.rgba()).unwrap();
        unsafe {
            let open = OpenClipboardGuard::open().unwrap();
            assert_ne!(EmptyClipboard(), 0);
            set_clipboard_bytes(CF_DIBV5, &dib).unwrap();
            drop(open);
            clipboard_wnd_proc(null_mut(), WM_CLIPBOARDUPDATE, 0, 0);
        }
        assert!(notices.try_recv().is_ok());
        let got = backend.read_clipboard_image().unwrap().unwrap();
        assert_eq!((got.width(), got.height()), (w, h));
        for (a, b) in got.rgba().chunks(4).zip(image.rgba().chunks(4)) {
            assert_eq!(a[3], b[3]);
            if b[3] >= 64 {
                assert!(a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 4), "{a:?} {b:?}");
            }
        }

        // A PNG whose chunks look whole but whose data is damaged is refused
        // at decoding, not passed on.
        let png_format = png_clipboard_formats()[0];
        unsafe {
            let open = OpenClipboardGuard::open().unwrap();
            assert_ne!(EmptyClipboard(), 0);
            let mut broken = encoded.png().to_vec();
            let middle = broken.len() / 2;
            broken[middle] ^= 0xFF;
            set_clipboard_bytes(png_format, &broken).unwrap();
            drop(open);
        }
        assert!(backend.read_clipboard_image().is_err());
    }

    #[test]
    fn service_mode_leaves_images_to_the_relay() {
        let desktop = WindowsDesktopBackend::for_console(1);
        assert!(desktop.clipboard_image_supported());
        assert!(desktop.subscribe_clipboard_image_changes().is_none());
        assert_eq!(desktop.read_clipboard_image(), Ok(None));
        let image = crate::clipboard_image::ClipboardImage::new(1, 1, vec![1, 2, 3, 255]).unwrap();
        let encoded = crate::clipboard_image::EncodedImage::encode(&image).unwrap();
        assert!(desktop.set_clipboard_image(&encoded, &|| true).is_err());
    }

    /// Runs the ignored test `exact` in a child process, which enters its own
    /// window station before touching any clipboard. One at a time: Windows
    /// names such a station after the logon session, so children that run
    /// together share it and its clipboard.
    pub(crate) fn run_in_child(exact: &str) {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .args([exact, "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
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
    fn image_clipboard_in_private_window_station() {
        run_in_child("desktop::windows::clipboard_image_private_station_tests::child");
    }

    #[test]
    #[ignore = "started by image_clipboard_in_private_window_station"]
    fn child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        enter_private_station();
        let window = unsafe {
            CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        assert!(!window.is_null());
        LISTENER_WINDOW.store(window as isize, Ordering::SeqCst);
        let mut notices = CLIPBOARD_IMAGE_TX
            .get_or_init(|| Notices::new(8))
            .tx.subscribe();
        let listener = || unsafe { clipboard_wnd_proc(null_mut(), WM_CLIPBOARDUPDATE, 0, 0) };

        unsafe {
            let _open = OpenClipboardGuard::open().unwrap();
            assert_ne!(EmptyClipboard(), 0);
        }
        assert_eq!(read_win32_clipboard_image(), Ok(None));

        // Transparent, half transparent and opaque pixels.
        let (w, h) = (3, 2);
        let rgba: Vec<u8> = [
            [255, 0, 0, 255],
            [0, 0, 255, 0],
            [0, 200, 0, 128],
            [1, 2, 3, 255],
            [250, 250, 250, 255],
            [0, 0, 0, 0],
        ]
        .concat();
        let png = structural_png(w, h);
        let dib = rgba_to_dibv5(w, h, &rgba).unwrap();
        let before = clipboard_sequence();
        let written = write_host_clipboard_image(&png, &dib, before, &|| true).unwrap();
        assert_ne!(written, before);
        assert_eq!(clipboard_sequence(), written);
        // The Host's own write is not announced.
        listener();
        assert!(notices.try_recv().is_err());
        // The same write by a client in this process is, like any copy.
        let client = write_win32_clipboard_image(&png, &dib, written, &|| true).unwrap();
        listener();
        assert!(notices.try_recv().is_ok());
        let written = write_host_clipboard_image(&png, &dib, client, &|| true).unwrap();
        listener();
        assert!(notices.try_recv().is_err());

        // PNG first; Windows derives the other bitmap formats.
        assert_eq!(read_win32_clipboard_image(), Ok(Some(RawImage::Png(png.clone()))));
        for format in [CF_DIBV5, CF_DIB, CF_BITMAP] {
            assert_ne!(unsafe { IsClipboardFormatAvailable(format) }, 0, "{format}");
        }
        let v5 = raw_format(CF_DIBV5).unwrap();
        let exact = dib_to_rgba(&v5[..dib_extent(&v5).unwrap()]).unwrap();
        assert_eq!(exact.pixels[..8], [255, 0, 0, 255, 0, 0, 0, 0]);
        assert_eq!(exact.pixels[12..], rgba[12..20].iter().chain(&[0; 4]).copied().collect::<Vec<_>>()[..]);
        let derived = dib_to_rgba(&raw_format(CF_DIB).unwrap()).unwrap();
        assert_eq!((derived.width, derived.height), (w, h));
        assert_eq!(&derived.pixels[..4], &[255, 0, 0, 255]);
        assert_eq!(&derived.pixels[12..20], &[1, 2, 3, 255, 250, 250, 250, 255]);

        // Stale sequence or a write that is no longer current leaves the
        // clipboard alone.
        let other = rgba_to_dibv5(1, 1, &[9, 9, 9, 255]).unwrap();
        assert!(write_host_clipboard_image(&png, &other, written - 1, &|| true).is_err());
        assert!(write_host_clipboard_image(&png, &other, written, &|| false).is_err());
        assert!(write_win32_clipboard_image(&png, &other, written - 1, &|| true).is_err());
        assert!(write_win32_clipboard_image(&png, &other, written, &|| false).is_err());
        assert_eq!(clipboard_sequence(), written);
        assert_eq!(raw_format(CF_DIBV5).unwrap()[..dib.len()], dib[..]);

        // Another application copies an image: announced once.
        unsafe {
            let open = OpenClipboardGuard::open().unwrap();
            assert_ne!(EmptyClipboard(), 0);
            set_clipboard_bytes(CF_DIBV5, &other).unwrap();
            drop(open);
        }
        listener();
        assert!(notices.try_recv().is_ok());
        assert!(notices.try_recv().is_err());

        // Text and files take precedence and are not announced as images.
        set_win32_clipboard_text("text").unwrap();
        assert_eq!(read_win32_clipboard_image(), Ok(None));
        listener();
        assert!(notices.try_recv().is_err());
        set_win32_clipboard_files(&[PathBuf::from(r"C:\DeskPane\test.png")]).unwrap();
        assert_eq!(read_win32_clipboard_image(), Ok(None));
        listener();
        assert!(notices.try_recv().is_err());

        // A corrupt bitmap from another application is not read.
        unsafe {
            let open = OpenClipboardGuard::open().unwrap();
            assert_ne!(EmptyClipboard(), 0);
            let mut broken = other.clone();
            broken[4..8].copy_from_slice(&40_000i32.to_le_bytes());
            set_clipboard_bytes(CF_DIBV5, &broken).unwrap();
            drop(open);
        }
        assert_eq!(read_win32_clipboard_image(), Ok(None));

        backend_round_trip();

        // Leave nothing behind in the station.
        unsafe {
            let _open = OpenClipboardGuard::open().unwrap();
            assert_ne!(EmptyClipboard(), 0);
        }
    }
}

/// Files take precedence over text that is offered beside them, also when the
/// list of files cannot be read. Uses a window station of its own, as above.
#[cfg(test)]
mod text_sample_station_tests {
    use super::clipboard_image_private_station_tests::{enter_private_station, run_in_child, CHILD};
    use super::*;

    #[test]
    fn text_beside_unreadable_files_does_not_count_as_a_copy() {
        run_in_child("desktop::windows::text_sample_station_tests::child");
    }

    #[test]
    #[ignore = "started by text_beside_unreadable_files_does_not_count_as_a_copy"]
    fn child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        enter_private_station();
        CLIPBOARD_TX.get_or_init(|| Notices::new(8));
        let mut samples = CLIPBOARD_SAMPLES_TX.get_or_init(|| broadcast::channel(8).0).subscribe();
        let text: Vec<u8> = "X\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        // A DROPFILES header for wide names, then a list without any name. It
        // reads as no files, and like a busy clipboard leads on to the text.
        let mut files: Vec<u8> = [20u32, 0, 0, 0, 1].into_iter().flat_map(u32::to_le_bytes).collect();
        files.extend([0; 4]);

        for with_files in [true, false] {
            unsafe {
                let open = OpenClipboardGuard::open().unwrap();
                assert_ne!(EmptyClipboard(), 0);
                set_clipboard_bytes(CF_UNICODETEXT, &text).unwrap();
                if with_files {
                    set_clipboard_bytes(CF_HDROP, &files).unwrap();
                }
                drop(open);
            }
            assert!(!matches!(get_win32_clipboard_files(), Ok(Some(_))));
            unsafe { clipboard_wnd_proc(null_mut(), WM_CLIPBOARDUPDATE, 0, 0) };
            let sample = samples.try_recv().unwrap();
            assert_eq!(sample.text, "X");
            // A session refuses zero.
            assert_eq!(sample.selection == 0, with_files, "files: {with_files}");
            assert!(samples.try_recv().is_err());
        }
    }
}

/// The clipboard while another program reads it. Uses a window station of its
/// own, as above.
#[cfg(test)]
pub(crate) mod busy_clipboard_station_tests {
    use super::clipboard_image_private_station_tests::{enter_private_station, run_in_child, CHILD};
    use super::*;
    use std::sync::mpsc;
    use windows_sys::Win32::System::{
        DataExchange::EnumClipboardFormats, StationsAndDesktops::SetThreadDesktop,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};

    /// Another program that has the clipboard open. Like many, it names no
    /// window for it.
    pub(crate) struct Rival(mpsc::Sender<()>, std::thread::JoinHandle<bool>);

    impl Rival {
        /// `desktop` as returned by `enter_private_station`.
        pub(crate) fn open(desktop: usize) -> Self {
            let (opened_tx, opened) = mpsc::channel();
            let (close, closed) = mpsc::channel();
            let thread = std::thread::spawn(move || unsafe {
                assert_ne!(SetThreadDesktop(desktop as _), 0);
                let deadline = Instant::now() + Duration::from_millis(500);
                while OpenClipboard(null_mut()) == 0 {
                    assert!(Instant::now() < deadline, "timed out opening the test clipboard");
                    std::thread::sleep(Duration::from_millis(5));
                }
                opened_tx.send(()).unwrap();
                let _ = closed.recv();
                let kept = EnumClipboardFormats(0) != 0;
                CloseClipboard();
                kept
            });
            opened.recv().unwrap();
            Self(close, thread)
        }

        /// Whether it had the clipboard until now.
        pub(crate) fn close(self) -> bool {
            self.0.send(()).unwrap();
            self.1.join().unwrap()
        }
    }

    /// How long a write waits for another program, and what ends that early.
    fn write_while_busy(desktop: usize) {
        use std::cell::{Cell, RefCell};
        let place = |expected, wait: &dyn Fn() -> bool, asked: &AtomicU32| {
            let current = || asked.fetch_add(1, Ordering::SeqCst) == 0;
            write_relayed_clipboard_image(b"png", b"dib", expected, wait, &current)
        };
        set_win32_clipboard_text("theirs").unwrap();
        let before = clipboard_sequence();
        let rival = RefCell::new(Some(Rival::open(desktop)));
        let (waited, asked) = (Cell::new(0), AtomicU32::new(0));
        let count = |more: bool| {
            waited.set(waited.get() + 1);
            more
        };

        // For good, no longer wanted, and older than what is there.
        assert!(place(before, &|| count(true), &asked).is_err());
        assert_eq!(waited.take(), COPY_RETRIES);
        assert!(place(before, &|| count(false), &asked).is_err());
        assert_eq!(waited.take(), 1);
        assert!(place(before - 1, &|| count(true), &asked).is_err());
        assert_eq!(waited.take(), 0);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(clipboard_sequence(), before);

        // The other program is done after a while. `current` is asked once.
        let release = || {
            if waited.get() == 2 {
                assert!(rival.take().unwrap().close(), "closed under the other program");
            }
            count(true)
        };
        assert_eq!(place(before, &release, &asked), Ok(clipboard_sequence()));
        assert_eq!((waited.get(), asked.load(Ordering::SeqCst)), (3, 1));
        assert_ne!(clipboard_sequence(), before);
    }

    #[test]
    fn a_copy_that_another_program_is_reading_is_not_lost() {
        run_in_child("desktop::windows::busy_clipboard_station_tests::child");
    }

    #[test]
    #[ignore = "started by a_copy_that_another_program_is_reading_is_not_lost"]
    fn child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let desktop = enter_private_station();
        write_while_busy(desktop);
        let window = ReaderWindow::new();
        let hwnd = window.handle();
        assert!(!hwnd.is_null());
        CLIPBOARD_TX.get_or_init(|| Notices::new(8));
        let mut texts = CLIPBOARD_SAMPLES_TX.get_or_init(|| broadcast::channel(8).0).subscribe();
        let mut files = CLIPBOARD_FILES_TX.get_or_init(|| broadcast::channel(8).0).subscribe();
        let changed = || unsafe { clipboard_wnd_proc(hwnd, WM_CLIPBOARDUPDATE, 0, 0) };
        // The listener's message loop.
        let run = |ms: u64| unsafe {
            let end = Instant::now() + Duration::from_millis(ms);
            let mut msg: MSG = std::mem::zeroed();
            while Instant::now() < end {
                while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
                    clipboard_wnd_proc(hwnd, msg.message, msg.wParam, msg.lParam);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        set_win32_clipboard_text("text").unwrap();
        let rival = Rival::open(desktop);
        changed();
        run(50);
        assert!(texts.try_recv().is_err());
        assert!(rival.close(), "closed under the other program");
        run(200);
        let sample = texts.try_recv().expect("copy lost");
        assert_eq!((&*sample.text, sample.selection), ("text", clipboard_sequence()));
        assert!(texts.try_recv().is_err());

        let paths = [PathBuf::from(r"C:\DeskPane\test.txt")];
        set_win32_clipboard_files(&paths).unwrap();
        let rival = Rival::open(desktop);
        changed();
        assert!(files.try_recv().is_err());
        assert!(rival.close(), "closed under the other program");
        run(200);
        assert_eq!(files.try_recv().expect("files lost"), paths);
        assert!(files.try_recv().is_err());

        // Images are read by a worker, which waits for a moment on its own.
        let image = ClipboardImage::new(1, 1, vec![9, 9, 9, 255]).unwrap();
        let image = EncodedImage::encode(&image).unwrap();
        let dib = clipboard_image_win32::dibv5_for(&image).unwrap();
        let sequence =
            write_win32_clipboard_image(image.png(), &dib, clipboard_sequence(), &|| true).unwrap();
        let rival = Rival::open(desktop);
        assert!(read_win32_clipboard_image().is_err());
        assert!(Selection::new(sequence).unwrap().read_image(|| true).is_none());
        assert!(rival.close(), "closed under the other program");
        assert!(Selection::new(sequence).unwrap().read_image(|| true).is_some());
        // Nothing announces the image again, so they wait as long as for text.
        for relayed in [false, true] {
            let rival = Rival::open(desktop);
            let closing = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                rival.close()
            });
            let found = if relayed {
                Selection::new(sequence).unwrap().read_image(|| true).is_some()
            } else {
                read_copied_image().is_ok_and(|image| image.is_some())
            };
            assert!(found, "image lost, relayed: {relayed}");
            assert!(closing.join().unwrap(), "closed under the other program");
        }

        // A program that never lets go is not asked for ever.
        set_win32_clipboard_text("held").unwrap();
        let rival = Rival::open(desktop);
        changed();
        run(1500);
        assert_eq!(COPY_RETRIES_LEFT.load(Ordering::SeqCst), 0);
        assert!(rival.close());
        run(50);
        assert!(texts.try_recv().is_err());
        assert!(files.try_recv().is_err());
    }
}
