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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_protocol::{
    RemoteAppEntry, RemoteWindowInfo, RemoteWindowRect, REMOTE_APP_MAX_CATALOG_ENTRIES,
    REMOTE_APP_MAX_WINDOWS,
};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, ERROR_ELEVATION_REQUIRED, FILETIME, HANDLE, HWND, LPARAM,
    MAX_PATH, POINT, RECT,
};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetMonitorInfoW,
    MonitorFromPoint, MonitorFromWindow, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HDC, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::Threading::{
    AttachThreadInput, CreateProcessAsUserW, CreateProcessW, GetCurrentProcessId,
    GetCurrentThreadId, GetProcessTimes, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    CREATE_UNICODE_ENVIRONMENT, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_INFORMATION,
    STARTUPINFOW,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, FindWindowExW, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetWindow, GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    PostMessageW, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, ShowWindowAsync,
    WindowFromPoint, GA_ROOT, GA_ROOTOWNER, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, HWND_NOTOPMOST,
    HWND_TOPMOST, SMTO_ABORTIFHUNG, SMTO_BLOCK, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE, WM_CLOSE, WM_NULL, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP, PW_RENDERFULLCONTENT,
};

use super::backend::{
    window_node_to_info, LaunchError, LaunchWindowStability, RemoteAppBackend, WindowInspection,
};
use super::geometry::{
    compute_compensated_resize_rect, BoundsRect, PendingMoveTracker, PendingSizeCorrection,
    PerWindowGeometryRunner, ProbeBudgetTracker, ResizeContext, SubmitOutcome,
};
use super::ownership::{
    belongs_to_window_tree_with_foreground, evaluate_audio_isolation, foreground_belongs_to_tree,
    hit_test_window_tree_with_foreground, independent_main_windows, is_directly_owned_by,
    is_explicit_menu_or_dropdown, is_independent_main_window, is_valid_main_window_identity,
    owned_popups_for_with_foreground, HitTestOutcome, WindowNode,
};

const WDA_NONE: u32 = 0;
const HIGH_INTEGRITY_RID: u32 = 0x3000;
const LAUNCH_WINDOW_TIMEOUT: Duration = Duration::from_secs(8);
const FOCUS_ACTIVATION_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusDispatchOutcome {
    Completed,
    TimedOut,
    Busy,
}

type FocusJob = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
struct FocusCancelToken {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    expected_gen: u64,
}

impl FocusCancelToken {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
            || self.generation.load(std::sync::atomic::Ordering::Acquire) != self.expected_gen
    }
}

/// Single-slot bounded worker for Win32 foreground activation so a window that
/// stalls *after* the responsiveness probe can neither stall `handoff_mu` nor
/// leak unbounded activation threads. Timed-out or invalidated jobs are cancelled
/// so they cannot take focus after control changes hands.
struct BoundedFocusRunner {
    busy: Arc<std::sync::atomic::AtomicBool>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    tx: Mutex<Option<std::sync::mpsc::Sender<FocusJob>>>,
}

impl BoundedFocusRunner {
    fn new() -> Self {
        Self {
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            tx: Mutex::new(None),
        }
    }

    fn ensure_sender(&self) -> std::sync::mpsc::Sender<FocusJob> {
        let mut guard = self.tx.lock().unwrap();
        if let Some(tx) = guard.as_ref() {
            return tx.clone();
        }
        let (tx, rx) = std::sync::mpsc::channel::<FocusJob>();
        let busy = self.busy.clone();
        std::thread::Builder::new()
            .name("deskpane-focus-worker".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                    busy.store(false, std::sync::atomic::Ordering::Release);
                }
            })
            .expect("spawn focus worker");
        *guard = Some(tx.clone());
        tx
    }

    fn invalidate(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    fn run(
        &self,
        timeout: Duration,
        job: impl FnOnce(FocusCancelToken) + Send + 'static,
    ) -> FocusDispatchOutcome {
        let my_gen = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        if self
            .busy
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return FocusDispatchOutcome::Busy;
        }
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let token = FocusCancelToken {
            cancelled: cancelled.clone(),
            generation: self.generation.clone(),
            expected_gen: my_gen,
        };
        let worker_token = token.clone();
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let sender = self.ensure_sender();
        let sent = sender.send(Box::new(move || {
            if !worker_token.is_cancelled() {
                job(worker_token);
            }
            let _ = done_tx.send(());
        }));
        if sent.is_err() {
            cancelled.store(true, std::sync::atomic::Ordering::Release);
            self.busy.store(false, std::sync::atomic::Ordering::Release);
            return FocusDispatchOutcome::Busy;
        }
        match done_rx.recv_timeout(timeout) {
            Ok(()) => FocusDispatchOutcome::Completed,
            Err(_) => {
                // Cancel before releasing the caller so a late wake-up cannot steal focus
                // after control changes hands.
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                self.invalidate();
                FocusDispatchOutcome::TimedOut
            }
        }
    }
}

#[derive(Debug, Clone)]
struct CatalogTarget {
    entry: RemoteAppEntry,
    exe_path: PathBuf,
    args: Option<String>,
    working_dir: Option<PathBuf>,
    exe_name_lower: String,
}

#[derive(Default)]
struct GeometryState {
    pending_moves: PendingMoveTracker,
    pending_size_corrections: HashMap<String, PendingSizeCorrection>,
    deferred_moves: HashMap<String, (u64, i32, i32, u8)>,
    move_request_seqs: HashMap<String, u64>,
    move_completed_seqs: HashMap<String, u64>,
    resize_request_seqs: HashMap<String, u64>,
    resize_completed_seqs: HashMap<String, u64>,
    pending_submitter: HashMap<String, String>,
    move_submitters: HashMap<String, String>,
    resize_submitters: HashMap<String, String>,
    probe_budgets: ProbeBudgetTracker,
}

impl GeometryState {
    fn check_owned_probe_targets(
        &mut self,
        window_id: &str,
        submitter: Option<&str>,
    ) -> Option<(Option<u64>, Option<u64>)> {
        let mv_seq = self.deferred_moves.get(window_id).map(|&(s, ..)| s);
        let rs_seq = self
            .pending_size_corrections
            .get(window_id)
            .map(|e| e.request_seq);
        if mv_seq.is_none() && rs_seq.is_none() {
            return None;
        }
        let owns_mv = mv_seq.is_some()
            && submitter.is_none_or(|s| {
                self.move_submitters.get(window_id).map(String::as_str) == Some(s)
            });
        let owns_rs = rs_seq.is_some()
            && submitter.is_none_or(|s| {
                self.resize_submitters.get(window_id).map(String::as_str) == Some(s)
            });
        if !owns_mv && !owns_rs {
            // Another stream owns the pending geometry; do not spend its probe budget.
            return None;
        }
        let owned_mv = if let Some(seq) = mv_seq.filter(|_| owns_mv) {
            if self.probe_budgets.has_move_budget(window_id, seq) {
                Some(seq)
            } else {
                self.cancel_move_state(window_id);
                None
            }
        } else {
            None
        };
        let owned_rs = if let Some(seq) = rs_seq.filter(|_| owns_rs) {
            if self.probe_budgets.has_resize_budget(window_id, seq) {
                Some(seq)
            } else {
                self.cancel_resize_state(window_id);
                None
            }
        } else {
            None
        };
        (owned_mv.is_some() || owned_rs.is_some()).then_some((owned_mv, owned_rs))
    }

    /// Charges unresponsive probe budgets strictly for the exact `(op, seq)`
    /// entries checked before probing, never touching newer sequences or
    /// another stream's operations.
    fn record_unresponsive_probe(
        &mut self,
        window_id: &str,
        submitter: Option<&str>,
        probed_mv_seq: Option<u64>,
        probed_rs_seq: Option<u64>,
    ) {
        if let Some(seq) = probed_mv_seq {
            let still_owned = self.deferred_moves.get(window_id).is_some_and(|&(s, ..)| s == seq)
                && submitter.is_none_or(|s| {
                    self.move_submitters.get(window_id).map(String::as_str) == Some(s)
                });
            if still_owned && !self.probe_budgets.consume_move(window_id, seq) {
                self.cancel_move_state(window_id);
            }
        }
        if let Some(seq) = probed_rs_seq {
            let still_owned = self
                .pending_size_corrections
                .get(window_id)
                .is_some_and(|e| e.request_seq == seq)
                && submitter.is_none_or(|s| {
                    self.resize_submitters.get(window_id).map(String::as_str) == Some(s)
                });
            if still_owned && !self.probe_budgets.consume_resize(window_id, seq) {
                self.cancel_resize_state(window_id);
            }
        }
    }

    #[cfg(test)]
    fn try_consume_owned_probe_budgets(
        &mut self,
        window_id: &str,
        submitter: Option<&str>,
    ) -> bool {
        let Some((mv_seq, rs_seq)) = self.check_owned_probe_targets(window_id, submitter) else {
            return false;
        };
        self.record_unresponsive_probe(window_id, submitter, mv_seq, rs_seq);
        true
    }

    fn completed_move_seq(&self, window_id: &str) -> u64 {
        self.move_completed_seqs
            .get(window_id)
            .copied()
            .unwrap_or(0)
    }

    fn cancel_move_if_seq(&mut self, window_id: &str, seq: u64) -> bool {
        if self.current_move_seq(window_id) == seq {
            self.cancel_move_state(window_id);
            true
        } else {
            false
        }
    }

    fn cancel_resize_if_seq(&mut self, window_id: &str, seq: u64) -> bool {
        if self.current_resize_seq(window_id) == seq {
            self.cancel_resize_state(window_id);
            true
        } else {
            false
        }
    }

    /// Transitions an unsettled move whose worker failed or timed out into a
    /// bounded `deferred_moves` retry so `pending_moves` never strands future
    /// resizes permanently. Never touches a newer request sequence.
    fn requeue_move_on_failure(
        &mut self,
        window_id: &str,
        seq: u64,
        x: i32,
        y: i32,
        max_retries: u8,
    ) -> bool {
        if self.current_move_seq(window_id) != seq || self.completed_move_seq(window_id) >= seq {
            return false;
        }
        if max_retries == 0 {
            self.cancel_move_state(window_id);
            return false;
        }
        if !self.deferred_moves.contains_key(window_id) {
            self.deferred_moves
                .insert(window_id.to_string(), (seq, x, y, max_retries));
            self.probe_budgets.reset_move(window_id, seq);
        }
        true
    }

