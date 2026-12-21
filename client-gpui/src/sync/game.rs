//! A game wake carries no pixel buffer. Steady arrivals use the latest
//! frame directly. A brief burst can instead be scheduled across refreshes.
mod pacing;
use crate::bridge::display::EarlyFrame;
use gpui_kit::{App, PowerMode, ThermalState, Window};

#[derive(Default)]
pub struct GameDraw {
    link: Option<EarlyFrame>,
    pub pacing: pacing::Pacing<crate::bridge::IncomingFrame>,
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
        self.pacing = Default::default();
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
