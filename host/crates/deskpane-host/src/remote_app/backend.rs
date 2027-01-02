//! Platform abstraction and mock backend for remote single-application catalog,
//! safe launch by opaque `app_id`, window ownership inspection, and lifecycle control.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_media_win::capture::wgc::{compute_composite_layout, OwnedPopupRect};
use deskpane_protocol::{
    RemoteAppAudioIsolation, RemoteAppEntry, RemoteWindowInfo, RemoteWindowRect,
};

use super::ownership::{
    evaluate_audio_isolation, foreground_belongs_to_tree, hit_test_window_tree_with_foreground,
    independent_main_windows, is_independent_main_window, is_valid_main_window_identity,
    owned_popups_for_with_foreground, HitTestOutcome, WindowNode,
};

/// Minimum continuous presence before a newly appeared window is bound.
/// Splash screens and re-created main windows (same PID / executable) must
/// not be captured as if they were the app's stable main window.
pub const LAUNCH_WINDOW_STABILITY: Duration = Duration::from_millis(350);

/// Tracks whether one candidate HWND has been present continuously for
/// [`LAUNCH_WINDOW_STABILITY`]. A disappearance or a different HWND restarts
/// the stability window, so a splash that swaps for the real main window
/// gets a fresh window instead of being bound (or closing the session).
#[derive(Debug, Default, Clone, Copy)]
pub struct LaunchWindowStability {
    pending: Option<(u64, Instant)>,
}

impl LaunchWindowStability {
    /// The deadline limits discovery. Only a candidate already present at
    /// the deadline may finish its stability check afterwards.
    pub fn observe_until(
        &mut self, now: Instant, deadline: Instant, candidate: Option<u64>,
    ) -> Result<bool, LaunchError> {
        if now >= deadline && !self.pending.is_some_and(|(hwnd, _)| Some(hwnd) == candidate) {
            return Err(LaunchError::Timeout("deskpane:app_launch_timeout".into()));
        }
        Ok(self.observe(now, candidate))
    }