    /// Transitions an uncompleted resize whose worker failed or timed out into
    /// bounded `deferred_apply` recovery so it never waits forever on a
    /// completion that cannot arrive. Never touches a newer request sequence.
    fn requeue_resize_on_failure(
        &mut self,
        window_id: &str,
        seq: u64,
        fallback_retries: u8,
    ) -> bool {
        if self.current_resize_seq(window_id) != seq || self.completed_resize_seq(window_id) >= seq
        {
            return false;
        }
        if fallback_retries == 0 {
            self.cancel_resize_state(window_id);
            return false;
        }
        if let Some(entry) = self
            .pending_size_corrections
            .get_mut(window_id)
            .filter(|e| e.request_seq == seq)
        {
            entry.deferred_apply = true;
            entry.retries_left = entry.retries_left.min(fallback_retries);
            true
        } else {
            false
        }
    }
    fn bump_move_seq(&mut self, window_id: &str) -> u64 {
        let seq = self
            .move_request_seqs
            .entry(window_id.to_string())
            .or_insert(0);
        *seq += 1;
        *seq
    }

    fn bump_resize_seq(&mut self, window_id: &str) -> u64 {
        let seq = self
            .resize_request_seqs
            .entry(window_id.to_string())
            .or_insert(0);
        *seq += 1;
        *seq
    }

    fn current_move_seq(&self, window_id: &str) -> u64 {
        self.move_request_seqs.get(window_id).copied().unwrap_or(0)
    }

    fn current_resize_seq(&self, window_id: &str) -> u64 {
        self.resize_request_seqs.get(window_id).copied().unwrap_or(0)
    }

    fn completed_resize_seq(&self, window_id: &str) -> u64 {
        self.resize_completed_seqs
            .get(window_id)
            .copied()
            .unwrap_or(0)
    }

    fn mark_move_completed(&mut self, window_id: &str, seq: u64) {
        let cur = self
            .move_completed_seqs
            .entry(window_id.to_string())
            .or_insert(0);
        if seq > *cur {
            *cur = seq;
        }
        let completed = *cur;
        self.pending_moves.complete_up_to(window_id, completed);
        if self
            .deferred_moves
            .get(window_id)
            .is_some_and(|&(s, ..)| s <= completed)
        {
            self.deferred_moves.remove(window_id);
        }
        if self.current_move_seq(window_id) <= completed {
            self.move_submitters.remove(window_id);
        }
        self.probe_budgets.remove_move_up_to(window_id, completed);
    }

    fn mark_resize_completed(&mut self, window_id: &str, seq: u64) {
        let cur = self
            .resize_completed_seqs
            .entry(window_id.to_string())
            .or_insert(0);
        if seq > *cur {
            *cur = seq;
        }
    }

    fn cancel_move_state(&mut self, window_id: &str) {
        self.bump_move_seq(window_id);
        self.pending_moves.remove(window_id);
        self.deferred_moves.remove(window_id);
        self.move_submitters.remove(window_id);
        self.probe_budgets.remove_move(window_id);
    }

    fn cancel_resize_state(&mut self, window_id: &str) {
        self.bump_resize_seq(window_id);
        self.pending_size_corrections.remove(window_id);
        self.resize_submitters.remove(window_id);
        self.probe_budgets.remove_resize(window_id);
    }

    fn cancel_pending(&mut self, window_id: &str) {
        self.cancel_move_state(window_id);
        self.cancel_resize_state(window_id);
        self.pending_submitter.remove(window_id);
        self.probe_budgets.remove_window(window_id);
    }

    fn clear_window(&mut self, window_id: &str) {
        self.cancel_pending(window_id);
        self.move_request_seqs.remove(window_id);
        self.move_completed_seqs.remove(window_id);
        self.resize_request_seqs.remove(window_id);
        self.resize_completed_seqs.remove(window_id);
    }
}

pub struct WindowsRemoteAppBackend {
    service_mode: bool,
    catalog_cache: Mutex<HashMap<String, CatalogTarget>>,
    geometry: Arc<Mutex<GeometryState>>,
    geometry_runner: PerWindowGeometryRunner,
    focus_runner: BoundedFocusRunner,
}

impl WindowsRemoteAppBackend {
    pub fn new(service_mode: bool) -> Self {
        Self {
            service_mode,
            catalog_cache: Mutex::new(HashMap::new()),
            geometry: Arc::new(Mutex::new(GeometryState::default())),
            geometry_runner: PerWindowGeometryRunner::new(),
            focus_runner: BoundedFocusRunner::new(),
        }
    }

    fn clear_window_pending(&self, window_id: &str) {
        self.geometry_runner.remove_window(window_id);
        self.geometry.lock().unwrap().clear_window(window_id);
    }

