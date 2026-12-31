//! Stable application keys never leave the Host.
mod preferences;
#[cfg(test)]
mod replay;
use deskpane_protocol::{InputEvent, Scene};
pub(crate) use preferences::Preferences;
use std::time::{Duration, Instant};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::source;

#[cfg(any(windows, test))]
fn app_key(path: &str, aumid: &str) -> u64 {
    use sha2::{Digest, Sha256};
    // Same executable installed for two Windows users must not share rules.
    let mut h = Sha256::new();
    h.update(std::env::var("USERPROFILE").unwrap_or_default().as_bytes());
    h.update([0]);
    h.update(path.as_bytes());
    h.update([0]);
    h.update(aumid.as_bytes());
    u64::from_le_bytes(h.finalize()[..8].try_into().unwrap()).max(1)
}

#[cfg(any(windows, test))]
fn engine_load(instance: &str, prefix: &str, value: f64) -> Option<u8> {
    // Match a complete PID field, not e.g. pid_123 when looking for pid_12.
    let (_, engine) = instance.strip_prefix(prefix)?.rsplit_once("_engtype_")?;
    (engine.eq_ignore_ascii_case("3d") && (0.0..=100.0).contains(&value)).then_some(value as u8)
}

#[cfg(any(windows, test))]
fn fresh_load(pid: u32, sampled: u32, age: Duration, load: Option<u8>) -> Option<u8> {
    load.filter(|_| pid != 0 && pid == sampled && age < Duration::from_millis(1400))
}

pub type Source = Box<dyn Fn() -> Snapshot + Send + Sync>;

#[derive(Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Snapshot {
    // Only app can identify a persisted preference. focus is a random nonce
    // for one foreground window, available even if OpenProcess fails.
    app: u64,
    focus: u64,
    #[serde(skip)]
    off_display: bool,
    monitor: (i32, i32),
    // Peak 3D utilization on any one engine of the foreground process.
    gpu_3d: Option<u8>,
    borderless: bool,
    browser: bool,
    player: bool,
    fullscreen: bool,
    pad: bool,
    playing: bool,
    video: bool,
    // Chromium browsers and some players label video with sound as music, so
    // it never rules out a moving picture. It only asks for a longer one.
    music: bool,
    paused: bool,
    /// Visible frame of the foreground window in physical desktop pixels.
    window: [i32; 4],
    /// Its dots per inch, 96 at 100% scaling.
    dpi: u16,
}

// Keep Win32 handles and PIDs in the user probe. A temporary path lookup
// failure on the same window should not drop an explicit preference.
#[cfg(any(windows, test))]
#[derive(Default)]
struct Foreground {
    window: (usize, u32),
    nonce: u64,
    app: u64,
}

#[cfg(any(windows, test))]
impl Foreground {
    fn tag(&mut self, hwnd: usize, pid: u32, s: &mut Snapshot) {
        if self.window != (hwnd, pid) || (self.app != 0 && s.app != 0 && self.app != s.app) {
            self.window = (hwnd, pid);
            self.nonce = rand::random::<u64>().max(1);
            self.app = 0;
        }
        if s.app != 0 {
            self.app = s.app;
        }
        s.app = self.app;
        s.focus = self.nonce;
    }
}

impl Snapshot {
    fn active_3d(&self) -> bool {
        self.gpu_3d.is_some_and(|load| load >= 10)
    }

    fn busy_3d(&self) -> bool {
        self.gpu_3d.is_some_and(|load| load >= 50)
    }

    // Game evidence takes precedence over browser and playback hints.
    // All times are in milliseconds from the first qualifying sample.
    fn game_dwell(&self, motion: Motion, input: bool) -> Option<u64> {
        if self.fullscreen && motion.screen {
            Some(300)
        } else if self.busy_3d() {
            Some(400)
        } else if input && (motion.screen || self.active_3d()) {
            Some(600)
        } else if self.fullscreen {
            Some(if self.borderless { 800 } else { 1200 })
        } else if motion.screen
            && motion.local != Some(false)
            && (motion.rapid || self.active_3d() || self.borderless)
        {
            Some(900)
        } else {
            None
        }
    }

    fn focus(&self) -> u64 {
        if self.focus != 0 {
            self.focus
        } else {
            self.app
        }
    }

    pub fn window(&self) -> Option<[i32; 4]> {
        let w = self.window;
        (self.focus() != 0 && w[2] > w[0] && w[3] > w[1]).then_some(w)
    }

    pub fn dpi(&self) -> u16 {
        self.dpi
    }
}

/// Captured images since the stream started: all of them, those that could
/// be attributed to the foreground window, and those that changed it.
#[derive(Debug, Default, Clone, Copy)]
pub struct Frames {
    all: u64,
    seen: u64,
    local: u64,
    dpi: u16,
}

