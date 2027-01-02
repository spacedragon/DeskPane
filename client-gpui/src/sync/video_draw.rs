//! A video wake carries no pixel buffer. Rendering still picks the latest
//! frame, including after a late decode, coalesced invalidation, or stall.
//! Early draws are available in every video mode (Office, Game and Media);
//! Media's audio-sync hold in `VideoPacingQueue` is separate from VSync
//! and still applies when a frame is due.
use crate::bridge::display::EarlyFrame;
use gpui_kit::{App, PowerMode, ThermalState, Window};

/// Whether a new decoded frame should take the video wake path, which
/// may draw between display refreshes. A stream at or below the display
/// rate pairs with refreshes either way; a faster stream only does so
/// when VSync is off, so its frames are submitted as they arrive.
pub fn video_wake_is_pair(requested_fps: u32, display_hz: u32, vsync_enabled: bool) -> bool {
    requested_fps <= display_hz || !vsync_enabled
}

/// Whether an active video session may draw early at all. This is about
/// the session, not the mode: a suspended or epoch-less session draws
/// only on ordinary refreshes, in every mode.
pub fn video_early_draw_eligible(active: bool, suspended: bool, has_epoch: bool) -> bool {
    active && !suspended && has_epoch
}

/// Power and thermal safety ceiling for early draws, in every mode and
/// whether VSync is on or off. Low power and Serious or Critical thermal
/// states defer to the next refresh instead of drawing between ticks.
pub fn power_allows_early_draw(power: PowerMode, thermal: ThermalState) -> bool {
    power != PowerMode::LowPower && matches!(thermal, ThermalState::Nominal | ThermalState::Fair)
}

#[derive(Default)]
pub struct VideoDraw {
    #[cfg(target_os = "macos")]
    link: Option<gpui_apple::display_link::VideoLink>,
    #[cfg(not(target_os = "macos"))]
    link: Option<EarlyFrame>,
}

impl VideoDraw {
    pub fn observe(&mut self, window: &Window, enabled: bool) {
        let link = if enabled && window.is_visible() {
            EarlyFrame::current()
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        let link = link.and_then(EarlyFrame::bind_video);
        self.link = link;
    }

    fn frame(&self) -> Option<&EarlyFrame> {
        #[cfg(target_os = "macos")]
        return self.link.as_ref()?.frame();
        #[cfg(not(target_os = "macos"))]
        self.link.as_ref()
    }

    pub fn clear(&mut self) {
        self.link = None;
    }

    /// Ask the captured window's display link to present new video
    /// pictures between refresh cycles, or to wait for the next cycle.
    /// A no-op on platforms without an early-frame link.
    pub fn set_unsynced_video(&self, unsynced: bool) {
        if let Some(link) = self.frame() {
            link.clone().set_unsynced_video(unsynced);
        }
    }

    /// Set the captured window's frame-rate range for a display
    /// refreshing at `hz`, or clear it when `hz` is unknown. Other
    /// windows' links are untouched.
    pub fn set_frame_rate_range_for_hz(&self, hz: u32) {
        if let Some(link) = self.frame() {
            link.clone().set_frame_rate_range_for_hz(hz);
        }
    }

    pub fn after_update(
        &mut self,
        cx: &App,
        enabled: bool,
        changed: bool,
    ) -> Option<EarlyFrame> {
        if !enabled {
            self.clear();
        }
        if !changed || self.link.is_none() {
            return None;
        }
        if !power_allows_early_draw(cx.power_mode(), cx.thermal_state()) {
            return None;
        }
        self.frame().cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PowerMode, ThermalState, power_allows_early_draw, video_early_draw_eligible,
        video_wake_is_pair,
    };

    #[test]
    fn vsync_on_keeps_a_faster_stream_on_the_plain_wake() {
        assert!(!video_wake_is_pair(90, 60, true));
        assert!(!video_wake_is_pair(61, 60, true));
        assert!(!video_wake_is_pair(240, 120, true));
    }

    #[test]
    fn vsync_off_uses_video_wake_above_the_display_rate() {
        assert!(video_wake_is_pair(90, 60, false));
        assert!(video_wake_is_pair(60, 60, true));
        assert!(video_wake_is_pair(30, 60, true));
        assert!(!video_wake_is_pair(61, 60, true));
        assert!(video_wake_is_pair(240, 120, false));
    }

    #[test]
    fn early_draw_eligibility_depends_on_session_not_mode() {
        assert!(video_early_draw_eligible(true, false, true));
        assert!(!video_early_draw_eligible(false, false, true));
        assert!(!video_early_draw_eligible(true, true, true));
        assert!(!video_early_draw_eligible(true, false, false));
    }

    #[test]
    fn power_and_thermal_cap_early_draws_in_every_mode() {
        for power in [PowerMode::Unknown, PowerMode::Balanced] {
            for thermal in [ThermalState::Nominal, ThermalState::Fair] {
                assert!(power_allows_early_draw(power, thermal));
            }
            for thermal in [ThermalState::Serious, ThermalState::Critical] {
                assert!(!power_allows_early_draw(power, thermal));
            }
        }
        // Low power defers even when thermally nominal.
        assert!(!power_allows_early_draw(
            PowerMode::LowPower,
            ThermalState::Nominal
        ));
    }
}