    fn prepare_pending_geometry_inner(&self, window_id: &str, submitter: Option<&str>) -> bool {
        let Some((hwnd, expected_pid, expected_ctime)) = parse_window_id(window_id) else {
            self.clear_window_pending(window_id);
            return false;
        };
        let Some((probed_mv_seq, probed_rs_seq)) = self
            .geometry
            .lock()
            .unwrap()
            .check_owned_probe_targets(window_id, submitter)
        else {
            return false;
        };
        if verify_live_hwnd(hwnd, expected_pid, expected_ctime).is_err() {
            self.clear_window_pending(window_id);
            return false;
        }
        let raw_hwnd = hwnd as usize as HWND;
        if unsafe { IsIconic(raw_hwnd) != 0 || IsZoomed(raw_hwnd) != 0 } {
            return false;
        }
        // Probe responsiveness strictly OUTSIDE `handoff_mu`. Healthy polls
        // never burn the unresponsive-probe budget; only failed probes charge
        // the exact matching `(op, seq)` checked before probing.
        let responsive = unsafe { is_window_responsive(raw_hwnd, 100) };
        if !responsive {
            self.geometry.lock().unwrap().record_unresponsive_probe(
                window_id,
                submitter,
                probed_mv_seq,
                probed_rs_seq,
            );
        }
        responsive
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
            .find(|c| matches_target_exe_name(exe_name_lower, &c.exe_name_lower))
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
            let app_pid = resolve_effective_app_pid(node.hwnd as usize as HWND, node.pid, &node.class_name);
            let app_id = query_process_exe_name(app_pid)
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

        // Wait bounded time for the launched application to present an
        // independent attachable main window, and only bind after that
        // window has persisted continuously for the stability window.
        // A splash screen that disappears or swaps HWNDs (same PID / exe)
        // must get a fresh stability window instead of being bound and
        // immediately reported closed. The spawned PID is kept for this
        // whole poll; closing the spawn handles above only releases the
        // launch handles, not the process.
        let deadline = Instant::now() + LAUNCH_WINDOW_TIMEOUT;
        let mut stability = LaunchWindowStability::default();
        loop {
            let nodes = snapshot_windows();
            let mains = independent_main_windows(&nodes, self_pid);
            // Prefer a newly appeared main window from the exact spawned PID first,
            // then a newly appeared main window whose effective app executable matches
            // (covers single-instance apps and UWP apps hosted inside ApplicationFrameHost).
            let candidate = mains
                .iter()
                .find(|n| !existing_hwnds.contains(&n.hwnd) && n.pid == spawned_pid)
                .or_else(|| {
                    mains.iter().find(|n| {
                        if existing_hwnds.contains(&n.hwnd) {
                            return false;
                        }
                        let app_pid = resolve_effective_app_pid(
                            n.hwnd as usize as HWND,
                            n.pid,
                            &n.class_name,
                        );
                        query_process_exe_name(app_pid).is_some_and(|e| {
                            matches_target_exe_name(&e, &target.exe_name_lower)
                        })
                    })
                });
            if !stability.observe_until(Instant::now(), deadline, candidate.map(|n| n.hwnd))? {
                std::thread::sleep(Duration::from_millis(120));
                continue;
            }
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

    }

    fn inspect_window(&self, window_id: &str) -> Option<WindowInspection> {
        let (hwnd, expected_pid, expected_ctime) = match parse_window_id(window_id) {
            Some(parsed) => parsed,
            None => {
                self.clear_window_pending(window_id);
                return None;
            }
        };
        let raw_hwnd = hwnd as usize as HWND;
        unsafe {
            if IsWindow(raw_hwnd) == 0 {
                self.clear_window_pending(window_id);
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(raw_hwnd, &mut pid);
            if pid != expected_pid {
                self.clear_window_pending(window_id);
                return None;
            }
            if process_creation_time(pid) != expected_ctime {
                self.clear_window_pending(window_id);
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
        let app_pid = resolve_effective_app_pid(raw_hwnd, node.pid, &node.class_name);
        let app_id = query_process_exe_name(app_pid)
            .and_then(|exe| self.lookup_catalog_app_id(&exe.to_ascii_lowercase()));
        let info = window_node_to_info(node, window_id.to_string(), app_id, &popups);
        let audio_isolation = if is_application_frame_window(&node.class_name) {
            // ApplicationFrameHost is shared across hosted UWP apps and does not own
            // the hosted app's audio session; fail closed instead of attributing its PID.
            deskpane_protocol::RemoteAppAudioIsolation::Unavailable {
                reason: "deskpane:app_audio_unsupported".into(),
            }
        } else {
            evaluate_audio_isolation(
                node,
                &nodes,
                self_pid,
                self.service_mode,
                self.process_audio_supported(),
            )
        };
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
        let hwnd_val = hwnd as usize;
        let self_pid = unsafe { GetCurrentProcessId() };

        let (fg_val, should_preserve, can_attach) = unsafe {
            if restore && IsIconic(raw_hwnd) != 0 {
                let _ = ShowWindowAsync(raw_hwnd, SW_RESTORE);
            }
            let fg = GetForegroundWindow();
            if fg == raw_hwnd {
                return Ok(());
            }
            let mut fg_pid = 0u32;
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, &mut fg_pid)
            } else {
                0
            };

            // Check the shared window ownership tree before preserving a foreground popup so
            // an independent borderless WS_POPUP main window in the same process never blocks
            // activating this window.
            let preserve = if !fg.is_null() && fg_pid == expected_pid {
                let nodes = snapshot_windows();
                if let (Some(target_node), Some(fg_node)) = (
                    nodes.iter().find(|n| n.hwnd == hwnd && n.pid == expected_pid),
                    nodes.iter().find(|n| n.hwnd == fg as usize as u64),
                ) {
                    should_preserve_foreground_popup(target_node, fg_node, &nodes, self_pid)
                } else {
                    false
                }
            } else {
                false
            };

            let fg_class = if !fg.is_null() {
                query_window_class_name(fg)
            } else {
                String::new()
            };
            let fg_elevated = fg_pid != 0 && is_process_elevated(fg_pid);
            let can_attach = !fg.is_null()
                && fg_tid != 0
                && !fg_elevated
                && is_safe_foreground_for_attach(&fg_class)
                && is_window_responsive(fg, 100);

            if !is_window_responsive(raw_hwnd, 100) {
                return Ok(());
            }

            (fg as usize, preserve, can_attach)
        };

        if should_preserve {
            return Ok(());
        }

        // Run potentially blocking Win32 activation calls on a single-slot bounded worker so a
        // target that stalls after the probe cannot hold `handoff_mu` indefinitely or steal focus
        // after timeout/handoff.
        let _ = self.focus_runner.run(FOCUS_ACTIVATION_TIMEOUT, move |token| unsafe {
            let target = hwnd_val as HWND;
            let fg = fg_val as HWND;
            if token.is_cancelled() || IsWindow(target) == 0 {
                return;
            }
            let mut fg_pid = 0u32;
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, &mut fg_pid)
            } else {
                0
            };
            if token.is_cancelled() {
                return;
            }
            if can_attach && fg_tid != 0 {
                let cur_tid = GetCurrentThreadId();
                let attached = if fg_tid != cur_tid {
                    AttachThreadInput(cur_tid, fg_tid, 1) != 0
                } else {
                    false
                };
                if !token.is_cancelled() {
                    let _ = BringWindowToTop(target);
                }
                if !token.is_cancelled() {
                    let _ = SetForegroundWindow(target);
                }
                if attached {
                    let _ = AttachThreadInput(cur_tid, fg_tid, 0);
                }
            } else {
                if !token.is_cancelled() {
                    let _ = BringWindowToTop(target);
                }
                if !token.is_cancelled() {
                    let _ = SetForegroundWindow(target);
                }
            }

            // If Windows Foreground Lock prevented raising a normal window above other normal
            // windows, lift it non-activatingly via TOPMOST -> NOTOPMOST (still below system
            // topmost dialogs) and retry SetForegroundWindow.
            if !token.is_cancelled() && GetForegroundWindow() != target {
                let ex_style = GetWindowLongW(target, GWL_EXSTYLE) as u32;
                if (ex_style & WS_EX_TOPMOST) == 0 {
                    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
                    let _ = SetWindowPos(target, HWND_TOPMOST, 0, 0, 0, 0, flags);
                    let _ = SetWindowPos(target, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
                    if !token.is_cancelled() {
                        let _ = SetForegroundWindow(target);
                    }
                }
            }
        });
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
                let _ = ShowWindowAsync(raw_hwnd, SW_RESTORE);
            }
            if IsZoomed(raw_hwnd) != 0 {
                // Leave maximized windows maximized rather than fighting shell geometry.
                return self
                    .inspect_window(window_id)
                    .map(|i| i.info)
                    .ok_or_else(|| "deskpane:app_window_closed".into());
            }
            // Supersede any older queued resize and retain the original un-clamped
            // dimensions BEFORE any fallible read/probe so a transient failure
            // never drops the final resize request.
            let (seq, move_pending) = {
                let mut g = self.geometry.lock().unwrap();
                let seq = g.bump_resize_seq(window_id);
                g.probe_budgets.reset_resize(window_id, seq);
                if let Some(sub) = g.pending_submitter.remove(window_id) {
                    g.resize_submitters.insert(window_id.to_string(), sub);
                }
                g.pending_size_corrections.insert(
                    window_id.to_string(),
                    PendingSizeCorrection {
                        request_seq: seq,
                        desired_vis: (width, height),
                        effective_target: (width, height),
                        issued_outer: (0, 0),
                        issued_insets: (0, 0, 0, 0),
                        deferred_apply: true,
                        retries_left: 3,
                        stable_polls_left: 2,
                    },
                );
                let move_pending = !g.pending_moves.is_destination_settled(window_id)
                    || g.deferred_moves.contains_key(window_id);
                (seq, move_pending)
            };
            // If a move is still pending/deferred, wait for it to finish or exhaust
            // retries before computing/settling against the destination monitor.
            if move_pending {
                self.geometry_runner.cancel_resize(window_id);
                return self
                    .inspect_window(window_id)
                    .map(|i| i.info)
                    .ok_or_else(|| "deskpane:app_window_closed".into());
            }
            let Some((raw_rect, vis_rect)) = read_window_rects(raw_hwnd) else {
                self.geometry_runner.cancel_resize(window_id);
                return self
                    .inspect_window(window_id)
                    .map(|i| i.info)
                    .ok_or_else(|| "deskpane:app_window_closed".into());
            };
            let responsive = is_window_responsive(raw_hwnd, 100);
            if !responsive {
                self.geometry_runner.cancel_resize(window_id);
                return self
                    .inspect_window(window_id)
                    .map(|i| i.info)
                    .ok_or_else(|| "deskpane:app_window_closed".into());
            }
            {
                let mut g = self.geometry.lock().unwrap();
                if g.current_resize_seq(window_id) == seq {
                    let (source_dpi_scale, dest_dpi_scale, work_area) =
                        query_resize_monitor_info(raw_hwnd, None);
                    let plan = compute_compensated_resize_rect(ResizeContext {
                        raw: rect_to_bounds(raw_rect),
                        vis: rect_to_bounds(vis_rect),
                        work_area: work_area.map(rect_to_bounds),
                        req_width: width,
                        req_height: height,
                        source_dpi_scale,
                        dest_dpi_scale,
                        pending_raw_origin: None,
                    });
                    g.pending_size_corrections.insert(
                        window_id.to_string(),
                        PendingSizeCorrection {
                            request_seq: seq,
                            desired_vis: (width, height),
                            effective_target: (plan.target_vis_w, plan.target_vis_h),
                            issued_outer: (plan.width, plan.height),
                            issued_insets: plan.used_insets,
                            deferred_apply: false,
                            retries_left: 3,
                            stable_polls_left: 2,
                        },
                    );
                }
            }
            let geom = self.geometry.clone();
            let wid = window_id.to_string();
            let hwnd_val = hwnd as usize;
            // Execute synchronous SetWindowPos on the per-window bounded coalescing worker
            // so stalls never block other windows or handoff_mu, and superseded/handoff
            // operations skip the native write.
            let submit_outcome = self.geometry_runner.submit_resize_checked(
                window_id,
                FOCUS_ACTIVATION_TIMEOUT,
                move |job_epoch, cur_epoch| {
                    let target = hwnd_val as HWND;
                    if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch {
                        return;
                    }
                    if IsZoomed(target) != 0 {
                        let mut g = geom.lock().unwrap();
                        if cur_epoch.load(std::sync::atomic::Ordering::Acquire) == job_epoch {
                            g.cancel_resize_if_seq(&wid, seq);
                        }
                        return;
                    }
                    if verify_live_hwnd(hwnd, expected_pid, expected_ctime).is_err() {
                        // Transient validation failure: keep bounded deferred_apply recovery
                        // instead of marking a cancelled/failed write complete.
                        let mut g = geom.lock().unwrap();
                        if cur_epoch.load(std::sync::atomic::Ordering::Acquire) == job_epoch {
                            g.requeue_resize_on_failure(&wid, seq, 2);
                        }
                        return;
                    }
                    if let Some((fresh_raw, fresh_vis)) = read_window_rects(target) {
                        let (src_dpi, dst_dpi, fresh_wa) = query_resize_monitor_info(target, None);
                        let plan = compute_compensated_resize_rect(ResizeContext {
                            raw: rect_to_bounds(fresh_raw),
                            vis: rect_to_bounds(fresh_vis),
                            work_area: fresh_wa.map(rect_to_bounds),
                            req_width: width,
                            req_height: height,
                            source_dpi_scale: src_dpi,
                            dest_dpi_scale: dst_dpi,
                            pending_raw_origin: None,
                        });
                        {
                            let mut g = geom.lock().unwrap();
                            if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                                || g.current_resize_seq(&wid) != seq
                            {
                                return;
                            }
                            if !g.pending_moves.is_destination_settled(&wid)
                                || g.deferred_moves.contains_key(&wid)
                            {
                                // A later move ran ahead and is still pending/deferred: keep the
                                // original un-clamped size deferred until that move resolves.
                                if let Some(entry) = g
                                    .pending_size_corrections
                                    .get_mut(&wid)
                                    .filter(|e| e.request_seq == seq)
                                {
                                    entry.deferred_apply = true;
                                }
                                return;
                            }
                        }
                        let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
                        if !plan.move_origin {
                            flags |= SWP_NOMOVE;
                        }
                        let ok = SetWindowPos(
                            target,
                            null_mut(),
                            plan.x,
                            plan.y,
                            plan.width,
                            plan.height,
                            flags,
                        );
                        // Re-check epoch and live request under the same lock before writing back
                        // so a late completion after cancellation can never restore a stale resize.
                        let mut g = geom.lock().unwrap();
                        if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                            || g.current_resize_seq(&wid) != seq
                        {
                            return;
                        }
                        if ok != 0 {
                            g.pending_size_corrections.insert(
                                wid.clone(),
                                PendingSizeCorrection {
                                    request_seq: seq,
                                    desired_vis: (width, height),
                                    effective_target: (plan.target_vis_w, plan.target_vis_h),
                                    issued_outer: (plan.width, plan.height),
                                    issued_insets: plan.used_insets,
                                    deferred_apply: false,
                                    retries_left: 2,
                                    stable_polls_left: 2,
                                },
                            );
                            g.mark_resize_completed(&wid, seq);
                        } else {
                            // Failed initial write must NOT count as complete; leave deferred_apply
                            // true so bounded recovery retries even if borders are unchanged.
                            g.pending_size_corrections.insert(
                                wid.clone(),
                                PendingSizeCorrection {
                                    request_seq: seq,
                                    desired_vis: (width, height),
                                    effective_target: (plan.target_vis_w, plan.target_vis_h),
                                    issued_outer: (plan.width, plan.height),
                                    issued_insets: plan.used_insets,
                                    deferred_apply: true,
                                    retries_left: 2,
                                    stable_polls_left: 2,
                                },
                            );
                        }
                    } else {
                        // Failed initial bounds read: keep deferred_apply true for bounded retry
                        // instead of stalling on a completion that cannot arrive.
                        let mut g = geom.lock().unwrap();
                        if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                            || g.current_resize_seq(&wid) != seq
                        {
                            return;
                        }
                        if let Some(entry) = g
                            .pending_size_corrections
                            .get_mut(&wid)
                            .filter(|e| e.request_seq == seq)
                        {
                            entry.deferred_apply = true;
                        }
                    }
                },
            );
            if submit_outcome != SubmitOutcome::Completed {
                self.geometry
                    .lock()
                    .unwrap()
                    .requeue_resize_on_failure(window_id, seq, 2);
            }
        }
        self.inspect_window(window_id)
            .map(|i| i.info)
            .ok_or_else(|| "deskpane:app_window_closed".into())
    }

    fn set_geometry_submitter(&self, window_id: &str, submitter: &str) {
        self.geometry
            .lock()
            .unwrap()
            .pending_submitter
            .insert(window_id.to_string(), submitter.to_string());
    }

    fn cancel_pending_geometry(&self, window_id: &str) {
        self.geometry_runner.cancel_window(window_id);
        self.geometry.lock().unwrap().cancel_pending(window_id);
    }

    fn cancel_pending_geometry_for(&self, window_id: &str, submitter: &str) {
        let (cancel_mv, cancel_rs) = {
            let mut g = self.geometry.lock().unwrap();
            let mv = g.move_submitters.get(window_id).map(String::as_str) == Some(submitter);
            let rs = g.resize_submitters.get(window_id).map(String::as_str) == Some(submitter);
            if mv {
                g.cancel_move_state(window_id);
            }
            if rs {
                g.cancel_resize_state(window_id);
            }
            if g.pending_submitter.get(window_id).map(String::as_str) == Some(submitter) {
                g.pending_submitter.remove(window_id);
            }
            (mv, rs)
        };
        if cancel_mv {
            self.geometry_runner.cancel_move(window_id);
        }
        if cancel_rs {
            self.geometry_runner.cancel_resize(window_id);
        }
    }

    fn has_pending_geometry(&self, window_id: &str) -> bool {
        let g = self.geometry.lock().unwrap();
        g.deferred_moves.contains_key(window_id)
            || g.pending_size_corrections.contains_key(window_id)
    }

    fn prepare_pending_geometry(&self, window_id: &str) -> bool {
        self.prepare_pending_geometry_inner(window_id, None)
    }

    fn prepare_pending_geometry_for(&self, window_id: &str, submitter: &str) -> bool {
        self.prepare_pending_geometry_inner(window_id, Some(submitter))
    }

    fn apply_pending_size_correction(&self, window_id: &str) -> Option<RemoteWindowInfo> {
        // Fast check before any Win32 calls so idle windows never contend on `handoff_mu`.
        if !self.has_pending_geometry(window_id) {
            return None;
        }
        let (hwnd, expected_pid, expected_ctime) = parse_window_id(window_id)?;
        if verify_live_hwnd(hwnd, expected_pid, expected_ctime).is_err() {
            self.clear_window_pending(window_id);
            return None;
        }
        let raw_hwnd = hwnd as usize as HWND;
        if unsafe { IsIconic(raw_hwnd) != 0 || IsZoomed(raw_hwnd) != 0 } {
            return None;
        }

        // First flush a deferred move preserved after an earlier failed responsiveness probe.
        let (deferred_mv, exhausted_mv) = {
            let mut g = self.geometry.lock().unwrap();
            match g.deferred_moves.get(window_id).copied() {
                Some((seq, x, y, retries)) if retries > 0 => {
                    let next_r = retries - 1;
                    g.deferred_moves
                        .insert(window_id.to_string(), (seq, x, y, next_r));
                    (Some((seq, x, y, next_r)), false)
                }
                Some((seq, ..)) => {
                    // Exhausted retries: invalidate queued move job, owner, budget,
                    // and tracker entry atomically by sequence.
                    let cancelled = g.cancel_move_if_seq(window_id, seq);
                    (None, cancelled)
                }
                None => (None, false),
            }
        };
        if exhausted_mv {
            self.geometry_runner.cancel_move(window_id);
        }
        if let Some((mv_seq, x, y, next_mv_retries)) = deferred_mv {
            let geom = self.geometry.clone();
            let wid = window_id.to_string();
            let hwnd_val = hwnd as usize;
            let completed = self.geometry_runner.submit_move(
                window_id,
                FOCUS_ACTIVATION_TIMEOUT,
                move |job_epoch, cur_epoch| unsafe {
                    let target = hwnd_val as HWND;
                    if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                        || geom.lock().unwrap().current_move_seq(&wid) != mv_seq
                    {
                        return;
                    }
                    if verify_live_hwnd(hwnd, expected_pid, expected_ctime).is_err() {
                        if next_mv_retries == 0 {
                            let mut g = geom.lock().unwrap();
                            if cur_epoch.load(std::sync::atomic::Ordering::Acquire) == job_epoch {
                                g.cancel_move_if_seq(&wid, mv_seq);
                            }
                        }
                        return;
                    }
                    let ok = SetWindowPos(
                        target,
                        null_mut(),
                        x,
                        y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    let mut g = geom.lock().unwrap();
                    if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                        || g.current_move_seq(&wid) != mv_seq
                    {
                        return;
                    }
                    if ok != 0 {
                        if g.deferred_moves.get(&wid).is_some_and(|&(s, ..)| s == mv_seq) {
                            g.deferred_moves.remove(&wid);
                            g.probe_budgets.remove_move(&wid);
                        }
                        g.mark_move_completed(&wid, mv_seq);
                    } else if next_mv_retries == 0 {
                        g.cancel_move_if_seq(&wid, mv_seq);
                    }
                },
            );
            if !completed && next_mv_retries == 0 {
                let cancelled = self
                    .geometry
                    .lock()
                    .unwrap()
                    .cancel_move_if_seq(window_id, mv_seq);
                if cancelled {
                    self.geometry_runner.cancel_move(window_id);
                }
                return None;
            }
            if !completed {
                return None;
            }
        }

        let (pending, current_seq, completed_seq) = {
            let mut g = self.geometry.lock().unwrap();
            let pending = g.pending_size_corrections.get(window_id).copied()?;
            let current_seq = g.current_resize_seq(window_id);
            if pending.request_seq != current_seq {
                g.pending_size_corrections.remove(window_id);
                return None;
            }
            if !g.pending_moves.is_destination_settled(window_id)
                || g.deferred_moves.contains_key(window_id)
            {
                return None;
            }
            let completed_seq = g.completed_resize_seq(window_id);
            if !pending.deferred_apply && completed_seq < pending.request_seq {
                // Resize write has not completed yet — never retire early.
                return None;
            }
            (pending, current_seq, completed_seq)
        };
        let Some((raw_rect, vis_rect)) = (unsafe { read_window_rects(raw_hwnd) }) else {
            // Bounded retry on transient read failures; retire on exhaustion so idle
            // polls never stay stuck forever.
            let exhausted = {
                let mut g = self.geometry.lock().unwrap();
                if let Some(entry) = g
                    .pending_size_corrections
                    .get_mut(window_id)
                    .filter(|e| e.request_seq == current_seq)
                {
                    if entry.retries_left == 0 {
                        g.cancel_resize_state(window_id);
                        true
                    } else {
                        entry.retries_left -= 1;
                        false
                    }
                } else {
                    false
                }
            };
            if exhausted {
                self.geometry_runner.cancel_resize(window_id);
            }
            return None;
        };
        let observed_outer = (raw_rect.right - raw_rect.left, raw_rect.bottom - raw_rect.top);
        let observed_vis = (
            (vis_rect.right - vis_rect.left).max(0) as u32,
            (vis_rect.bottom - vis_rect.top).max(0) as u32,
        );
        if pending.can_retire(completed_seq, observed_outer, observed_vis) {
            let mut g = self.geometry.lock().unwrap();
            if g.pending_size_corrections
                .get(window_id)
                .is_some_and(|e| e.request_seq == current_seq)
            {
                g.pending_size_corrections.remove(window_id);
                g.probe_budgets.remove_resize(window_id);
            }
            return None;
        }
        let cur_insets = (
            vis_rect.left - raw_rect.left,
            vis_rect.top - raw_rect.top,
            observed_outer.0 - (vis_rect.right - vis_rect.left),
            observed_outer.1 - (vis_rect.bottom - vis_rect.top),
        );
        if !pending.needs_correction(current_seq, completed_seq, cur_insets, observed_vis) {
            let retire = if pending.retries_left == 0 || pending.stable_polls_left == 0 {
                true
            } else {
                let mut g = self.geometry.lock().unwrap();
                if let Some(entry) = g
                    .pending_size_corrections
                    .get_mut(window_id)
                    .filter(|e| e.request_seq == current_seq)
                {
                    entry.stable_polls_left = entry.stable_polls_left.saturating_sub(1);
                    entry.stable_polls_left == 0
                } else {
                    false
                }
            };
            if retire {
                self.geometry.lock().unwrap().cancel_resize_state(window_id);
                self.geometry_runner.cancel_resize(window_id);
            }
            return None;
        }
        // Decrement retries before dispatch so failures/timeouts also count against the limit.
        let next_retries = pending.retries_left.saturating_sub(1);
        {
            let mut g = self.geometry.lock().unwrap();
            if g.current_resize_seq(window_id) != current_seq {
                return None;
            }
            g.pending_size_corrections.insert(
                window_id.to_string(),
                PendingSizeCorrection {
                    retries_left: next_retries,
                    ..pending
                },
            );
        }
        // Route corrective writes through the per-window bounded runner so a stalled
        // target can never hold `handoff_mu` indefinitely.
        let geom = self.geometry.clone();
        let wid = window_id.to_string();
        let hwnd_val = hwnd as usize;
        let desired_vis = pending.desired_vis;
        let completed = self.geometry_runner.submit_resize(
            window_id,
            FOCUS_ACTIVATION_TIMEOUT,
            move |job_epoch, cur_epoch| unsafe {
                let target = hwnd_val as HWND;
                if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                    || verify_live_hwnd(hwnd, expected_pid, expected_ctime).is_err()
                    || IsZoomed(target) != 0
                {
                    return;
                }
                if geom.lock().unwrap().current_resize_seq(&wid) != current_seq {
                    return;
                }
                let Some((fresh_raw, fresh_vis)) = read_window_rects(target) else {
                    let mut g = geom.lock().unwrap();
                    if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                        || g.current_resize_seq(&wid) != current_seq
                    {
                        return;
                    }
                    if let Some(entry) = g
                        .pending_size_corrections
                        .get_mut(&wid)
                        .filter(|e| e.request_seq == current_seq)
                    {
                        entry.deferred_apply = true;
                    }
                    return;
                };
                let (src_dpi, dst_dpi, fresh_wa) = query_resize_monitor_info(target, None);
                let plan = compute_compensated_resize_rect(ResizeContext {
                    raw: rect_to_bounds(fresh_raw),
                    vis: rect_to_bounds(fresh_vis),
                    work_area: fresh_wa.map(rect_to_bounds),
                    req_width: desired_vis.0,
                    req_height: desired_vis.1,
                    source_dpi_scale: src_dpi,
                    dest_dpi_scale: dst_dpi,
                    pending_raw_origin: None,
                });
                {
                    let mut g = geom.lock().unwrap();
                    if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                        || g.current_resize_seq(&wid) != current_seq
                    {
                        return;
                    }
                    if !g.pending_moves.is_destination_settled(&wid)
                        || g.deferred_moves.contains_key(&wid)
                    {
                        if let Some(entry) = g
                            .pending_size_corrections
                            .get_mut(&wid)
                            .filter(|e| e.request_seq == current_seq)
                        {
                            entry.deferred_apply = true;
                        }
                        return;
                    }
                }
                let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
                if !plan.move_origin {
                    flags |= SWP_NOMOVE;
                }
                let ok = SetWindowPos(
                    target,
                    null_mut(),
                    plan.x,
                    plan.y,
                    plan.width,
                    plan.height,
                    flags,
                );
                let mut g = geom.lock().unwrap();
                if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                    || g.current_resize_seq(&wid) != current_seq
                {
                    return;
                }
                if ok != 0 {
                    g.pending_size_corrections.insert(
                        wid.clone(),
                        PendingSizeCorrection {
                            request_seq: current_seq,
                            desired_vis,
                            effective_target: (plan.target_vis_w, plan.target_vis_h),
                            issued_outer: (plan.width, plan.height),
                            issued_insets: plan.used_insets,
                            deferred_apply: false,
                            retries_left: next_retries,
                            stable_polls_left: 2,
                        },
                    );
                    g.mark_resize_completed(&wid, current_seq);
                }
            },
        );
        if !completed && next_retries == 0 {
            let cancelled = self
                .geometry
                .lock()
                .unwrap()
                .cancel_resize_if_seq(window_id, current_seq);
            if cancelled {
                self.geometry_runner.cancel_resize(window_id);
            }
            return None;
        }
        self.inspect_window(window_id).map(|i| i.info)
    }

    fn move_window(&self, window_id: &str, x: i32, y: i32) -> Result<RemoteWindowInfo, String> {
        let (hwnd, expected_pid, expected_ctime) =
            parse_window_id(window_id).ok_or_else(|| "deskpane:app_not_found".to_string())?;
        verify_live_hwnd(hwnd, expected_pid, expected_ctime)?;
        let responsive = unsafe { is_window_responsive(hwnd as usize as HWND, 100) };
        let seq = {
            let mut g = self.geometry.lock().unwrap();
            let seq = g.bump_move_seq(window_id);
            g.probe_budgets.reset_move(window_id, seq);
            if let Some(sub) = g.pending_submitter.remove(window_id) {
                g.move_submitters.insert(window_id.to_string(), sub);
            }
            // Every new move supersedes any older deferred move AND replaces the
            // coalesced latest target without touching an independent pending resize.
            g.deferred_moves.remove(window_id);
            g.pending_moves.record(window_id, seq, (x, y));
            if !responsive {
                g.deferred_moves
                    .insert(window_id.to_string(), (seq, x, y, 3));
            }
            seq
        };
        if !responsive {
            self.geometry_runner.cancel_move(window_id);
            return self
                .inspect_window(window_id)
                .map(|i| i.info)
                .ok_or_else(|| "deskpane:app_window_closed".into());
        }
        let geom = self.geometry.clone();
        let wid = window_id.to_string();
        let hwnd_val = hwnd as usize;
        // Execute synchronous SetWindowPos on the per-window bounded coalescing worker.
        let submit_outcome = self.geometry_runner.submit_move_checked(
            window_id,
            FOCUS_ACTIVATION_TIMEOUT,
            move |job_epoch, cur_epoch| unsafe {
                let target = hwnd_val as HWND;
                if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                    || geom.lock().unwrap().current_move_seq(&wid) != seq
                {
                    return;
                }
                if verify_live_hwnd(hwnd, expected_pid, expected_ctime).is_err() {
                    // Never strand `pending_moves` when pre-write validation fails:
                    // transition into bounded retry so healthy polls either recover
                    // the move or expire it and unblock subsequent resizes.
                    let mut g = geom.lock().unwrap();
                    if cur_epoch.load(std::sync::atomic::Ordering::Acquire) == job_epoch {
                        g.requeue_move_on_failure(&wid, seq, x, y, 2);
                    }
                    return;
                }
                let ok = SetWindowPos(
                    target,
                    null_mut(),
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let mut g = geom.lock().unwrap();
                if cur_epoch.load(std::sync::atomic::Ordering::Acquire) != job_epoch
                    || g.current_move_seq(&wid) != seq
                {
                    return;
                }
                if ok == 0 {
                    // Preserve latest destination for bounded retry instead of dropping it;
                    // a newer move supersedes this entry via `deferred_moves.remove`.
                    g.requeue_move_on_failure(&wid, seq, x, y, 2);
                } else {
                    g.mark_move_completed(&wid, seq);
                }
            },
        );
        if submit_outcome != SubmitOutcome::Completed {
            self.geometry
                .lock()
                .unwrap()
                .requeue_move_on_failure(window_id, seq, x, y, 2);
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

    fn capture_window_snapshot(&self, window_id: &str) -> Option<deskpane_protocol::PreviewImage> {
        // Never capture while the console session is locked or showing UAC/LogonUI.
        if !deskpane_media_win::preview::unlocked() {
            return None;
        }
        let (hwnd, expected_pid, expected_ctime) = parse_window_id(window_id)?;
        verify_live_hwnd(hwnd, expected_pid, expected_ctime).ok()?;
        let raw_hwnd = hwnd as usize as HWND;
        let node = snapshot_single_hwnd(raw_hwnd, expected_pid)?;
        if !node.is_visible
            || node.is_minimized
            || node.is_cloaked
            || node.is_protected
            || node.is_elevated
        {
            return None;
        }

        // Verify window responsiveness before allocating a DIB or calling
        // PrintWindow, which can block indefinitely on a hung message loop.
        if !unsafe { is_window_responsive(raw_hwnd, 150) } {
            return None;
        }

        let (raw_rect, vis_rect) = unsafe { read_window_rects(raw_hwnd)? };
        let width = raw_rect.right.saturating_sub(raw_rect.left);
        let height = raw_rect.bottom.saturating_sub(raw_rect.top);
        if !(32..=16384).contains(&width) || !(32..=16384).contains(&height) {
            return None;
        }
        let raw_bounds = RemoteWindowRect {
            x: raw_rect.left,
            y: raw_rect.top,
            width: width as u32,
            height: height as u32,
        };
        let vis_bounds = RemoteWindowRect {
            x: vis_rect.left,
            y: vis_rect.top,
            width: vis_rect.right.saturating_sub(vis_rect.left).max(0) as u32,
            height: vis_rect.bottom.saturating_sub(vis_rect.top).max(0) as u32,
        };
        let (crop_x, crop_y, crop_w, crop_h) =
            crate::preview::compute_dwm_crop_region(raw_bounds, vis_bounds);

        struct OwnedDc(HDC);
        impl Drop for OwnedDc {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        let _ = DeleteDC(self.0);
                    }
                }
            }
        }
        struct OwnedBitmap(HBITMAP);
        impl Drop for OwnedBitmap {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        let _ = DeleteObject(self.0);
                    }
                }
            }
        }

        unsafe {
            let mem_dc = OwnedDc(CreateCompatibleDC(null_mut()));
            if mem_dc.0.is_null() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..std::mem::zeroed()
                },
                ..std::mem::zeroed()
            };
            let mut bits: *mut c_void = null_mut();
            let bitmap = OwnedBitmap(CreateDIBSection(
                mem_dc.0,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                null_mut(),
                0,
            ));
            if bitmap.0.is_null() || bits.is_null() {
                return None;
            }
            let pixel_count = (width as usize).checked_mul(height as usize)?;
            bits.cast::<u32>().write_bytes(0, pixel_count);
            let old = SelectObject(mem_dc.0, bitmap.0);
            if old.is_null() {
                return None;
            }
            let printed = PrintWindow(raw_hwnd, mem_dc.0, PW_RENDERFULLCONTENT);
            let _ = SelectObject(mem_dc.0, old);
            if GdiFlush() == 0 || printed == 0 {
                return None;
            }

            // Fail closed if the desktop locked, minimized, or gained display
            // protection while PrintWindow was executing.
            if !deskpane_media_win::preview::unlocked() || IsIconic(raw_hwnd) != 0 {
                return None;
            }
            let mut affinity: u32 = WDA_NONE;
            if GetWindowDisplayAffinity(raw_hwnd, &mut affinity) == 0 || affinity != WDA_NONE {
                return None;
            }

            let stride_words = width as usize;
            let words = std::slice::from_raw_parts(bits.cast::<u32>(), pixel_count);
            let mut first_word: Option<u32> = None;
            let mut varies = false;
            'check_usable: for row in (crop_y as usize)..((crop_y + crop_h) as usize) {
                let row_start = row * stride_words + crop_x as usize;
                let row_slice = &words[row_start..row_start + crop_w as usize];
                for &w in row_slice {
                    match first_word {
                        None => first_word = Some(w),
                        Some(first) if (w ^ first) & 0x00ff_ffff != 0 => {
                            varies = true;
                            break 'check_usable;
                        }
                        _ => {}
                    }
                }
            }
            if !varies {
                return None;
            }
            let bgra = std::slice::from_raw_parts(bits.cast::<u8>(), pixel_count * 4);
            let raw_stride = stride_words * 4;
            let crop_offset = (crop_y as usize) * raw_stride + (crop_x as usize) * 4;
            crate::preview::remote_app_snapshot_from_bgra(
                crop_w,
                crop_h,
                raw_stride,
                &bgra[crop_offset..],
            )
        }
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

        let class_name = query_window_class_name(hwnd);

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

        let app_pid = resolve_effective_app_pid(hwnd, pid, &class_name);
        let app_name = query_process_exe_path(app_pid)
            .and_then(|p| p.file_stem().and_then(|s| s.to_str()).map(ToString::to_string))
            .unwrap_or_else(|| class_name.clone());
        // Fail closed if either the hosting frame or the hosted UWP child process is elevated.
        let is_elevated = is_process_elevated(pid) || (app_pid != pid && is_process_elevated(app_pid));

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
        // Use the same snapshot as direct inspection. Let the shared
        // classifier decide which hidden or cloaked siblings still count.
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if let Some(node) = snapshot_single_hwnd(hwnd, pid) {
            out.push(node);
        }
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
        || name.contains("卸载")
        || name.contains("反安装")
        || name.contains("解除安装")
        || name.contains("修复")
        || name.contains("帮助")
        || name.contains("自述")
}

