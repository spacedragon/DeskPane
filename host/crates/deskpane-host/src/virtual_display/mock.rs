//! A simulated virtual display driver with the behavior measured on Windows
//! with VirtualDrivers 26.12.3.103: the display appears at 1920x1080 60 Hz,
//! gets a new `DISPLAYn` name each time it reappears and falls back to its
//! default mode. Used by tests and by the synthetic desktop.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use deskpane_protocol::{DisplayMode, VirtualDisplayLayout};

use super::{reason, Adapter, Backend, Failure, Output, SavedDisplay};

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

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFailure {
    Outputs,
    Connected,
}

#[derive(Debug, Clone)]
pub struct State {
    pub adapter: Adapter,
    pub enabled: bool,
    /// The displays that are not ours and are on the desktop.
    pub physical: Vec<Output>,
    /// Monitors that are connected but off.
    pub off: Vec<Output>,
    /// The layout the user saved in Windows, by monitor.
    pub database: Vec<Output>,
    /// What the main display supports.
    pub main_modes: Vec<DisplayMode>,
    pub next_gdi: u32,
    pub ours: Option<Output>,
    pub offered: Vec<DisplayMode>,
    /// DeskPane created the configuration, so `add_mode` may extend it.
    pub owned_config: bool,
    /// A test can pause the next read and revoke control before it returns.
    pub block_read: Option<Arc<(tokio::sync::Notify, std::sync::Barrier)>>,
    /// Inject a late change after the immediate and settled layout reads.
    #[cfg(test)]
    pub on_final_read: Option<fn(&MockBackend)>,
    #[cfg(test)]
    layout_reads_left: Option<u8>,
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
    /// A monitor reconnects before the Host reads the final layout.
    pub monitor_after_mode: Option<Output>,
    /// This monitor appears at the next pause, as a monitor switching back.
    pub connects_on_pause: Option<Output>,
    /// Windows refuses to mirror the main display.
    pub refuses_mirror: bool,
    /// Windows accepts a mirror and shrinks both displays, as measured with
    /// a clone group and no modes.
    pub mirror_shrinks: bool,
    /// Mirroring changes the scale of the other displays.
    pub mirror_scales_others: bool,
    /// Windows refuses to turn the other displays off.
    pub refuses_replace: bool,
    /// Windows accepts to turn the other displays off and leaves them on.
    pub ignores_replace: bool,
    /// The next this many attempts to put the other displays back fail.
    pub fail_restore: u32,
    /// The next this many attempts to use the layout saved in Windows fail.
    pub fail_database: u32,
    /// Fail one query after the next successful database restore.
    #[cfg(test)]
    pub fail_after_database: Option<ReadFailure>,
    /// Fail the nth output query after the next successful exact restore.
    #[cfg(test)]
    pub fail_after_restore: Option<usize>,
    /// Fail the first connection query following a mode change.
    #[cfg(test)]
    pub fail_connected_after_mode: bool,
    /// Fail this many output reads before the injected connection error.
    #[cfg(test)]
    pub fail_reads_before_connection: usize,
    /// Script successive output queries (true means the read fails).
    #[cfg(test)]
    pub output_failures: std::collections::VecDeque<bool>,
    #[cfg(test)]
    restore_reads_left: Option<usize>,
    #[cfg(test)]
    next_failure: Option<ReadFailure>,
    /// The next this many attempts to stop the adapter fail.
    pub fail_disable: u32,
    /// Calls to `set_enabled`, for assertions.
    pub toggles: Vec<bool>,
    pub layouts: Vec<VirtualDisplayLayout>,
    /// Attempts to put the other displays back, and how.
    pub restores: Vec<&'static str>,
    /// At some moment a monitor was connected and nothing showed a picture.
    pub went_dark: bool,
    pub mode_sets: Vec<(String, DisplayMode)>,
}

