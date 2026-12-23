use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use deskpane_protocol::{DisplayInfo, KeyCode, MouseButton, VirtualPoint, MAX_CLIPBOARD_TEXT_BYTES};
use tokio::sync::broadcast;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, BOOL, ERROR_ACCESS_DENIED, HANDLE, HGLOBAL, HWND,
    LPARAM, LRESULT, RECT, WPARAM,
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
    SetClipboardData,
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
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW,
    GetWindowThreadProcessId, RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG,
    WM_CLIPBOARDUPDATE, WNDCLASSW,
};

use crate::elevation::{is_process_elevated, UipiWarnRateLimiter};

use super::DesktopBackend;

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const MONITORINFOF_PRIMARY: u32 = 1;
const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;
const UIPI_PROBE_INTERVAL: Duration = Duration::from_millis(500);
const UIPI_WARN_INTERVAL: Duration = Duration::from_secs(5);

// WM_CLIPBOARDUPDATE may arrive after a new grant. Each subscriber needs its
// own native baseline, including when text and file grants start separately.
struct ClipboardListeners<T>(Mutex<Vec<(u32, broadcast::Sender<T>)>>);

impl<T: Clone> ClipboardListeners<T> {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn subscribe(&self, capacity: usize, sequence: impl FnOnce() -> u32) -> broadcast::Receiver<T> {
        let (tx, rx) = broadcast::channel(capacity);
        let mut listeners = self.0.lock().unwrap();
        listeners.retain(|(_, tx)| tx.receiver_count() != 0);
        listeners.push((sequence(), tx));
        rx
    }

    fn capture(&self, seq: u32, read: impl FnOnce() -> (Option<T>, u32)) {
        if seq == 0 {
            return;
        }
        // Snapshot recipients before asking another application to render
        // data. A grant made during that read cannot inherit its result.
        let mut recipients = Vec::new();
        self.0.lock().unwrap().retain_mut(|(baseline, tx)| {
            if tx.receiver_count() == 0 {
                return false;
            }
            // Zero is unavailable. The first reliable sample only establishes
            // a baseline. Reject duplicates, old reads and ambiguous wraparound.
            if *baseline == 0 {
                *baseline = seq;
            } else if (seq.wrapping_sub(*baseline) as i32) > 0 {
                *baseline = seq;
                recipients.push(tx.clone());
            }
            true
        });
        if recipients.is_empty() {
            return;
        }
        let (value, after) = read();
        if let Some(value) = value.filter(|_| after == seq) {
            for tx in recipients {
                let _ = tx.send(value.clone());
            }
        }
    }
}

static CLIPBOARD_LISTENER: OnceLock<()> = OnceLock::new();
static CLIPBOARD_TEXT: ClipboardListeners<String> = ClipboardListeners::new();
static CLIPBOARD_FILES: ClipboardListeners<Vec<PathBuf>> = ClipboardListeners::new();
static CLIPBOARD_LISTENER_HWND: AtomicUsize = AtomicUsize::new(0);
static SELF_CLIPBOARD_WRITE_SEQ: AtomicU32 = AtomicU32::new(0);

pub struct WindowsDesktopBackend {
    managed_session: Option<u32>,
    input_failure: Mutex<Option<String>>,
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
        CLIPBOARD_LISTENER.get_or_init(spawn_clipboard_listener_thread);
        let is_elevated = is_process_elevated().unwrap_or(false);
        Self {
            managed_session: None,
            input_failure: Mutex::default(),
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
    fn clipboard_filters_self_writes(&self) -> bool {
        true
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        let mut displays: Vec<DisplayInfo> = Vec::new();
        let ptr = (&mut displays as *mut Vec<DisplayInfo>) as LPARAM;
        let ok = unsafe { EnumDisplayMonitors(null_mut(), null(), Some(enum_monitor_proc), ptr) };
        if ok == 0 {
            return Err("EnumDisplayMonitors failed".to_string());
        }
        Ok(displays)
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
        if self.managed_session.is_some() {
            return broadcast::channel(1).1;
        }
        CLIPBOARD_TEXT.subscribe(64, || unsafe { GetClipboardSequenceNumber() })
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
        Some(CLIPBOARD_FILES.subscribe(32, || unsafe { GetClipboardSequenceNumber() }))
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

/// Retries `OpenClipboard` with short backoff because other Windows apps (browsers,
/// editors, clipboard managers) frequently hold transient clipboard locks during copy.
/// Pattern shared by Chromium (`ui/base/clipboard/clipboard_win.cc`) and FreeRDP (`cliprdr`).
unsafe fn open_clipboard_with_retry(hwnd: HWND) -> bool {
    for attempt in 0..10 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(4));
        }
        if OpenClipboard(hwnd) != 0 {
            return true;
        }
    }
    false
}

unsafe fn read_open_win32_clipboard_text() -> Result<Option<String>, String> {
    if IsClipboardFormatAvailable(CF_HDROP) != 0 {
        return Ok(None);
    }
    let handle = GetClipboardData(CF_UNICODETEXT);
    if handle.is_null() {
        return Ok(None);
    }
    let units = (GlobalSize(handle) / 2).min(MAX_CLIPBOARD_TEXT_BYTES + 1);
    if units == 0 {
        return Ok(None);
    }
    let ptr = GlobalLock(handle) as *const u16;
    if ptr.is_null() {
        return Ok(None);
    }
    let words = std::slice::from_raw_parts(ptr, units);
    let end = words.iter().position(|&c| c == 0).unwrap_or(units);
    let text = String::from_utf16_lossy(&words[..end]);
    GlobalUnlock(handle);
    Ok(Some(text))
}

