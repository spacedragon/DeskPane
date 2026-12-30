//! Native Windows implementation of `RemoteAppBackend`:
//! - Authorized Start Menu + inbox application catalog (strictly local `.exe` targets, no arbitrary commands)
//! - Safe non-elevated application launching (interactive user session only; never as SYSTEM)
//! - Top-level independent main window enumeration, DPI/bounds, elevation & display affinity checks
//! - Owned menu/dialog tracking, occlusion hit-test, focus/restore, resize/move, and graceful `WM_CLOSE`.

#![cfg(windows)]

use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use deskpane_protocol::{
    RemoteAppEntry, RemoteWindowInfo, RemoteWindowRect, REMOTE_APP_MAX_CATALOG_ENTRIES,
    REMOTE_APP_MAX_WINDOWS,
};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    CloseHandle, BOOL, FILETIME, HANDLE, HWND, LPARAM, MAX_PATH, POINT, RECT,
};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, CreateProcessW, GetCurrentProcessId, GetProcessTimes, OpenProcess,
    OpenProcessToken, QueryFullProcessImageNameW, CREATE_UNICODE_ENVIRONMENT,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindow,
    GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
    SetForegroundWindow, SetWindowPos, ShowWindow, WindowFromPoint, GA_ROOT, GA_ROOTOWNER,
    GWL_EXSTYLE, GWL_STYLE, GW_OWNER, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SW_RESTORE, WM_CLOSE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::backend::{window_node_to_info, LaunchError, RemoteAppBackend, WindowInspection};
use super::ownership::{
    belongs_to_window_tree_with_foreground, evaluate_audio_isolation, foreground_belongs_to_tree,
    hit_test_window_tree_with_foreground, independent_main_windows, is_independent_main_window,
    is_valid_main_window_identity, owned_popups_for_with_foreground, HitTestOutcome, WindowNode,
};

const WDA_NONE: u32 = 0;
const HIGH_INTEGRITY_RID: u32 = 0x3000;
const LAUNCH_WINDOW_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
struct CatalogTarget {
    entry: RemoteAppEntry,
    exe_path: PathBuf,
    args: Option<String>,
    working_dir: Option<PathBuf>,
    exe_name_lower: String,
}

pub struct WindowsRemoteAppBackend {
    service_mode: bool,
    catalog_cache: Mutex<HashMap<String, CatalogTarget>>,
}

impl WindowsRemoteAppBackend {
    pub fn new(service_mode: bool) -> Self {
        Self {
            service_mode,
            catalog_cache: Mutex::new(HashMap::new()),
        }
    }

    fn refresh_catalog(&self) -> Vec<CatalogTarget> {
        let targets = discover_authorized_apps();
        let mut cache = self.catalog_cache.lock().unwrap();
        cache.clear();
        for item in &targets {
            cache.insert(item.entry.app_id.clone(), item.clone());
        }
        targets
    }

    fn lookup_catalog_app_id(&self, exe_name_lower: &str) -> Option<String> {
        let cache = self.catalog_cache.lock().unwrap();
        cache
            .values()
            .find(|c| c.exe_name_lower == exe_name_lower)
            .map(|c| c.entry.app_id.clone())
    }
}

impl RemoteAppBackend for WindowsRemoteAppBackend {
    fn supported(&self) -> bool {
        true
    }

    fn process_audio_supported(&self) -> bool {
        !self.service_mode && windows_supports_process_loopback()
    }

    fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
        let targets = self.refresh_catalog();
        Ok(targets.into_iter().map(|t| t.entry).collect())
    }

    fn list_windows(&self) -> Result<Vec<RemoteWindowInfo>, String> {
        if self.catalog_cache.lock().unwrap().is_empty() {
            let _ = self.refresh_catalog();
        }
        let self_pid = unsafe { GetCurrentProcessId() };
        let fg_hwnd = unsafe { GetForegroundWindow() } as usize as u64;
        let fg = (fg_hwnd != 0).then_some(fg_hwnd);
        let nodes = snapshot_windows();
        let mains = independent_main_windows(&nodes, self_pid);
        let mut out = Vec::with_capacity(mains.len());
        for node in mains {
            let window_id = make_window_id(node.hwnd, node.pid);
            let app_id = query_process_exe_name(node.pid)
                .and_then(|exe| self.lookup_catalog_app_id(&exe.to_ascii_lowercase()));
            let popups = owned_popups_for_with_foreground(node, &nodes, self_pid, fg);
            out.push(window_node_to_info(node, window_id, app_id, &popups));
            if out.len() >= REMOTE_APP_MAX_WINDOWS {
                break;
            }
        }
        Ok(out)
    }

    fn launch_app(&self, app_id: &str) -> Result<RemoteWindowInfo, LaunchError> {
        let target = {
            let mut cache = self.catalog_cache.lock().unwrap();
            if !cache.contains_key(app_id) {
                drop(cache);
                let _ = self.refresh_catalog();
                cache = self.catalog_cache.lock().unwrap();
            }
            cache.get(app_id).cloned()
        }
        .ok_or_else(|| LaunchError::NotFound("deskpane:app_not_found".into()))?;

        if !target.entry.launchable || !is_safe_exe_target(&target.exe_path) {
            return Err(LaunchError::Restricted("deskpane:app_launch_failed".into()));
        }

        let self_pid = unsafe { GetCurrentProcessId() };
        let existing_hwnds: HashSet<u64> = independent_main_windows(&snapshot_windows(), self_pid)
            .into_iter()
            .map(|n| n.hwnd)
            .collect();

        let spawned_pid = spawn_authorized_target(&target, self.service_mode)?;

        // Wait bounded time for the launched application to present an independent attachable main window.
        let deadline = Instant::now() + LAUNCH_WINDOW_TIMEOUT;
        while Instant::now() < deadline {
            let nodes = snapshot_windows();
            let mains = independent_main_windows(&nodes, self_pid);
            // Prefer a newly appeared main window from the exact spawned PID first,
            // then a newly appeared main window from the same executable (single-instance apps).
            let candidate = mains
                .iter()
                .find(|n| !existing_hwnds.contains(&n.hwnd) && n.pid == spawned_pid)
                .or_else(|| {
                    mains.iter().find(|n| {
                        !existing_hwnds.contains(&n.hwnd)
                            && query_process_exe_name(n.pid)
                                .is_some_and(|e| e.eq_ignore_ascii_case(&target.exe_name_lower))
                    })
                });
            if let Some(node) = candidate {
                let window_id = make_window_id(node.hwnd, node.pid);
                let fg_hwnd = unsafe { GetForegroundWindow() } as usize as u64;
                let popups = owned_popups_for_with_foreground(
                    node,
                    &nodes,
                    self_pid,
                    (fg_hwnd != 0).then_some(fg_hwnd),
                );
                let info = window_node_to_info(
                    node,
                    window_id,
                    Some(target.entry.app_id.clone()),
                    &popups,
                );
                if !info.attachable {
                    return Err(LaunchError::Restricted(
                        info.unavailable_reason
                            .unwrap_or_else(|| "deskpane:app_window_protected".into()),
                    ));
                }
                return Ok(info);
            }
            std::thread::sleep(Duration::from_millis(120));
        }

        Err(LaunchError::Timeout("deskpane:app_launch_timeout".into()))
    }

    fn inspect_window(&self, window_id: &str) -> Option<WindowInspection> {
        let (hwnd, expected_pid, expected_ctime) = parse_window_id(window_id)?;
        let raw_hwnd = hwnd as usize as HWND;
        unsafe {
            if IsWindow(raw_hwnd) == 0 {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(raw_hwnd, &mut pid);
            if pid != expected_pid {
                return None;
            }
            if process_creation_time(pid) != expected_ctime {
                return None;
            }
        }

        let self_pid = unsafe { GetCurrentProcessId() };
        let fg_hwnd = unsafe { GetForegroundWindow() } as usize as u64;
        let fg = (fg_hwnd != 0).then_some(fg_hwnd);
        let nodes = snapshot_windows();
        let direct_node;
        let node = match nodes.iter().find(|n| n.hwnd == hwnd && n.pid == expected_pid) {
            Some(found) => found,
            None => {
                // The HWND is still alive (`IsWindow` + PID + creation time verified above),
                // so it is temporarily hidden or cloaked rather than closed.
                direct_node = snapshot_single_hwnd(raw_hwnd, expected_pid)?;
                &direct_node
            }
        };
        // Reject structural non-main windows (e.g. owned #32770 dialogs), while allowing
        // temporarily hidden, cloaked, or untitled live main windows to report Unavailable.
        if !is_valid_main_window_identity(node, self_pid) {
            return None;
        }
        let popups = owned_popups_for_with_foreground(node, &nodes, self_pid, fg);
        let app_id = query_process_exe_name(node.pid)
            .and_then(|exe| self.lookup_catalog_app_id(&exe.to_ascii_lowercase()));
        let info = window_node_to_info(node, window_id.to_string(), app_id, &popups);
        let audio_isolation = evaluate_audio_isolation(
            node,
            &nodes,
            self_pid,
            self.service_mode,
            self.process_audio_supported(),
        );
        let foreground_in_tree = foreground_belongs_to_tree(node, fg_hwnd, &nodes, self_pid);

        Some(WindowInspection {
            info,
            audio_isolation,
            foreground_in_tree,
            alive: true,
        })
    }

    fn hit_test(&self, window_id: &str, desktop_x: i32, desktop_y: i32) -> HitTestOutcome {
        let Some((hwnd, expected_pid, expected_ctime)) = parse_window_id(window_id) else {
            return HitTestOutcome::OutsideWindowTree;
        };
        if process_creation_time(expected_pid) != expected_ctime {
            return HitTestOutcome::OutsideWindowTree;
        }
        let self_pid = unsafe { GetCurrentProcessId() };
        let fg_hwnd = unsafe { GetForegroundWindow() } as usize as u64;
        let fg = (fg_hwnd != 0).then_some(fg_hwnd);
        let nodes = snapshot_windows();
        let Some(main) = nodes.iter().find(|n| n.hwnd == hwnd && n.pid == expected_pid) else {
            return HitTestOutcome::OutsideWindowTree;
        };
        if !is_independent_main_window(main, self_pid) {
            return HitTestOutcome::OutsideWindowTree;
        }

        // First verify via z-ordered window tree snapshot.
        let tree_result =
            hit_test_window_tree_with_foreground(main, desktop_x, desktop_y, &nodes, self_pid, fg);
        if !matches!(tree_result, HitTestOutcome::Allowed { .. }) {
            return tree_result;
        }

        // Cross-check with live Win32 WindowFromPoint -> GA_ROOT so no transient overlay steals clicks.
        let top_hwnd = unsafe {
            let hit = WindowFromPoint(POINT {
                x: desktop_x,
                y: desktop_y,
            });
            if hit.is_null() {
                0u64
            } else {
                let root = GetAncestor(hit, GA_ROOT);
                (if root.is_null() { hit } else { root }) as usize as u64
            }
        };
        if top_hwnd == 0 {
            return HitTestOutcome::OutsideWindowTree;
        }
        if top_hwnd == main.hwnd {
            return HitTestOutcome::Allowed { hit_hwnd: top_hwnd };
        }
        if let Some(hit_node) = nodes.iter().find(|n| n.hwnd == top_hwnd) {
            if belongs_to_window_tree_with_foreground(main, hit_node, &nodes, self_pid, fg) {
                return HitTestOutcome::Allowed { hit_hwnd: top_hwnd };
            }
        }
        HitTestOutcome::Occluded {
            occluding_hwnd: top_hwnd,
        }
    }

    fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
        let (hwnd, expected_pid, expected_ctime) =
            parse_window_id(window_id).ok_or_else(|| "deskpane:app_not_found".to_string())?;
        verify_live_hwnd(hwnd, expected_pid, expected_ctime)?;
        let raw_hwnd = hwnd as usize as HWND;
        unsafe {
            if restore && IsIconic(raw_hwnd) != 0 {
                ShowWindow(raw_hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(raw_hwnd);
        }
        Ok(())
    }

    fn resize_window(
        &self,
        window_id: &str,
        width: u32,
        height: u32,
    ) -> Result<RemoteWindowInfo, String> {
        let (hwnd, expected_pid, expected_ctime) =
            parse_window_id(window_id).ok_or_else(|| "deskpane:app_not_found".to_string())?;
        verify_live_hwnd(hwnd, expected_pid, expected_ctime)?;
        let raw_hwnd = hwnd as usize as HWND;
        unsafe {
            if IsIconic(raw_hwnd) != 0 {
                ShowWindow(raw_hwnd, SW_RESTORE);
            }
            let ok = SetWindowPos(
                raw_hwnd,
                null_mut(),
                0,
                0,
                width as i32,
                height as i32,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if ok == 0 {
                return Err("SetWindowPos(resize) failed".into());
            }
        }
        self.inspect_window(window_id)
            .map(|i| i.info)
            .ok_or_else(|| "deskpane:app_window_closed".into())
    }

    fn move_window(&self, window_id: &str, x: i32, y: i32) -> Result<RemoteWindowInfo, String> {
        let (hwnd, expected_pid, expected_ctime) =
            parse_window_id(window_id).ok_or_else(|| "deskpane:app_not_found".to_string())?;
        verify_live_hwnd(hwnd, expected_pid, expected_ctime)?;
        let raw_hwnd = hwnd as usize as HWND;
        unsafe {
            let ok = SetWindowPos(
                raw_hwnd,
                null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if ok == 0 {
                return Err("SetWindowPos(move) failed".into());
            }
        }
        self.inspect_window(window_id)
            .map(|i| i.info)
            .ok_or_else(|| "deskpane:app_window_closed".into())
    }

    fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
        let (hwnd, expected_pid, expected_ctime) =
            parse_window_id(window_id).ok_or_else(|| "deskpane:app_not_found".to_string())?;
        verify_live_hwnd(hwnd, expected_pid, expected_ctime)?;
        let raw_hwnd = hwnd as usize as HWND;
        // Graceful WM_CLOSE only — never TerminateProcess so save prompts stay visible.
        let ok = unsafe { PostMessageW(raw_hwnd, WM_CLOSE, 0, 0) };
        if ok == 0 {
            return Err("PostMessageW(WM_CLOSE) failed".into());
        }
        // Briefly observe if the window closed immediately without prompting.
        std::thread::sleep(Duration::from_millis(150));
        let closed = unsafe { IsWindow(raw_hwnd) == 0 };
        Ok(closed)
    }
}

fn verify_live_hwnd(hwnd: u64, expected_pid: u32, expected_ctime: u64) -> Result<(), String> {
    let raw_hwnd = hwnd as usize as HWND;
    unsafe {
        if IsWindow(raw_hwnd) == 0 {
            return Err("deskpane:app_window_closed".into());
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(raw_hwnd, &mut pid);
        if pid != expected_pid || process_creation_time(pid) != expected_ctime {
            return Err("deskpane:app_window_closed".into());
        }
    }
    Ok(())
}

fn make_window_id(hwnd: u64, pid: u32) -> String {
    let ctime = process_creation_time(pid);
    format!("win:{hwnd:016x}:{pid}:{ctime:x}")
}

fn parse_window_id(window_id: &str) -> Option<(u64, u32, u64)> {
    let rest = window_id.strip_prefix("win:")?;
    let mut parts = rest.split(':');
    let hwnd = u64::from_str_radix(parts.next()?, 16).ok()?;
    let pid = parts.next()?.parse::<u32>().ok()?;
    let ctime = u64::from_str_radix(parts.next()?, 16).ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((hwnd, pid, ctime))
}

fn process_creation_time(pid: u32) -> u64 {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return 0;
        }
        let mut create = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = create;
        let mut kernel = create;
        let mut user = create;
        let ok = GetProcessTimes(handle, &mut create, &mut exit, &mut kernel, &mut user);
        CloseHandle(handle);
        if ok == 0 {
            return 0;
        }
        ((create.dwHighDateTime as u64) << 32) | (create.dwLowDateTime as u64)
    }
}

fn query_process_exe_path(pid: u32) -> Option<PathBuf> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
    }
}

