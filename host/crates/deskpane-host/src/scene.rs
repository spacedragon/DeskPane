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

pub type Source = Box<dyn Fn() -> Snapshot + Send + Sync>;

#[derive(Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Snapshot {
    app: u64,
    monitor: (i32, i32),
    known: bool,
    engine: bool,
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
        self.engine = matches!(
            class,
            "unitywndclass" | "unrealwindow" | "sdl_app" | "glfw30" | "valve001"
        ) || exe.ends_with("-win64-shipping.exe");
        self.known = matches!(
            exe,
            "cs2.exe"
                | "dota2.exe"
                | "eldenring.exe"
                | "cyberpunk2077.exe"
                | "league of legends.exe"
                | "valorant-win64-shipping.exe"
                | "overwatch.exe"
                | "genshinimpact.exe"
                | "yuanshen.exe"
                | "starrail.exe"
                | "wow.exe"
                | "gta5.exe"
                | "rdr2.exe"
                | "b1-win64-shipping.exe"
                | "fortniteclient-win64-shipping.exe"
                | "minecraft.windows.exe"
        ) || [
            r"\steamapps\common\",
            r"\epic games\",
            r"\xboxgames\",
            r"\gog games\",
            r"\riot games\",
            r"\ubisoft game launcher\games\",
        ]
        .iter()
        .any(|s| path.contains(s));
    }
}

