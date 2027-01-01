//! Screen Recording and Accessibility are separate grants.
//!
//! Preflight only. Nothing here calls `CGRequestScreenCaptureAccess` or shows
//! the Accessibility prompt. A missing Screen Recording grant blocks capture,
//! system audio and remote input together.

use crate::desktop::DesktopBackend;
use crate::local::PrivacyPane;

pub const SCREEN_RECORDING_ID: &str = "deskpane:macos_screen_recording";
pub const ACCESSIBILITY_ID: &str = "deskpane:macos_accessibility";

pub const SCREEN_RECORDING: &str = "Screen Recording permission is not granted. DeskPane is not capturing this Mac and remote keyboard and mouse stay off. Enable DeskPane under System Settings, Privacy & Security, Screen Recording, then reconnect.";

pub const ACCESSIBILITY: &str = "Accessibility permission is not granted. The desktop picture can be shared, but remote keyboard and mouse stay off. Enable DeskPane under System Settings, Privacy & Security, Accessibility, then reconnect.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grants {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub audio_exclusion: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub capture: bool,
    pub input: bool,
    pub audio: bool,
    pub guidance: Option<&'static str>,
}

pub fn decide(grants: Grants) -> Decision {
    if !grants.screen_recording {
        Decision {
            capture: false,
            input: false,
            audio: false,
            guidance: Some(SCREEN_RECORDING),
        }
    } else if !grants.accessibility {
        Decision {
            capture: true,
            input: false,
            audio: grants.audio_exclusion,
            guidance: Some(ACCESSIBILITY),
        }
    } else {
        Decision {
            capture: true,
            input: true,
            audio: grants.audio_exclusion,
            guidance: None,
        }
    }
}

/// Current process preflight. This does not prompt.
pub fn live() -> Grants {
    Grants {
        screen_recording: unsafe { super::ffi::dp_screen_recording() != 0 },
        accessibility: unsafe { super::ffi::dp_accessibility() != 0 },
        audio_exclusion: unsafe { super::ffi::dp_audio_exclusion_available() != 0 },
    }
}

pub fn privacy_url(pane: PrivacyPane) -> &'static str {
    match pane {
        PrivacyPane::ScreenRecording => {
            "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_ScreenCapture"
        }
        PrivacyPane::Accessibility => {
            "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_Accessibility"
        }
    }
}

pub fn open_privacy(pane: PrivacyPane) -> Result<(), String> {
    if cfg!(test)
        || std::env::var_os("DESKPANE_ISOLATED_TESTS").is_some()
        || std::env::var_os("DESKPANE_PROFILE_DIR").is_some()
    {
        return Err("System Settings stays closed during tests".into());
    }
    let status = std::process::Command::new("open")
        .arg(privacy_url(pane))
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("could not open System Settings".into())
    }
}

/// What the local capability report should keep after the provider objects exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapabilityPatch {
    pub video: bool,
    pub audio: bool,
    pub keyboard: bool,
    pub guidance: Option<&'static str>,
}

pub fn capability_patch(desktop: &dyn DesktopBackend) -> CapabilityPatch {
    if desktop.simulated() {
        return CapabilityPatch {
            video: false,
            audio: false,
            keyboard: false,
            guidance: None,
        };
    }
    match desktop.macos_capability() {
        Some(found) => CapabilityPatch {
            video: found.capture,
            audio: found.audio,
            keyboard: found.input,
            guidance: found.guidance,
        },
        None => CapabilityPatch {
            video: true,
            audio: true,
            keyboard: desktop.desktop_control_supported(),
            guidance: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::PrivacyPane;

    fn grants(screen: bool, accessibility: bool, audio: bool) -> Grants {
        Grants {
            screen_recording: screen,
            accessibility,
            audio_exclusion: audio,
        }
    }

    #[test]
    fn screen_recording_blocks_capture_input_and_audio() {
        for accessibility in [false, true] {
            let decision = decide(grants(false, accessibility, true));
            assert!(!decision.capture && !decision.input && !decision.audio);
            assert_eq!(decision.guidance, Some(SCREEN_RECORDING));
        }
    }

    #[test]
    fn accessibility_blocks_input_only() {
        let decision = decide(grants(true, false, true));
        assert!(decision.capture && !decision.input && decision.audio);
        assert_eq!(decision.guidance, Some(ACCESSIBILITY));
        let silent = decide(grants(true, false, false));
        assert!(silent.capture && !silent.input && !silent.audio);
    }

    #[test]
    fn both_grants_enable_capture_and_input() {
        let decision = decide(grants(true, true, true));
        assert!(decision.capture && decision.input && decision.audio);
        assert!(decision.guidance.is_none());
        assert!(!decide(grants(true, true, false)).audio);
    }

    #[test]
    fn privacy_urls_open_the_current_settings_panes() {
        assert!(privacy_url(PrivacyPane::ScreenRecording).contains("Privacy_ScreenCapture"));
        assert!(privacy_url(PrivacyPane::Accessibility).contains("Privacy_Accessibility"));
        assert!(privacy_url(PrivacyPane::ScreenRecording).contains("PrivacySecurity"));
    }

    #[test]
    fn preflight_matches_the_decision_without_prompting() {
        let found = live();
        let decision = decide(found);
        assert_eq!(decision.capture, found.screen_recording);
        assert_eq!(decision.input, found.screen_recording && found.accessibility);
        assert_eq!(decision.audio, found.screen_recording && found.audio_exclusion);
    }
}
