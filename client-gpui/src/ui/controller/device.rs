//! The sidebar selection can change while the media bridge still belongs
//! to an open session (even a local, disconnected view-only session).
use deskpane_i18n as tr;
use super::*;
use crate::model::store::{CaptureInput, DevicePreferences};

impl AppController {
    pub(in crate::ui) fn selected_is_live(&self) -> bool {
        self.selected_host_id == self.media_host_id
    }

    fn profile_id(&self, surface: Surface) -> Option<&str> {
        match surface {
            Surface::Settings => self.selected_host_id.as_deref(),
            Surface::Session => self.media_host_id.as_deref(),
        }
    }

    pub(in crate::ui) fn profile(&self, surface: Surface) -> &DevicePreferences {
        self.prefs.profile(self.profile_id(surface))
    }

    pub(in crate::ui) fn edit_profile(
        &mut self,
        surface: Surface,
        edit: impl FnOnce(&mut DevicePreferences),
    ) {
        let target = self.profile_id(surface).map(str::to_owned);
        let prefs = self.prefs.profile_mut(target.as_deref());
        let previous = prefs.clone();
        edit(prefs);
        if *prefs == previous {
            return;
        }
        if target == self.media_host_id {
            if prefs.audio != previous.audio {
                prefs.audio.apply(&self.bridge, &self.audio_snapshot);
                self.audio_snapshot = self.bridge.audio_snapshot();
            }
            self.apply_controls();
        }
        self.save_preferences();
    }

    fn apply_controls(&mut self) {
        let p = self.prefs.profile(self.media_host_id.as_deref());
        self.scale_mode = if p.original_scale {
            ScaleMode::Original1to1
        } else {
            ScaleMode::FitWindow
        };
        self.brightness = p.brightness_percent.clamp(20, 100) as f32 / 100.;
        self.show_stats = p.show_stats;
        self.cursor_state.hide_local_cursor_enabled = p.hide_cursor;
        self.forward_system_shortcuts = p.forward_shortcuts;
        self.relative_mouse_mode = p.relative_mouse;
        self.auto_reconnect = p.auto_reconnect;
        self.sync_native_control_hooks();
    }

    pub(in crate::ui) fn selected_audio(&self) -> AudioSnapshot {
        if self.selected_is_live() {
            return self.audio_snapshot.clone();
        }
        let a = &self.profile(Surface::Settings).audio;
        let (mode, uid) = match &a.input {
            CaptureInput::Auto => ("auto", None),
            CaptureInput::Off => ("off", None),
            CaptureInput::Device(uid) => ("device", Some(uid.clone())),
        };
        AudioSnapshot {
            volume: a.volume_percent as f32 / 100.,
            is_muted_pref: a.muted,
            mute_when_window_inactive: a.mute_inactive,
            input_selection_mode: mode.into(),
            input_selection_uid: uid,
            output_selection_mode: if a.output_uid.is_some() {
                "device"
            } else {
                "system_default"
            }
            .into(),
            output_selection_uid: a.output_uid.clone(),
            inputs: self.audio_snapshot.inputs.clone(),
            outputs: self.audio_snapshot.outputs.clone(),
            ..Default::default()
        }
    }

    pub(in crate::ui) fn video_availability(&self, surface: Surface) -> NetworkVideoAvailability {
        if surface == Surface::Session || self.selected_is_live() {
            return self.network_video_availability();
        }
        let host = self.selected_host();
        resolve_network_video_availability(
            host.map(|h| h.host_name.as_str()),
            host.map(transport_kind_for_host),
            &HostLink::Disconnected,
            false,
        )
    }

    pub(in crate::ui) fn selected_router(&self) -> VideoSourceRouter {
        if self.selected_is_live() {
            return self.video_router.clone();
        }
        self.standby_router(None)
    }

    fn standby_router(&self, source_override: Option<String>) -> VideoSourceRouter {
        VideoSourceRouter::new(
            self.profile(Surface::Settings).source.clone(),
            source_override,
            self.selected_host()
                .is_some_and(|h| transport_kind_for_host(h) == TransportKind::Iroh),
            &self
                .video_devices
                .iter()
                .map(|d| (d.id.as_str(), d.is_external, d.is_test_pattern))
                .collect::<Vec<_>>(),
        )
    }

