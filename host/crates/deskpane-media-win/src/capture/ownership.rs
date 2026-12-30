//! Shared cross-platform window classification, ownership tree, hit-testing,
//! focus validation, and process audio isolation rules for single-application
//! capture (WGC) and Host sessions.
//!
//! Both `deskpane-media-win::capture::wgc` and `deskpane-host::remote_app` use
//! this exact module so capture composition and session input/focus ownership
//! can never disagree about which windows belong to a bound main window.

use deskpane_protocol::{RemoteAppAudioIsolation, RemoteWindowRect};

/// Snapshot of one Win32 top-level window in z-order (index 0 = topmost).
#[derive(Debug, Clone, PartialEq)]
pub struct WindowNode {
    pub hwnd: u64,
    pub pid: u32,
    pub thread_id: u32,
    pub owner_hwnd: u64,
    pub root_owner_hwnd: u64,
    pub class_name: String,
    pub is_popup: bool,
    pub is_tool_window: bool,
    pub is_app_window: bool,
    pub is_visible: bool,
    pub is_minimized: bool,
    pub is_cloaked: bool,
    pub is_elevated: bool,
    pub is_protected: bool,
    pub rect: RemoteWindowRect,
    pub title: String,
    pub app_name: String,
    pub dpi_scale: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTestOutcome {
    /// Point lands directly on the bound main window or one of its owned popups/dialogs.
    Allowed { hit_hwnd: u64 },
    /// Point lies outside the main window and all owned popups (e.g. empty corner of union box).
    OutsideWindowTree,
    /// An unrelated window sits above the bound window tree at this coordinate.
    Occluded { occluding_hwnd: u64 },
}

const IGNORED_SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "Windows.UI.Core.CoreWindow",
    "ForegroundStaging",
    "ApplicationManager_DesktopShellWindow",
    "MultitaskingViewFrame",
];

/// Structural identity check for an independent top-level main application window,
/// independent of transient visibility, cloaking, title, or size changes.
///
/// Always rejects owned dialogs (such as `#32770` with `owner_hwnd != 0`),
/// tool-only windows, shell chrome, and `self_pid`.
pub fn is_valid_main_window_identity(node: &WindowNode, self_pid: u32) -> bool {
    if node.hwnd == 0 || node.pid == 0 || node.pid == self_pid {
        return false;
    }
    if node.owner_hwnd != 0 {
        return false;
    }
    if node.is_tool_window && !node.is_app_window {
        return false;
    }
    if IGNORED_SHELL_CLASSES.contains(&node.class_name.as_str()) {
        return false;
    }
    true
}

/// Returns true if `node` is currently a visible, attachable independent top-level
/// main application window (including borderless `WS_POPUP` main windows that have
/// a title and no owner, while excluding owned dialogs/menus, cloaked shells,
/// tool-only windows, shell chrome, and `self_pid`).
pub fn is_independent_main_window(node: &WindowNode, self_pid: u32) -> bool {
    if !is_valid_main_window_identity(node, self_pid) {
        return false;
    }
    if !node.is_visible || node.is_cloaked {
        return false;
    }
    if node.title.trim().is_empty() && !node.is_minimized {
        return false;
    }
    if !node.is_minimized && (node.rect.width < 32 || node.rect.height < 32) {
        return false;
    }
    true
}

/// Returns all currently visible independent top-level main windows in z-order.
pub fn independent_main_windows(nodes: &[WindowNode], self_pid: u32) -> Vec<&WindowNode> {
    nodes
        .iter()
        .filter(|n| is_independent_main_window(n, self_pid))
        .collect()
}

/// Returns true if `candidate` is directly or transitively owned by `main` via
/// Win32 `GW_OWNER` / `GA_ROOTOWNER`, excluding other independent main windows.
pub fn is_directly_owned_by(
    main: &WindowNode,
    candidate: &WindowNode,
    nodes: &[WindowNode],
    self_pid: u32,
) -> bool {
    if candidate.hwnd == main.hwnd
        || candidate.pid != main.pid
        || !candidate.is_visible
        || candidate.is_cloaked
    {
        return false;
    }
    if is_independent_main_window(candidate, self_pid) {
        return false;
    }
    if candidate.owner_hwnd == main.hwnd || candidate.root_owner_hwnd == main.hwnd {
        return true;
    }
    // Walk transitive ownership chain with a bounded cycle guard.
    let mut cur_owner = candidate.owner_hwnd;
    for _ in 0..8 {
        if cur_owner == 0 {
            break;
        }
        if cur_owner == main.hwnd {
            return true;
        }
        if let Some(parent) = nodes.iter().find(|n| n.hwnd == cur_owner) {
            if parent.pid != main.pid {
                return false;
            }
            cur_owner = parent.owner_hwnd;
        } else {
            break;
        }
    }
    false
}

