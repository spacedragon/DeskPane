//! A game wake carries no pixel buffer. Rendering still picks the latest
//! frame, including after a late decode, coalesced invalidation, or stall.
use crate::bridge::display::EarlyFrame;
use gpui_kit::{App, PowerMode, ThermalState, Window};

/// Whether a new decoded frame should take the video wake path, which
/// may draw between display refreshes. A stream at or below the display
/// rate pairs with refreshes either way; a faster stream only does so
/// when VSync is off, so its frames are submitted as they arrive.
pub fn video_wake_is_pair(requested_fps: u32, display_hz: u32, vsync_enabled: bool) -> bool {
    requested_fps <= display_hz || !vsync_enabled
}

#[derive(Default)]
pub struct GameDraw {
    link: Option<EarlyFrame>,
}

impl GameDraw {
    pub fn observe(&mut self, window: &Window, enabled: bool) {
        self.link = if enabled && window.is_visible() {
            EarlyFrame::current()
        } else {
            None
        };
    }

    pub fn clear(&mut self) {
        self.link = None;
    }

    /// Ask the captured window's display link to present new video
    /// pictures between refresh cycles, or to wait for the next cycle.
    /// A no-op on platforms without an early-frame link.
    pub fn set_unsynced_video(&self, unsynced: bool) {
        if let Some(link) = &self.link {
            link.clone().set_unsynced_video(unsynced);
        }
    }

    pub fn after_update(&mut self, cx: &App, enabled: bool, changed: bool) -> Option<EarlyFrame> {
        if !enabled {
            self.clear();
        }
        if !changed || self.link.is_none() {
            return None;
        }
        if cx.power_mode() == PowerMode::LowPower
            || !matches!(
                cx.thermal_state(),
                ThermalState::Nominal | ThermalState::Fair
            )
        {
            return None;
        }
        self.link.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::video_wake_is_pair;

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
}