fn query_process_exe_name(pid: u32) -> Option<String> {
    query_process_exe_path(pid)?
        .file_name()?
        .to_str()
        .map(ToString::to_string)
}

fn is_process_elevated(pid: u32) -> bool {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            // Access denied on OpenProcess usually means higher privilege / PPL process.
            return true;
        }
        let mut token: HANDLE = null_mut();
        let ok = OpenProcessToken(handle, TOKEN_QUERY, &mut token);
        CloseHandle(handle);
        if ok == 0 || token.is_null() {
            return true;
        }
        let mut elevation: u32 = 0;
        let mut ret_len: u32 = 0;
        let elev_ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
            &mut ret_len,
        );
        let mut high_integrity = false;
        let mut il_len = 0u32;
        GetTokenInformation(token, TokenIntegrityLevel, null_mut(), 0, &mut il_len);
        if il_len > 0 {
            let mut buf = vec![0u8; il_len as usize];
            if GetTokenInformation(
                token,
                TokenIntegrityLevel,
                buf.as_mut_ptr().cast(),
                il_len,
                &mut il_len,
            ) != 0
            {
                let label = &*(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
                if !label.Label.Sid.is_null() {
                    let count = *windows_sys::Win32::Security::GetSidSubAuthorityCount(
                        label.Label.Sid,
                    );
                    if count > 0 {
                        let rid = *windows_sys::Win32::Security::GetSidSubAuthority(
                            label.Label.Sid,
                            u32::from(count - 1),
                        );
                        high_integrity = rid >= HIGH_INTEGRITY_RID;
                    }
                }
            }
        }
        CloseHandle(token);
        (elev_ok != 0 && elevation != 0) || high_integrity
    }
}

