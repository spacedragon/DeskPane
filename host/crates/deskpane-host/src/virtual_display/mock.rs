//! A simulated virtual display driver with the behavior measured on Windows
//! with VirtualDrivers 26.12.3.103: the display appears at 1920x1080 60 Hz,
//! gets a new `DISPLAYn` name each time it reappears and falls back to its
//! default mode. Used by tests and by the synthetic desktop.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use deskpane_protocol::{DisplayMode, VirtualDisplayLayout};

use super::{reason, Adapter, Backend, Failure, Output};

/// Modes the driver offers without a configuration file.
pub fn fallback_modes() -> Vec<DisplayMode> {
    let mut modes = Vec::new();
    for (w, h) in [(800, 600), (1280, 720), (1366, 768), (1920, 1080), (2560, 1440), (3840, 2160)] {
        for hz in [30, 60, 90, 120, 144, 165] {
            // The driver lists 130 Hz instead of 120 Hz for 1280x720.
            let hz = if (w, h, hz) == (1280, 720, 120) { 130 } else { hz };
            modes.push(DisplayMode::new(w, h, hz));
        }
    }
    modes
}

#[derive(Debug, Clone)]
pub struct State {
    pub adapter: Adapter,
    pub enabled: bool,
    /// The displays that are not ours.
    pub physical: Vec<Output>,
    pub next_gdi: u32,
    pub ours: Option<Output>,
    pub offered: Vec<DisplayMode>,
    /// DeskPane created the configuration, so `add_mode` may extend it.
    pub owned_config: bool,
    // Faults.
    pub fail_enable: bool,
    pub never_appears: bool,
    pub becomes_primary: bool,
    pub moves_others: bool,
    pub ignores_mode: bool,
    /// A mode change makes the display the main display.
    pub primary_after_mode: bool,
    /// A mode change makes the display disappear.
    pub vanishes_after_mode: bool,
    /// This monitor appears at the next pause, as a monitor switching back.
    pub connects_on_pause: Option<Output>,
    /// Windows refuses to mirror the main display.
    pub refuses_mirror: bool,
    /// Mirroring would change the other displays, as Windows does when it
    /// picks a common mode for all of them. The backend puts them back.
    pub mirror_moves_others: bool,
    /// Mirroring changes only the scale of the other displays, too late for
    /// the backend to notice. Extending gives it back.
    pub mirror_scales_others: bool,
    /// Mirroring changes the other displays and the backend cannot put them
    /// back.
    pub restore_fails: bool,
    /// The next this many attempts to stop the adapter fail.
    pub fail_disable: u32,
    /// Calls to `set_enabled`, for assertions.
    pub toggles: Vec<bool>,
    pub layouts: Vec<VirtualDisplayLayout>,
    pub mode_sets: Vec<(String, DisplayMode)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            adapter: Adapter::Disabled,
            enabled: false,
            physical: vec![Output {
                id: "DISPLAY5".into(),
                device_path: r"\\?\DISPLAY#ABC1234#5&1f2e3d4c&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".into(),
                ours: false,
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                refresh_millihz: 60_000,
                scale: 150,
                primary: true,
                cloned: false,
            }],
            next_gdi: 46,
            ours: None,
            offered: fallback_modes(),
            owned_config: false,
            fail_enable: false,
            never_appears: false,
            becomes_primary: false,
            moves_others: false,
            ignores_mode: false,
            primary_after_mode: false,
            vanishes_after_mode: false,
            connects_on_pause: None,
            refuses_mirror: false,
            mirror_moves_others: false,
            mirror_scales_others: false,
            restore_fails: false,
            fail_disable: 0,
            toggles: Vec::new(),
            layouts: Vec::new(),
            mode_sets: Vec::new(),
        }
    }
}

impl State {
    fn right_edge(&self) -> i32 {
        self.physical.iter().map(|o| o.x + o.width as i32).max().unwrap_or(0)
    }

    /// No monitor: Windows shows only a fallback output without a device
    /// path, as measured on a computer whose monitor was switched off.
    pub fn headless() -> Self {
        Self {
            physical: vec![Output {
                id: "DISPLAY5".into(),
                device_path: String::new(),
                ours: false,
                x: 0,
                y: 0,
                width: 1024,
                height: 768,
                refresh_millihz: 60_000,
                scale: 150,
                primary: true,
                cloned: false,
            }],
            ..Self::default()
        }
    }

    pub fn appear(&mut self) {
        if self.never_appears {
            return;
        }
        let id = format!("DISPLAY{}", self.next_gdi);
        self.next_gdi += 11;
        // Without a monitor, the display replaces the fallback output and
        // becomes the main display. The fallback does not come back.
        let alone = !self.physical.iter().any(Output::is_monitor);
        if alone {
            self.physical.clear();
        }
        self.ours = Some(Output {
            id,
            device_path: r"\\?\DISPLAY#MTT1337#1&5c6d7e8f&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".into(),
            ours: true,
            x: self.right_edge(),
            y: 0,
            width: 1920,
            height: 1080,
            refresh_millihz: 60_000,
            scale: 100,
            primary: self.becomes_primary || alone,
            cloned: false,
        });
        if self.moves_others {
            for o in &mut self.physical {
                o.x += 1;
            }
        }
    }

    /// The main display, which a mirroring display shows.
    pub fn main(&self) -> Option<&Output> {
        self.physical.iter().find(|o| o.primary && o.is_monitor())
    }

    /// The display leaves the desktop without its adapter stopping, as when
    /// another program or the user takes it off.
    pub fn detach(&mut self) {
        self.ours = None;
    }

    /// The adapter restarts on its own, as after a driver or device reset.
    pub fn bounce(&mut self) {
        if self.enabled {
            self.ours = None;
            self.appear();
        }
    }
}

