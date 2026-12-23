//! Client-side Office 4:4:4 chroma negotiation, anti-mislabeling effective format
//! resolution, and user-facing fallback reason mapping.

use deskpane_i18n as tr;
use deskpane_protocol::VideoChroma;

/// CoreVideo FourCC `'444f'` (`kCVPixelFormatType_444YpCbCr8BiPlanarFullRange`).
pub const FOURCC_444F: u32 = u32::from_be_bytes(*b"444f");
/// CoreVideo FourCC `'444v'` (`kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange`).
pub const FOURCC_444V: u32 = u32::from_be_bytes(*b"444v");
/// CoreVideo FourCC `'420f'` (`kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`).
pub const FOURCC_420F: u32 = u32::from_be_bytes(*b"420f");
/// CoreVideo FourCC `'420v'` (`kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`).
pub const FOURCC_420V: u32 = u32::from_be_bytes(*b"420v");

/// Authoritative snapshot of Office 4:4:4 chroma preference, capability negotiation,
/// and actual observed decode format for one device / session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromaDisplayState {
    pub requested: bool,
    pub client_supported: bool,
    pub host_supported: bool,
    pub connected: bool,
    pub network_video_active: bool,
    pub is_game_mode: bool,
    pub runtime_decode_fallback: bool,
    pub host_reported_chroma: Option<VideoChroma>,
    pub host_reported_reason: Option<String>,
    /// Actual decoded surface FourCC from the platform video bridge (`444f`, `420f`, etc.).
    pub decoded_pixel_format: Option<u32>,
}

impl ChromaDisplayState {
    /// Whether `VideoPolicy.office_chroma_444` should be set on the wire.
    ///
    /// Never advertises `true` to a Host that did not negotiate `office_chroma_444`,
    /// nor after a local runtime decoder fallback.
    pub fn policy_requests_444(&self) -> bool {
        self.requested
            && self.client_supported
            && self.host_supported
            && !self.runtime_decode_fallback
    }

    /// Classifies the actual decoded surface FourCC when known.
    pub fn decoded_chroma(&self) -> Option<VideoChroma> {
        match self.decoded_pixel_format? {
            FOURCC_444F | FOURCC_444V => Some(VideoChroma::Yuv444),
            FOURCC_420F | FOURCC_420V => Some(VideoChroma::Yuv420),
            _ => None,
        }
    }

    /// Actual effective chroma format of the active network stream.
    ///
    /// Anti-mislabeling rule: only reports `Yuv444` when both the Host stream status
    /// (if present) and the actual decoded surface (if present) agree on 4:4:4.
    /// A decoded `420f` surface or an older Host never displays as `4:4:4`.
    pub fn effective_chroma(&self) -> Option<VideoChroma> {
        if !self.connected || !self.network_video_active {
            return None;
        }
        let decoded = self.decoded_chroma();
        if !self.host_supported {
            return Some(VideoChroma::Yuv420);
        }
        match (self.host_reported_chroma, decoded) {
            (Some(VideoChroma::Yuv444), Some(VideoChroma::Yuv444)) => Some(VideoChroma::Yuv444),
            (Some(VideoChroma::Yuv444), None) => None,
            _ => Some(VideoChroma::Yuv420),
        }
    }

    /// Whether the toggle control should be disabled on the given surface.
    pub fn switch_disabled(&self, is_settings_surface: bool) -> bool {
        if !self.client_supported {
            return true;
        }
        if !self.connected {
            return !is_settings_surface;
        }
        !self.host_supported
    }

    /// Localized fallback reason when 4:4:4 is unavailable or could not activate.
    pub fn fallback_reason(&self) -> Option<String> {
        if !self.client_supported {
            return Some(tr::chroma_reason_client_unsupported().to_owned());
        }
        if !self.requested {
            if self.connected && !self.host_supported {
                return Some(tr::chroma_reason_host_unsupported().to_owned());
            }
            return None;
        }
        if self.effective_chroma() == Some(VideoChroma::Yuv444) {
            return None;
        }
        if self.runtime_decode_fallback {
            return Some(tr::chroma_reason_decode_fallback().to_owned());
        }
        if self.connected && !self.host_supported {
            return Some(tr::chroma_reason_host_unsupported().to_owned());
        }
        if self.connected && self.network_video_active && self.is_game_mode {
            return Some(tr::chroma_reason_game_mode().to_owned());
        }
        if let Some(reason) = self.host_reported_reason.as_deref() {
            return Some(tr::peer_message(reason).to_owned());
        }
        if self.connected && self.network_video_active {
            return Some(tr::chroma_reason_fallback_generic().to_owned());
        }
        None
    }

    /// Concise status subtitle shown alongside the Office 4:4:4 switch.
    pub fn status_line(&self) -> String {
        if !self.client_supported {
            return tr::chroma_fallback_status(tr::chroma_reason_client_unsupported());
        }
        if !self.connected {
            return if self.requested {
                tr::chroma_next_connection().to_owned()
            } else {
                tr::chroma_off_status().to_owned()
            };
        }
        if !self.host_supported {
            return tr::chroma_fallback_status(tr::chroma_reason_host_unsupported());
        }
        if !self.network_video_active {
            return if self.requested {
                tr::chroma_waiting_stream().to_owned()
            } else {
                tr::chroma_off_status().to_owned()
            };
        }
        match self.effective_chroma() {
            Some(VideoChroma::Yuv444) => tr::chroma_active_444().to_owned(),
            _ if !self.requested => tr::chroma_off_status().to_owned(),
            _ => match self.fallback_reason() {
                Some(reason) => tr::chroma_fallback_status(reason),
                None => tr::chroma_active_420().to_owned(),
            },
        }
    }

