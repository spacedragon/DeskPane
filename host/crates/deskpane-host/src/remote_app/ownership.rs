//! Cross-platform window ownership tree, hit-testing, focus validation, and
//! process audio isolation rules for single-application sessions.
//!
//! Re-exports the single shared implementation from
//! `deskpane_media_win::capture::ownership` so WGC capture composition and
//! Host session ownership can never diverge.

pub use deskpane_media_win::capture::ownership::{
    belongs_to_window_tree, belongs_to_window_tree_with_foreground, evaluate_audio_isolation,
    foreground_belongs_to_tree, hit_test_window_tree, hit_test_window_tree_with_foreground,
    independent_main_windows, is_directly_owned_by, is_explicit_menu_or_dropdown,
    is_independent_main_window, is_structural_main_window, is_valid_main_window_identity,
    owned_popups_for, owned_popups_for_with_foreground, HitTestOutcome, WindowNode,
};

#[cfg(test)]
mod tests {
    use deskpane_protocol::{RemoteAppAudioIsolation, RemoteWindowRect};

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
        assert!(belongs_to_window_tree_with_foreground(&win_a, &menu_a, &nodes, 9999, Some(win_a.hwnd)));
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
        assert!(belongs_to_window_tree_with_foreground(&win_b, &menu_b, &raised_b, 9999, Some(win_b.hwnd)));
        assert!(!belongs_to_window_tree(&win_a, &menu_b, &raised_b, 9999));

        // With explicit unrelated foreground (uncertain owner), NEITHER claims menu_b.
        assert!(!belongs_to_window_tree_with_foreground(
            &win_b,
            &menu_b,
            &raised_b,
            9999,
            Some(0x9999)
        ));
        assert!(!belongs_to_window_tree_with_foreground(
            &win_a,
            &menu_b,
            &raised_b,
            9999,
            Some(0x9999)
        ));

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

    #[test]
    fn transient_title_visibility_or_ambiguous_surfaces_preserve_identity_and_mute_audio() {
        let win_a = node(0x100, 6000, 1, 0, 0, 800, 600, "App A");
        // Borderless WS_POPUP main window B that temporarily clears its title while visible.
        let mut win_b = node(0x200, 6000, 1, 820, 0, 800, 600, "");
        win_b.is_popup = true;
        win_b.is_app_window = false;

        let nodes_untitled_b = vec![win_b.clone(), win_a.clone()];
        assert!(is_structural_main_window(&win_b, 9999));
        assert!(!belongs_to_window_tree(&win_a, &win_b, &nodes_untitled_b, 9999));
        assert_eq!(
            evaluate_audio_isolation(&win_a, &nodes_untitled_b, 9999, false, true),
            RemoteAppAudioIsolation::Unavailable {
                reason: "deskpane:app_audio_shared_process".into(),
            }
        );

        // If B becomes temporarily hidden or cloaked, A's process audio MUST stay muted.
        let mut hidden_b = win_b.clone();
        hidden_b.title = "App B".into();
        hidden_b.is_visible = false;
        assert_eq!(
            evaluate_audio_isolation(&win_a, &[hidden_b.clone(), win_a.clone()], 9999, false, true),
            RemoteAppAudioIsolation::Unavailable {
                reason: "deskpane:app_audio_shared_process".into(),
            }
        );
        let mut cloaked_b = hidden_b;
        cloaked_b.is_visible = true;
        cloaked_b.is_cloaked = true;
        assert_eq!(
            evaluate_audio_isolation(&win_a, &[cloaked_b, win_a.clone()], 9999, false, true),
            RemoteAppAudioIsolation::Unavailable {
                reason: "deskpane:app_audio_shared_process".into(),
            }
        );

        // If bound A itself becomes hidden, cloaked, or untitled while B remains visible,
        // A MUST NOT report process audio as Available!
        let mut visible_b = node(0x200, 6000, 1, 820, 0, 800, 600, "App B");
        visible_b.is_popup = false;
        let mut hidden_a = win_a.clone();
        hidden_a.is_visible = false;
        assert!(matches!(
            evaluate_audio_isolation(&hidden_a, &[visible_b.clone(), hidden_a.clone()], 9999, false, true),
            RemoteAppAudioIsolation::Unavailable { .. }
        ));
        let mut cloaked_a = win_a.clone();
        cloaked_a.is_cloaked = true;
        assert!(matches!(
            evaluate_audio_isolation(&cloaked_a, &[visible_b.clone(), cloaked_a.clone()], 9999, false, true),
            RemoteAppAudioIsolation::Unavailable { .. }
        ));
        let mut untitled_a = win_a.clone();
        untitled_a.title.clear();
        assert!(matches!(
            evaluate_audio_isolation(&untitled_a, &[visible_b, untitled_a.clone()], 9999, false, true),
            RemoteAppAudioIsolation::Unavailable { .. }
        ));

        // Ambiguous unowned non-menu WS_POPUP surface (even small) is excluded from composition
        // AND mutes process audio.
        let mut ambiguous_popup = node(0x300, 6000, 1, 20, 20, 24, 24, "");
        ambiguous_popup.class_name = "CustomPopup".into();
        ambiguous_popup.is_popup = true;
        ambiguous_popup.is_app_window = false;
        let nodes_amb = vec![ambiguous_popup.clone(), win_a.clone()];
        assert!(!belongs_to_window_tree(&win_a, &ambiguous_popup, &nodes_amb, 9999));
        assert_eq!(
            evaluate_audio_isolation(&win_a, &nodes_amb, 9999, false, true),
            RemoteAppAudioIsolation::Unavailable {
                reason: "deskpane:app_audio_shared_process".into(),
            }
        );
    }
}