fn is_application_frame_window(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("ApplicationFrameWindow")
}

/// Resolves the hosted UWP `Windows.UI.Core.CoreWindow` PID inside an
/// `ApplicationFrameWindow` so catalog matching, display names, and elevation
/// checks reflect the real app instead of `ApplicationFrameHost.exe`.
/// Callers must keep the HWND's owning Win32 PID for `window_id` and WGC binding.
fn resolve_effective_app_pid(hwnd: HWND, raw_pid: u32, class_name: &str) -> u32 {
    if !is_application_frame_window(class_name) {
        return raw_pid;
    }
    let core_class = wide("Windows.UI.Core.CoreWindow");
    let mut child: HWND = null_mut();
    for _ in 0..16 {
        child = unsafe { FindWindowExW(hwnd, child, core_class.as_ptr(), null()) };
        if child.is_null() {
            break;
        }
        let mut child_pid = 0u32;
        unsafe { GetWindowThreadProcessId(child, &mut child_pid) };
        if child_pid != 0 && child_pid != raw_pid {
            return child_pid;
        }
    }
    raw_pid
}

fn matches_target_exe_name(candidate_exe: &str, target_exe: &str) -> bool {
    if candidate_exe.eq_ignore_ascii_case(target_exe) {
        return true;
    }
    // Windows 10/11 inbox launcher stubs redirect to a differently named packaged binary.
    target_exe.eq_ignore_ascii_case("calc.exe")
        && (candidate_exe.eq_ignore_ascii_case("calculatorapp.exe")
            || candidate_exe.eq_ignore_ascii_case("win32calc.exe")
            || candidate_exe.eq_ignore_ascii_case("calculator.exe"))
}