/// Clones share one state, so a test can inspect and steer the backend that
/// the manager owns.
#[derive(Clone, Default)]
pub struct MockBackend(pub Arc<Mutex<State>>);

impl MockBackend {
    pub fn with(f: impl FnOnce(&mut State)) -> Self {
        let mock = Self::default();
        f(&mut mock.state());
        mock
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
}

impl Backend for MockBackend {
    fn adapter(&mut self) -> Result<Adapter, Failure> {
        let s = self.state();
        Ok(match s.adapter {
            Adapter::Disabled | Adapter::Enabled if s.enabled => Adapter::Enabled,
            Adapter::Disabled | Adapter::Enabled => Adapter::Disabled,
            other => other,
        })
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), Failure> {
        let mut s = self.state();
        s.toggles.push(enabled);
        if !matches!(s.adapter, Adapter::Disabled | Adapter::Enabled) {
            return Err(Failure::new(reason::DRIVER_MISSING, "no adapter"));
        }
        if enabled && s.fail_enable {
            return Err(Failure::new(reason::FAILED, "enable failed"));
        }
        if !enabled && s.fail_disable > 0 {
            s.fail_disable -= 1;
            return Err(Failure::new(reason::FAILED, "disable failed"));
        }
        if s.enabled == enabled {
            return Ok(());
        }
        s.enabled = enabled;
        if enabled {
            s.appear();
        } else {
            s.ours = None;
            if s.moves_others {
                for o in &mut s.physical {
                    o.x -= 1;
                }
            }
        }
        Ok(())
    }

    fn outputs(&mut self) -> Result<Vec<Output>, Failure> {
        let s = self.state();
        let mut all = s.physical.clone();
        all.extend(s.ours.clone());
        Ok(all)
    }

    fn modes(&mut self, id: &str) -> Result<Vec<DisplayMode>, Failure> {
        let s = self.state();
        if s.ours.as_ref().is_some_and(|o| o.id == id) {
            Ok(s.offered.clone())
        } else {
            Err(Failure::new(reason::FAILED, "unknown display"))
        }
    }

    fn set_mode(&mut self, id: &str, mode: DisplayMode) -> Result<(), Failure> {
        let mut s = self.state();
        s.mode_sets.push((id.to_owned(), mode));
        if !s.offered.contains(&mode) {
            return Err(Failure::new(reason::MODE_UNSUPPORTED, "not offered"));
        }
        let ignores = s.ignores_mode;
        let primary = s.primary_after_mode;
        let Some(o) = s.ours.as_mut().filter(|o| o.id == id) else {
            return Err(Failure::new(reason::FAILED, "unknown display"));
        };
        if primary {
            o.primary = true;
        }
        if !ignores {
            o.width = mode.width;
            o.height = mode.height;
            o.refresh_millihz = mode.refresh_hz * 1000;
        }
        if s.vanishes_after_mode {
            s.ours = None;
        }
        Ok(())
    }

    fn set_layout(&mut self, layout: VirtualDisplayLayout) -> Result<(), Failure> {
        let mut s = self.state();
        s.layouts.push(layout);
        if s.ours.is_none() {
            return Err(Failure::new(reason::FAILED, "no display"));
        }
        match layout {
            VirtualDisplayLayout::Mirror => {
                let main = s.main().cloned();
                let Some(main) = main.filter(|_| !s.refuses_mirror) else {
                    return Err(Failure::new(reason::FAILED, "SetDisplayConfig refused the clone path"));
                };
                // Measured with an 800x600 virtual display: Windows shrank
                // the main display to a size both support.
                let fits = s.ours.as_ref().is_some_and(|o| (o.width, o.height) == (main.width, main.height));
                if s.restore_fails {
                    for o in &mut s.physical {
                        (o.width, o.height, o.scale) = (1280, 720, 100);
                    }
                    return Err(Failure::new(reason::RESTORE_FAILED, "other displays changed and are not as before"));
                }
                if s.mirror_moves_others || !fits {
                    return Err(Failure::new(reason::FAILED, "the layout would change other displays"));
                }
                if s.mirror_scales_others {
                    for o in &mut s.physical {
                        o.scale = 100;
                    }
                }
                let o = s.ours.as_mut().expect("ours");
                // One monitor to applications, under the main display's name.
                o.id = main.id.clone();
                (o.x, o.y, o.width, o.height) = (main.x, main.y, main.width, main.height);
                o.primary = true;
                o.cloned = true;
            }
            VirtualDisplayLayout::Extend => {
                if s.ours.as_ref().is_some_and(|o| !o.cloned) {
                    return Ok(());
                }
                let id = format!("DISPLAY{}", s.next_gdi);
                s.next_gdi += 11;
                if s.mirror_scales_others {
                    for o in &mut s.physical {
                        o.scale = 150;
                    }
                }
                let x = s.right_edge();
                let o = s.ours.as_mut().expect("ours");
                o.id = id;
                (o.x, o.y, o.width, o.height, o.refresh_millihz) = (x, 0, 1920, 1080, 60_000);
                o.primary = false;
                o.cloned = false;
            }
        }
        Ok(())
    }

    fn add_mode(&mut self, mode: DisplayMode) -> Result<bool, Failure> {
        let mut s = self.state();
        if !s.owned_config {
            return Ok(false);
        }
        if !s.offered.contains(&mode) {
            s.offered.push(mode);
        }
        Ok(true)
    }

    fn pause(&mut self, _: Duration) {
        let mut s = self.state();
        if let Some(monitor) = s.connects_on_pause.take() {
            s.physical.push(monitor);
        }
    }
}
