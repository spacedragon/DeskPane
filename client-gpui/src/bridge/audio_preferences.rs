use super::{AudioSnapshot, NativeBridge};
use crate::model::store::{CaptureInput, DeviceAudio};

impl From<&AudioSnapshot> for DeviceAudio {
    fn from(s: &AudioSnapshot) -> Self {
        Self {
            muted: s.is_muted_pref,
            volume_percent: (s.volume.clamp(0., 1.) * 100.).round() as u8,
            mute_inactive: s.mute_when_window_inactive,
            input: match s.input_selection_mode.as_str() {
                "off" => CaptureInput::Off,
                "device" => s
                    .input_selection_uid
                    .clone()
                    .map(CaptureInput::Device)
                    .unwrap_or_default(),
                _ => CaptureInput::Auto,
            },
            output_uid: s.output_selection_uid.clone(),
        }
    }
}

impl DeviceAudio {
    pub(crate) fn apply(&self, bridge: &NativeBridge, current: &AudioSnapshot) {
        let old = Self::from(current);
        if old.output_uid != self.output_uid {
            match &self.output_uid {
                Some(uid) => bridge.set_audio_output_device(uid),
                None => bridge.set_audio_output_default(),
            }
        }
        if old.volume_percent != self.volume_percent {
            bridge.set_audio_volume(self.volume_percent as f32 / 100.);
        }
        if old.muted != self.muted {
            bridge.set_audio_muted(self.muted);
        }
        if old.mute_inactive != self.mute_inactive {
            bridge.set_audio_mute_when_inactive(self.mute_inactive);
        }
        if old.input != self.input {
            match &self.input {
                CaptureInput::Auto => bridge.set_audio_input_auto(),
                CaptureInput::Off => bridge.set_audio_input_off(),
                CaptureInput::Device(uid) => bridge.set_audio_input_device(uid),
            }
        }
    }
}