fn is_safe_foreground_for_attach(class_name: &str) -> bool {
    !matches!(
        class_name,
        "Shell_SystemDialog"
            | "Shell_SystemDialogProxy"
            | "ForegroundStaging"
            | "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
    )
}

unsafe fn query_window_class_name(hwnd: HWND) -> String {
    let mut class_buf = [0u16; 128];
    let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
    if class_len > 0 {
        String::from_utf16_lossy(&class_buf[..class_len as usize])
    } else {
        String::new()
    }
}

unsafe fn is_window_responsive(hwnd: HWND, timeout_ms: u32) -> bool {
    let mut result = 0usize;
    SendMessageTimeoutW(
        hwnd,
        WM_NULL,
        0,
        0,
        SMTO_ABORTIFHUNG | SMTO_BLOCK,
        timeout_ms,
        &mut result,
    ) != 0
}

/// Preserves foreground only when `fg_node` is an owned dialog/popup of `target`
/// or an explicit same-thread Win32 menu/dropdown (`#32768` / `ComboLBox`).
/// Independent borderless `WS_POPUP` main windows in the same process return `false`
/// so they never block activating `target`.
fn should_preserve_foreground_popup(
    target: &WindowNode,
    fg_node: &WindowNode,
    nodes: &[WindowNode],
    self_pid: u32,
) -> bool {
    if fg_node.hwnd == target.hwnd || fg_node.pid != target.pid {
        return false;
    }
    if is_directly_owned_by(target, fg_node, nodes, self_pid) {
        return true;
    }
    fg_node.thread_id == target.thread_id
        && fg_node.owner_hwnd == 0
        && is_explicit_menu_or_dropdown(fg_node)
}