    /// Observe the current best candidate (if any). Returns true only when
    /// the same HWND has been observed continuously for at least the
    /// stability interval.
    pub fn observe(&mut self, now: Instant, candidate: Option<u64>) -> bool {
        let Some(hwnd) = candidate else {
            self.pending = None;
            return false;
        };
        match self.pending {
            Some((seen, first_seen)) if seen == hwnd => {
                now.duration_since(first_seen) >= LAUNCH_WINDOW_STABILITY
            }
            _ => {
                self.pending = Some((hwnd, now));
                false
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct WindowInspection {
    pub info: RemoteWindowInfo,
    pub audio_isolation: RemoteAppAudioIsolation,
    pub foreground_in_tree: bool,
    pub alive: bool,
}

#[derive(Debug, Clone)]
pub enum LaunchError {
    NotFound(String),
    Restricted(String),
    Timeout(String),
    Failed(String),
}

pub trait RemoteAppBackend: Send + Sync {
    fn supported(&self) -> bool;
    fn process_audio_supported(&self) -> bool;
    fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String>;
    fn list_windows(&self) -> Result<Vec<RemoteWindowInfo>, String>;
    fn launch_app(&self, app_id: &str) -> Result<RemoteWindowInfo, LaunchError>;
    fn inspect_window(&self, window_id: &str) -> Option<WindowInspection>;
    fn hit_test(&self, window_id: &str, desktop_x: i32, desktop_y: i32) -> HitTestOutcome;
    fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String>;
    fn resize_window(&self, window_id: &str, width: u32, height: u32)
        -> Result<RemoteWindowInfo, String>;
    /// Fast non-blocking check for whether `window_id` has pending deferred
    /// geometry or size-correction work so idle polling never probes or locks.
    fn has_pending_geometry(&self, _window_id: &str) -> bool {
        false
    }
    /// Probes responsiveness and advances the bounded probe budget **outside**
    /// `handoff_mu`. Returns `true` when ready to call `apply_pending_size_correction`
    /// under `with_app_control`.
    fn prepare_pending_geometry(&self, window_id: &str) -> bool {
        self.has_pending_geometry(window_id)
    }
    /// Submitter-scoped variant so only the stream that owns the latest pending
    /// move/resize spends the probe budget or triggers expiry.
    fn prepare_pending_geometry_for(&self, window_id: &str, _submitter: &str) -> bool {
        self.prepare_pending_geometry(window_id)
    }
    /// Applies a bounded post-settle corrective resize if a mixed-DPI move changed
    /// actual frame insets from the estimate used to issue the resize. Callers must
    /// hold app control (`with_app_control`) before invoking.
    fn apply_pending_size_correction(&self, _window_id: &str) -> Option<RemoteWindowInfo> {
        None
    }
    /// Records which session is submitting the next move/resize on `window_id`
    /// so closing one stream never cancels another stream's pending work.
    fn set_geometry_submitter(&self, _window_id: &str, _submitter: &str) {}
    /// Invalidates any pending background geometry work for `window_id`
    /// (e.g. when control changes hands).
    fn cancel_pending_geometry(&self, _window_id: &str) {}
    /// Invalidates only pending geometry work submitted by `submitter`.
    fn cancel_pending_geometry_for(&self, window_id: &str, _submitter: &str) {
        self.cancel_pending_geometry(window_id);
    }
    fn move_window(&self, window_id: &str, x: i32, y: i32) -> Result<RemoteWindowInfo, String>;
    /// Requests graceful close (`WM_CLOSE` on Windows) so unsaved-work prompts remain intact.
    fn request_quit_window(&self, window_id: &str) -> Result<bool, String>;
    /// Captures one static lightly-frosted preview image of a running window.
    /// Returns `None` when the window is minimized, protected, elevated,
    /// unattachable, or capture is unavailable. Never bypasses OS protection.
    fn capture_window_snapshot(&self, _window_id: &str) -> Option<deskpane_protocol::PreviewImage> {
        None
    }
}

/// Default backend for unsupported / headless hosts (e.g. macOS/Linux Host for now).
#[derive(Default)]
pub struct UnsupportedRemoteAppBackend;

impl RemoteAppBackend for UnsupportedRemoteAppBackend {
    fn supported(&self) -> bool {
        false
    }

    fn process_audio_supported(&self) -> bool {
        false
    }

    fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
        Err("deskpane:app_unsupported_host".into())
    }

    fn list_windows(&self) -> Result<Vec<RemoteWindowInfo>, String> {
        Err("deskpane:app_unsupported_host".into())
    }

    fn launch_app(&self, _app_id: &str) -> Result<RemoteWindowInfo, LaunchError> {
        Err(LaunchError::Failed("deskpane:app_unsupported_host".into()))
    }

    fn inspect_window(&self, _window_id: &str) -> Option<WindowInspection> {
        None
    }

    fn hit_test(&self, _window_id: &str, _desktop_x: i32, _desktop_y: i32) -> HitTestOutcome {
        HitTestOutcome::OutsideWindowTree
    }

    fn focus_window(&self, _window_id: &str, _restore: bool) -> Result<(), String> {
        Err("deskpane:app_unsupported_host".into())
    }

    fn resize_window(
        &self,
        _window_id: &str,
        _width: u32,
        _height: u32,
    ) -> Result<RemoteWindowInfo, String> {
        Err("deskpane:app_unsupported_host".into())
    }

    fn move_window(&self, _window_id: &str, _x: i32, _y: i32) -> Result<RemoteWindowInfo, String> {
        Err("deskpane:app_unsupported_host".into())
    }

    fn request_quit_window(&self, _window_id: &str) -> Result<bool, String> {
        Err("deskpane:app_unsupported_host".into())
    }
}

pub fn create_default_remote_app_backend(
    use_mock: bool,
    service_mode: bool,
) -> Arc<dyn RemoteAppBackend> {
    if use_mock {
        return Arc::new(MockRemoteAppBackend::with_sample_apps());
    }
    #[cfg(windows)]
    {
        Arc::new(super::windows::WindowsRemoteAppBackend::new(service_mode))
    }
    #[cfg(not(windows))]
    {
        let _ = service_mode;
        Arc::new(UnsupportedRemoteAppBackend)
    }
}

/// Helper converting a `WindowNode` + optional owned popups into wire `RemoteWindowInfo`.
pub fn window_node_to_info(
    node: &WindowNode,
    window_id: String,
    app_id: Option<String>,
    popups: &[&WindowNode],
) -> RemoteWindowInfo {
    let (attachable, unavailable_reason) = if node.is_elevated {
        (false, Some("deskpane:app_window_elevated".into()))
    } else if node.is_protected {
        (false, Some("deskpane:app_window_protected".into()))
    } else if !node.is_visible
        || node.is_cloaked
        || (!node.is_minimized
            && (node.title.trim().is_empty() || node.rect.width < 32 || node.rect.height < 32))
    {
        (false, Some("deskpane:app_window_unavailable".into()))
    } else {
        (true, None)
    };
    // Use the exact same halo/canvas bounds as WGC (`compute_composite_layout`) so
    // far-offscreen or runaway owned dialogs excluded from capture never inflate
    // `effective_rect` for input mapping.
    let composite_rect = if popups.is_empty() {
        None
    } else {
        let popup_rects: Vec<OwnedPopupRect> = popups
            .iter()
            .map(|p| OwnedPopupRect {
                hwnd: p.hwnd,
                rect: p.rect,
            })
            .collect();
        compute_composite_layout(node.rect, &popup_rects).and_then(|layout| {
            if layout.popups.is_empty() {
                None
            } else {
                (layout.composite_rect != node.rect).then_some(layout.composite_rect)
            }
        })
    };
    RemoteWindowInfo {
        window_id,
        hwnd: node.hwnd,
        pid: node.pid,
        app_id,
        app_name: node.app_name.clone(),
        title: node.title.clone(),
        x: node.rect.x,
        y: node.rect.y,
        width: node.rect.width,
        height: node.rect.height,
        dpi_scale: node.dpi_scale,
        minimized: node.is_minimized,
        elevated: node.is_elevated,
        protected: node.is_protected,
        attachable,
        unavailable_reason,
        composite_rect,
    }
}

/// Deterministic, stateful cross-platform mock backend used for integration tests
/// and `--mock-desktop` runs.
#[derive(Debug, Default)]
pub struct MockRemoteAppState {
    pub catalog: Vec<RemoteAppEntry>,
    /// Z-ordered window nodes (index 0 = topmost).
    pub nodes: Vec<WindowNode>,
    pub window_ids: HashMap<u64, String>,
    pub window_app_ids: HashMap<u64, String>,
    pub foreground_hwnd: u64,
    pub next_hwnd: u64,
    pub next_pid: u32,
    pub process_audio_supported: bool,
    pub service_mode: bool,
    /// When true, `request_quit_window` leaves the window open (simulating a Save prompt).
    pub quit_prompts_save: HashMap<String, bool>,
    pub quit_requests: Vec<String>,
    pub focus_requests: Vec<(String, bool)>,
    /// Simulate Windows restoring a window while denying foreground activation.
    pub restore_without_focus: bool,
    /// Simulate an application moving or resizing itself on activation.
    pub next_focus_rect: Option<RemoteWindowRect>,
    pub resize_requests: Vec<(String, u32, u32)>,
    pub move_requests: Vec<(String, i32, i32)>,
    /// Optional explicit snapshots returned by `capture_window_snapshot` (keyed by window_id).
    pub window_snapshots: HashMap<String, deskpane_protocol::PreviewImage>,
    /// When true (default in `with_sample_apps`), synthesizes a lightly-frosted
    /// preview for eligible windows that have no explicit override.
    pub synthesize_snapshots: bool,
    /// Optional delay inside `capture_window_snapshot` for concurrency/timeout tests.
    pub snapshot_delay: Option<Duration>,
    /// Window IDs passed to `capture_window_snapshot` (for asserting stuck windows are skipped).
    pub snapshot_calls: Vec<String>,
}

pub type MockSnapshotHook = Arc<dyn Fn(&str) + Send + Sync>;

pub struct MockRemoteAppBackend {
    pub state: Mutex<MockRemoteAppState>,
    /// Optional per-call hook invoked inside `capture_window_snapshot` (outside `state` lock).
    pub on_snapshot: Mutex<Option<MockSnapshotHook>>,
}

impl Default for MockRemoteAppBackend {
    fn default() -> Self {
        Self::with_sample_apps()
    }
}

impl MockRemoteAppBackend {
    pub fn with_sample_apps() -> Self {
        let mut st = MockRemoteAppState {
            catalog: vec![
                RemoteAppEntry {
                    app_id: "app:notepad".into(),
                    name: "Notepad".into(),
                    publisher: Some("Microsoft".into()),
                    category: Some("Accessories".into()),
                    launchable: true,
                },
                RemoteAppEntry {
                    app_id: "app:calculator".into(),
                    name: "Calculator".into(),
                    publisher: Some("Microsoft".into()),
                    category: Some("Accessories".into()),
                    launchable: true,
                },
                RemoteAppEntry {
                    app_id: "app:editor".into(),
                    name: "Code Editor".into(),
                    publisher: Some("DeskPane Test".into()),
                    category: Some("Development".into()),
                    launchable: true,
                },
            ],
            nodes: vec![WindowNode {
                hwnd: 0x1000,
                pid: 4100,
                thread_id: 100,
                owner_hwnd: 0,
                root_owner_hwnd: 0,
                class_name: "Notepad".into(),
                is_popup: false,
                is_tool_window: false,
                is_app_window: true,
                is_visible: true,
                is_minimized: false,
                is_cloaked: false,
                is_elevated: false,
                is_protected: false,
                rect: RemoteWindowRect {
                    x: 120,
                    y: 90,
                    width: 960,
                    height: 640,
                },
                title: "Existing Document - Notepad".into(),
                app_name: "Notepad".into(),
                dpi_scale: 1.0,
            }],
            window_ids: HashMap::new(),
            window_app_ids: HashMap::new(),
            foreground_hwnd: 0x1000,
            next_hwnd: 0x2000,
            next_pid: 4200,
            process_audio_supported: true,
            service_mode: false,
            quit_prompts_save: HashMap::new(),
            quit_requests: Vec::new(),
            focus_requests: Vec::new(),
            restore_without_focus: false,
            next_focus_rect: None,
            resize_requests: Vec::new(),
            move_requests: Vec::new(),
            window_snapshots: HashMap::new(),
            synthesize_snapshots: true,
            snapshot_delay: None,
            snapshot_calls: Vec::new(),
        };
        st.window_ids
            .insert(0x1000, "win:00001000:4100:1".into());
        st.window_app_ids.insert(0x1000, "app:notepad".into());
        Self {
            state: Mutex::new(st),
            on_snapshot: Mutex::new(None),
        }
    }

    pub fn add_window(&self, node: WindowNode, app_id: Option<String>) -> String {
        let mut st = self.state.lock().unwrap();
        let id = format!("win:{:08x}:{}:1", node.hwnd, node.pid);
        st.window_ids.insert(node.hwnd, id.clone());
        if let Some(aid) = app_id {
            st.window_app_ids.insert(node.hwnd, aid);
        }
        st.nodes.insert(0, node);
        id
    }

    fn find_by_window_id<'a>(
        st: &'a MockRemoteAppState,
        window_id: &str,
    ) -> Option<&'a WindowNode> {
        let hwnd = st
            .window_ids
            .iter()
            .find_map(|(&h, id)| (id == window_id).then_some(h))?;
        st.nodes.iter().find(|n| n.hwnd == hwnd)
    }
}

impl RemoteAppBackend for MockRemoteAppBackend {
    fn supported(&self) -> bool {
        true
    }