fn snapshot_single_hwnd(hwnd: HWND, expected_pid: u32) -> Option<WindowNode> {
    unsafe {
        if IsWindow(hwnd) == 0 {
            return None;
        }
        let mut pid: u32 = 0;
        let thread_id = GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid != expected_pid {
            return None;
        }
        let is_visible = IsWindowVisible(hwnd) != 0;
        let is_minimized = IsIconic(hwnd) != 0;
        let mut cloaked: u32 = 0;
        let is_cloaked = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ) == 0
            && cloaked != 0;

        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        ) == 0
            || GetWindowRect(hwnd, &mut rect) != 0;

        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        let class_name = if class_len > 0 {
            String::from_utf16_lossy(&class_buf[..class_len as usize])
        } else {
            String::new()
        };

        let title_len = GetWindowTextLengthW(hwnd);
        let title = if title_len > 0 {
            let mut title_buf = vec![0u16; (title_len as usize) + 1];
            let read = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
            String::from_utf16_lossy(&title_buf[..read.max(0) as usize])
        } else {
            String::new()
        };

        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let owner_hwnd = GetWindow(hwnd, GW_OWNER) as usize as u64;
        let root_owner_hwnd = GetAncestor(hwnd, GA_ROOTOWNER) as usize as u64;

        let mut affinity: u32 = WDA_NONE;
        let is_protected = GetWindowDisplayAffinity(hwnd, &mut affinity) != 0 && affinity != WDA_NONE;
        let dpi = GetDpiForWindow(hwnd);
        let dpi_scale = if dpi > 0 { f64::from(dpi) / 96.0 } else { 1.0 };

        let app_name = query_process_exe_path(pid)
            .and_then(|p| p.file_stem().and_then(|s| s.to_str()).map(ToString::to_string))
            .unwrap_or_else(|| class_name.clone());
        let is_elevated = is_process_elevated(pid);

        Some(WindowNode {
            hwnd: hwnd as usize as u64,
            pid,
            thread_id,
            owner_hwnd,
            root_owner_hwnd,
            class_name,
            is_popup: (style & WS_POPUP) != 0,
            is_tool_window: (ex_style & WS_EX_TOOLWINDOW) != 0,
            is_app_window: (ex_style & WS_EX_APPWINDOW) != 0,
            is_visible,
            is_minimized,
            is_cloaked,
            is_elevated,
            is_protected,
            rect: RemoteWindowRect {
                x: rect.left,
                y: rect.top,
                width: (rect.right - rect.left).max(0) as u32,
                height: (rect.bottom - rect.top).max(0) as u32,
            },
            title,
            app_name,
            dpi_scale,
        })
    }
}