unsafe fn read_window_rects(raw_hwnd: HWND) -> Option<(RECT, RECT)> {
    let mut raw_rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if GetWindowRect(raw_hwnd, &mut raw_rect) == 0 {
        return None;
    }
    let mut vis_rect = raw_rect;
    let _ = DwmGetWindowAttribute(
        raw_hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS as u32,
        (&mut vis_rect as *mut RECT).cast(),
        std::mem::size_of::<RECT>() as u32,
    );
    Some((raw_rect, vis_rect))
}

fn rect_to_bounds(r: RECT) -> BoundsRect {
    BoundsRect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

unsafe fn query_resize_monitor_info(
    raw_hwnd: HWND,
    pending_origin: Option<(i32, i32)>,
) -> (f64, f64, Option<RECT>) {
    let src_dpi = GetDpiForWindow(raw_hwnd);
    let source_dpi_scale = if src_dpi > 0 {
        f64::from(src_dpi) / 96.0
    } else {
        1.0
    };
    let monitor = if let Some((px, py)) = pending_origin {
        MonitorFromPoint(POINT { x: px, y: py }, MONITOR_DEFAULTTONEAREST)
    } else {
        MonitorFromWindow(raw_hwnd, MONITOR_DEFAULTTONEAREST)
    };
    let dest_dpi = if !monitor.is_null() {
        let mut mx = 0u32;
        let mut my = 0u32;
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut mx, &mut my) == 0 && mx > 0 {
            mx
        } else {
            src_dpi
        }
    } else {
        src_dpi
    };
    let dest_dpi_scale = if dest_dpi > 0 {
        f64::from(dest_dpi) / 96.0
    } else {
        source_dpi_scale
    };
    let mut mon_info: MONITORINFO = std::mem::zeroed();
    mon_info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let work_area = if !monitor.is_null() && GetMonitorInfoW(monitor, &mut mon_info) != 0 {
        Some(mon_info.rcWork)
    } else {
        None
    };
    (source_dpi_scale, dest_dpi_scale, work_area)
}

fn run_spawn_with_cleanup(
    spawn: impl FnOnce() -> (i32, u32),
    cleanup: impl FnOnce(),
) -> Result<(), LaunchError> {
    let (ok, err) = spawn();
    cleanup();
    if ok == 0 {
        Err(map_spawn_error_code(err))
    } else {
        Ok(())
    }
}