    fn process_audio_supported(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.process_audio_supported && !st.service_mode
    }

    fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
        Ok(self.state.lock().unwrap().catalog.clone())
    }

    fn list_windows(&self) -> Result<Vec<RemoteWindowInfo>, String> {
        let st = self.state.lock().unwrap();
        let fg = (st.foreground_hwnd != 0).then_some(st.foreground_hwnd);
        let mains = independent_main_windows(&st.nodes, 0);
        Ok(mains
            .into_iter()
            .map(|n| {
                let id = st
                    .window_ids
                    .get(&n.hwnd)
                    .cloned()
                    .unwrap_or_else(|| format!("win:{:08x}:{}:1", n.hwnd, n.pid));
                let popups = owned_popups_for_with_foreground(n, &st.nodes, 0, fg);
                window_node_to_info(n, id, st.window_app_ids.get(&n.hwnd).cloned(), &popups)
            })
            .collect())
    }

    fn launch_app(&self, app_id: &str) -> Result<RemoteWindowInfo, LaunchError> {
        let mut st = self.state.lock().unwrap();
        let entry = st
            .catalog
            .iter()
            .find(|a| a.app_id == app_id && a.launchable)
            .cloned()
            .ok_or_else(|| LaunchError::NotFound("deskpane:app_not_found".into()))?;

        let hwnd = st.next_hwnd;
        st.next_hwnd += 0x100;
        let pid = st.next_pid;
        st.next_pid += 1;
        let offset = ((pid % 5) as i32) * 40;
        let node = WindowNode {
            hwnd,
            pid,
            thread_id: pid,
            owner_hwnd: 0,
            root_owner_hwnd: 0,
            class_name: "MockAppWindow".into(),
            is_popup: false,
            is_tool_window: false,
            is_app_window: true,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x: 160 + offset,
                y: 120 + offset,
                width: 960,
                height: 640,
            },
            title: format!("Untitled - {}", entry.name),
            app_name: entry.name.clone(),
            dpi_scale: 1.0,
        };
        let window_id = format!("win:{hwnd:08x}:{pid}:1");
        st.window_ids.insert(hwnd, window_id.clone());
        st.window_app_ids.insert(hwnd, entry.app_id.clone());
        st.nodes.insert(0, node.clone());
        st.foreground_hwnd = hwnd;