/// For an unowned same-thread Win32 menu/dropdown (`#32768` / `ComboLBox`),
/// deterministically selects the single primary independent main window on
/// `(pid, thread_id)` directly beneath it in z-order (falling back to topmost).
fn primary_thread_owner_hwnd(
    candidate: &WindowNode,
    nodes: &[WindowNode],
    self_pid: u32,
) -> Option<u64> {
    let is_same_thread_main = |n: &&WindowNode| {
        n.pid == candidate.pid
            && n.thread_id == candidate.thread_id
            && is_independent_main_window(n, self_pid)
    };
    if let Some(idx) = nodes.iter().position(|n| n.hwnd == candidate.hwnd) {
        if let Some(below) = nodes[idx + 1..]
            .iter()
            .find(|n| is_same_thread_main(n) && !n.is_minimized)
        {
            return Some(below.hwnd);
        }
    }
    nodes
        .iter()
        .find(|n| is_same_thread_main(n) && !n.is_minimized)
        .or_else(|| nodes.iter().find(is_same_thread_main))
        .map(|n| n.hwnd)
}

/// Resolves which independent main window on `(pid, thread_id)` directly owns `fg_hwnd`.
fn foreground_main_on_thread(
    pid: u32,
    thread_id: u32,
    fg_hwnd: u64,
    nodes: &[WindowNode],
    self_pid: u32,
) -> Option<u64> {
    if fg_hwnd == 0 {
        return None;
    }
    let fg_node = nodes.iter().find(|n| n.hwnd == fg_hwnd);
    for m in nodes.iter().filter(|n| {
        n.pid == pid && n.thread_id == thread_id && is_independent_main_window(n, self_pid)
    }) {
        if fg_hwnd == m.hwnd {
            return Some(m.hwnd);
        }
        if let Some(fg) = fg_node {
            if is_directly_owned_by(m, fg, nodes, self_pid) {
                return Some(m.hwnd);
            }
        }
    }
    None
}

/// Unified window-tree ownership rule shared by WGC capture and Host sessions.
///
/// - Another independent top-level main window (including titled ownerless `WS_POPUP`)
///   is NEVER claimed.
/// - Direct/transitive `GW_OWNER` / `GA_ROOTOWNER` dialogs and popups ALWAYS belong
///   strictly to their owning main window.
/// - Unowned same-thread Win32 menus (`#32768`, `ComboLBox`) and unowned popups:
///   - When only ONE independent main window exists on `(pid, thread_id)`, it owns them.
///   - When MULTIPLE independent main windows share `(pid, thread_id)`:
///     - If `foreground_hwnd` is known (`Some(fg)`): ONLY the main window whose direct
///       tree holds foreground may claim the unowned menu/popup; if foreground is on an
///       unrelated window (uncertain ownership), ALL same-thread main windows exclude it.
///     - If `foreground_hwnd` is `None`: only explicit `#32768`/`ComboLBox` menus are
///       assigned to the single z-order primary main window beneath them; generic unowned
///       `WS_POPUP`s with uncertain ownership are excluded.
pub fn belongs_to_window_tree_with_foreground(
    main: &WindowNode,
    candidate: &WindowNode,
    nodes: &[WindowNode],
    self_pid: u32,
    foreground_hwnd: Option<u64>,
) -> bool {
    if candidate.hwnd == main.hwnd {
        return candidate.pid == main.pid;
    }
    if candidate.pid != main.pid || !candidate.is_visible || candidate.is_cloaked {
        return false;
    }
    // Never claim another independent top-level main window (even borderless WS_POPUP).
    if is_independent_main_window(candidate, self_pid) {
        return false;
    }
    if is_directly_owned_by(main, candidate, nodes, self_pid) {
        return true;
    }

    // Unowned same-thread menus / popups (owner_hwnd == 0).
    let is_explicit_menu =
        candidate.class_name == "#32768" || candidate.class_name == "ComboLBox";
    if candidate.thread_id != main.thread_id
        || candidate.owner_hwnd != 0
        || !(is_explicit_menu || candidate.is_popup)
    {
        return false;
    }

    let same_thread_mains: Vec<&WindowNode> = nodes
        .iter()
        .filter(|n| {
            n.pid == candidate.pid
                && n.thread_id == candidate.thread_id
                && is_independent_main_window(n, self_pid)
        })
        .collect();

    match same_thread_mains.as_slice() {
        [] => false,
        [only] => only.hwnd == main.hwnd,
        _ => {
            if let Some(fg) = foreground_hwnd {
                // Disambiguate strictly by active foreground owner on this thread.
                // If foreground is elsewhere (uncertain), fail closed and exclude.
                foreground_main_on_thread(
                    candidate.pid,
                    candidate.thread_id,
                    fg,
                    nodes,
                    self_pid,
                ) == Some(main.hwnd)
            } else if is_explicit_menu {
                // Without foreground context, assign explicit #32768/ComboLBox menus to
                // the single main window directly beneath the menu in z-order.
                primary_thread_owner_hwnd(candidate, nodes, self_pid) == Some(main.hwnd)
            } else {
                // Uncertain unowned generic WS_POPUP on a multi-window thread: exclude.
                false
            }
        }
    }
}