    /// True when the status subtitle represents an active fallback or unsupported warning.
    pub fn is_fallback_warning(&self) -> bool {
        !self.client_supported
            || (self.requested
                && self.connected
                && self.effective_chroma() != Some(VideoChroma::Yuv444)
                && self.fallback_reason().is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_connected() -> ChromaDisplayState {
        ChromaDisplayState {
            requested: false,
            client_supported: true,
            host_supported: true,
            connected: true,
            network_video_active: true,
            is_game_mode: false,
            runtime_decode_fallback: false,
            host_reported_chroma: Some(VideoChroma::Yuv420),
            host_reported_reason: None,
            decoded_pixel_format: Some(FOURCC_420F),
        }
    }

    #[test]
    fn default_off_stays_420_without_warning() {
        let st = base_connected();
        assert!(!st.policy_requests_444());
        assert_eq!(st.effective_chroma(), Some(VideoChroma::Yuv420));
        assert_eq!(st.fallback_reason(), None);
        assert!(!st.is_fallback_warning());
        assert_eq!(st.status_line(), tr::chroma_off_status());
    }

    #[test]
    fn active_444_requires_both_host_and_decoded_surface_agreement() {
        let mut st = base_connected();
        st.requested = true;
        st.host_reported_chroma = None;
        st.decoded_pixel_format = Some(FOURCC_444F);
        assert_ne!(st.effective_chroma(), Some(VideoChroma::Yuv444));
        st.host_reported_chroma = Some(VideoChroma::Yuv444);
        st.decoded_pixel_format = None;
        assert_eq!(st.effective_chroma(), None);
        st.decoded_pixel_format = Some(FOURCC_444F);
        assert!(st.policy_requests_444());
        assert_eq!(st.effective_chroma(), Some(VideoChroma::Yuv444));
        assert_eq!(st.fallback_reason(), None);
        assert!(!st.is_fallback_warning());
        assert_eq!(st.status_line(), tr::chroma_active_444());

        // Anti-mislabeling: if decoded surface is still 420f despite Host claiming 444,
        // never claim 4:4:4!
        st.decoded_pixel_format = Some(FOURCC_420F);
        assert_eq!(st.effective_chroma(), Some(VideoChroma::Yuv420));
        assert!(st.is_fallback_warning());

        // Anti-mislabeling: if Host reports 420 even with a stale 444f frame, report 420.
        st.host_reported_chroma = Some(VideoChroma::Yuv420);
        st.decoded_pixel_format = Some(FOURCC_444F);
        assert_eq!(st.effective_chroma(), Some(VideoChroma::Yuv420));
    }

    #[test]
    fn game_mode_and_unsupported_peers_fall_back_with_clear_reason() {
        // Game mode
        let mut game = base_connected();
        game.requested = true;
        game.is_game_mode = true;
        game.host_reported_reason = Some("deskpane:chroma_game_mode".into());
        assert_eq!(game.effective_chroma(), Some(VideoChroma::Yuv420));
        assert_eq!(
            game.fallback_reason().as_deref(),
            Some(tr::chroma_reason_game_mode())
        );

        // Older / unsupported Host
        let mut old_host = base_connected();
        old_host.requested = true;
        old_host.host_supported = false;
        old_host.host_reported_chroma = None;
        assert!(!old_host.policy_requests_444());
        assert_eq!(old_host.effective_chroma(), Some(VideoChroma::Yuv420));
        assert_eq!(
            old_host.fallback_reason().as_deref(),
            Some(tr::chroma_reason_host_unsupported())
        );
        assert!(old_host.switch_disabled(true));

        // Unsupported local client
        let mut old_client = base_connected();
        old_client.requested = true;
        old_client.client_supported = false;
        assert!(!old_client.policy_requests_444());
        assert_eq!(
            old_client.fallback_reason().as_deref(),
            Some(tr::chroma_reason_client_unsupported())
        );
        assert!(old_client.switch_disabled(true));

        // Runtime decoder fallback
        let mut dec_fb = base_connected();
        dec_fb.requested = true;
        dec_fb.runtime_decode_fallback = true;
        assert!(!dec_fb.policy_requests_444());
        assert_eq!(
            dec_fb.fallback_reason().as_deref(),
            Some(tr::chroma_reason_decode_fallback())
        );

        // Host encoder unsupported fallback reason
        let mut enc_fb = base_connected();
        enc_fb.requested = true;
        enc_fb.host_reported_reason = Some("deskpane:chroma_encoder_unsupported".into());
        assert_eq!(
            enc_fb.fallback_reason().as_deref(),
            Some(tr::chroma_reason_encoder_unsupported())
        );
    }

    #[test]
    fn offline_settings_allow_preset_only_on_capable_client() {
        let mut offline = base_connected();
        offline.connected = false;
        offline.network_video_active = false;
        offline.host_supported = false;
        assert!(!offline.switch_disabled(true));
        assert!(offline.switch_disabled(false));
        assert_eq!(offline.status_line(), tr::chroma_off_status());

        offline.requested = true;
        assert_eq!(offline.status_line(), tr::chroma_next_connection());

        offline.client_supported = false;
        assert!(offline.switch_disabled(true));
    }
}