impl Frames {
    pub fn set_dpi(&mut self, dpi: u16) {
        self.dpi = dpi;
    }

    pub fn count(&mut self, foreground: Option<(u32, u32)>) {
        self.all += 1;
        if let Some((changed, window)) = foreground {
            self.seen += 1;
            self.local += u64::from(significant(changed, window, self.dpi));
        }
    }
}

/// Whether one image changed enough of the foreground window to be part of a
/// video, rather than a caret, a spinner or a small animated image. Measured
/// in Edge at 100%: a 200 x 150 animation with a spinner and a caret changed
/// about 49,000 pixels per image, a 320 x 180 video 57,600 and a 426 x 240
/// video 102,000. Small windows count once most of them changes.
fn significant(changed: u32, window: u32, dpi: u16) -> bool {
    // Logical pixels, so the threshold holds at any display scaling.
    let dpi = if dpi == 0 {
        96
    } else {
        u64::from(dpi.clamp(48, 480))
    };
    let logical = |px: u32| u64::from(px) * 96 * 96 / (dpi * dpi);
    let needed = (logical(window) * 6 / 10).min(VIDEO_PIXELS);
    window > 0 && logical(changed) >= needed.max(1)
}
const VIDEO_PIXELS: u64 = 80_000;

/// A moving picture somewhere on the display, and in the foreground window
/// when the capture can tell (None otherwise).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    pub screen: bool,
    // Sustained capture activity fast enough for windowed play on its own.
    pub rapid: bool,
    pub local: Option<bool>,
}

impl From<bool> for Motion {
    fn from(moving: bool) -> Self {
        Self {
            screen: moving,
            rapid: false,
            local: Some(moving),
        }
    }
}

#[cfg(any(windows, test))]
impl Snapshot {
    fn identify(&mut self, path: &str, class: &str) {
        let exe = path.rsplit('\\').next().unwrap_or(path);
        self.browser = matches!(
            exe,
            "chrome.exe"
                | "msedge.exe"
                | "firefox.exe"
                | "brave.exe"
                | "vivaldi.exe"
                | "opera.exe"
                | "arc.exe"
        );
        self.player = matches!(
            exe,
            "vlc.exe"
                | "mpv.exe"
                | "potplayermini64.exe"
                | "potplayermini.exe"
                | "mpc-hc64.exe"
                | "mpc-be64.exe"
                | "wmplayer.exe"
                | "video.ui.exe"
                | "mediaplayer.exe"
                | "bilibili.exe"
        ) || matches!(
            class,
            "mpv" | "potplayer64" | "mediaplayerclassicw" | "vlc video output"
        );
    }
}

// Use monitor bounds, including negative origins. A captionless game can
// leave a narrow strip around the edges. Ordinary maximized windows usually
// stop at the taskbar, so use the tighter tolerance for framed windows.
#[cfg(any(windows, test))]
fn covers_monitor(window: [i32; 4], monitor: [i32; 4], borderless: bool) -> bool {
    let [l, t, r, b] = window.map(i64::from);
    let [x, y, right, bottom] = monitor.map(i64::from);
    let tolerance = |span: i64| if borderless { (span / 50).max(3) } else { 3 };
    let dx = tolerance(right - x);
    let dy = tolerance(bottom - y);
    l < r
        && t < b
        && x < right
        && y < bottom
        && l <= x + dx
        && t <= y + dy
        && r >= right - dx
        && b >= bottom - dy
}

#[derive(Default)]
pub struct Detector {
    pub current: Scene,
    pub manual: Option<Scene>,
    pub remembered: Option<Scene>,
    focus: u64,
    last_visible: Option<Instant>,
    last_game: Option<Instant>,
    pending: Option<(Scene, Instant)>,
    last_scroll: Option<Instant>,
    last_action: Option<Instant>,
    last_pad: Option<Instant>,
    steering: bool,
    transitions: u64,
    evidence: Option<(u16, Scene)>,
    // A page navigation key is held down, and the last change of one.
    paging: bool,
    last_page: Option<Instant>,
    window: [i32; 4],
    moved: Option<Instant>,
}
fn paging_key(key: deskpane_protocol::KeyCode) -> bool {
    use deskpane_protocol::KeyCode::*;
    matches!(
        key,
        PageUp | PageDown | Home | End | ArrowUp | ArrowDown | Space
    )
}

impl Detector {
    pub fn input(&mut self, event: &InputEvent) {
        if let InputEvent::Key { key, .. } = event {
            self.page(*key, Instant::now());
        }
        match event {
            InputEvent::MouseWheel { .. } => self.last_scroll = Some(Instant::now()),
            InputEvent::Key { pressed: true, .. }
            | InputEvent::MouseButton { pressed: true, .. } => {
                self.last_action = Some(Instant::now())
            }
            _ => {}
        }
    }