unsafe fn read_open_win32_clipboard_files() -> Result<Option<Vec<PathBuf>>, String> {
    use windows_sys::Win32::UI::Shell::{DragQueryFileW, HDROP};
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

fn set_win32_clipboard_text(text: &str) -> Result<(), String> {
    if text.contains('\0') {
        return Err("invalid_clipboard_text".to_string());
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * size_of::<u16>();

    unsafe {
        let owner = CLIPBOARD_LISTENER_HWND.load(Ordering::Acquire) as HWND;
        if !open_clipboard_with_retry(owner) {
            return Err("clipboard_busy".to_string());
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
                GlobalFree(hmem);
                return Err("GlobalLock failed".to_string());
            }
            copy_nonoverlapping(wide.as_ptr(), locked, wide.len());
            GlobalUnlock(hmem);

            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                GlobalFree(hmem);
                return Err("SetClipboardData failed".to_string());
            }
            SELF_CLIPBOARD_WRITE_SEQ.store(GetClipboardSequenceNumber(), Ordering::Release);
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

fn get_win32_clipboard_text() -> Result<Option<String>, String> {
    unsafe {
        if !open_clipboard_with_retry(null_mut()) {
            return Err("clipboard_busy".to_string());
        }
        let result = read_open_win32_clipboard_text();
        CloseClipboard();
        result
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
            CLIPBOARD_LISTENER_HWND.store(hwnd as usize, Ordering::Release);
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

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        let seq = GetClipboardSequenceNumber();
        if seq == 0
            || (!hwnd.is_null() && GetClipboardOwner() == hwnd)
            || seq == SELF_CLIPBOARD_WRITE_SEQ.load(Ordering::Acquire)
        {
            return 0;
        }
        if open_clipboard_with_retry(null_mut()) {
            // Opening can block, and fetching a delayed format can itself
            // change the sequence. Never attach a read to a different copy.
            if GetClipboardSequenceNumber() != seq {
                CloseClipboard();
                return 0;
            }
            if IsClipboardFormatAvailable(CF_HDROP) != 0 {
                CLIPBOARD_FILES.capture(seq, || {
                    let files = read_open_win32_clipboard_files().ok().flatten();
                    (files, GetClipboardSequenceNumber())
                });
            } else {
                CLIPBOARD_TEXT.capture(seq, || {
                    let text = read_open_win32_clipboard_text().ok().flatten();
                    (text, GetClipboardSequenceNumber())
                });
            }
            CloseClipboard();
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[repr(C)]
struct DropFilesHeader {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

fn get_win32_clipboard_files() -> Result<Option<Vec<PathBuf>>, String> {
    unsafe {
        if !open_clipboard_with_retry(null_mut()) {
            return Err("clipboard_busy".to_string());
        }
        let result = read_open_win32_clipboard_files();
        CloseClipboard();
        result
    }
}

fn set_win32_clipboard_files(paths: &[PathBuf]) -> Result<(), String> {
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
        let owner = CLIPBOARD_LISTENER_HWND.load(Ordering::Acquire) as HWND;
        if !open_clipboard_with_retry(owner) {
            return Err("clipboard_busy".to_string());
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
            SELF_CLIPBOARD_WRITE_SEQ.store(GetClipboardSequenceNumber(), Ordering::Release);
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

#[test]
fn delayed_clipboard_notifications_cannot_cross_a_grant() {
    fn check<T: Clone + std::fmt::Debug + PartialEq>(value: T) {
        let listeners = ClipboardListeners::new();
        for baseline in [10, 20] {
            let mut rx = listeners.subscribe(8, || baseline);
            // A delayed notification for an existing copy, a read started
            // before the grant, and a change during the read are all unsafe.
            for seq in [baseline, baseline - 1, 0, baseline + (1 << 31)] {
                listeners.capture(seq, || panic!("unexpected read of old or ambiguous content"));
            }
            listeners.capture(baseline + 1, || (Some(value.clone()), baseline + 2));
            listeners.capture(baseline + 2, || (Some(value.clone()), 0));
            assert!(matches!(
                rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));

            // A genuine new copy is allowed, but only for existing recipients.
            let mut late = None;
            listeners.capture(baseline + 3, || {
                late = Some(listeners.subscribe(8, || baseline + 3));
                (Some(value.clone()), baseline + 3)
            });
            assert_eq!(rx.try_recv().unwrap(), value);
            assert!(late.unwrap().try_recv().is_err());
            listeners.capture(baseline + 3, || panic!("duplicate notification"));
        }
    }
    check("synthetic".to_string());
    check(vec![PathBuf::from("synthetic.txt")]);
}

#[test]
fn unavailable_clipboard_sequence_needs_a_baseline_before_sharing() {
    let listeners = ClipboardListeners::new();
    let mut rx = listeners.subscribe(8, || 0);
    listeners.capture(0, || panic!("unavailable"));
    listeners.capture(u32::MAX, || panic!("baseline"));
    listeners.capture(1, || (Some("after wrap"), 1));
    assert_eq!(rx.try_recv().unwrap(), "after wrap");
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