fn map_spawn_error_code(err: u32) -> LaunchError {
    if err == ERROR_ELEVATION_REQUIRED {
        LaunchError::Restricted("deskpane:app_window_elevated".into())
    } else {
        LaunchError::Failed("deskpane:app_launch_failed".into())
    }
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
            run_spawn_with_cleanup(
                || {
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
                    let err = if ok == 0 { GetLastError() } else { 0 };
                    (ok, err)
                },
                || {
                    if has_env {
                        let _ = DestroyEnvironmentBlock(env);
                    }
                    CloseHandle(user_token);
                },
            )?;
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
            return Err(map_spawn_error_code(unsafe { GetLastError() }));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localized_uninstall_and_setup_names_are_filtered() {
        assert!(is_disallowed_catalog_name("WeGame卸载"));
        assert!(is_disallowed_catalog_name("卸载某某软件"));
        assert!(is_disallowed_catalog_name("Uninstall Foo"));
        assert!(is_disallowed_catalog_name("App 修复工具"));
        assert!(!is_disallowed_catalog_name("WeGame"));
        assert!(!is_disallowed_catalog_name("Notepad"));
        assert!(!is_disallowed_catalog_name("Calculator"));
    }

    #[test]
    fn calc_stub_matches_packaged_calculator_executable() {
        assert!(matches_target_exe_name("CalculatorApp.exe", "calc.exe"));
        assert!(matches_target_exe_name("win32calc.exe", "calc.exe"));
        assert!(matches_target_exe_name("notepad.exe", "notepad.exe"));
        assert!(!matches_target_exe_name("ApplicationFrameHost.exe", "calc.exe"));
    }

    #[test]
    fn elevation_required_maps_to_restricted_elevated_reason() {
        assert!(matches!(
            map_spawn_error_code(ERROR_ELEVATION_REQUIRED),
            LaunchError::Restricted(msg) if msg == "deskpane:app_window_elevated"
        ));
        assert!(matches!(
            map_spawn_error_code(2),
            LaunchError::Failed(msg) if msg == "deskpane:app_launch_failed"
        ));
    }

    #[test]
    fn foreground_attach_skips_system_dialogs_and_shell() {
        assert!(!is_safe_foreground_for_attach("Shell_SystemDialog"));
        assert!(!is_safe_foreground_for_attach("Shell_SystemDialogProxy"));
        assert!(!is_safe_foreground_for_attach("Progman"));
        assert!(is_safe_foreground_for_attach("Notepad"));
        assert!(is_safe_foreground_for_attach("CabinetWClass"));
    }

    #[test]
    fn compensated_resize_adds_dwm_shadow_insets_and_clamps_to_work_area() {
        // Mirrors GTI 200% DPI Notepad: 20px horizontal and 10px vertical invisible shadow.
        let raw = BoundsRect { left: 0, top: 0, right: 2560, bottom: 1344 };
        let vis = BoundsRect { left: 10, top: 0, right: 2550, bottom: 1334 };
        let wa = BoundsRect { left: 0, top: 0, right: 3840, bottom: 2064 };
        let plan = compute_compensated_resize_rect(ResizeContext {
            raw,
            vis,
            work_area: Some(wa),
            req_width: 820,
            req_height: 560,
            source_dpi_scale: 2.0,
            dest_dpi_scale: 2.0,
            pending_raw_origin: None,
        });
        assert_eq!(plan.width, 840);
        assert_eq!(plan.height, 570);
        assert_eq!(plan.used_insets, (10, 0, 20, 10));
        assert!(!plan.move_origin);

        // When growing near the right/bottom edge, shift origin back inside work area.
        let edge_raw = BoundsRect { left: 3200, top: 1600, right: 3820, bottom: 2050 };
        let edge_vis = BoundsRect { left: 3210, top: 1600, right: 3810, bottom: 2040 };
        let edge = compute_compensated_resize_rect(ResizeContext {
            raw: edge_raw,
            vis: edge_vis,
            work_area: Some(wa),
            req_width: 1000,
            req_height: 800,
            source_dpi_scale: 2.0,
            dest_dpi_scale: 2.0,
            pending_raw_origin: None,
        });
        assert!(edge.move_origin);
        assert_eq!(edge.x, 2830);
        assert_eq!(edge.y, 1264);
        assert_eq!(edge.width, 1020);
        assert_eq!(edge.height, 810);

        // Equal-size requests are never skipped so queued async resizes stay FIFO-ordered.
        let same = compute_compensated_resize_rect(ResizeContext {
            raw,
            vis,
            work_area: Some(wa),
            req_width: 2540,
            req_height: 1334,
            source_dpi_scale: 2.0,
            dest_dpi_scale: 2.0,
            pending_raw_origin: None,
        });
        assert_eq!(same.width, 2560);
        assert_eq!(same.height, 1344);
        assert!(!same.move_origin);
    }

    #[test]
    fn pending_move_is_preserved_across_cross_monitor_resize_with_different_dpi() {
        // Window is still observed on Monitor 1 (raw 100, 100; 100% DPI), while moves
        // to raw B (2200, 100) and then raw C (4900, 100) on Monitor 2 (1920..5760, 200% DPI) are queued.
        let raw_old = BoundsRect { left: 100, top: 100, right: 916, bottom: 708 };
        let vis_old = BoundsRect { left: 108, top: 100, right: 908, bottom: 700 };
        let dest_wa = BoundsRect { left: 1920, top: 0, right: 5760, bottom: 2064 };
        let mut moves = PendingMoveTracker::default();
        moves.record("win:1", 1, (2200, 100));
        moves.record("win:1", 2, (4900, 100));

        assert_eq!(moves.target_for("win:1"), Some((4900, 100)));
        assert!(!moves.is_destination_settled("win:1"));

        // Completing move B (seq 1) pops only B and MUST preserve C (seq 2)!
        moves.complete_up_to("win:1", 1);
        assert_eq!(moves.target_for("win:1"), Some((4900, 100)));
        assert!(!moves.is_destination_settled("win:1"));

        // Resize fits on Monitor 2 without clamping: keep SWP_NOMOVE so the queued move lands.
        let fit = compute_compensated_resize_rect(ResizeContext {
            raw: raw_old,
            vis: vis_old,
            work_area: Some(dest_wa),
            req_width: 800,
            req_height: 600,
            source_dpi_scale: 1.0,
            dest_dpi_scale: 2.0,
            pending_raw_origin: moves.target_for("win:1"),
        });
        assert!(!fit.move_origin);
        assert_eq!(fit.width, 832);
        assert_eq!(fit.height, 616);
        assert_eq!(fit.used_insets, (16, 0, 32, 16));

        // Resize exceeds Monitor 2 right edge: clamp against Monitor 2 with 200% scaled insets.
        let clamped = compute_compensated_resize_rect(ResizeContext {
            raw: raw_old,
            vis: vis_old,
            work_area: Some(dest_wa),
            req_width: 1200,
            req_height: 800,
            source_dpi_scale: 1.0,
            dest_dpi_scale: 2.0,
            pending_raw_origin: moves.target_for("win:1"),
        });
        assert!(clamped.move_origin);
        assert_eq!(clamped.clamped_vis_x, 4560);
        assert_eq!(clamped.clamped_vis_y, 100);
        assert_eq!(clamped.x, 4544);
        assert_eq!(clamped.width, 1232);
        assert_eq!(clamped.height, 816);
        moves.record("win:1", 3, (clamped.x, clamped.y));

        // Completing C (seq 2) keeps clamped (seq 3); completing seq 3 clears queue.
        moves.complete_up_to("win:1", 2);
        assert_eq!(moves.target_for("win:1"), Some((4544, 100)));
        moves.complete_up_to("win:1", 3);
        assert_eq!(moves.target_for("win:1"), None);
        assert!(moves.is_destination_settled("win:1"));

        // Unstarted round trip A -> B -> A stays pending; completed round trip clears completely
        // so a subsequent local drag to C never gets pulled back to A.
        moves.record("win:1", 4, (2200, 100));
        moves.record("win:1", 5, (100, 100));
        assert_eq!(moves.target_for("win:1"), Some((100, 100)));
        assert!(!moves.is_destination_settled("win:1"));
        moves.complete_up_to("win:1", 5);
        assert_eq!(moves.target_for("win:1"), None);
        assert!(moves.is_destination_settled("win:1"));
    }

    #[test]
    fn mixed_dpi_resize_scales_insets_in_both_directions_and_corrects_after_settle() {
        let wa_200 = BoundsRect { left: 1920, top: 0, right: 5760, bottom: 2064 };
        let wa_100 = BoundsRect { left: 0, top: 0, right: 1920, bottom: 1040 };

        // 100% -> 200%: 16px horizontal inset scales to 32px near the right work-area edge.
        let grow = compute_compensated_resize_rect(ResizeContext {
            raw: BoundsRect { left: 100, top: 100, right: 916, bottom: 708 },
            vis: BoundsRect { left: 108, top: 100, right: 908, bottom: 700 },
            work_area: Some(wa_200),
            req_width: 800,
            req_height: 600,
            source_dpi_scale: 1.0,
            dest_dpi_scale: 2.0,
            pending_raw_origin: Some((5200, 100)),
        });
        assert!(grow.move_origin);
        assert_eq!(grow.clamped_vis_x, 4960);
        assert_eq!(grow.x, 4944);
        assert_eq!(grow.width, 832);
        assert_eq!(grow.height, 616);
        assert_eq!(grow.used_insets, (16, 0, 32, 16));

        // 200% -> 100%: 32px horizontal inset shrinks to 16px near the right work-area edge.
        let shrink = compute_compensated_resize_rect(ResizeContext {
            raw: BoundsRect { left: 2000, top: 100, right: 2832, bottom: 716 },
            vis: BoundsRect { left: 2016, top: 100, right: 2816, bottom: 700 },
            work_area: Some(wa_100),
            req_width: 800,
            req_height: 600,
            source_dpi_scale: 2.0,
            dest_dpi_scale: 1.0,
            pending_raw_origin: Some((1500, 100)),
        });
        assert!(shrink.move_origin);
        assert_eq!(shrink.clamped_vis_x, 1120);
        assert_eq!(shrink.x, 1112);
        assert_eq!(shrink.width, 816);
        assert_eq!(shrink.height, 608);
        assert_eq!(shrink.used_insets, (8, 0, 16, 8));

        // Correction must NOT retire before resize seq completes & outer matches,
        // even when visible size already equals 800x600.
        let corr_grow = PendingSizeCorrection {
            request_seq: 5,
            desired_vis: (800, 600),
            effective_target: (800, 600),
            issued_outer: (grow.width, grow.height),
            issued_insets: grow.used_insets,
            deferred_apply: false,
            retries_left: 2,
            stable_polls_left: 2,
        };
        assert!(!corr_grow.can_retire(4, (816, 608), (800, 600)));
        assert!(!corr_grow.can_retire(5, (816, 608), (800, 600)));
        assert!(corr_grow.can_retire(5, (832, 616), (800, 600)));
        assert!(corr_grow.needs_correction(5, 5, (8, 0, 16, 8), (816, 608)));
        assert!(corr_grow.needs_correction(5, 5, (12, 0, 24, 12), (808, 604)));
        assert!(!corr_grow.needs_correction(5, 4, (8, 0, 16, 8), (816, 608)));
        assert!(!corr_grow.needs_correction(6, 6, (8, 0, 16, 8), (816, 608)));
        assert!(!corr_grow.needs_correction(5, 5, grow.used_insets, (816, 608)));

        let corr_shrink = PendingSizeCorrection {
            request_seq: 7,
            desired_vis: (800, 600),
            effective_target: (800, 600),
            issued_outer: (shrink.width, shrink.height),
            issued_insets: shrink.used_insets,
            deferred_apply: false,
            retries_left: 2,
            stable_polls_left: 2,
        };
        assert!(!corr_shrink.can_retire(6, (832, 616), (800, 600)));
        assert!(corr_shrink.needs_correction(7, 7, (16, 0, 32, 16), (784, 592)));
        assert!(corr_shrink.needs_correction(7, 7, (12, 0, 24, 12), (792, 596)));
    }

    #[test]
    fn service_launch_error_survives_cleanup_clobbering_last_error() {
        let res = run_spawn_with_cleanup(
            || (0, ERROR_ELEVATION_REQUIRED),
            || unsafe {
                windows_sys::Win32::Foundation::SetLastError(0);
            },
        );
        assert!(matches!(
            res,
            Err(LaunchError::Restricted(ref reason)) if reason == "deskpane:app_window_elevated"
        ));
    }

    fn test_window_node(hwnd: u64, pid: u32, tid: u32, class_name: &str, title: &str) -> WindowNode {
        WindowNode {
            hwnd,
            pid,
            thread_id: tid,
            owner_hwnd: 0,
            root_owner_hwnd: 0,
            class_name: class_name.into(),
            is_popup: false,
            is_tool_window: false,
            is_app_window: true,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect { x: 0, y: 0, width: 800, height: 600 },
            title: title.into(),
            app_name: "TestApp".into(),
            dpi_scale: 1.0,
        }
    }

    #[test]
    fn foreground_popup_guard_distinguishes_owned_menus_from_sibling_main_windows() {
        let win_a = test_window_node(0x100, 5000, 1, "AppFrame", "Window A");
        let mut sibling_b = test_window_node(0x200, 5000, 1, "AppFrame", "Window B");
        sibling_b.is_popup = true;
        sibling_b.is_app_window = false;

        let mut owned_dialog = test_window_node(0x101, 5000, 1, "#32770", "Find");
        owned_dialog.owner_hwnd = 0x100;
        owned_dialog.root_owner_hwnd = 0x100;
        owned_dialog.is_popup = true;
        owned_dialog.is_app_window = false;

        let mut menu = test_window_node(0x102, 5000, 1, "#32768", "");
        menu.is_popup = true;
        menu.is_app_window = false;

        let nodes = vec![menu.clone(), owned_dialog.clone(), sibling_b.clone(), win_a.clone()];
        // Independent borderless WS_POPUP main window in same process must NOT suppress activation.
        assert!(!should_preserve_foreground_popup(&win_a, &sibling_b, &nodes, 9999));
        // Owned dialog and explicit Win32 menu MUST stay preserved.
        assert!(should_preserve_foreground_popup(&win_a, &owned_dialog, &nodes, 9999));
        assert!(should_preserve_foreground_popup(&win_a, &menu, &nodes, 9999));
    }

    #[test]
    fn focus_worker_returns_promptly_and_cancels_stale_activation_after_timeout() {
        let runner = BoundedFocusRunner::new();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let took_focus_after_timeout = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = took_focus_after_timeout.clone();
        let started = Instant::now();
        let outcome = runner.run(Duration::from_millis(80), move |token| {
            // Simulate an in-progress native operation already running when handoff occurs.
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
            if !token.is_cancelled() {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        assert!(entered_rx.recv_timeout(Duration::from_millis(500)).is_ok());
        assert_eq!(outcome, FocusDispatchOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_millis(500));

        // Simulate ownership handoff invalidating any in-progress focus token.
        runner.invalidate();

        // While stalled, another call fails fast without spawning extra threads.
        assert_eq!(
            runner.run(Duration::from_millis(40), |_| {}),
            FocusDispatchOutcome::Busy
        );

        // Once released, the cancelled job must NOT execute post-op focus activation,
        // and subsequent activations work normally.
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut recovered = false;
        while Instant::now() < deadline {
            if runner.run(Duration::from_millis(40), |_| {}) == FocusDispatchOutcome::Completed {
                recovered = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(recovered);
        assert!(!took_focus_after_timeout.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn split_stream_probe_budgets_survive_unresponsive_rounds_and_expire_independently() {
        let wid = "win:00001000:4100:1";
        for move_polls_first in [true, false] {
            let mut g = GeometryState::default();
            let mv_seq = g.bump_move_seq(wid);
            g.probe_budgets.reset_move(wid, mv_seq);
            g.move_submitters.insert(wid.into(), "stream-a".into());
            g.pending_moves.record(wid, mv_seq, (2000, 100));
            g.deferred_moves.insert(wid.into(), (mv_seq, 2000, 100, 3));

            let rs_seq = g.bump_resize_seq(wid);
            g.probe_budgets.reset_resize(wid, rs_seq);
            g.resize_submitters.insert(wid.into(), "stream-b".into());
            g.pending_size_corrections.insert(
                wid.into(),
                PendingSizeCorrection {
                    request_seq: rs_seq,
                    desired_vis: (1600, 900),
                    effective_target: (1600, 900),
                    issued_outer: (0, 0),
                    issued_insets: (0, 0, 0, 0),
                    deferred_apply: true,
                    retries_left: 3,
                    stable_polls_left: 2,
                },
            );

            // Two unresponsive rounds from BOTH active streams leave two attempts each.
            for _ in 0..2 {
                assert!(g.try_consume_owned_probe_budgets(wid, Some("stream-a")));
                assert!(g.try_consume_owned_probe_budgets(wid, Some("stream-b")));
            }
            assert!(g.deferred_moves.contains_key(wid));
            assert!(g.pending_size_corrections.contains_key(wid));

            // On recovery, whichever stream polls first proceeds and both operations survive.
            let order = if move_polls_first {
                ["stream-a", "stream-b"]
            } else {
                ["stream-b", "stream-a"]
            };
            assert!(g.try_consume_owned_probe_budgets(wid, Some(order[0])));
            assert!(g.deferred_moves.contains_key(wid));
            assert!(g.pending_size_corrections.contains_key(wid));
            assert!(g.try_consume_owned_probe_budgets(wid, Some(order[1])));
            assert!(g.deferred_moves.contains_key(wid));
            assert!(g.pending_size_corrections.contains_key(wid));

            // Exhausting stream A's remaining 4th attempt succeeds; the 5th expires
            // ONLY the move, never stream B's resize.
            assert!(g.try_consume_owned_probe_budgets(wid, Some("stream-a")));
            assert!(g.deferred_moves.contains_key(wid));
            assert!(!g.try_consume_owned_probe_budgets(wid, Some("stream-a")));
            assert!(!g.deferred_moves.contains_key(wid));
            assert!(g.current_move_seq(wid) > mv_seq);
            assert!(g.pending_size_corrections.contains_key(wid));
            assert_eq!(g.current_resize_seq(wid), rs_seq);

            // A fresh move submission gets a new sequence and full budget.
            let mv_seq_2 = g.bump_move_seq(wid);
            g.probe_budgets.reset_move(wid, mv_seq_2);
            g.move_submitters.insert(wid.into(), "stream-a".into());
            g.deferred_moves.insert(wid.into(), (mv_seq_2, 2100, 120, 3));
            for _ in 0..4 {
                assert!(g.try_consume_owned_probe_budgets(wid, Some("stream-a")));
            }
            assert!(g.deferred_moves.contains_key(wid));
        }
    }

    #[test]
    fn move_and_resize_failures_recover_without_stranding_or_stale_cancellation() {
        let wid = "win:00001000:4100:1";
        let mut g = GeometryState::default();

        // 1. First move records pending_moves then fails pre-write validation or spawn:
        //    must transition into bounded deferred_moves instead of stranding pending_moves.
        let mv1 = g.bump_move_seq(wid);
        g.move_submitters.insert(wid.into(), "stream-a".into());
        g.probe_budgets.reset_move(wid, mv1);
        g.pending_moves.record(wid, mv1, (2000, 100));
        assert!(g.requeue_move_on_failure(wid, mv1, 2000, 100, 2));
        assert!(g.deferred_moves.contains_key(wid));
        assert!(!g.pending_moves.is_destination_settled(wid));

        // Healthy polls (check without record_unresponsive_probe) must NOT burn budget.
        for _ in 0..6 {
            assert_eq!(
                g.check_owned_probe_targets(wid, Some("stream-a")),
                Some((Some(mv1), None))
            );
        }
        assert!(g.probe_budgets.has_move_budget(wid, mv1));

        // Retries exhausting clears pending_moves, owner, and budget so resize is unblocked.
        assert!(g.cancel_move_if_seq(wid, mv1));
        assert!(g.pending_moves.is_destination_settled(wid));
        assert!(!g.deferred_moves.contains_key(wid));
        assert!(!g.move_submitters.contains_key(wid));

        // 2. Stale failure or stale unresponsive probe from mv2 cannot affect mv3.
        let mv2 = g.bump_move_seq(wid);
        g.move_submitters.insert(wid.into(), "stream-a".into());
        g.probe_budgets.reset_move(wid, mv2);
        g.pending_moves.record(wid, mv2, (2100, 120));
        g.deferred_moves.insert(wid.into(), (mv2, 2100, 120, 2));
        let stale_probe = g.check_owned_probe_targets(wid, Some("stream-a"));
        assert_eq!(stale_probe, Some((Some(mv2), None)));

        let mv3 = g.bump_move_seq(wid);
        g.move_submitters.insert(wid.into(), "stream-b".into());
        g.probe_budgets.reset_move(wid, mv3);
        g.pending_moves.record(wid, mv3, (2200, 140));
        g.deferred_moves.insert(wid.into(), (mv3, 2200, 140, 2));

        assert!(!g.requeue_move_on_failure(wid, mv2, 2100, 120, 2));
        assert!(!g.cancel_move_if_seq(wid, mv2));
        g.record_unresponsive_probe(wid, Some("stream-a"), Some(mv2), None);
        assert!(g.deferred_moves.get(wid).is_some_and(|&(s, x, y, _)| (s, x, y) == (mv3, 2200, 140)));
        assert!(g.probe_budgets.has_move_budget(wid, mv3));

        // 3. Resize submission/validation failure marks deferred_apply true with bounded retries;
        //    stale resize failure cannot touch a newer resize sequence.
        let rs1 = g.bump_resize_seq(wid);
        g.resize_submitters.insert(wid.into(), "stream-b".into());
        g.probe_budgets.reset_resize(wid, rs1);
        g.pending_size_corrections.insert(
            wid.into(),
            PendingSizeCorrection {
                request_seq: rs1,
                desired_vis: (1600, 900),
                effective_target: (1600, 900),
                issued_outer: (1620, 910),
                issued_insets: (10, 0, 20, 10),
                deferred_apply: false,
                retries_left: 3,
                stable_polls_left: 2,
            },
        );
        assert!(g.requeue_resize_on_failure(wid, rs1, 2));
        let entry = g.pending_size_corrections.get(wid).unwrap();
        assert!(entry.deferred_apply);
        assert_eq!(entry.retries_left, 2);

        let rs2 = g.bump_resize_seq(wid);
        g.pending_size_corrections.insert(
            wid.into(),
            PendingSizeCorrection {
                request_seq: rs2,
                desired_vis: (1400, 800),
                effective_target: (1400, 800),
                issued_outer: (1420, 810),
                issued_insets: (10, 0, 20, 10),
                deferred_apply: false,
                retries_left: 3,
                stable_polls_left: 2,
            },
        );
        assert!(!g.requeue_resize_on_failure(wid, rs1, 2));
        assert!(!g.cancel_resize_if_seq(wid, rs1));
        assert_eq!(g.pending_size_corrections.get(wid).unwrap().request_seq, rs2);
        assert!(!g.pending_size_corrections.get(wid).unwrap().deferred_apply);
    }

    #[test]
    fn late_move_completion_clears_matching_deferred_move_without_clearing_newer() {
        let wid = "win:00001000:4100:1";
        let mut g = GeometryState::default();

        // 1. Move 1 times out and enters deferred_moves with its probe budget.
        let mv1 = g.bump_move_seq(wid);
        g.move_submitters.insert(wid.into(), "stream-a".into());
        g.probe_budgets.reset_move(wid, mv1);
        g.pending_moves.record(wid, mv1, (1800, 120));
        assert!(g.requeue_move_on_failure(wid, mv1, 1800, 120, 2));
        assert!(g.deferred_moves.contains_key(wid));
        assert!(!g.pending_moves.is_destination_settled(wid));

        // Original worker finishes late: must clear pending_moves, deferred_moves,
        // owner, and budget for mv1 so the next poll never replays the old move.
        g.mark_move_completed(wid, mv1);
        assert!(g.pending_moves.is_destination_settled(wid));
        assert!(!g.deferred_moves.contains_key(wid));
        assert!(!g.move_submitters.contains_key(wid));
        assert_eq!(g.check_owned_probe_targets(wid, Some("stream-a")), None);

        // 2. A newer deferred move (mv3) and its budget/owner must NOT be cleared
        //    when an older move (mv2) reports late completion.
        let mv2 = g.bump_move_seq(wid);
        let mv3 = g.bump_move_seq(wid);
        g.move_submitters.insert(wid.into(), "stream-b".into());
        g.probe_budgets.reset_move(wid, mv3);
        g.pending_moves.record(wid, mv3, (2200, 260));
        g.deferred_moves.insert(wid.into(), (mv3, 2200, 260, 2));

        g.mark_move_completed(wid, mv2);
        assert!(!g.pending_moves.is_destination_settled(wid));
        assert!(g
            .deferred_moves
            .get(wid)
            .is_some_and(|&(s, x, y, _)| (s, x, y) == (mv3, 2200, 260)));
        assert_eq!(
            g.move_submitters.get(wid).map(String::as_str),
            Some("stream-b")
        );
        assert_eq!(
            g.check_owned_probe_targets(wid, Some("stream-b")),
            Some((Some(mv3), None))
        );
    }
}