fn snapshot_windows() -> Vec<WindowNode> {
    let mut nodes: Vec<WindowNode> = Vec::new();
    let ptr = (&mut nodes as *mut Vec<WindowNode>) as LPARAM;

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out = &mut *(lparam as *mut Vec<WindowNode>);
        let is_visible = IsWindowVisible(hwnd) != 0;
        let is_minimized = IsIconic(hwnd) != 0;
        let mut cloaked: u32 = 0;
        let is_cloaked = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ) == 0
            && cloaked != 0;

        let mut pid: u32 = 0;
        let thread_id = GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return 1;
        }

        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let owner_hwnd = GetWindow(hwnd, GW_OWNER) as usize as u64;
        let is_tool_window = (ex_style & WS_EX_TOOLWINDOW) != 0;
        let is_app_window = (ex_style & WS_EX_APPWINDOW) != 0;

        // For hidden or cloaked windows, skip non-structural background helper HWNDs
        // early while keeping top-level application windows so process audio isolation
        // detects sibling windows that are temporarily hidden or on another desktop.
        if (!is_visible || is_cloaked)
            && (owner_hwnd != 0 || (is_tool_window && !is_app_window))
        {
            return 1;
        }

        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let has_rect = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        ) == 0
            || GetWindowRect(hwnd, &mut rect) != 0;
        if !has_rect {
            return 1;
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if (!is_visible || is_cloaked) && !is_minimized && (width < 32 || height < 32) {
            return 1;
        }

        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        let class_name = if class_len > 0 {
            String::from_utf16_lossy(&class_buf[..class_len as usize])
        } else {
            String::new()
        };

        let title_len = GetWindowTextLengthW(hwnd);
        let title = if title_len > 0 {
            let mut title_buf = vec![0u16; (title_len as usize) + 1];
            let read = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
            String::from_utf16_lossy(&title_buf[..read.max(0) as usize])
        } else {
            String::new()
        };

        let root_owner_hwnd = GetAncestor(hwnd, GA_ROOTOWNER) as usize as u64;

        let mut affinity: u32 = WDA_NONE;
        let is_protected = GetWindowDisplayAffinity(hwnd, &mut affinity) != 0 && affinity != WDA_NONE;
        let dpi = GetDpiForWindow(hwnd);
        let dpi_scale = if dpi > 0 { f64::from(dpi) / 96.0 } else { 1.0 };

        let app_name = query_process_exe_path(pid)
            .and_then(|p| p.file_stem().and_then(|s| s.to_str()).map(ToString::to_string))
            .unwrap_or_else(|| class_name.clone());
        let is_elevated = is_process_elevated(pid);

        out.push(WindowNode {
            hwnd: hwnd as usize as u64,
            pid,
            thread_id,
            owner_hwnd,
            root_owner_hwnd,
            class_name,
            is_popup: (style & WS_POPUP) != 0,
            is_tool_window,
            is_app_window,
            is_visible,
            is_minimized,
            is_cloaked,
            is_elevated,
            is_protected,
            rect: RemoteWindowRect {
                x: rect.left,
                y: rect.top,
                width,
                height,
            },
            title,
            app_name,
            dpi_scale,
        });
        1
    }

    unsafe {
        let _ = EnumWindows(Some(enum_proc), ptr);
    }
    nodes
}

