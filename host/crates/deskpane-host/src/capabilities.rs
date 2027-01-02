use serde::Serialize;

use crate::desktop::DesktopBackend;

/// Machine-readable Host feature state for a local or shared management UI.
///
/// These are locally usable features, not a claim that a particular remote
/// connection negotiated every feature. Explicit simulation is identified as
/// such and is not reported as real desktop input or clipboard support.
/// Authenticated sessions still receive their own negotiated
/// `Welcome.capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostCapabilities {
    pub platform: String,
    pub simulated_desktop: bool,
    pub keyboard_mouse_input: bool,
    pub clipboard: bool,
    pub video_stream: bool,
    pub audio_stream: bool,
    pub independent_terminal: bool,
    pub file_transfer: bool,
    pub power: bool,
    pub terminal_shell: String,
    pub terminal_authorization: &'static str,
    pub transports: Vec<&'static str>,
    pub graphical_session_reason: Option<&'static str>,
}

impl HostCapabilities {
    pub fn detect(desktop: &dyn DesktopBackend) -> Self {
        let simulated_desktop = desktop.simulated();
        let caps = Self {
            platform: std::env::consts::OS.to_string(),
            simulated_desktop,
            keyboard_mouse_input: !simulated_desktop
                && desktop.desktop_control_supported(),
            clipboard: !simulated_desktop && desktop.clipboard_supported(),
            video_stream: crate::video_stream::default_video_stream_provider().is_some(),
            audio_stream: crate::audio_stream::default_audio_stream_provider().is_some(),
            #[cfg(unix)]
            independent_terminal: unsafe { libc::geteuid() != 0 },
            #[cfg(not(unix))]
            independent_terminal: cfg!(windows) && !crate::elevation::current_elevation_status().is_elevated(),
            file_transfer: true,
            power: crate::power::SystemPower::supported(),
            terminal_shell: if cfg!(target_os = "linux") {
                "$SHELL, falling back to /bin/sh; root is refused".into()
            } else if cfg!(windows) {
                "PowerShell or cmd.exe, subject to the Windows user-session policy".into()
            } else {
                "$SHELL, falling back to /bin/zsh".into()
            },
            terminal_authorization: "valid paired device token + per-device terminal grant + remote control enabled; rechecked on open, resume and permission changes",
            transports: vec!["TLS direct", "iroh QUIC direct/relay", "LAN discovery"],
            graphical_session_reason: if cfg!(target_os = "linux") && !simulated_desktop {
                Some("No active Linux portal grant. Sharing requires KDE Wayland Desktop Mode and local consent")
            } else {
                None
            },
        };
        #[cfg(target_os = "macos")]
        let mut caps = caps;
        #[cfg(target_os = "macos")]
        apply_macos(&mut caps, desktop);
        caps
    }
}

#[cfg(target_os = "macos")]
fn apply_macos(caps: &mut HostCapabilities, desktop: &dyn DesktopBackend) {
    let patch = crate::macos::permissions::capability_patch(desktop);
    caps.video_stream &= patch.video;
    caps.audio_stream &= patch.audio;
    caps.keyboard_mouse_input = patch.keyboard;
    if !desktop.simulated() {
        caps.graphical_session_reason = patch.guidance;
    }
}

/// Local shared-UI snapshot. Excludes credentials, pairing codes and PTY data.
#[derive(Debug, Serialize)]
pub struct HostStatus {
    pub capabilities: HostCapabilities,
    pub control_enabled: bool,
    pub desktop_restart_required: bool,
    pub control_client_id: Option<String>,
    #[cfg(target_os = "linux")]
    pub portal_video_active: bool,
    #[cfg(target_os = "linux")]
    pub portal_audio_active: bool,
    pub attached_terminals: usize,
    pub detached_terminals: usize,
    pub active_file_transfers: usize,
}

impl crate::session::HostRuntime {
    pub async fn status(&self) -> HostStatus {
        let mut capabilities = HostCapabilities::detect(self.desktop.as_ref());
        capabilities.video_stream = self.video_stream_provider.is_some();
        capabilities.audio_stream = self.audio_stream_provider.is_some();
        #[cfg(target_os = "linux")]
        let (portal_video_active, portal_audio_active) = match self.open_share() {
            Some(share) if share.live() => {
                capabilities.video_stream = true;
                capabilities.audio_stream = share.audio;
                capabilities.keyboard_mouse_input = share.desktop_control_supported();
                capabilities.graphical_session_reason = None;
                share.active_streams()
            }
            Some(_) => {
                capabilities.video_stream = false;
                capabilities.audio_stream = false;
                capabilities.keyboard_mouse_input = false;
                (false, false)
            }
            None => (false, false),
        };
        #[cfg(target_os = "macos")]
        apply_macos(&mut capabilities, self.desktop.as_ref());
        let control_enabled = self.state.lock().await.control_enabled
            && self.service_gate.as_ref().is_none_or(|gate| *gate.borrow());
        let control_client_id = self.active_session_client_id.lock().await.clone();
        let (attached_terminals, detached_terminals) = self.terminals.live_counts();
        let active_file_transfers = self.file_transfers.active_count();
        HostStatus {
            capabilities,
            control_enabled,
            control_client_id,
            desktop_restart_required: self.codes().restart_required(),
            #[cfg(target_os = "linux")]
            portal_video_active,
            #[cfg(target_os = "linux")]
            portal_audio_active,
            attached_terminals,
            detached_terminals,
            active_file_transfers,
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;
    use crate::macos::MacosDesktop;
    use crate::macos::permissions::{self, Grants};

    #[test]
    fn mac_capability_report_follows_the_desktop_probe() {
        let denied = MacosDesktop::with_probe(Grants {
            screen_recording: false,
            accessibility: true,
            audio_exclusion: true,
        });
        let caps = HostCapabilities::detect(&denied);
        assert!(!caps.video_stream && !caps.audio_stream && !caps.keyboard_mouse_input);
        assert_eq!(caps.graphical_session_reason, Some(permissions::SCREEN_RECORDING));

        let input_off = MacosDesktop::with_probe(Grants {
            screen_recording: true,
            accessibility: false,
            audio_exclusion: true,
        });
        let caps = HostCapabilities::detect(&input_off);
        assert!(caps.video_stream && caps.audio_stream && !caps.keyboard_mouse_input);
        assert_eq!(caps.graphical_session_reason, Some(permissions::ACCESSIBILITY));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::desktop::unsupported::UnsupportedDesktopBackend;

    #[test]
    fn linux_status_reports_terminal_without_desktop_features() {
        let desktop = UnsupportedDesktopBackend::new("Linux");
        let caps = HostCapabilities::detect(&desktop);
        assert_eq!(caps.independent_terminal, unsafe { libc::geteuid() != 0 });
        assert!(!caps.keyboard_mouse_input);
        assert!(!caps.clipboard);
        assert!(!caps.video_stream);
        assert!(!caps.audio_stream);
        assert!(caps.graphical_session_reason.is_some());
    }
}