    // Keyboard scrolling moves a page as much as the wheel does.
    fn page(&mut self, key: deskpane_protocol::KeyCode, at: Instant) {
        if paging_key(key) {
            self.last_page = Some(at);
        }
    }

    /// Keys the injector holds down right now. It forgets them on release,
    /// pause and failed injection, so a lost key-up cannot stick.
    pub fn held_keys(&mut self, keys: &[deskpane_protocol::KeyCode]) {
        use deskpane_protocol::KeyCode::*;
        self.paging = keys.iter().copied().any(paging_key);
        self.steering = keys.iter().any(|key| {
            matches!(
                key,
                KeyW | KeyA | KeyS | KeyD | ArrowUp | ArrowDown | ArrowLeft | ArrowRight
            )
        });
    }

    pub fn tick(&mut self, now: Instant, s: Snapshot, motion: impl Into<Motion>) -> Scene {
        use Scene::*;
        let mut motion = motion.into();
        let recent = |t: Option<Instant>, ms| {
            t.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(ms))
        };
        let forced = self.manual.or(self.remembered);
        let focus = s.focus();
        let pending_game =
            self.pending.is_some_and(|(m, _)| m == Game) && recent(self.last_game, 300);
        // An empty probe heartbeat has no successor identity. Bridge a short
        // outage, but never bridge a known switch or a different monitor.
        if focus == 0
            && !s.off_display
            && forced.is_none()
            && ((self.current == Game
                && self.last_game.is_some()
                && recent(self.last_visible, 500))
                || pending_game)
        {
            return self.current;
        }
        let switched = self.focus != focus;
        if switched || !recent(self.last_visible, 600) {
            self.focus = focus;
            self.last_pad = None;
            self.last_action = None;
            self.last_scroll = None;
            self.last_page = None;
            self.last_game = None;
            self.pending = None;
            self.current = forced.unwrap_or(Office);
        }
        if focus != 0 {
            self.last_visible = Some(now);
        }
        if s.pad {
            self.last_pad = Some(now);
        }
        // Dragging or resizing the window changes its whole area.
        if switched || self.window != s.window {
            self.window = s.window;
            self.moved = (!switched).then_some(now);
        }
        motion.local = motion.local.map(|m| m && !recent(self.moved, 600));
        let local = motion.local;
        // Without attribution, whole-display motion as before, except for the
        // weak evidence of a music label or a browser's paused session.
        let seen = local.unwrap_or(motion.screen);
        let pad = recent(self.last_pad, 1500);
        // Treat paging keys as scroll hints only for browser media detection.
        let scroll = recent(self.last_scroll, 900)
            || s.browser && (self.paging || recent(self.last_page, 900));
        let (desired, dwell) = if let Some(mode) = forced {
            self.last_game = None;
            (mode, 0)
        } else if focus == 0 {
            (Office, 0)
        } else if let Some(ms) = s.game_dwell(motion, pad || self.steering) {
            self.last_game = Some(now);
            (Game, ms)
        } else if self.current == Game && recent(self.last_game, 3000) {
            // Keep menus and brief gaps in the same game responsive.
            (Game, 0)
        } else if pending_game && !switched {
            // A gap can preserve a candidate but cannot confirm it.
            return self.current;
        } else if scroll {
            (Office, 2100)
        } else if s.playing
            && (s.video && !s.browser
                || (s.browser || s.player) && if s.music { local == Some(true) } else { seen })
        {
            // A music label asks for a longer moving picture.
            let dwell = match (s.video, s.music) {
                (true, _) => 400,
                (_, true) => 1500,
                _ => 550,
            };
            (Media, dwell)
        } else if (s.browser || s.player)
            && seen
            && !(s.player && s.paused)
            // A browser exposes one session for all its tabs, so a paused
            // one may belong to another page. Like a music label, it counts
            // only with motion inside the foreground window.
            && (!(s.music || s.paused) || local == Some(true))
            && !recent(self.last_action, 200)
        {
            (Media, if s.player { 500 } else { 650 })
        } else {
            (Office, 2100)
        };
        self.log_evidence(&s, motion, switched, desired);
        if desired == self.current {
            self.pending = None;
            return self.current;
        }
        // The game hold has already paid the exit delay.
        let dwell = if self.current == Game { 0 } else { dwell };
        let since = match self.pending {
            Some((m, t)) if m == desired => t,
            _ => {
                self.pending = Some((desired, now));
                now
            }
        };
        if now.duration_since(since) >= Duration::from_millis(dwell) {
            self.current = desired;
            self.pending = None;
            self.transitions += 1;
            tracing::debug!(?desired, changes = self.transitions, "scene transition");
        }
        self.current
    }
}