fn windows_supports_process_loopback() -> bool {
    // WASAPI Process Loopback requires Windows 10 build 20348+ / Windows 11.
    // Query via RtlGetVersion (natively accurate without manifest skew).
    #[repr(C)]
    struct OsVersionInfoExW {
        os_version_info_size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform_id: u32,
        csd_version: [u16; 128],
        service_pack_major: u16,
        service_pack_minor: u16,
        suite_mask: u16,
        product_type: u8,
        reserved: u8,
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfoExW) -> i32;
    }
    let mut info = OsVersionInfoExW {
        os_version_info_size: std::mem::size_of::<OsVersionInfoExW>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform_id: 0,
        csd_version: [0; 128],
        service_pack_major: 0,
        service_pack_minor: 0,
        suite_mask: 0,
        product_type: 0,
        reserved: 0,
    };
    unsafe { RtlGetVersion(&mut info) == 0 && (info.major > 10 || (info.major == 10 && info.build >= 20348)) }
}

fn is_safe_exe_target(path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    let raw = path.to_string_lossy();
    if raw.starts_with("\\\\") {
        // Reject UNC network paths.
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

fn is_disallowed_catalog_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("uninstall")
        || lower.contains("uninst")
        || lower.contains("setup")
        || lower.contains("installer")
        || lower.contains("update")
        || lower.contains("readme")
        || lower.contains("help")
        || lower.contains("deskpane")
}

fn compute_app_id(exe_path: &Path, args: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(exe_path.to_string_lossy().to_ascii_lowercase().as_bytes());
    if let Some(a) = args {
        hasher.update(b"\0");
        hasher.update(a.trim().as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(20);
    hex.push_str("app:");
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn discover_authorized_apps() -> Vec<CatalogTarget> {
    let mut seen_ids = HashSet::new();
    let mut out = Vec::new();

    // 1. Safe Windows inbox accessories that always exist in System32.
    let windir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let sys32 = windir.join("System32");
    for (name, exe, category) in [
        ("Notepad", "notepad.exe", "Accessories"),
        ("Paint", "mspaint.exe", "Accessories"),
        ("Calculator", "calc.exe", "Accessories"),
    ] {
        let path = sys32.join(exe);
        if is_safe_exe_target(&path) {
            let app_id = compute_app_id(&path, None);
            if seen_ids.insert(app_id.clone()) {
                out.push(CatalogTarget {
                    entry: RemoteAppEntry {
                        app_id,
                        name: name.into(),
                        publisher: Some("Microsoft".into()),
                        category: Some(category.into()),
                        launchable: true,
                    },
                    exe_path: path,
                    args: None,
                    working_dir: None,
                    exe_name_lower: exe.to_ascii_lowercase(),
                });
            }
        }
    }

    // 2. Installed Start Menu applications via .lnk shortcuts (resolved safely via COM IShellLinkW).
    let mut roots = Vec::new();
    if let Some(pd) = std::env::var_os("ProgramData") {
        roots.push(
            PathBuf::from(pd)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    if let Some(ad) = std::env::var_os("APPDATA") {
        roots.push(
            PathBuf::from(ad)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }

    for root in roots {
        if out.len() >= REMOTE_APP_MAX_CATALOG_ENTRIES {
            break;
        }
        scan_start_menu_dir(&root, 0, &mut seen_ids, &mut out);
    }

    out.sort_by_key(|a| a.entry.name.to_lowercase());
    out.truncate(REMOTE_APP_MAX_CATALOG_ENTRIES);
    out
}

fn scan_start_menu_dir(
    dir: &Path,
    depth: usize,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<CatalogTarget>,
) {
    if depth > 3 || out.len() >= REMOTE_APP_MAX_CATALOG_ENTRIES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= REMOTE_APP_MAX_CATALOG_ENTRIES {
            break;
        }
        let path = entry.path();
        if path.is_dir() {
            scan_start_menu_dir(&path, depth + 1, seen_ids, out);
            continue;
        }
        if !path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            continue;
        }
        let Some(display_name) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if is_disallowed_catalog_name(display_name) {
            continue;
        }
        if let Some((exe_path, args, working_dir)) = resolve_lnk_shortcut(&path) {
            if !is_safe_exe_target(&exe_path) {
                continue;
            }
            let Some(exe_name) = exe_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let exe_lower = exe_name.to_ascii_lowercase();
            // Reject shells/interpreters from auto-discovered Start Menu shortcuts.
            if matches!(
                exe_lower.as_str(),
                "cmd.exe" | "powershell.exe" | "pwsh.exe" | "wscript.exe" | "cscript.exe" | "mshta.exe" | "rundll32.exe"
            ) {
                continue;
            }
            let app_id = compute_app_id(&exe_path, args.as_deref());
            if seen_ids.insert(app_id.clone()) {
                let category = dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.eq_ignore_ascii_case("Programs"))
                    .map(ToString::to_string);
                out.push(CatalogTarget {
                    entry: RemoteAppEntry {
                        app_id,
                        name: display_name.to_string(),
                        publisher: None,
                        category,
                        launchable: true,
                    },
                    exe_path,
                    args,
                    working_dir,
                    exe_name_lower: exe_lower,
                });
            }
        }
    }
}

/// Resolves a local `.lnk` shortcut target using COM `IShellLinkW` + `IPersistFile`.
fn resolve_lnk_shortcut(lnk_path: &Path) -> Option<(PathBuf, Option<String>, Option<PathBuf>)> {
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED, STGM,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let res = (|| -> Option<(PathBuf, Option<String>, Option<PathBuf>)> {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
            let persist: IPersistFile = link.cast().ok()?;
            let wide_lnk = wide(lnk_path);
            persist
                .Load(PCWSTR(wide_lnk.as_ptr()), STGM(0))
                .ok()?;

            let mut target_buf = [0u16; MAX_PATH as usize];
            link.GetPath(&mut target_buf, null_mut(), 0).ok()?;
            let target_len = target_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(target_buf.len());
            if target_len == 0 {
                return None;
            }
            let exe_path = PathBuf::from(OsString::from_wide(&target_buf[..target_len]));

            let mut args_buf = [0u16; 512];
            let args = link.GetArguments(&mut args_buf).ok().and_then(|()| {
                let len = args_buf.iter().position(|&c| c == 0).unwrap_or(0);
                let s = String::from_utf16_lossy(&args_buf[..len]).trim().to_string();
                (!s.is_empty()).then_some(s)
            });

            let mut dir_buf = [0u16; MAX_PATH as usize];
            let working_dir = link.GetWorkingDirectory(&mut dir_buf).ok().and_then(|()| {
                let len = dir_buf.iter().position(|&c| c == 0).unwrap_or(0);
                let p = PathBuf::from(OsString::from_wide(&dir_buf[..len]));
                p.is_dir().then_some(p)
            });

            Some((exe_path, args, working_dir))
        })();
        if com_ok {
            CoUninitialize();
        }
        res
    }
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

fn spawn_authorized_target(target: &CatalogTarget, service_mode: bool) -> Result<u32, LaunchError> {
    let app_wide = wide(&target.exe_path);
    let mut cmd_line = format!("\"{}\"", target.exe_path.to_string_lossy());
    if let Some(args) = &target.args {
        cmd_line.push(' ');
        cmd_line.push_str(args);
    }
    let mut cmd_wide = wide(&cmd_line);
    let work_wide = target.working_dir.as_ref().map(wide);
    let work_ptr = work_wide.as_ref().map_or(null(), |w| w.as_ptr());

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    if service_mode {
        // Never launch applications as SYSTEM. Require an active interactive ordinary console user.
        unsafe {
            let console = WTSGetActiveConsoleSessionId();
            if console == 0 || console == u32::MAX {
                return Err(LaunchError::Restricted(
                    "deskpane:app_service_user_required".into(),
                ));
            }
            let mut user_token: HANDLE = null_mut();
            if WTSQueryUserToken(console, &mut user_token) == 0 || user_token.is_null() {
                return Err(LaunchError::Restricted(
                    "deskpane:app_service_user_required".into(),
                ));
            }
            let mut env: *mut c_void = null_mut();
            let has_env = CreateEnvironmentBlock(&mut env, user_token, 0) != 0;
            let mut desktop = wide("winsta0\\default");
            si.lpDesktop = desktop.as_mut_ptr();
            let ok = CreateProcessAsUserW(
                user_token,
                app_wide.as_ptr(),
                cmd_wide.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_UNICODE_ENVIRONMENT,
                if has_env { env } else { null() },
                work_ptr,
                &si,
                &mut pi,
            );
            if has_env {
                let _ = DestroyEnvironmentBlock(env);
            }
            CloseHandle(user_token);
            if ok == 0 {
                return Err(LaunchError::Failed("deskpane:app_launch_failed".into()));
            }
        }
    } else {
        let ok = unsafe {
            CreateProcessW(
                app_wide.as_ptr(),
                cmd_wide.as_mut_ptr(),
                null(),
                null(),
                0,
                0,
                null(),
                work_ptr,
                &si,
                &mut pi,
            )
        };
        if ok == 0 {
            return Err(LaunchError::Failed("deskpane:app_launch_failed".into()));
        }
    }

    let pid = pi.dwProcessId;
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    Ok(pid)
}