/// Convenience wrapper without explicit `foreground_hwnd`.
pub fn belongs_to_window_tree(
    main: &WindowNode,
    candidate: &WindowNode,
    nodes: &[WindowNode],
    self_pid: u32,
) -> bool {
    belongs_to_window_tree_with_foreground(main, candidate, nodes, self_pid, None)
}

/// Returns all visible owned menus/dialogs belonging to `main` (excluding `main` itself),
/// using `foreground_hwnd` to exclude uncertain unowned popups on multi-window threads.
pub fn owned_popups_for_with_foreground<'a>(
    main: &WindowNode,
    nodes: &'a [WindowNode],
    self_pid: u32,
    foreground_hwnd: Option<u64>,
) -> Vec<&'a WindowNode> {
    nodes
        .iter()
        .filter(|n| {
            n.hwnd != main.hwnd
                && !n.is_minimized
                && belongs_to_window_tree_with_foreground(main, n, nodes, self_pid, foreground_hwnd)
        })
        .collect()
}

/// Returns all visible owned menus/dialogs belonging to `main` (excluding `main` itself).
pub fn owned_popups_for<'a>(
    main: &WindowNode,
    nodes: &'a [WindowNode],
    self_pid: u32,
) -> Vec<&'a WindowNode> {
    owned_popups_for_with_foreground(main, nodes, self_pid, None)
}

/// Returns true iff `foreground_hwnd` belongs strictly to `main`'s window tree.
pub fn foreground_belongs_to_tree(
    main: &WindowNode,
    foreground_hwnd: u64,
    nodes: &[WindowNode],
    self_pid: u32,
) -> bool {
    if foreground_hwnd == 0 {
        return false;
    }
    if foreground_hwnd == main.hwnd {
        return true;
    }
    nodes
        .iter()
        .find(|n| n.hwnd == foreground_hwnd)
        .is_some_and(|fg| {
            belongs_to_window_tree_with_foreground(main, fg, nodes, self_pid, Some(foreground_hwnd))
        })
}

/// Z-order aware hit-test verifying that `(desktop_x, desktop_y)` lands on `main`
/// or one of its owned popups/dialogs without being covered by an unrelated window.
/// `nodes` must be ordered top-to-bottom in z-order.
pub fn hit_test_window_tree_with_foreground(
    main: &WindowNode,
    desktop_x: i32,
    desktop_y: i32,
    nodes: &[WindowNode],
    self_pid: u32,
    foreground_hwnd: Option<u64>,
) -> HitTestOutcome {
    if main.is_minimized || !main.is_visible || main.is_cloaked {
        return HitTestOutcome::OutsideWindowTree;
    }
    let inside_tree = main.rect.contains(desktop_x, desktop_y)
        || owned_popups_for_with_foreground(main, nodes, self_pid, foreground_hwnd)
            .iter()
            .any(|p| p.rect.contains(desktop_x, desktop_y));
    if !inside_tree {
        return HitTestOutcome::OutsideWindowTree;
    }

    for node in nodes {
        if !node.is_visible || node.is_cloaked || node.is_minimized {
            continue;
        }
        if !node.rect.contains(desktop_x, desktop_y) {
            continue;
        }
        if belongs_to_window_tree_with_foreground(main, node, nodes, self_pid, foreground_hwnd) {
            return HitTestOutcome::Allowed {
                hit_hwnd: node.hwnd,
            };
        }
        return HitTestOutcome::Occluded {
            occluding_hwnd: node.hwnd,
        };
    }

    HitTestOutcome::OutsideWindowTree
}

/// Convenience hit-test wrapper without explicit `foreground_hwnd`.
pub fn hit_test_window_tree(
    main: &WindowNode,
    desktop_x: i32,
    desktop_y: i32,
    nodes: &[WindowNode],
    self_pid: u32,
) -> HitTestOutcome {
    hit_test_window_tree_with_foreground(main, desktop_x, desktop_y, nodes, self_pid, None)
}

/// Determines whether audio for `main` can be reliably isolated via WASAPI Process Loopback.
///
/// If multiple independent top-level main windows share `main.pid`, Windows Process Loopback
/// cannot separate their audio streams reliably — stay silent (`Unavailable`) and NEVER fall back
/// to `SystemAll`.
pub fn evaluate_audio_isolation(
    main: &WindowNode,
    nodes: &[WindowNode],
    self_pid: u32,
    service_mode: bool,
    process_loopback_supported: bool,
) -> RemoteAppAudioIsolation {
    if !process_loopback_supported {
        return RemoteAppAudioIsolation::Unavailable {
            reason: "deskpane:app_audio_unsupported".into(),
        };
    }
    if service_mode {
        return RemoteAppAudioIsolation::Unavailable {
            reason: "deskpane:app_audio_service_mode".into(),
        };
    }
    let same_pid_main_windows = independent_main_windows(nodes, self_pid)
        .into_iter()
        .filter(|w| w.pid == main.pid)
        .count();
    if same_pid_main_windows > 1 {
        return RemoteAppAudioIsolation::Unavailable {
            reason: "deskpane:app_audio_shared_process".into(),
        };
    }
    RemoteAppAudioIsolation::Available { pid: main.pid }
}
