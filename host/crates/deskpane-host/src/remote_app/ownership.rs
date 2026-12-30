//! Cross-platform window ownership tree, hit-testing, focus validation, and
//! process audio isolation rules for single-application sessions.

use deskpane_protocol::{RemoteAppAudioIsolation, RemoteWindowRect};

/// Snapshot of one visible Win32 top-level window in z-order (index 0 = topmost).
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

/// Returns true if `node` represents an independent top-level main application window
/// (excluding owned dialogs/menus, cloaked UWP shells, tool windows, shell chrome, and `self_pid`).
pub fn is_independent_main_window(node: &WindowNode, self_pid: u32) -> bool {
    if node.hwnd == 0 || node.pid == 0 || node.pid == self_pid {
        return false;
    }
    if !node.is_visible || node.is_cloaked {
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
    if node.title.trim().is_empty() && !node.is_minimized {
        return false;
    }
    if !node.is_minimized && (node.rect.width < 32 || node.rect.height < 32) {
        return false;
    }
    true
}

/// Returns all independent top-level main windows in z-order.
pub fn independent_main_windows(nodes: &[WindowNode], self_pid: u32) -> Vec<&WindowNode> {
    nodes
        .iter()
        .filter(|n| is_independent_main_window(n, self_pid))
        .collect()
}

/// For an unowned same-thread menu/popup (`owner_hwnd == 0`), deterministically
/// selects at most ONE independent top-level main window on `(pid, thread_id)`
/// that may claim it: the topmost non-minimized main window beneath the popup in
/// z-order, falling back to the topmost main window on that thread.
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

/// Returns true if `candidate` belongs strictly to `main`'s window tree:
/// - `candidate` is `main` itself, OR
/// - `candidate` is owned directly or transitively by `main` (`owner_hwnd` / `root_owner_hwnd`), OR
/// - `candidate` is a Win32 menu (`#32768`), combo dropdown (`ComboLBox`), or unowned `WS_POPUP`
///   on `main`'s thread (`thread_id == main.thread_id`), NOT itself an independent main window,
///   and `main` is the single z-order primary main window for that popup on that thread.
///
/// Crucially, another independent top-level main window of the SAME PID is NEVER matched,
/// and two same-thread main windows NEVER both claim the same unowned menu/popup.
pub fn belongs_to_window_tree(
    main: &WindowNode,
    candidate: &WindowNode,
    nodes: &[WindowNode],
    self_pid: u32,
) -> bool {
    if candidate.hwnd == main.hwnd {
        return candidate.pid == main.pid;
    }
    if candidate.pid != main.pid || !candidate.is_visible || candidate.is_cloaked {
        return false;
    }
    // Never claim another independent top-level main window of the same process.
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

    // Same-thread menus / popups that Windows creates with null GW_OWNER (e.g. #32768 menus).
    // Assign to at most one independent main window on the thread so two same-thread main
    // windows can never simultaneously claim the same unowned menu.
    candidate.thread_id == main.thread_id
        && candidate.owner_hwnd == 0
        && (candidate.class_name == "#32768"
            || candidate.class_name == "ComboLBox"
            || candidate.is_popup)
        && primary_thread_owner_hwnd(candidate, nodes, self_pid) == Some(main.hwnd)
}

/// Returns all visible owned menus/dialogs belonging to `main` (excluding `main` itself).
pub fn owned_popups_for<'a>(
    main: &WindowNode,
    nodes: &'a [WindowNode],
    self_pid: u32,
) -> Vec<&'a WindowNode> {
    nodes
        .iter()
        .filter(|n| {
            n.hwnd != main.hwnd
                && !n.is_minimized
                && belongs_to_window_tree(main, n, nodes, self_pid)
        })
        .collect()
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
        .is_some_and(|fg| belongs_to_window_tree(main, fg, nodes, self_pid))
}