impl Detector {
    // Flags only: no application key, title or media metadata.
    fn log_evidence(&mut self, s: &Snapshot, motion: Motion, switched: bool, desired: Scene) {
        let Motion {
            screen,
            rapid,
            local,
        } = motion;
        let bits = [
            s.focus() != 0,
            s.active_3d(),
            s.busy_3d(),
            s.borderless,
            s.browser,
            s.player,
            s.fullscreen,
            s.pad,
            s.playing,
            s.video,
            s.music,
            s.paused,
            screen,
            rapid,
            local.is_some(),
            local == Some(true),
        ]
        .iter()
        .enumerate()
        .fold(0u16, |acc, (i, &b)| acc | (u16::from(b) << i));
        if !switched && self.evidence == Some((bits, desired)) {
            return;
        }
        self.evidence = Some((bits, desired));
        tracing::debug!(
            switched,
            foreground = s.focus() != 0,
            active_3d = s.active_3d(),
            busy_3d = s.busy_3d(),
            borderless = s.borderless,
            browser = s.browser,
            player = s.player,
            fullscreen = s.fullscreen,
            pad = s.pad,
            playing = s.playing,
            video = s.video,
            music = s.music,
            paused = s.paused,
            motion = screen,
            rapid,
            manual = ?self.manual,
            remembered = ?self.remembered,
            ?local,
            ?desired,
            current = ?self.current,
            "scene evidence"
        );
    }
}

pub fn visible(sample: Snapshot, display: Option<&deskpane_protocol::DisplayInfo>) -> Snapshot {
    if display.is_none_or(|d| (d.x, d.y) != sample.monitor) {
        return Snapshot {
            off_display: sample.focus() != 0,
            ..Default::default()
        };
    }
    sample
}

impl Detector {
    pub fn set_manual(&mut self, mode: Option<Scene>) {
        if self.manual != mode {
            self.pending = None;
            self.manual = mode;
            self.last_game = None;
            // Do not treat a previous manual lock as automatic evidence.
            self.current = mode.unwrap_or_default();
        }
    }

    pub fn reset(&mut self) {
        *self = Self {
            manual: self.manual,
            current: self.manual.unwrap_or_default(),
            ..Default::default()
        };
    }
}

/// Whether starting a stream should discard scene history. Replacing a
/// running stream (e.g. a cursor-mode restart) must preserve the detector,
/// cadence and last-reported scene, or the first tick re-reports Office
/// and can trigger another restart in sustained fullscreen.
/// A genuine first start has no history worth keeping.
pub fn reset_scene_on_start(replacing: bool) -> bool {
    !replacing
}

#[derive(Default)]
pub struct Cadence {
    focus: u64,
    samples: std::collections::VecDeque<(Instant, Frames)>,
}
impl Cadence {
    pub fn observe_for(&mut self, sample: Snapshot, now: Instant, frames: Frames) -> Motion {
        if self.focus != sample.focus() {
            self.focus = sample.focus();
            self.samples.clear();
        }
        self.observe(now, frames)
    }