#[derive(Default)]
pub struct Detector {
    pub current: Scene,
    pub manual: Option<Scene>,
    pub remembered: Option<Scene>,
    app: u64,
    games: std::collections::HashSet<u64>,
    pending: Option<(Scene, Instant)>,
    last_scroll: Option<Instant>,
    last_action: Option<Instant>,
    last_pad: Option<Instant>,
    direction: Option<Instant>,
    transitions: u64,
    evidence: Option<(u16, Scene)>,
    // Page navigation keys held down, and the last change of one of them.
    paging: u8,
    last_page: Option<Instant>,
}
impl Detector {
    pub fn input(&mut self, event: &InputEvent) {
        // Retain only the time of a navigation pulse, no key history.
        use deskpane_protocol::KeyCode::*;
        if matches!(
            event,
            InputEvent::Key {
                pressed: true,
                key: KeyW | KeyA | KeyS | KeyD | ArrowUp | ArrowDown | ArrowLeft | ArrowRight,
                ..
            }
        ) {
            self.direction = Some(Instant::now());
        }
        if let InputEvent::Key { key, pressed, .. } = event {
            self.page(*key, *pressed, Instant::now());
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
    fn page(&mut self, key: deskpane_protocol::KeyCode, pressed: bool, at: Instant) {
        use deskpane_protocol::KeyCode::*;
        let bit = match key {
            PageUp => 0,
            PageDown => 1,
            Home => 2,
            End => 3,
            ArrowUp => 4,
            ArrowDown => 5,
            Space => 6,
            _ => return,
        };
        if pressed {
            self.paging |= 1 << bit;
        } else {
            self.paging &= !(1 << bit);
        }
        self.last_page = Some(at);
    }

    pub fn tick(&mut self, now: Instant, s: Snapshot, motion: bool) -> Scene {
        use Scene::*;
        let switched = self.app != s.app;
        if switched {
            self.app = s.app;
            self.last_pad = None;
            self.direction = None;
            self.last_action = None;
            self.last_scroll = None;
            self.paging = 0;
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
        let action = recent(self.last_action, 650);
        let pad = recent(self.last_pad, 1500);
        // Arrows and Space also steer games and players, so keys count only in browsers.
        let scroll = recent(self.last_scroll, 900)
            || s.browser && (self.paging != 0 || recent(self.last_page, 900));
        let (desired, dwell) = if let Some(mode) = self.manual.or(self.remembered) {
            (mode, 0)
        } else if s.app == 0 || s.blocked {
            (Office, 2100)
        } else if !s.browser && !s.player && (s.known || self.games.contains(&s.app)) {
            (Game, 200)
        } else if scroll {
            (Office, 2100)
        } else if s.playing && (s.video && !s.browser || motion && (s.browser || s.player)) {
            // A music label asks for a longer moving picture.
            let dwell = match (s.video, s.music) {
                (true, _) => 400,
                (_, true) => 1500,
                _ => 550,
            };
            (Media, dwell)
        } else if !s.browser
            && !s.player
            && motion
            && (pad
                || s.engine && (s.fullscreen || action)
                || s.fullscreen && recent(self.direction, 650) && !s.playing)
        {
            (Game, 1200)
        } else if (s.browser || s.player)
            && motion
            // A browser exposes one session for all its tabs, so a paused
            // one may belong to a page other than the foreground tab.
            && !(s.player && s.paused)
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
        let since = match self.pending {
            Some((m, t)) if m == desired => t,
            _ => {
                self.pending = Some((desired, now));
                now
            }
        };
        if now.duration_since(since) >= Duration::from_millis(dwell) {
            if desired == Game
                && self.manual.is_none()
                && self.remembered.is_none()
                && !s.known
                && self.games.len() < 128
            {
                self.games.insert(s.app);
            }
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
    fn log_evidence(&mut self, s: &Snapshot, motion: bool, switched: bool, desired: Scene) {
        let bits = [
            s.app != 0,
            s.known,
            s.engine,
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
            known = s.known,
            engine = s.engine,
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
            ..Default::default()
        };
    }
}

#[derive(Default)]
pub struct Cadence(std::collections::VecDeque<(Instant, u64)>);
impl Cadence {
    pub fn observe(&mut self, now: Instant, count: u64) -> bool {
        self.0.push_back((now, count));
        while self.0.len() > 4 {
            self.0.pop_front();
        }
        let (start, base) = self.0[0];
        let elapsed = now.duration_since(start).as_secs_f64();
        (0.18..0.55).contains(&elapsed) && count.saturating_sub(base) as f64 / elapsed >= 14.0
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
    fn transition(d: &mut Detector, t: Instant, s: Snapshot, motion: bool, mode: Scene) -> u64 {
        for ms in (0..=3000).step_by(100) {
            if d.tick(after(t, ms), s, motion) == mode {
                return ms;
            }
        }
        panic!("no transition to {mode:?}");
    }
    #[test]
    fn foreground_library_windowed_and_launcher_exit() {
        for name in [
            "cs2.exe",
            r"d:\steamapps\common\title\foo.exe",
            r"d:\xboxgames\foo.exe",
        ] {
            let t = Instant::now();
            let mut d = Detector::default();
            assert_eq!(transition(&mut d, t, app(name), false, Game), 200);
            let mut launcher = app(r"d:\steamapps\common\title\launcher.exe");
            launcher.app = 2;
            assert_eq!(
                transition(&mut d, after(t, 300), launcher, true, Office),
                2100
            );
        }
    }
    #[test]
    fn controller_and_windowed_engine_learn_per_app_without_mouse_lock() {
        for pad in [true, false] {
            let t = Instant::now();
            let mut d = Detector::default();
            let mut s = app("unknown.exe");
            s.pad = pad;
            s.engine = !pad;
            d.tick(t, s, false);
            for i in 0..=12 {
                let now = after(t, i * 100);
                if !pad {
                    d.last_action = Some(now);
                }
                let mode = d.tick(now, s, true);
                assert_eq!(mode, if i == 12 { Game } else { Office });
            }
            assert_eq!(
                transition(&mut d, after(t, 1400), Snapshot::default(), false, Office),
                2100
            );
            assert_eq!(
                transition(&mut d, after(t, 4000), app("unknown.exe"), false, Game),
                200
            );
            d.reset();
            assert_eq!(d.tick(after(t, 4400), app("unknown.exe"), true), Office);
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
        d.page(PageDown, true, t);
        for n in 1..=50 {
            assert_eq!(d.tick(after(t, n * 100), s, true), Office);
        }
        d.page(PageDown, false, after(t, 5000));
        for n in 51..=100 {
            let now = after(t, n * 100);
            d.page(PageDown, n % 4 == 0, now);
            assert_eq!(d.tick(now, s, true), Office);
        }
        // A player keeps the arrows for seeking, a game for steering.
        let mut d = Detector::default();
        let player = Snapshot {
            app: 2,
            ..app("potplayermini64.exe")
        };
        d.tick(t, player, false);
        d.page(deskpane_protocol::KeyCode::ArrowUp, true, t);
        assert_eq!(transition(&mut d, after(t, 100), player, true, Media), 500);
    }
    #[test]
    fn cadence_excludes_static_and_stale_windows() {
        let t = Instant::now();
        let mut c = Cadence::default();
        assert!(!c.observe(t, 10));
        assert!(!c.observe(after(t, 100), 10));
        assert!(c.observe(after(t, 200), 14));
        assert!(!c.observe(after(t, 1500), 45));
    }
}