        Ok(window_node_to_info(&node, window_id, Some(entry.app_id), &[]))
    }

    fn inspect_window(&self, window_id: &str) -> Option<WindowInspection> {
        let st = self.state.lock().unwrap();
        let node = Self::find_by_window_id(&st, window_id)?;
        // Reject structural non-main windows (e.g. owned #32770 dialogs), while keeping
        // temporarily hidden, cloaked, or untitled live main windows alive as Unavailable.
        if !is_valid_main_window_identity(node, 0) {
            return None;
        }
        let fg = (st.foreground_hwnd != 0).then_some(st.foreground_hwnd);
        let popups = owned_popups_for_with_foreground(node, &st.nodes, 0, fg);
        let info = window_node_to_info(
            node,
            window_id.to_string(),
            st.window_app_ids.get(&node.hwnd).cloned(),
            &popups,
        );
        let audio_isolation = evaluate_audio_isolation(
            node,
            &st.nodes,
            0,
            st.service_mode,
            st.process_audio_supported,
        );
        let foreground_in_tree =
            foreground_belongs_to_tree(node, st.foreground_hwnd, &st.nodes, 0);
        Some(WindowInspection {
            info,
            audio_isolation,
            foreground_in_tree,
            alive: true,
        })
    }

    fn hit_test(&self, window_id: &str, desktop_x: i32, desktop_y: i32) -> HitTestOutcome {
        let st = self.state.lock().unwrap();
        let Some(node) = Self::find_by_window_id(&st, window_id) else {
            return HitTestOutcome::OutsideWindowTree;
        };
        if !is_independent_main_window(node, 0) {
            return HitTestOutcome::OutsideWindowTree;
        }
        let fg = (st.foreground_hwnd != 0).then_some(st.foreground_hwnd);
        hit_test_window_tree_with_foreground(node, desktop_x, desktop_y, &st.nodes, 0, fg)
    }

    fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let hwnd = st
            .window_ids
            .iter()
            .find_map(|(&h, id)| (id == window_id).then_some(h))
            .ok_or_else(|| "deskpane:app_window_closed".to_string())?;
        if let Some(pos) = st.nodes.iter().position(|n| n.hwnd == hwnd) {
            let mut node = st.nodes.remove(pos);
            if restore {
                node.is_minimized = false;
            }
            if let Some(rect) = st.next_focus_rect.take() {
                node.rect = rect;
            }
            st.nodes.insert(0, node);
            if !restore || !st.restore_without_focus {
                st.foreground_hwnd = hwnd;
            }
            st.focus_requests.push((window_id.to_string(), restore));
            Ok(())
        } else {
            Err("deskpane:app_window_closed".into())
        }
    }

    fn resize_window(
        &self,
        window_id: &str,
        width: u32,
        height: u32,
    ) -> Result<RemoteWindowInfo, String> {
        let mut st = self.state.lock().unwrap();
        let hwnd = st
            .window_ids
            .iter()
            .find_map(|(&h, id)| (id == window_id).then_some(h))
            .ok_or_else(|| "deskpane:app_window_closed".to_string())?;
        let node = st
            .nodes
            .iter_mut()
            .find(|n| n.hwnd == hwnd)
            .ok_or_else(|| "deskpane:app_window_closed".to_string())?;
        node.rect.width = width;
        node.rect.height = height;
        let cloned = node.clone();
        st.resize_requests
            .push((window_id.to_string(), width, height));
        let popups = owned_popups_for_with_foreground(
            &cloned,
            &st.nodes,
            0,
            (st.foreground_hwnd != 0).then_some(st.foreground_hwnd),
        );
        Ok(window_node_to_info(
            &cloned,
            window_id.to_string(),
            st.window_app_ids.get(&hwnd).cloned(),
            &popups,
        ))
    }

    fn move_window(&self, window_id: &str, x: i32, y: i32) -> Result<RemoteWindowInfo, String> {
        let mut st = self.state.lock().unwrap();
        let hwnd = st
            .window_ids
            .iter()
            .find_map(|(&h, id)| (id == window_id).then_some(h))
            .ok_or_else(|| "deskpane:app_window_closed".to_string())?;
        let node = st
            .nodes
            .iter_mut()
            .find(|n| n.hwnd == hwnd)
            .ok_or_else(|| "deskpane:app_window_closed".to_string())?;
        node.rect.x = x;
        node.rect.y = y;
        let cloned = node.clone();
        st.move_requests.push((window_id.to_string(), x, y));
        let popups = owned_popups_for_with_foreground(
            &cloned,
            &st.nodes,
            0,
            (st.foreground_hwnd != 0).then_some(st.foreground_hwnd),
        );
        Ok(window_node_to_info(
            &cloned,
            window_id.to_string(),
            st.window_app_ids.get(&hwnd).cloned(),
            &popups,
        ))
    }

    fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
        let mut st = self.state.lock().unwrap();
        let hwnd = st
            .window_ids
            .iter()
            .find_map(|(&h, id)| (id == window_id).then_some(h))
            .ok_or_else(|| "deskpane:app_window_closed".to_string())?;
        st.quit_requests.push(window_id.to_string());
        if st.quit_prompts_save.get(window_id).copied().unwrap_or(false) {
            return Ok(false);
        }
        st.nodes.retain(|n| n.hwnd != hwnd && n.owner_hwnd != hwnd && n.root_owner_hwnd != hwnd);
        st.window_ids.remove(&hwnd);
        st.window_app_ids.remove(&hwnd);
        Ok(true)
    }

    fn capture_window_snapshot(&self, window_id: &str) -> Option<deskpane_protocol::PreviewImage> {
        let hook = self.on_snapshot.lock().unwrap().clone();
        let (delay, explicit, synthetic) = {
            let mut st = self.state.lock().unwrap();
            st.snapshot_calls.push(window_id.to_string());
            let node = Self::find_by_window_id(&st, window_id)?;
            if !node.is_visible
                || node.is_minimized
                || node.is_cloaked
                || node.is_protected
                || node.is_elevated
                || node.rect.width < 32
                || node.rect.height < 32
            {
                return None;
            }
            let explicit = st.window_snapshots.get(window_id).cloned();
            let synthetic = if explicit.is_none() && st.synthesize_snapshots {
                Some((node.app_name.clone(), node.rect.width, node.rect.height))
            } else {
                None
            };
            (st.snapshot_delay, explicit, synthetic)
        };
        if let Some(hook) = hook {
            hook(window_id);
        }
        if let Some(d) = delay {
            std::thread::sleep(d);
        }
        if explicit.is_some() {
            return explicit;
        }
        let (app_name, w, h) = synthetic?;
        let (sw, sh) = crate::preview::fit_dimensions(w, h, 320, 200);
        let bgra = synthesize_mock_window_bgra(&app_name, sw, sh);
        crate::preview::remote_app_snapshot_from_bgra(sw, sh, sw as usize * 4, &bgra)
    }
}