    pub fn observe(&mut self, now: Instant, frames: Frames) -> Motion {
        self.samples.push_back((now, frames));
        while self.samples.len() > 4 {
            self.samples.pop_front();
        }
        let (start, base) = self.samples[0];
        let elapsed = now.duration_since(start).as_secs_f64();
        let moving =
            |n: u64, rate: f64| (0.18..0.55).contains(&elapsed) && n as f64 / elapsed >= rate;
        let images = frames.all.saturating_sub(base.all);
        let attributed = frames.seen.saturating_sub(base.seen);
        let changes = frames.local.saturating_sub(base.local);
        // Unknown images cannot establish a static foreground. Four large
        // changes among four attributed images out of 18 are inconclusive,
        // while four out of 18 fully attributed images are below threshold.
        let local = if moving(changes, 14.0) {
            Some(true)
        } else if attributed < images
            && (attributed == 0 || moving(changes + (images - attributed), 14.0))
        {
            None
        } else {
            Some(false)
        };
        Motion {
            screen: moving(images, 14.0),
            rapid: moving(images, 28.0),
            local,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Scene::*;
    fn app(name: &str) -> Snapshot {
        let mut s = Snapshot {
            app: 1,
            ..Default::default()
        };
        s.identify(name, "");
        s
    }
    fn after(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }
    fn transition(
        d: &mut Detector,
        t: Instant,
        s: Snapshot,
        motion: impl Into<Motion>,
        mode: Scene,
    ) -> u64 {
        let motion = motion.into();
        for ms in (0..=3000).step_by(100) {
            if d.tick(after(t, ms), s, motion) == mode {
                return ms;
            }
        }
        panic!("no transition to {mode:?}");
    }
    #[test]
    fn gpu_readings_are_specific_to_the_foreground_pid_engine_and_interval() {
        let prefix = "pid_12_";
        let instance = "pid_12_luid_0x00000000_0x00000123_phys_0_eng_0_engtype_3D";
        assert_eq!(engine_load(instance, prefix, 97.8), Some(97));
        assert_eq!(engine_load(instance, "pid_1_", 97.8), None);
        assert_eq!(
            engine_load("pid_12_eng_2_engtype_VideoDecode", prefix, 99.0),
            None
        );
        assert_eq!(engine_load(instance, prefix, f64::NAN), None);
        assert_eq!(
            fresh_load(12, 12, Duration::from_secs(1), Some(97)),
            Some(97)
        );
        assert_eq!(
            fresh_load(12, 12, Duration::from_millis(1400), Some(97)),
            None
        );
        assert_eq!(fresh_load(12, 123, Duration::ZERO, Some(97)), None);
        assert_eq!(fresh_load(0, 0, Duration::ZERO, Some(97)), None);
    }

    fn rendering() -> Snapshot {
        Snapshot {
            fullscreen: true,
            gpu_3d: Some(97),
            ..app("unknown.exe")
        }
    }

    #[test]
    fn names_install_locations_and_classes_never_imply_game() {
        for name in [
            "cs2.exe",
            r"d:\steamapps\common\title\foo.exe",
            r"d:\xboxgames\title-win64-shipping.exe",
        ] {
            let mut s = app(name);
            s.identify(name, "unitywndclass");
            let mut d = Detector::default();
            let t = Instant::now();
            for n in 0..40 {
                assert_eq!(d.tick(after(t, n * 100), s, true), Office);
            }
        }
    }

    #[test]
    fn game_entry_routes_are_independent_of_labels_and_input() {
        let windowed = Snapshot {
            fullscreen: false,
            ..rendering()
        };
        let full = Snapshot {
            gpu_3d: None,
            ..rendering()
        };
        for (s, moving, ms) in [
            (full, true, 300),
            (full, false, 1200),
            (
                Snapshot {
                    borderless: true,
                    ..full
                },
                false,
                800,
            ),
            (
                Snapshot {
                    paused: true,
                    browser: true,
                    ..full
                },
                true,
                300,
            ),
            (
                Snapshot {
                    player: true,
                    playing: true,
                    music: true,
                    ..full
                },
                true,
                300,
            ),
            (
                Snapshot {
                    playing: true,
                    video: true,
                    ..windowed
                },
                false,
                400,
            ),
            (windowed, true, 400),
            (
                Snapshot {
                    gpu_3d: Some(16),
                    ..windowed
                },
                true,
                900,
            ),
            (
                Snapshot {
                    borderless: true,
                    ..app("unknown.exe")
                },
                true,
                900,
            ),
            (
                Snapshot {
                    pad: true,
                    ..app("unknown.exe")
                },
                true,
                600,
            ),
        ] {
            let mut d = Detector::default();
            assert_eq!(transition(&mut d, Instant::now(), s, moving, Game), ms);
        }
        let mut d = Detector::default();
        d.held_keys(&[deskpane_protocol::KeyCode::KeyW]);
        assert_eq!(
            transition(&mut d, Instant::now(), app("code.exe"), true, Game),
            600
        );
    }

    #[test]
    fn game_bridges_missing_samples_and_menus_but_never_a_focus_change() {
        let s = Snapshot {
            fullscreen: false,
            focus: 10,
            ..rendering()
        };
        let menu = Snapshot { gpu_3d: None, ..s };
        let mut d = Detector::default();
        let t = Instant::now();
        for ms in (0..=400).step_by(100) {
            let sample = if ms == 200 { menu } else { s };
            assert_eq!(
                d.tick(after(t, ms), sample, false),
                if ms == 400 { Game } else { Office }
            );
        }
        for ms in (500..3400).step_by(100) {
            let sample = if ms < 900 { Snapshot::default() } else { menu };
            assert_eq!(d.tick(after(t, ms), sample, false), Game);
        }
        assert_eq!(d.tick(after(t, 3400), menu, false), Office);
        assert_eq!(transition(&mut d, after(t, 3500), s, false, Game), 400);
        let other = Snapshot { focus: 11, ..s };
        assert_eq!(transition(&mut d, after(t, 4000), other, false, Game), 400);
        assert_eq!(d.tick(after(t, 4500), visible(s, None), true), Office);
        assert_eq!(transition(&mut d, after(t, 4600), s, false, Game), 400);
        assert_eq!(
            transition(&mut d, after(t, 5100), Snapshot::default(), false, Office),
            400
        );
        assert_eq!(d.tick(after(t, 5600), s, true), Office);
        assert_eq!(d.tick(after(t, 8000), s, true), Office);
    }

    #[test]
    fn muted_video_browser_player_and_manual_priority() {
        let t = Instant::now();
        for (s, expected) in [
            (
                Snapshot {
                    playing: true,
                    video: true,
                    ..app("chrome.exe")
                },
                400,
            ),
            (
                Snapshot {
                    playing: true,
                    ..app("firefox.exe")
                },
                600,
            ),
            (app("mpv.exe"), 500),
            (app("msedge.exe"), 700),
        ] {
            let mut d = Detector::default();
            assert_eq!(transition(&mut d, t, s, true, Media), expected);
            d.manual = Some(Game);
            assert_eq!(d.tick(after(t, 900), s, true), Game);
            d.manual = Some(Media);
            assert_eq!(d.tick(after(t, 1000), app("cs2.exe"), true), Media);
            d.manual = None;
            assert_eq!(
                transition(
                    &mut d,
                    after(t, 1100),
                    Snapshot { paused: true, ..s },
                    false,
                    Office
                ),
                2100
            );
        }
    }
    #[test]
    fn rejects_scroll_static_web_and_background_music() {
        let t = Instant::now();
        for (s, scroll, motion) in [
            (
                Snapshot {
                    playing: true,
                    music: true,
                    ..app("chrome.exe")
                },
                false,
                false,
            ),
            // Media Player labels its sessions correctly, so music stays
            // office even while its window animates.
            (
                Snapshot {
                    playing: true,
                    music: true,
                    ..app(r"c:\windows\system32\applicationframehost.exe")
                },
                false,
                true,
            ),
            (
                Snapshot {
                    playing: true,
                    video: true,
                    ..app("chrome.exe")
                },
                false,
                false,
            ),
            (app("chrome.exe"), true, true),
            (visible(app("cs2.exe"), None), false, true),
            (
                Snapshot {
                    paused: true,
                    ..app("vlc.exe")
                },
                false,
                true,
            ),
        ] {
            let mut d = Detector {
                focus: s.focus(),
                last_visible: Some(t),
                ..Default::default()
            };
            for n in 0..45 {
                let now = after(t, n * 100);
                if scroll {
                    d.last_scroll = Some(now);
                }
                assert_eq!(d.tick(now, s, motion), Office);
            }
        }
    }
    #[test]
    fn windowed_video_with_sound_tolerates_incorrect_session_labels() {
        let t = Instant::now();
        let media_player = r"c:\windows\system32\applicationframehost.exe";
        for (s, motion, expected) in [
            // Edge and PotPlayer label a playing video as music.
            (
                Snapshot {
                    playing: true,
                    music: true,
                    ..app("msedge.exe")
                },
                true,
                1500,
            ),
            (
                Snapshot {
                    playing: true,
                    music: true,
                    ..app("potplayermini64.exe")
                },
                true,
                1500,
            ),
            // The one session of the browser belongs to another, paused page.
            (
                Snapshot {
                    paused: true,
                    ..app("msedge.exe")
                },
                true,
                700,
            ),
            (
                Snapshot {
                    playing: true,
                    video: true,
                    ..app(media_player)
                },
                false,
                400,
            ),
        ] {
            let mut d = Detector::default();
            assert_eq!(transition(&mut d, t, s, motion, Media), expected);
            for n in 1..=100 {
                assert_eq!(d.tick(after(t, expected + n * 100), s, motion), Media);
            }
            let office = Snapshot {
                app: 2,
                ..app("notes.exe")
            };
            let back = after(t, expected + 10_100);
            assert_eq!(transition(&mut d, back, office, true, Office), 0);
        }
    }
    #[test]
    fn brief_motion_beside_music_stays_office() {
        // A window opening or a page animating for a second while music plays.
        let t = Instant::now();
        for name in ["msedge.exe", "potplayermini64.exe"] {
            let s = Snapshot {
                playing: true,
                music: true,
                ..app(name)
            };
            let mut d = Detector::default();
            for n in 0..60 {
                assert_eq!(d.tick(after(t, n * 100), s, n % 20 < 12), Office);
            }
        }
    }
    #[test]
    fn keyboard_scrolling_beside_music_stays_office() {
        use deskpane_protocol::KeyCode::PageDown;
        let t = Instant::now();
        let s = Snapshot {
            playing: true,
            music: true,
            ..app("msedge.exe")
        };
        // Held down, then pressed repeatedly.
        let mut d = Detector::default();
        d.tick(t, s, false);
        d.page(PageDown, t);
        d.held_keys(&[PageDown]);
        for n in 1..=50 {
            assert_eq!(d.tick(after(t, n * 100), s, true), Office);
        }
        d.page(PageDown, after(t, 5000));
        d.held_keys(&[]);
        for n in 51..=100 {
            let now = after(t, n * 100);
            let down = n % 4 == 0;
            d.page(PageDown, now);
            d.held_keys(if down { &[PageDown] } else { &[] });
            assert_eq!(d.tick(now, s, true), Office);
        }
        // A held direction with motion can be game input in a player too.
        let mut d = Detector::default();
        let player = Snapshot {
            app: 2,
            ..app("potplayermini64.exe")
        };
        d.tick(t, player, false);
        d.page(deskpane_protocol::KeyCode::ArrowUp, t);
        d.held_keys(&[deskpane_protocol::KeyCode::ArrowUp]);
        assert_eq!(transition(&mut d, after(t, 100), player, true, Game), 600);
    }
    #[test]
    fn paging_ends_when_the_injector_lets_go() {
        use crate::desktop::mock::MockDesktopBackend;
        use crate::input_state::InputStateTracker;
        use deskpane_protocol::KeyCode::PageDown;
        let video = Snapshot {
            playing: true,
            music: true,
            ..app("msedge.exe")
        };
        let press = InputEvent::Key {
            key: PageDown,
            pressed: true,
            repeat: false,
        };
        let desktop = MockDesktopBackend::default();
        // A bulk release and a control pause both release every held key
        // without sending a key-up through the detector.
        let mut held = InputStateTracker::default();
        let mut d = Detector::default();
        let t = Instant::now();
        d.tick(t, video, false);
        d.input(&press);
        held.apply_event(&press, None, &[], &desktop).unwrap();
        d.held_keys(held.pressed_keys());
        for n in 1..=30 {
            assert_eq!(d.tick(after(t, n * 100), video, true), Office);
        }
        held.release_all(&desktop);
        d.held_keys(held.pressed_keys());
        assert_eq!(transition(&mut d, after(t, 3100), video, true, Media), 1500);
        // A key-down that failed to inject is never held.
        let mut d = Detector::default();
        let t = Instant::now();
        d.tick(t, video, false);
        d.input(&press);
        d.held_keys(InputStateTracker::default().pressed_keys());
        assert!(transition(&mut d, after(t, 100), video, true, Media) <= 2400);
    }
    #[test]
    fn video_beside_a_static_browser_page_stays_office() {
        let t = Instant::now();
        let beside = Motion {
            screen: true,
            rapid: false,
            local: Some(false),
        };
        let unattributed = Motion {
            screen: true,
            rapid: false,
            local: None,
        };
        let music = Snapshot {
            playing: true,
            music: true,
            ..app("msedge.exe")
        };
        let paused = Snapshot {
            paused: true,
            ..app("msedge.exe")
        };
        // Without attribution, weak session evidence never relies on the
        // whole display. Other cases keep using it.
        for (s, motion) in [
            (music, beside),
            (paused, beside),
            (app("msedge.exe"), beside),
            (app("potplayermini64.exe"), beside),
            (music, unattributed),
            (paused, unattributed),
        ] {
            let mut d = Detector::default();
            for n in 0..60 {
                assert_eq!(d.tick(after(t, n * 100), s, motion), Office);
            }
        }
        for (s, expected) in [(app("msedge.exe"), 700), (app("mpv.exe"), 500)] {
            let mut d = Detector::default();
            assert_eq!(transition(&mut d, t, s, unattributed, Media), expected);
        }
    }
    #[test]
    fn dragging_a_window_is_not_video() {
        let t = Instant::now();
        let mut d = Detector::default();
        let mut s = Snapshot {
            playing: true,
            music: true,
            ..app("msedge.exe")
        };
        for n in 0..60 {
            s.window = [n as i32 * 10, 0, n as i32 * 10 + 800, 600];
            assert_eq!(d.tick(after(t, n * 100), s, true), Office);
        }
        // Once it rests for 0.6 s, its own picture counts again.
        assert_eq!(transition(&mut d, after(t, 6000), s, true, Media), 2000);
    }
    #[test]
    fn small_changes_inside_the_window_are_not_video() {
        let window = 1600 * 1000;
        assert!(!significant(48 * 48, window, 96));
        assert!(!significant(49_000, window, 96));
        assert!(significant(426 * 240, window, 96));
        // The same page at 150%.
        assert!(!significant(49_000 * 9 / 4, window * 9 / 4, 144));
        assert!(significant(426 * 240 * 9 / 4, window * 9 / 4, 144));
        // A small player window filled with video.
        assert!(significant(300 * 170, 320 * 180, 96));
        assert!(!significant(0, 0, 96));
    }
    #[test]
    fn cadence_excludes_static_and_stale_windows() {
        let t = Instant::now();
        let mut c = Cadence::default();
        let mut f = Frames::default();
        let mut feed = |c: &mut Cadence, ms, n, local: Option<bool>| {
            for _ in 0..n {
                f.count(local.map(|l| if l { (80, 100) } else { (1, 100) }));
            }
            c.observe(after(t, ms), f)
        };
        assert_eq!(feed(&mut c, 0, 10, Some(true)), false.into());
        assert_eq!(feed(&mut c, 100, 0, None), false.into());
        assert_eq!(feed(&mut c, 200, 4, Some(true)), true.into());
        assert_eq!(feed(&mut c, 1500, 31, Some(true)), false.into());
        // Video in another window: the display moves, the foreground does not.
        let mut c = Cadence::default();
        for i in 0..4 {
            let m = feed(&mut c, 2000 + i * 100, 3, Some(false));
            assert_eq!((m.screen, m.local), (i > 1, Some(false)));
        }
        // A capture path without attribution.
        let mut c = Cadence::default();
        for i in 0..4 {
            let m = feed(&mut c, 3000 + i * 100, 3, None);
            // With no images yet, nothing moved anywhere.
            let local = (i == 0).then_some(false);
            assert_eq!((m.screen, m.local), (i > 1, local));
        }
    }

    #[test]
    fn cadence_discards_the_last_windows_frames_on_switch() {
        let mut cadence = Cadence::default();
        let s = Snapshot {
            focus: 1,
            ..rendering()
        };
        let now = Instant::now();
        let mut frames = Frames::default();
        cadence.observe_for(s, now, frames);
        for _ in 0..12 {
            frames.count(None);
        }
        assert!(cadence.observe_for(s, after(now, 200), frames).rapid);
        let next = Snapshot { focus: 2, ..s };
        assert_eq!(
            cadence.observe_for(next, after(now, 300), frames),
            false.into()
        );
    }

    #[test]
    fn area_threshold_holds_at_any_capture_rate() {
        // Each captured image is judged by its own area, so the result does
        // not depend on the video's frame rate or the display's refresh rate.
        // When capture falls behind, one image carries the union of several
        // frames: never smaller, so it still counts.
        let window = 1100 * 700;
        for rate in [20, 30, 60, 144] {
            for (changed, video) in [(window, true), (64 * 64, false)] {
                let t = Instant::now();
                let mut c = Cadence::default();
                let mut f = Frames::default();
                let mut last = Motion::default();
                for tick in 0..10u64 {
                    let images = (tick + 1) * rate / 10 - tick * rate / 10;
                    for _ in 0..images {
                        f.count(Some((changed, window)));
                    }
                    last = c.observe(after(t, tick * 100), f);
                }
                assert_eq!(
                    last,
                    Motion {
                        screen: true,
                        rapid: rate >= 28,
                        local: Some(video)
                    },
                    "{rate} images/s, {changed} px"
                );
            }
        }
    }

    #[test]
    fn sustained_fullscreen_stays_game_across_replacements_then_exits() {
        // Replacement starts (cursor-mode restarts) preserve history:
        // after qualifying as Game, further detector intervals in the same
        // sustained fullscreen keep reporting Game on the first tick, and
        // leaving fullscreen with static motion demotes to Office.
        assert!(!reset_scene_on_start(true));
        assert!(reset_scene_on_start(false));
        let mut detector = Detector::default();
        let t = Instant::now();
        let sample = rendering();
        // Qualify as Game, then keep ticking every detector interval
        // through sustained fullscreen without any reset, as a
        // replacement start would do.
        let mut qualified = false;
        for ms in (0..=3600).step_by(100) {
            let scene = detector.tick(after(t, ms), sample, true);
            if qualified {
                assert_eq!(scene, Game, "lost Game at {ms} ms");
            } else if scene == Game {
                qualified = true;
            }
        }
        assert!(qualified, "never qualified as Game");
        assert_eq!(detector.tick(after(t, 3700), sample, true), Game);
        // Exit fullscreen: static, windowed frames demote back to Office.
        let windowed = Snapshot {
            fullscreen: false,
            gpu_3d: None,
            ..app("code.exe")
        };
        let _ = transition(&mut detector, after(t, 3700), windowed, false, Office);
    }

    #[test]
    fn manual_game_lock_survives_reset_until_released() {
        let mut detector = Detector::default();
        detector.set_manual(Some(Scene::Game));
        assert_eq!(detector.current, Scene::Game);
        detector.reset();
        assert_eq!(detector.current, Scene::Game);
        detector.set_manual(None);
        assert_eq!(detector.current, Scene::Office);
    }
}
