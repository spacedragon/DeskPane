//! Deterministic probe-to-detector replays. No desktop, GPU or stream.
use super::*;
use crate::config::HostStore;
use deskpane_protocol::{DisplayInfo, Scene::*};

fn display() -> DisplayInfo {
    DisplayInfo {
        id: "capture".into(),
        name: String::new(),
        x: -3840,
        y: 0,
        width: 3840,
        height: 2160,
        dpi_scale: 1.5,
        is_primary: false,
    }
}

fn full() -> Snapshot {
    Snapshot {
        app: 1,
        monitor: (-3840, 0),
        fullscreen: true,
        window: [-3840, 0, 0, 2160],
        dpi: 144,
        ..Default::default()
    }
}

#[test]
fn geometry_and_capture_must_refer_to_the_same_monitor() {
    let mon = full().window;
    assert!(covers_monitor(mon, mon, false));
    assert!(covers_monitor([-3848, -8, 8, 2168], mon, false));
    assert!(covers_monitor([-3838, 2, -2, 2158], mon, false));
    let inset = [-3820, 20, -20, 2140];
    assert!(covers_monitor(inset, mon, true));
    assert!(!covers_monitor(inset, mon, false));
    assert!(!covers_monitor([-3840, 0, 0, 2090], mon, false));
    assert!(!covers_monitor([0, 0, 3840, 2160], mon, true));
    let other = DisplayInfo { x: 0, ..display() };
    let sample = visible(full(), Some(&other));
    assert!(sample.window().is_none());
    assert_eq!(sample.app, 0);
    let mut detector = Detector::default();
    let start = Instant::now();
    for i in 0..40 {
        assert_eq!(
            detector.tick(start + Duration::from_millis(100 * i), sample, true),
            Office
        );
    }
}

#[test]
fn explicit_office_survives_auto_restart_and_path_dropout_until_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let reopen = || Preferences::load(&store, "paired").unwrap();
    let mut p = reopen();
    let mut probe = Foreground::default();
    let mut s = full();
    probe.tag(1, 42, &mut s);
    let mut rule = p.focus(s);
    rule.mode = Some(Office);
    p.update(rule, s).unwrap();
    let mut p = reopen();
    let mut detector = Detector::default();
    let t = Instant::now();
    let tick = |i: u64, detector: &mut Detector, p: &mut Preferences, s: Snapshot| {
        detector.remembered = p.focus(s).mode;
        detector.tick(t + Duration::from_millis(100 * i), s, true)
    };
    for i in 0..=40 {
        s.app = 0;
        probe.tag(1, 42, &mut s);
        s.gpu_3d = Some(97);
        assert_eq!(p.focus(s).mode, Some(Office));
        if i == 10 {
            detector.set_manual(Some(Game));
        }
        if i == 20 {
            detector.set_manual(None);
        }
        assert_eq!(
            tick(i, &mut detector, &mut p, s),
            if (10..20).contains(&i) { Game } else { Office }
        );
    }
    assert_eq!(reopen().focus(s).mode, Some(Office));
    let mut forget = p.focus(s);
    forget.mode = None;
    p.update(forget, s).unwrap();
    for i in 41..=50 {
        assert_eq!(
            tick(i, &mut detector, &mut p, s),
            if i < 44 { Office } else { Game }
        );
    }
    assert_eq!(reopen().focus(s).mode, None);

    // A different window of that process without a path must not receive
    // the previous window's key, pending evidence, or edit capability.
    let mut unknown = Snapshot { app: 0, ..full() };
    probe.tag(2, 42, &mut unknown);
    assert_ne!(s.focus, unknown.focus);
    assert_eq!(p.focus(unknown).token, 0);
    assert!(p.update(forget, unknown).is_err());
    assert_eq!(tick(51, &mut detector, &mut p, unknown), Office);
}

#[test]
fn replay_foreground_4k60() {
    // Each 300 ms cadence window has 18 updates. GPU samples arrive at
    // 1 Hz after priming. Exercise the user-probe JSON boundary and limit.
    let windowed = Snapshot {
        fullscreen: false,
        window: [-3000, 100, -1080, 1180],
        ..full()
    };
    let media = Snapshot {
        browser: true,
        playing: true,
        video: true,
        ..full()
    };
    let high = [Some(97), Some(97)];
    let missing = [None, None];
    for (label, sample, attributed, significant, readings, expected_ms) in [
        ("full", full(), 18, 18, high, Some(300)),
        ("no metadata", full(), 0, 0, high, Some(300)),
        ("4 of 18 available", full(), 4, 4, high, Some(300)),
        ("4 of 18 significant", full(), 18, 4, high, Some(300)),
        (
            "no path or PDH",
            Snapshot { app: 0, ..full() },
            0,
            0,
            missing,
            Some(300),
        ),
        (
            "alternating PDH",
            full(),
            18,
            18,
            [None, Some(97)],
            Some(300),
        ),
        (
            "windowed GPU only",
            windowed,
            18,
            0,
            [None, Some(97)],
            Some(1400),
        ),
        ("windowed partial", windowed, 4, 4, missing, Some(1100)),
        ("windowed rapid", windowed, 18, 18, missing, Some(1100)),
        ("beside static office", windowed, 18, 0, missing, None),
        ("beside small animation", windowed, 18, 4, missing, None),
        (
            "fullscreen video tradeoff",
            media,
            18,
            18,
            missing,
            Some(300),
        ),
    ] {
        let mut probe = Foreground::default();
        let mut detector = Detector::default();
        let mut cadence = Cadence::default();
        let mut frames = Frames::default();
        let start = Instant::now();
        let mut first = None;
        let mut current = Snapshot::default();
        let mut heartbeat = 0;
        for step in 0..=200 {
            let ms = step * 100;
            let now = start + Duration::from_millis(ms);
            if ms >= heartbeat {
                let mut s = sample;
                probe.tag(1, 42, &mut s);
                if heartbeat >= 1000 {
                    s.gpu_3d = readings[(heartbeat / 1000 % 2) as usize];
                }
                let payload = serde_json::to_vec(&s).unwrap();
                assert!(payload.len() <= 1024);
                current = serde_json::from_slice(&payload).unwrap();
                heartbeat += 125;
            }
            let s = visible(current, Some(&display()));
            assert_eq!(s.window(), Some(sample.window));
            assert_eq!(s.app, sample.app);
            frames.set_dpi(s.dpi());
            for i in 6 * step..6 * step + 6 {
                let pixels = if i % 18 < significant {
                    3840 * 2160
                } else {
                    80
                };
                frames.count((i % 18 < attributed).then_some((pixels, 3840 * 2160)));
            }
            let motion = cadence.observe_for(s, now, frames);
            if step >= 3 && attributed == 4 {
                assert_eq!(motion.local, None);
            }
            let scene = detector.tick(now, s, motion);
            if scene == Game {
                first.get_or_insert(ms);
            }
            if first.is_some() {
                assert_eq!(scene, Game, "{label} at {ms} ms");
            }
            if expected_ms.is_none() {
                assert_eq!(scene, Office, "{label} at {ms} ms");
            }
        }
        println!("{label} first_game_ms={first:?}");
        assert_eq!(first, expected_ms, "{label}");
    }
}