fn synthesize_mock_window_bgra(app_name: &str, w: u32, h: u32) -> Vec<u8> {
    // Deterministic tasteful palette per application name so tests and mock
    // previews show distinct, recognizable window layouts.
    let hash = app_name.bytes().fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(u32::from(b)));
    let accent = match hash % 5 {
        0 => [37u8, 99, 235],
        1 => [16, 185, 129],
        2 => [245, 158, 11],
        3 => [139, 92, 246],
        _ => [236, 72, 153],
    };
    let dark_theme = hash % 2 == 0;
    let (bg, bar, side, card) = if dark_theme {
        ([26u8, 31, 44], [19, 23, 34], [22, 27, 39], [40, 48, 66])
    } else {
        ([244u8, 246, 250], [226, 232, 240], [235, 240, 247], [255, 255, 255])
    };
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let bar_h = (h / 8).max(10);
    let side_w = w / 4;
    for y in 0..h {
        for x in 0..w {
            let rgb = if y < bar_h {
                if x < w / 6 { accent } else { bar }
            } else if x < side_w {
                side
            } else if y > bar_h + h / 10
                && y < (h * 4) / 5
                && x > side_w + w / 16
                && x < (w * 15) / 16
            {
                if y < bar_h + h / 4 { accent } else { card }
            } else {
                bg
            };
            let i = ((y * w + x) * 4) as usize;
            buf[i] = rgb[2];
            buf[i + 1] = rgb[1];
            buf[i + 2] = rgb[0];
            buf[i + 3] = 255;
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_launch_gets_full_stability_check_without_extending_discovery() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(8);
        let mut late = LaunchWindowStability::default();
        assert!(!late.observe_until(start + Duration::from_millis(7800), deadline, Some(1)).unwrap());
        assert!(!late.observe_until(deadline, deadline, Some(1)).unwrap());
        assert!(late.observe_until(deadline + Duration::from_millis(150), deadline, Some(1)).unwrap());
        for candidate in [None, Some(2)] {
            assert!(matches!(late.observe_until(deadline, deadline, candidate), Err(LaunchError::Timeout(_))));
        }
        assert!(LaunchWindowStability::default().observe_until(deadline, deadline, Some(2)).is_err());
    }

    #[test]
    fn splash_replaced_just_before_deadline_does_not_lend_time_to_main_window() {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut tracker = LaunchWindowStability::default();
        assert!(!tracker.observe_until(deadline - Duration::from_millis(300), deadline, Some(1)).unwrap());
        assert!(!tracker.observe_until(deadline - Duration::from_millis(10), deadline, Some(2)).unwrap());
        assert!(!tracker.observe_until(deadline + Duration::from_millis(100), deadline, Some(2)).unwrap());
        assert!(tracker.observe_until(deadline + Duration::from_millis(340), deadline, Some(2)).unwrap());
    }

    #[test]
    fn launch_candidate_must_persist_for_stability_window() {
        let t0 = Instant::now();
        let mut stability = LaunchWindowStability::default();
        assert!(!stability.observe(t0, Some(0x100)));
        assert!(!stability.observe(t0 + Duration::from_millis(100), Some(0x100)));
        assert!(!stability.observe(
            t0 + LAUNCH_WINDOW_STABILITY - Duration::from_millis(1),
            Some(0x100)
        ));
        assert!(stability.observe(t0 + LAUNCH_WINDOW_STABILITY, Some(0x100)));
    }

    #[test]
    fn splash_replacement_restarts_stability_and_disappearance_clears_it() {
        let t0 = Instant::now();
        let mut stability = LaunchWindowStability::default();
        assert!(!stability.observe(t0, Some(0x100))); // splash
        // Splash swaps for the real main window: fresh stability window.
        assert!(!stability.observe(t0 + Duration::from_millis(200), Some(0x200)));
        assert!(!stability.observe(t0 + Duration::from_millis(400), Some(0x200)));
        assert!(stability.observe(t0 + Duration::from_millis(550), Some(0x200)));
        // A transient disappearance resets the tracker.
        assert!(!stability.observe(t0 + Duration::from_millis(600), None));
        assert!(!stability.observe(t0 + Duration::from_millis(700), Some(0x200)));
        assert!(stability.observe(t0 + Duration::from_millis(1050), Some(0x200)));
    }
}
