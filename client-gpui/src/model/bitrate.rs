//! Client-side recommended video bitrate state and preferences resolution.
//!
//! Keeps automatic-mode starting references separate from legacy/manual hard
//! bitrate caps (`video_limits_mbps`) so existing users' manual limits never
//! change while automatic mode starts from a format-aware recommendation (or
//! user-adjusted starting point) without imposing a fixed cap.

use deskpane_protocol::{
    RecommendedBitrateInput, VideoChroma, VideoCodec, VideoPolicy, recommended_bitrate_mbps,
};

use super::frame_rate::HostLimits;

/// Active client/stream parameters used to compute the recommended bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateContext {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub ten_bit: bool,
    pub chroma: VideoChroma,
}

impl BitrateContext {
    pub fn recommended_mbps(self) -> u16 {
        recommended_bitrate_mbps(RecommendedBitrateInput::new(
            self.width,
            self.height,
            self.fps,
            self.codec,
            self.ten_bit,
            self.chroma,
        ))
    }

    pub fn clamped_recommended_mbps(self, host_max_mbps: u16) -> u16 {
        self.recommended_mbps()
            .clamp(VideoPolicy::MIN, host_max_mbps.max(VideoPolicy::MIN))
    }
}

/// Resolved bitrate settings for the active host in the session HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateState {
    /// Formula-computed recommendation clamped to what the connected Host accepts.
    pub recommended_mbps: u16,
    /// Saved manual hard ceiling (`video_limits_mbps`), if any.
    pub manual_limit_mbps: Option<u16>,
    /// Saved Auto-mode starting reference (`video_start_mbps`), if customized.
    pub auto_start_override_mbps: Option<u16>,
    /// Maximum value accepted by the connected Host (`45` on legacy Hosts, `240` on new).
    pub host_max_mbps: u16,
    /// Whether the connected Host accepts `VideoPolicy::start_mbps`.
    pub host_supports_start_mbps: bool,
}

impl BitrateState {
    pub fn resolve(
        context: BitrateContext,
        manual_limit_mbps: Option<u16>,
        auto_start_override_mbps: Option<u16>,
        host_limits: HostLimits,
    ) -> Self {
        let max = host_limits.max_mbps.max(VideoPolicy::MIN);
        let recommended_mbps = context.clamped_recommended_mbps(max);
        Self {
            recommended_mbps,
            manual_limit_mbps: manual_limit_mbps.map(|v| v.clamp(VideoPolicy::MIN, max)),
            auto_start_override_mbps: auto_start_override_mbps
                .map(|v| v.clamp(VideoPolicy::MIN, max)),
            host_max_mbps: max,
            host_supports_start_mbps: host_limits.start_mbps,
        }
    }

    pub fn is_auto(self) -> bool {
        self.manual_limit_mbps.is_none()
    }

    /// Effective starting/reference bitrate in Auto mode.
    pub fn auto_start_mbps(self) -> u16 {
        self.auto_start_override_mbps
            .unwrap_or(self.recommended_mbps)
            .clamp(VideoPolicy::MIN, self.host_max_mbps)
    }

    /// Value shown on the bitrate slider thumb (Auto starting point or manual cap).
    pub fn slider_mbps(self) -> u16 {
        self.manual_limit_mbps
            .unwrap_or_else(|| self.auto_start_mbps())
            .clamp(VideoPolicy::MIN, self.host_max_mbps)
    }

    /// Whether the user customized the Auto starting reference away from the formula value.
    pub fn is_custom_auto_start(self) -> bool {
        self.is_auto()
            && self
                .auto_start_override_mbps
                .is_some_and(|v| v != self.recommended_mbps)
    }