    pub(in crate::ui) fn missing_source(&self, surface: Surface) -> Option<String> {
        let router = match surface {
            Surface::Settings => self.selected_router(),
            Surface::Session => self.video_router.clone(),
        };
        if router.active_video_device_id.is_some() {
            return None;
        }
        let VideoSourcePreference::LocalDevice { device_id } = router.preference else {
            return None;
        };
        let profile = self.profile(surface);
        let name = profile
            .capture_name
            .as_deref()
            .filter(|_| profile.capture_id.as_deref() == Some(&device_id))
            .unwrap_or(&device_id);
        Some(tr::card_missing(name))
    }

    pub(in crate::ui) fn choose_source(&mut self, surface: Surface, device: Option<&str>) {
        if let Some(id) = device {
            let Some(dev) = self.video_devices.iter().find(|d| d.id == id) else {
                return;
            };
            let name = dev.name.clone();
            let is_card = dev.is_external;
            self.edit_profile(surface, |p| p.choose_source(Some((id, &name, is_card))));
        } else {
            if !self.video_availability(surface).is_selectable() {
                return;
            }
            self.edit_profile(surface, |p| p.choose_source(None));
        }
        if surface == Surface::Settings && !self.selected_is_live() {
            return;
        }
        match device {
            Some(id) => self.select_video_device(id),
            None => self.select_network_video(),
        }
    }

    pub(in crate::ui) fn update_video_devices(&mut self, devices: Vec<VideoDeviceInfo>) {
        self.video_devices = devices;
        if self.video_router.network_video_active
            || self.active_video_device_id() == Some(NETWORK_VIDEO_DEVICE_ID)
        {
            return;
        }
        let previous = self.video_router.active_video_device_id.clone();
        let ids: Vec<_> = self.video_devices.iter().map(|d| d.id.as_str()).collect();
        self.video_router.on_video_devices_updated(&ids);
        if self.video_router.preference == VideoSourcePreference::Auto
            && !matches!(
                self.video_router.source_override.as_deref(),
                Some("test" | "test4k")
            )
            && !self.active_video_device().is_some_and(|d| d.is_external)
            && let Some(card) = self.video_devices.iter().find(|d| d.is_external)
        {
            self.video_router.active_video_device_id = Some(card.id.clone());
        }
        if previous != self.video_router.active_video_device_id {
            self.activate_preview();
        }
    }

    pub(super) fn reconcile_standby_preview_for_selected_host(&mut self) {
        if self.is_session_open() {
            return;
        }
        self.media_host_id = self.selected_host_id.clone();
        self.video_router = self.standby_router(self.video_router.source_override.clone());
        self.apply_controls();
        let policy = self.profile(Surface::Session).sync_mode;
        self.mode_classifier = ModeClassifier::new(policy);
        let now = Instant::now();
        let mode = self
            .mode_classifier
            .set_relative_mouse_mode(self.relative_mouse_mode, now);
        {
            let mut sync = self.av_sync.lock();
            sync.set_policy(policy, now);
            sync.set_effective_mode(mode, now);
            self.sync_snapshot = sync.snapshot(now, NativeBridge::mach_now_ns());
        }
        self.activate_preview();
    }

    pub(super) fn activate_preview(&mut self) {
        self.clear_preview();
        if self.input_controller.video_signal_active {
            self.pause_network_input();
        }
        self.current_frame = None;
        self.video_pacer.clear();
        self.render_fps = 0.;
        self.render_fps_frames = 0;
        self.render_fps_start = Instant::now();
        self.bridge.stop_video();
        self.profile(Surface::Session)
            .audio
            .apply(&self.bridge, &self.bridge.audio_snapshot());
        self.video_signal = match self.active_video_device_id() {
            Some(NETWORK_VIDEO_DEVICE_ID) => Self::armed_network_video_signal(),
            Some(id) if self.bridge.select_video_device(Some(id)).is_ok() => {
                VideoSignal::NoSignal {
                    device_name: self.active_video_device().map(|d| d.display_name().to_owned()),
                    reason: Some(tr::waiting_video_signal().into()),
                }
            }
            _ => {
                self.video_router.active_video_device_id = None;
                VideoSignal::NoDevice
            }
        };
        self.audio_snapshot = self.bridge.audio_snapshot();
        self.sync_native_control_hooks();
    }
}