/// Z-order aware hit-test verifying that `(desktop_x, desktop_y)` lands on `main`
/// or one of its owned popups/dialogs without being covered by an unrelated window.
/// `nodes` must be ordered top-to-bottom in z-order.
pub fn hit_test_window_tree(
    main: &WindowNode,
    desktop_x: i32,
    desktop_y: i32,
    nodes: &[WindowNode],
    self_pid: u32,
) -> HitTestOutcome {
    if main.is_minimized || !main.is_visible {
        return HitTestOutcome::OutsideWindowTree;
    }
    // Check whether the point lies inside main or any owned popup first.
    let inside_tree = main.rect.contains(desktop_x, desktop_y)
        || owned_popups_for(main, nodes, self_pid)
            .iter()
            .any(|p| p.rect.contains(desktop_x, desktop_y));
    if !inside_tree {
        return HitTestOutcome::OutsideWindowTree;
    }

    // Walk visible non-cloaked windows top-to-bottom to detect occlusion by an unrelated window.
    for node in nodes {
        if !node.is_visible || node.is_cloaked || node.is_minimized {
            continue;
        }
        if !node.rect.contains(desktop_x, desktop_y) {
            continue;
        }
        if belongs_to_window_tree(main, node, nodes, self_pid) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn node(hwnd: u64, pid: u32, tid: u32, x: i32, y: i32, w: u32, h: u32, title: &str) -> WindowNode {
        WindowNode {
            hwnd,
            pid,
            thread_id: tid,
            owner_hwnd: 0,
            root_owner_hwnd: 0,
            class_name: "TestWindow".into(),
            is_popup: false,
            is_tool_window: false,
            is_app_window: true,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x,
                y,
                width: w,
                height: h,
            },
            title: title.into(),
            app_name: "Editor".into(),
            dpi_scale: 1.0,
        }
    }

    #[test]
    fn two_main_windows_of_same_pid_never_claim_each_other_and_disable_shared_audio() {
        let win_a = node(0x100, 5000, 1, 0, 0, 800, 600, "Project A - Editor");
        let win_b = node(0x200, 5000, 1, 900, 0, 800, 600, "Project B - Editor");
        let mut dialog_a = node(0x101, 5000, 1, 100, 100, 300, 200, "Save As");
        dialog_a.owner_hwnd = 0x100;
        dialog_a.root_owner_hwnd = 0x100;
        let mut menu_a = node(0x102, 5000, 1, 750, 50, 180, 240, "");
        menu_a.class_name = "#32768".into();
        menu_a.is_popup = true;
        menu_a.is_app_window = false;

        let nodes = vec![menu_a.clone(), dialog_a.clone(), win_a.clone(), win_b.clone()];
        let mains = independent_main_windows(&nodes, 9999);
        assert_eq!(mains.len(), 2);

        // Window A owns dialog_a and menu_a, NOT win_b; and win_b MUST NOT also claim menu_a.
        assert!(belongs_to_window_tree(&win_a, &dialog_a, &nodes, 9999));
        assert!(belongs_to_window_tree(&win_a, &menu_a, &nodes, 9999));
        assert!(!belongs_to_window_tree(&win_a, &win_b, &nodes, 9999));
        assert!(!belongs_to_window_tree(&win_b, &dialog_a, &nodes, 9999));
        assert!(!belongs_to_window_tree(&win_b, &menu_a, &nodes, 9999));
        assert!(!belongs_to_window_tree(&win_b, &win_a, &nodes, 9999));

        // When win_b is raised above win_a and opens an unowned menu, only win_b claims it.
        let mut menu_b = node(0x202, 5000, 1, 950, 50, 180, 200, "");
        menu_b.class_name = "#32768".into();
        menu_b.is_popup = true;
        menu_b.is_app_window = false;
        let raised_b = vec![menu_b.clone(), win_b.clone(), win_a.clone()];
        assert!(belongs_to_window_tree(&win_b, &menu_b, &raised_b, 9999));
        assert!(!belongs_to_window_tree(&win_a, &menu_b, &raised_b, 9999));

        // Focus on win_b does NOT satisfy focus check for win_a.
        assert!(!foreground_belongs_to_tree(&win_a, win_b.hwnd, &nodes, 9999));
        assert!(foreground_belongs_to_tree(&win_a, dialog_a.hwnd, &nodes, 9999));

        // Shared PID across two independent main windows MUST stay silent (never SystemAll).
        assert_eq!(
            evaluate_audio_isolation(&win_a, &nodes, 9999, false, true),
            RemoteAppAudioIsolation::Unavailable {
                reason: "deskpane:app_audio_shared_process".into(),
            }
        );
    }

    #[test]
    fn two_distinct_apps_isolate_audio_and_detect_occlusion_and_gaps() {
        let app_a = node(0x100, 1001, 1, 100, 100, 600, 400, "Music Player");
        let app_b = node(0x200, 2002, 2, 400, 200, 500, 400, "Browser");
        let mut dialog_a = node(0x101, 1001, 1, 650, 120, 200, 150, "Equalizer");
        dialog_a.owner_hwnd = 0x100;
        dialog_a.root_owner_hwnd = 0x100;

        // Z-order: app_b is on top of app_a at (450, 250), dialog_a is topmost at (700, 150).
        let nodes = vec![dialog_a.clone(), app_b.clone(), app_a.clone()];

        assert_eq!(
            evaluate_audio_isolation(&app_a, &nodes, 9999, false, true),
            RemoteAppAudioIsolation::Available { pid: 1001 }
        );
        assert_eq!(
            evaluate_audio_isolation(&app_b, &nodes, 9999, false, true),
            RemoteAppAudioIsolation::Available { pid: 2002 }
        );

        // Exposed area of app_a is allowed.
        assert_eq!(
            hit_test_window_tree(&app_a, 150, 150, &nodes, 9999),
            HitTestOutcome::Allowed { hit_hwnd: 0x100 }
        );
        // Owned dialog is allowed.
        assert_eq!(
            hit_test_window_tree(&app_a, 700, 150, &nodes, 9999),
            HitTestOutcome::Allowed { hit_hwnd: 0x101 }
        );
        // Region covered by unrelated app_b is occluded and must NOT click through!
        assert_eq!(
            hit_test_window_tree(&app_a, 450, 250, &nodes, 9999),
            HitTestOutcome::Occluded {
                occluding_hwnd: 0x200
            }
        );
        // Empty corner of union bounding box (below dialog_a, right of app_a) is outside tree!
        assert_eq!(
            hit_test_window_tree(&app_a, 750, 450, &nodes, 9999),
            HitTestOutcome::OutsideWindowTree
        );
    }
}