    /// Starting bitrate hint to place on `VideoPolicy::start_mbps`.
    ///
    /// Sent only when in Auto mode, the Host supports `video_start_mbps`, and
    /// the user explicitly customized a starting reference. Formula defaults
    /// are computed by the Host when a stream opens so mid-stream FPS, chroma,
    /// resolution, or codec changes never overwrite measured path bandwidth.
    pub fn wire_start_mbps(self) -> Option<u16> {
        if self.is_auto() && self.host_supports_start_mbps {
            self.auto_start_override_mbps
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_protocol::Capabilities;

    fn new_host_limits() -> HostLimits {
        HostLimits::from(&Capabilities {
            video_policy: true,
            video_max_mbps: Some(240),
            video_max_fps: Some(480),
            video_start_mbps: true,
            ..Default::default()
        })
    }

    fn legacy_host_limits() -> HostLimits {
        HostLimits::from(&Capabilities {
            video_policy: true,
            ..Default::default()
        })
    }

    #[test]
    fn auto_mode_exposes_recommended_start_and_custom_override_without_manual_cap() {
        let ctx = BitrateContext {
            width: 3840,
            height: 2160,
            fps: 120,
            codec: VideoCodec::Hevc,
            ten_bit: false,
            chroma: VideoChroma::Yuv420,
        };
        let limits = new_host_limits();

        let state = BitrateState::resolve(ctx, None, None, limits);
        assert!(state.is_auto());
        assert_eq!(state.recommended_mbps, 114);
        assert_eq!(state.slider_mbps(), 114);
        // Formula defaults stay off the wire; the Host computes them on stream open.
        assert_eq!(state.wire_start_mbps(), None);
        assert!(!state.is_custom_auto_start());

        // Dragging the slider in Auto mode sets a custom start reference without a manual cap.
        let custom = BitrateState::resolve(ctx, None, Some(90), limits);
        assert!(custom.is_auto());
        assert!(custom.is_custom_auto_start());
        assert_eq!(custom.slider_mbps(), 90);
        assert_eq!(custom.wire_start_mbps(), Some(90));
        let policy = limits.policy_with_start(
            true,
            custom.manual_limit_mbps,
            custom.wire_start_mbps(),
            120,
        );
        assert_eq!(policy.max_mbps, None);
        assert_eq!(policy.start_mbps, Some(90));
    }

    #[test]
    fn legacy_manual_limit_is_preserved_and_suppresses_auto_start_hint() {
        let ctx = BitrateContext {
            width: 3840,
            height: 2160,
            fps: 60,
            codec: VideoCodec::Hevc,
            ten_bit: false,
            chroma: VideoChroma::Yuv420,
        };
        let limits = new_host_limits();
        let state = BitrateState::resolve(ctx, Some(25), Some(90), limits);
        assert!(!state.is_auto());
        assert_eq!(state.recommended_mbps, 75);
        assert_eq!(state.slider_mbps(), 25);
        assert_eq!(state.wire_start_mbps(), None);
        let policy =
            limits.policy_with_start(true, state.manual_limit_mbps, state.wire_start_mbps(), 60);
        assert_eq!(policy.max_mbps, Some(25));
        assert_eq!(policy.start_mbps, None);
    }

    #[test]
    fn older_host_clamps_display_and_never_receives_start_mbps() {
        let ctx = BitrateContext {
            width: 3840,
            height: 2160,
            fps: 60,
            codec: VideoCodec::Hevc,
            ten_bit: false,
            chroma: VideoChroma::Yuv420,
        };
        let legacy = legacy_host_limits();
        let state = BitrateState::resolve(ctx, None, None, legacy);
        assert_eq!(state.recommended_mbps, VideoPolicy::LEGACY_MAX);
        assert_eq!(state.slider_mbps(), VideoPolicy::LEGACY_MAX);
        assert_eq!(state.wire_start_mbps(), None);
        let policy = legacy.policy_with_start(true, None, state.wire_start_mbps(), 60);
        assert!(
            !serde_json::to_string(&policy)
                .unwrap()
                .contains("start_mbps")
        );
    }
}
