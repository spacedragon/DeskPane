use deskpane_gpui::{
    model::{
        state::{
            ControlState, HostConnectedVideoAction, NETWORK_VIDEO_DEVICE_ID, SessionCommand,
            SessionLifecycle, TransportKind, VideoSourcePreference, VideoSourceRouter,
        },
        store::{CaptureInput, ClientPrefsStore, DeviceAudio, DevicePreferences, PairedHostRecord},
    },
    sync::SyncModePolicy,
};

fn host(id: &str) -> PairedHostRecord {
    PairedHostRecord {
        host_id: id.into(),
        host_name: "Same display name".into(),
        address: "iroh:fixture".into(),
        port: 0,
        cert_fingerprint: "test".into(),
        auth_token: "test".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    }
}

fn card(id: &str) -> VideoSourcePreference {
    VideoSourcePreference::LocalDevice {
        device_id: id.into(),
    }
}

#[test]
fn profiles_follow_identity_across_restart_rename_and_reorder() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientPrefsStore::new(dir.path().join("prefs.json"));
    let mut data = store.load();
    let mut pair = [host("a"), host("b")];
    assert!(data.initialize_profiles(&pair, DeviceAudio::default()));
    let game = data.profile_mut(Some("a"));
    game.choose_source(Some(("usb-2", "HDMI", true)));
    game.audio = DeviceAudio {
        volume_percent: 32,
        muted: true,
        mute_inactive: true,
        input: CaptureInput::Device("input-1".into()),
        output_uid: Some("output-3".into()),
    };
    game.sync_mode = SyncModePolicy::Game;
    game.hide_cursor = false;
    game.forward_shortcuts = false;
    game.relative_mouse = true;
    game.auto_reconnect = true;
    game.brightness_percent = 70;
    game.original_scale = true;
    game.show_stats = true;
    let expected = game.clone();
    data.video_limits_mbps.insert("a".into(), 40);
    store.save(&data).unwrap();
    pair.reverse();
    pair[1].host_name = "Renamed".into();
    let mut reloaded = store.load();
    assert!(!reloaded.initialize_profiles(&pair, DeviceAudio::default()));
    assert_eq!(reloaded, data);
    assert_eq!(reloaded.profile(Some("a")), &expected);
    let net = reloaded.profile(Some("b"));
    assert_eq!(net.source, VideoSourcePreference::NetworkIroh);
    assert_eq!(net.audio, DeviceAudio::default());
    assert!(!net.relative_mouse && !net.auto_reconnect && net.forward_shortcuts);
    assert!(!reloaded.video_limits_mbps.contains_key("b"));

    for id in ["a", "b", "a", "b"] {
        for control in [true, false] {
            let mut router = VideoSourceRouter::new(
                reloaded.profile(Some(id)).source.clone(),
                None,
                true,
                &[("usb-1", true, false), ("usb-2", true, false)],
            );
            let network = id == "b";
            let mut session = SessionLifecycle::new();
            let cmd = if control {
                session.enter_desktop(Some(id))
            } else {
                session.enter_view_only_with_host(
                    Some(id),
                    router.active_video_device_id.as_deref() == Some(NETWORK_VIDEO_DEVICE_ID),
                )
            };
            if control || network {
                assert_eq!(cmd, Some(SessionCommand::ConnectHost(id.into())));
                session.on_host_connected(id, TransportKind::Iroh);
                let action = router.on_host_connected(TransportKind::Iroh, true, true, 2);
                assert_eq!(
                    action,
                    if network {
                        HostConnectedVideoAction::StartNetworkStream { start_audio: true }
                    } else {
                        HostConnectedVideoAction::KeepLocal
                    }
                );
            } else {
                assert!(cmd.is_none());
            }
            assert_eq!(
                session.desired_control_state,
                if control {
                    ControlState::Controlling
                } else {
                    ControlState::ViewOnly
                }
            );
            assert_eq!(
                router.active_video_device_id.as_deref(),
                Some(if network {
                    NETWORK_VIDEO_DEVICE_ID
                } else {
                    "usb-2"
                })
            );
        }
    }
}

#[test]
fn missing_card_does_not_fall_back_or_lose_its_binding() {
    let mut r = VideoSourceRouter::new(card("bound"), None, true, &[("other", true, false)]);
    assert!(r.active_video_device_id.is_none());
    assert!(r.should_ignore_bridge_video_event(Some("other")));
    assert_eq!(
        r.on_host_connected(TransportKind::Iroh, true, true, 0),
        HostConnectedVideoAction::KeepLocal
    );
    for ids in [
        &["other", "bound"][..],
        &["other"],
        &[],
        &["bound", "other"],
    ] {
        r.on_video_devices_updated(ids);
        assert_eq!(r.preference, card("bound"));
        assert_eq!(
            r.active_video_device_id.as_deref(),
            ids.contains(&"bound").then_some("bound")
        );
        assert!(r.should_ignore_bridge_video_event(Some("other")));
    }
}

#[test]
fn legacy_global_card_is_migrated_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prefs.json");
    std::fs::write(&path, r#"{"videoSourcePreference":{"kind":"local_device","device_id":"legacy"},"videoLimitsMbps":{"a":25}}"#).unwrap();
    let store = ClientPrefsStore::new(path);
    let mut data = store.load();
    let audio = DeviceAudio {
        volume_percent: 55,
        ..Default::default()
    };
    data.initialize_profiles(&[host("a"), host("b")], audio.clone());
    assert_eq!(data.profile(Some("a")).source, card("legacy"));
    assert_eq!(data.profile(Some("a")).audio, audio);
    assert_eq!(
        data.profile(Some("b")).source,
        VideoSourcePreference::NetworkIroh
    );
    assert_eq!(data.video_limits_mbps["a"], 25);
    store.save(&data).unwrap();
    let mut restart = store.load();
    restart.initialize_profiles(&[host("c"), host("b"), host("a")], DeviceAudio::default());
    assert_eq!(
        restart.profile(Some("c")).source,
        VideoSourcePreference::NetworkIroh
    );
    assert_eq!(restart.profile(Some("a")), data.profile(Some("a")));
}

#[test]
fn network_fallback_keeps_the_remembered_card_but_does_not_auto_switch_on_replug() {
    let mut prefs = deskpane_gpui::model::store::DevicePreferences::default();
    prefs.choose_source(Some(("usb-2", "HDMI", true)));
    prefs.choose_source(None);
    let json = serde_json::to_string(&prefs).unwrap();
    let restored: deskpane_gpui::model::store::DevicePreferences =
        serde_json::from_str(&json).unwrap();
    assert_eq!(restored.capture_id.as_deref(), Some("usb-2"));
    assert_eq!(restored.capture_name.as_deref(), Some("HDMI"));
    let mut router = VideoSourceRouter::new(restored.source, None, true, &[]);
    router.on_video_devices_updated(&["usb-1", "usb-2"]);
    assert_eq!(
        router.active_video_device_id.as_deref(),
        Some(NETWORK_VIDEO_DEVICE_ID)
    );
}

#[test]
fn a_gamepad_is_used_unless_this_client_turned_it_off() {
    let saved: DevicePreferences = serde_json::from_str("{}").unwrap();
    assert!(saved.gamepad, "a file of an earlier version has no such choice");
    let off = DevicePreferences { gamepad: false, ..saved };
    let json = serde_json::to_string(&off).unwrap();
    assert!(!serde_json::from_str::<DevicePreferences>(&json).unwrap().gamepad);
}
