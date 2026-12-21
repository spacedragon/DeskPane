//! Stable application keys never leave the Host.
mod preferences;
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
    app: u64,
    monitor: (i32, i32),
    // Peak 3D utilization on any one engine of the foreground process.
    gpu_3d: Option<u8>,
    blocked: bool,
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

impl Snapshot {
    fn active_3d(&self) -> bool {
        self.gpu_3d.is_some_and(|load| load >= 10)
    }

    fn busy_3d(&self) -> bool {
        self.gpu_3d.is_some_and(|load| load >= 50)
    }

    fn game_candidate(&self) -> bool {
        self.app != 0
            && self.fullscreen
            && !self.blocked
            && !self.browser
            && !self.player
            && !self.playing
            && !self.paused
    }

    pub fn window(&self) -> Option<[i32; 4]> {
        let w = self.window;
        (self.app != 0 && w[2] > w[0] && w[3] > w[1]).then_some(w)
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
    pub local: Option<bool>,
}

impl From<bool> for Motion {
    fn from(moving: bool) -> Self {
        Self {
            screen: moving,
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
        self.blocked = [
            "launcher",
            "updater",
            "bootstrap",
            "crashreport",
            "steamwebhelper",
            "anticheat",
            "unins",
            "setup.exe",
            "overlay",
            "wallpaper",
        ]
        .iter()
        .any(|s| exe.contains(s))
            || matches!(
                exe,
                "steam.exe"
                    | "battle.net.exe"
                    | "riotclientservices.exe"
                    | "explorer.exe"
                    | "devenv.exe"
                    | "code.exe"
                    | "winword.exe"
                    | "powerpnt.exe"
                    | "excel.exe"
                    | "mstsc.exe"
                    | "windowsterminal.exe"
                    | "spotify.exe"
                    | "discord.exe"
                    | "obs64.exe"
            );
    }
}

#[derive(Default)]
pub struct Detector {
    pub current: Scene,
    pub manual: Option<Scene>,
    pub remembered: Option<Scene>,
    app: u64,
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
        let Motion {
            screen: motion,
            local,
        } = motion.into();
        let switched = self.app != s.app;
        if switched {
            self.app = s.app;
            self.last_pad = None;
            self.last_action = None;
            self.last_scroll = None;
            self.last_page = None;
            if self.pending.is_some_and(|(m, _)| m != Office) {
                self.pending = None;
            }
        }
        if s.pad {
            self.last_pad = Some(now);
        }
        let recent = |t: Option<Instant>, ms| {
            t.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(ms))
        };
        // Dragging or resizing the window changes its whole area.
        if self.window != s.window {
            self.window = s.window;
            self.moved = Some(now);
        }
        let local = local.map(|m| m && !recent(self.moved, 600));
        // Without attribution, whole-display motion as before, except for the
        // weak evidence of a music label or a browser's paused session.
        let seen = local.unwrap_or(motion);
        let pad = recent(self.last_pad, 1500);
        // Arrows and Space also steer games and players, so keys count only in browsers.
        let scroll = recent(self.last_scroll, 900)
            || s.browser && (self.paging || recent(self.last_page, 900));
        let (desired, dwell) = if let Some(mode) = self.manual.or(self.remembered) {
            (mode, 0)
        } else if s.app == 0 || s.blocked || scroll {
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
        } else if s.game_candidate()
            && seen
            && motion
            && (pad || self.steering && s.active_3d() || s.busy_3d())
        {
            // Strong sustained rendering can stand alone during cutscenes.
            // Allow time for a second 1 Hz GPU reading without input.
            (Game, if pad || self.steering { 1200 } else { 1700 })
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
        self.log_evidence(&s, motion, local, switched, desired);
        if desired == self.current {
            self.pending = None;
            return self.current;
        }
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
    fn log_evidence(
        &mut self,
        s: &Snapshot,
        motion: bool,
        local: Option<bool>,
        switched: bool,
        desired: Scene,
    ) {
        let bits = [
            s.app != 0,
            s.active_3d(),
            s.busy_3d(),
            s.blocked,
            s.browser,
            s.player,
            s.fullscreen,
            s.pad,
            s.playing,
            s.video,
            s.music,
            s.paused,
            motion,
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
            foreground = s.app != 0,
            active_3d = s.active_3d(),
            busy_3d = s.busy_3d(),
            blocked = s.blocked,
            browser = s.browser,
            player = s.player,
            fullscreen = s.fullscreen,
            pad = s.pad,
            playing = s.playing,
            video = s.video,
            music = s.music,
            paused = s.paused,
            motion,
            ?local,
            ?desired,
            current = ?self.current,
            "scene evidence"
        );
    }
}

pub fn visible(mut sample: Snapshot, display: Option<&deskpane_protocol::DisplayInfo>) -> Snapshot {
    if display.is_none_or(|d| (d.x, d.y) != sample.monitor) {
        sample.app = 0;
    }
    sample
}

impl Detector {
    pub fn set_manual(&mut self, mode: Option<Scene>) {
        if self.manual != mode {
            self.pending = None;
            self.manual = mode;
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

#[derive(Default)]
pub struct Cadence(std::collections::VecDeque<(Instant, Frames)>);
impl Cadence {
    pub fn observe(&mut self, now: Instant, frames: Frames) -> Motion {
        self.0.push_back((now, frames));
        while self.0.len() > 4 {
            self.0.pop_front();
        }
        let (start, base) = self.0[0];
        let elapsed = now.duration_since(start).as_secs_f64();
        let moving = |n: u64, base: u64| {
            (0.18..0.55).contains(&elapsed) && n.saturating_sub(base) as f64 / elapsed >= 14.0
        };
        // An image that cannot be attributed simply does not count as local.
        let attributed = frames.seen > base.seen || frames.all == base.all;
        Motion {
            screen: moving(frames.all, base.all),
            local: attributed.then(|| moving(frames.local, base.local)),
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
            s.fullscreen = true;
            let mut d = Detector::default();
            let t = Instant::now();
            for n in 0..40 {
                assert_eq!(d.tick(after(t, n * 100), s, true), Office);
            }
        }
    }

    #[test]
    fn sustained_fullscreen_rendering_needs_no_input_and_is_not_learned() {
        let t = Instant::now();
        let mut d = Detector::default();
        let s = rendering();
        let motion = Motion {
            screen: true,
            local: None,
        };
        assert_eq!(transition(&mut d, t, s, motion, Game), 1700);
        assert_eq!(transition(&mut d, after(t, 1800), s, false, Office), 2100);
        for n in 40..80 {
            assert_eq!(d.tick(after(t, n * 100), app("unknown.exe"), true), Office);
        }
        d.remembered = Some(Media);
        assert_eq!(d.tick(after(t, 8100), s, true), Media);
        d.set_manual(Some(Office));
        assert_eq!(d.tick(after(t, 8200), s, true), Office);
    }

    #[test]
    fn controller_or_held_directions_with_lighter_rendering() {
        for pad in [true, false] {
            let s = Snapshot {
                pad,
                gpu_3d: (!pad).then_some(16),
                ..rendering()
            };
            let mut d = Detector::default();
            if !pad {
                d.held_keys(&[deskpane_protocol::KeyCode::KeyW]);
            }
            let t = Instant::now();
            assert_eq!(transition(&mut d, t, s, true, Game), 1200);
            d.held_keys(&[]);
            let idle = Snapshot { pad: false, ..s };
            assert_eq!(transition(&mut d, after(t, 3000), idle, true, Office), 2100);
        }
    }

    #[test]
    fn game_needs_its_own_sustained_motion_and_live_evidence() {
        let s = rendering();
        let t = Instant::now();
        let other = deskpane_protocol::DisplayInfo {
            id: "other".into(),
            name: String::new(),
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: 1.0,
            is_primary: false,
        };
        for sample in [
            visible(s, Some(&other)),
            Snapshot {
                fullscreen: false,
                ..s
            },
            Snapshot { gpu_3d: None, ..s },
            Snapshot {
                gpu_3d: Some(4),
                ..s
            },
            Snapshot { paused: true, ..s },
            Snapshot {
                playing: true,
                music: true,
                ..s
            },
            Snapshot { blocked: true, ..s },
        ] {
            let mut d = Detector::default();
            d.held_keys(&[deskpane_protocol::KeyCode::KeyW]);
            for n in 0..40 {
                assert_eq!(d.tick(after(t, n * 100), sample, true), Office);
            }
        }
        let mut d = Detector::default();
        for n in 0..60 {
            let motion = Motion {
                screen: true,
                local: Some(n % 16 < 15),
            };
            assert_eq!(d.tick(after(t, n * 100), s, motion), Office);
        }
        for video in [
            Snapshot { browser: true, ..s },
            Snapshot { player: true, ..s },
            Snapshot {
                playing: true,
                video: true,
                ..s
            },
        ] {
            let mut d = Detector::default();
            let video = Snapshot { pad: true, ..video };
            assert!(transition(&mut d, t, video, true, Media) < 1000);
        }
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
    fn rejects_scroll_static_web_background_music_and_plain_fullscreen() {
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
            (
                Snapshot {
                    fullscreen: true,
                    ..app("notes.exe")
                },
                false,
                true,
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
                app: s.app,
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
    fn video_with_sound_is_media_whatever_the_session_says() {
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
                    fullscreen: true,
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
            assert_eq!(transition(&mut d, back, office, true, Office), 2100);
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
        // A player keeps the arrows for seeking, a game for steering.
        let mut d = Detector::default();
        let player = Snapshot {
            app: 2,
            ..app("potplayermini64.exe")
        };
        d.tick(t, player, false);
        d.page(deskpane_protocol::KeyCode::ArrowUp, t);
        d.held_keys(&[deskpane_protocol::KeyCode::ArrowUp]);
        assert_eq!(transition(&mut d, after(t, 100), player, true, Media), 500);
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
            local: Some(false),
        };
        let unattributed = Motion {
            screen: true,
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
                        local: Some(video)
                    },
                    "{rate} images/s, {changed} px"
                );
            }
        }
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