impl Default for State {
    fn default() -> Self {
        let physical = vec![Output {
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
        }];
        Self {
            adapter: Adapter::Disabled,
            enabled: false,
            database: physical.clone(),
            physical,
            off: Vec::new(),
            main_modes: [(3840, 2160, 60), (3840, 2160, 30), (2560, 1440, 60), (1920, 1080, 60), (1280, 720, 60)]
                .map(|(w, h, hz)| DisplayMode::new(w, h, hz))
                .to_vec(),
            next_gdi: 46,
            ours: None,
            offered: fallback_modes(),
            owned_config: false,
            block_read: None,
            #[cfg(test)]
            on_final_read: None,
            #[cfg(test)]
            layout_reads_left: None,
            fail_enable: false,
            never_appears: false,
            becomes_primary: false,
            moves_others: false,
            ignores_mode: false,
            primary_after_mode: false,
            vanishes_after_mode: false,
            monitor_after_mode: None,
            connects_on_pause: None,
            refuses_mirror: false,
            mirror_shrinks: false,
            mirror_scales_others: false,
            refuses_replace: false,
            ignores_replace: false,
            fail_restore: 0,
            fail_database: 0,
            #[cfg(test)]
            fail_after_database: None,
            #[cfg(test)]
            fail_after_restore: None,
            #[cfg(test)]
            fail_connected_after_mode: false,
            #[cfg(test)]
            fail_reads_before_connection: 0,
            #[cfg(test)]
            output_failures: Default::default(),
            #[cfg(test)]
            restore_reads_left: None,
            #[cfg(test)]
            next_failure: None,
            fail_disable: 0,
            toggles: Vec::new(),
            layouts: Vec::new(),
            restores: Vec::new(),
            went_dark: false,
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
            database: Vec::new(),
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
            primary: alone,
            cloned: false,
        });
        if self.becomes_primary {
            self.promote_ours();
        }
        if self.moves_others {
            for o in &mut self.physical {
                o.x += 1;
            }
        }
    }

    fn promote_ours(&mut self) {
        for main in self.physical.iter_mut().filter(|o| o.primary) {
            main.primary = false;
            main.x = -(main.width as i32);
        }
        let ours = self.ours.as_mut().unwrap();
        (ours.x, ours.primary) = (0, true);
    }

    fn note_dark(&mut self) {
        let shown = self.physical.iter().any(Output::is_monitor) || self.ours.is_some();
        self.went_dark |= !shown && !self.off.is_empty();
    }

    /// Our display gets its own part of the desktop, under a new name.
    fn put_ours_beside(&mut self) {
        let (id, x) = (format!("DISPLAY{}", self.next_gdi), self.right_edge());
        if let Some(o) = self.ours.as_mut() {
            if o.cloned {
                o.id = id;
                self.next_gdi += 11;
            }
            (o.x, o.y, o.primary, o.cloned) = (x, 0, false, false);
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

    /// Hold a manager read until the guard drops. A failed assertion must
    /// also release the blocking worker before the test runtime shuts down.
    pub async fn hold_manager(&self, reader: Arc<super::VirtualDisplays>) -> impl Drop {
        struct Release(Arc<(tokio::sync::Notify, std::sync::Barrier)>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.1.wait();
            }
        }
        let gate = Arc::new((tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
        self.state().block_read = Some(gate.clone());
        tokio::spawn(async move { reader.current().await });
        tokio::time::timeout(Duration::from_secs(5), gate.0.notified()).await.unwrap();
        Release(gate)
    }

    fn before_read(&self) {
        let gate = self.state().block_read.take();
        if let Some(gate) = gate {
            gate.0.notify_one();
            gate.1.wait();
        }
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
}

impl Backend for MockBackend {
    fn adapter(&mut self) -> Result<Adapter, Failure> {
        self.before_read();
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
            s.note_dark();
            if s.moves_others {
                for o in &mut s.physical {
                    o.x -= 1;
                }
            }
        }
        Ok(())
    }

    fn outputs(&mut self) -> Result<Vec<Output>, Failure> {
        self.before_read();
        #[cfg(test)]
        {
            let mut s = self.state();
            if s.output_failures.pop_front() == Some(true) {
                return Err(Failure::new(reason::FAILED, "cannot read outputs"));
            }
            if s.next_failure == Some(ReadFailure::Connected) && s.fail_reads_before_connection > 0 {
                s.fail_reads_before_connection -= 1;
                return Err(Failure::new(reason::FAILED, "cannot read outputs before connection query"));
            }
            if s.next_failure == Some(ReadFailure::Outputs) {
                s.next_failure = None;
                return Err(Failure::new(reason::FAILED, "cannot read restored outputs"));
            }
            if let Some(n) = s.restore_reads_left.take() {
                if n <= 1 {
                    return Err(Failure::new(reason::FAILED, "cannot read outputs after exact restore"));
                }
                s.restore_reads_left = Some(n - 1);
            }
            match s.layout_reads_left {
                Some(0) => {
                    s.layout_reads_left = None;
                    let hook = s.on_final_read.take();
                    drop(s);
                    if let Some(hook) = hook {
                        hook(self);
                    }
                }
                Some(n) => s.layout_reads_left = Some(n - 1),
                None => {}
            }
        }
        let s = self.state();
        let mut all = s.physical.clone();
        all.extend(s.ours.clone());
        Ok(all)
    }

    fn modes(&mut self, id: &str) -> Result<Vec<DisplayMode>, Failure> {
        let s = self.state();
        if s.ours.as_ref().is_some_and(|o| o.id == id) {
            Ok(s.offered.clone())
        } else if s.main().is_some_and(|o| o.id == id) {
            Ok(s.main_modes.clone())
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
        let Some(o) = s.ours.as_mut().filter(|o| o.id == id) else {
            return Err(Failure::new(reason::FAILED, "unknown display"));
        };
        if !ignores {
            o.width = mode.width;
            o.height = mode.height;
            o.refresh_millihz = mode.refresh_hz * 1000;
        }
        #[cfg(test)]
        if std::mem::take(&mut s.fail_connected_after_mode) {
            s.next_failure = Some(ReadFailure::Connected);
        }
        if s.primary_after_mode {
            s.promote_ours();
        }
        if let Some(monitor) = s.monitor_after_mode.take() {
            s.physical.push(monitor);
        }
        if s.vanishes_after_mode {
            s.ours = None;
        }
        Ok(())
    }

    fn set_layout(&mut self, layout: VirtualDisplayLayout, primary: Option<&str>) -> Result<(), Failure> {
        let mut s = self.state();
        s.layouts.push(layout);
        if s.ours.is_none() {
            return Err(Failure::new(reason::FAILED, "no display"));
        }
        match layout {
            VirtualDisplayLayout::Replace | VirtualDisplayLayout::ReplaceOnly => {
                if s.refuses_replace {
                    return Err(Failure::new(reason::FAILED, "SetDisplayConfig refused a single display"));
                }
                if s.ignores_replace {
                    return Ok(());
                }
                if layout == VirtualDisplayLayout::ReplaceOnly
                    && s.physical.iter().filter(|o| Some(o.device_path.as_str()) == primary).count() != 1
                {
                    return Err(Failure::new(reason::REPLACE_UNAVAILABLE, "ambiguous replacement target"));
                }
                let mut kept = Vec::new();
                for o in std::mem::take(&mut s.physical) {
                    if primary.map_or(o.primary, |path| o.device_path == path) && o.is_monitor() {
                        s.off.push(o);
                    } else {
                        kept.push(o);
                    }
                }
                s.physical = kept;
                #[cfg(test)]
                if s.on_final_read.is_some() {
                    s.layout_reads_left = Some(2);
                }
                let o = s.ours.as_mut().expect("ours");
                (o.x, o.y, o.primary) = (0, 0, true);
            }
            VirtualDisplayLayout::Mirror => {
                let main = s.main().cloned();
                let Some(main) = main.filter(|_| !s.refuses_mirror) else {
                    return Err(Failure::new(reason::FAILED, "SetDisplayConfig refused the clone path"));
                };
                let fits = s.ours.as_ref().is_some_and(|o| (o.width, o.height) == (main.width, main.height));
                if !fits {
                    return Err(Failure::new(reason::FAILED, "the displays have different sizes"));
                }
                let (shrinks, scales) = (s.mirror_shrinks, s.mirror_scales_others);
                for o in s.physical.iter_mut().filter(|_| shrinks || scales) {
                    o.scale = 100;
                    if shrinks {
                        (o.width, o.height) = (1280, 720);
                    }
                }
                let o = s.ours.as_mut().expect("ours");
                // One monitor to applications, under the main display's name.
                o.id = main.id.clone();
                (o.x, o.y, o.primary, o.cloned) = (main.x, main.y, true, true);
                if shrinks {
                    (o.width, o.height) = (1280, 720);
                }
            }
            VirtualDisplayLayout::Extend => {
                if s.ours.as_ref().is_some_and(|o| o.cloned) {
                    s.put_ours_beside();
                }
            }
        }
        Ok(())
    }

    fn set_main_mode(&mut self, id: &str, mode: DisplayMode) -> Result<(), Failure> {
        let mut s = self.state();
        if !s.main_modes.contains(&mode) {
            return Err(Failure::new(reason::MODE_FAILED, "the main display does not support it"));
        }
        let Some(o) = s.physical.iter_mut().find(|o| o.id == id) else {
            return Err(Failure::new(reason::FAILED, "unknown display"));
        };
        (o.width, o.height, o.refresh_millihz) = (mode.width, mode.height, mode.refresh_hz * 1000);
        Ok(())
    }

    fn connected(&mut self) -> Result<Vec<String>, Failure> {
        #[cfg(test)]
        {
            let mut s = self.state();
            if s.next_failure == Some(ReadFailure::Connected) {
                s.next_failure = None;
                return Err(Failure::new(reason::FAILED, "cannot read connected monitors"));
            }
        }
        let s = self.state();
        Ok(s.physical.iter().chain(&s.off).filter(|o| o.is_monitor()).map(|o| o.device_path.clone()).collect())
    }

    fn capture(&mut self) -> Result<Vec<SavedDisplay>, Failure> {
        let s = self.state();
        let saved = |o: &Output| SavedDisplay { output: o.clone(), native: serde_json::Value::Null };
        Ok(s.physical.iter().filter(|o| o.is_monitor()).map(saved).collect())
    }

    fn restore(&mut self, displays: &[SavedDisplay], keep: bool) -> Result<(), Failure> {
        let mut s = self.state();
        s.restores.push("record");
        if s.fail_restore > 0 {
            s.fail_restore -= 1;
            return Err(Failure::new(reason::FAILED, "SetDisplayConfig refused the recorded layout"));
        }
        let mut connected = std::mem::take(&mut s.physical);
        connected.append(&mut s.off);
        let mut leftover = Vec::new();
        for o in &connected {
            if !displays.iter().any(|d| d.output.device_path == o.device_path) && o.is_monitor() {
                leftover.push(o.clone());
            }
        }
        // Restore in the recorded order so primary/secondary order matches `displays`.
        for d in displays {
            if connected.iter().any(|o| o.device_path == d.output.device_path) {
                s.physical.push(d.output.clone());
            }
        }
        s.off = leftover;
        #[cfg(test)]
        if let Some(n) = s.fail_after_restore.take() {
            s.restore_reads_left = Some(n);
        }
        if keep {
            s.put_ours_beside();
        } else {
            s.ours = None;
        }
        s.note_dark();
        Ok(())
    }

    fn restore_database(&mut self) -> Result<(), Failure> {
        let mut s = self.state();
        s.restores.push("database");
        if s.fail_database > 0 {
            s.fail_database -= 1;
            return Err(Failure::new(reason::FAILED, "SetDisplayConfig refused the saved layout"));
        }
        #[cfg(test)]
        {
            s.next_failure = s.fail_after_database.take();
        }
        let connected = std::mem::take(&mut s.physical)
            .into_iter()
            .chain(std::mem::take(&mut s.off))
            .collect::<Vec<_>>();
        let database = s.database.clone();
        for user in &database {
            if connected.iter().any(|o| o.device_path == user.device_path) {
                s.physical.push(user.clone());
            }
        }
        for o in connected {
            if !s.physical.iter().any(|p| p.device_path == o.device_path) {
                s.physical.push(o);
            }
        }
        s.put_ours_beside();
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
