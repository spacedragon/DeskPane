//! Opt-in check against the real Windows display stack. It changes the
//! display layout, so it only runs with `DESKPANE_REAL_VD=1`, elevated, on
//! a computer where DeskPane installed its adapter (see
//! docs/virtual-display.md). It uses the service's ownership record and its
//! own ledger, adds the display for each reference mode, captures a frame,
//! restarts the adapter to provoke a new `DISPLAYn` name, and checks that
//! cleanup leaves every other display as it was. With another display it
//! also mirrors the main display and checks that nothing else changed.
//!
//! Without a monitor, the display is used on its own: a removal is refused,
//! and the end of the grace period removes it anyway.
#![cfg(windows)]

use std::time::{Duration, Instant};

use deskpane_host::display_driver::windows as driver;
use deskpane_host::virtual_display::windows::{active_outputs, WindowsBackend};
use deskpane_host::virtual_display::{alone as no_other_display, reason, FileLedger, Manager, Output};
use deskpane_media_win::capture::CaptureBackend as _;
use deskpane_media_win::capture::dxgi::DxgiCaptureBackend;
use deskpane_protocol::{DisplayMode, VirtualDisplayLayout, VirtualDisplayState};

/// Every display except DeskPane's.
fn others() -> Vec<Output> {
    let instance = driver::load_ownership(&driver::state_dir().unwrap()).map(|o| o.instance_id);
    let mut all: Vec<_> = active_outputs(instance.as_deref()).unwrap().into_iter().filter(|o| !o.ours).collect();
    all.sort_by(|a, b| a.device_path.cmp(&b.device_path));
    all
}

fn same_layout(a: &[Output], b: &[Output]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            (a.device_path.as_str(), a.x, a.y, a.width, a.height, a.refresh_millihz, a.primary)
                == (b.device_path.as_str(), b.x, b.y, b.width, b.height, b.refresh_millihz, b.primary)
        })
}

/// One frame of the display, as the stream would capture it. Like the
/// stream, capture starts again when Windows reports lost access, as after
/// a mode change of the main display.
fn capture(id: &str) -> Result<(u32, u32), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = String::from("no frame within 10 s");
    while Instant::now() < deadline {
        let mut capture = match DxgiCaptureBackend::new(0, id.to_owned()) {
            Ok(c) => c,
            Err(e) => {
                last = e;
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
        };
        while Instant::now() < deadline {
            match capture.acquire_frame(500) {
                Ok(Some(frame)) => return Ok((frame.width, frame.height)),
                Ok(None) => {}
                Err(deskpane_media_win::capture::CaptureError::AccessLost(e)) => {
                    println!("  capture restarts: {e}");
                    last = e;
                    break;
                }
                Err(e) => return Err(format!("{e:?}")),
            }
        }
    }
    Err(last)
}

#[test]
#[ignore = "changes the real display layout; set DESKPANE_REAL_VD=1 and run elevated"]
fn real_virtual_display_modes_reconnect_and_cleanup() {
    if std::env::var_os("DESKPANE_REAL_VD").is_none_or(|v| v != "1") {
        eprintln!("DESKPANE_REAL_VD=1 is not set, skipping");
        return;
    }
    let state = driver::state_dir().expect("service state folder");
    let owned = driver::load_ownership(&state).expect("DeskPane's adapter must be installed");
    println!("adapter {} shared={}", owned.instance_id, owned.shared);
    // The adapter runs on a copy of the driver by the approved publisher,
    // and the record still names the device that carries its token.
    let binding = driver::bound_package(&owned.instance_id).expect("bound package").expect("a bound package");
    println!("bound package {} signer {:?}", binding.inf, binding.signer);
    let signer = binding.signer.expect("the bound package is signed");
    assert!(signer.thumbprint.eq_ignore_ascii_case(deskpane_host::display_driver::PINNED.signer_thumbprint));
    let devices = driver::devices().expect("devices");
    deskpane_host::display_driver::install::verified(&devices, Some(&owned)).expect("the recorded adapter is verified");
    let before = others();
    let alone = no_other_display(&before);
    println!("before (headless={alone}): {before:#?}");
    let ledger = std::env::temp_dir().join(format!("deskpane-real-vd-{}.json", uuid::Uuid::new_v4()));
    let mut m = Manager::new(Box::new(WindowsBackend::new(state)), Box::new(FileLedger(ledger.clone())));
    m.grace = Duration::ZERO;
    let mut failures = Vec::new();

    for mode in [
        DisplayMode::new(1920, 1080, 60),
        DisplayMode::new(2560, 1440, 120),
        DisplayMode::new(3440, 1440, 100),
        DisplayMode::new(3840, 2160, 60),
    ] {
        let started = Instant::now();
        let s = m.request("real-test", Some(mode), Instant::now());
        println!(
            "REQUEST {mode}: state={:?} actual={:?} display={:?} reason={:?} took={:?}",
            s.state,
            s.actual,
            s.display_id,
            s.reason,
            started.elapsed()
        );
        if s.state != VirtualDisplayState::Active {
            println!("  offered: {:?}", s.modes);
            failures.push(format!("{mode}: {:?} {:?}", s.state, s.reason));
            continue;
        }
        let id = s.display_id.clone().unwrap();
        match capture(&id) {
            Ok((w, h)) => {
                println!("  CAPTURE {id}: {w}x{h}");
                if (w, h) != (mode.width, mode.height) {
                    failures.push(format!("{mode}: captured {w}x{h}"));
                }
            }
            Err(e) => {
                println!("  CAPTURE {id} failed: {e}");
                failures.push(format!("{mode}: capture {e}"));
            }
        }
        if alone {
            let all = active_outputs(Some(&owned.instance_id)).unwrap();
            println!("  LAYOUT {all:?}");
            if !s.alone || all.iter().filter(|o| o.ours).count() != 1 {
                failures.push(format!("{mode}: not used on its own: {all:#?}"));
            }
        } else if !same_layout(&before, &others()) {
            failures.push(format!("{mode}: other displays changed: {:#?}", others()));
        }
    }

    // Reconnect: Windows renames the display when the adapter restarts and
    // falls back to its default mode. The manager must restore the mode.
    let desired = DisplayMode::new(2560, 1440, 120);
    let s = m.request("real-test", Some(desired), Instant::now());
    if s.state == VirtualDisplayState::Active {
        let first = s.display_id.clone();
        // As after a driver reset: the product's own stop path.
        deskpane_host::virtual_display::windows::stop_adapter(&owned.instance_id).expect("stop");
        std::thread::sleep(Duration::from_secs(2));
        driver::set_enabled(&owned.instance_id, true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut last = None;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(500));
            if let Some(s) = m.tick(Instant::now()) {
                last = Some(s);
            }
            let current = m.current();
            if current.state == VirtualDisplayState::Active
                && current.display_id != first
                && current.actual.as_ref().is_some_and(|a| a.matches(&desired))
            {
                last = Some(current);
                break;
            }
        }
        println!("RECONNECT before={first:?} after={last:?}");
        match last {
            Some(s) if s.state == VirtualDisplayState::Active && s.actual.as_ref().is_some_and(|a| a.matches(&desired)) => {
                if s.display_id == first {
                    println!("  note: Windows kept the name {first:?}");
                }
            }
            other => failures.push(format!("reconnect: {other:?}")),
        }
    } else {
        failures.push(format!("reconnect setup: {:?}", s.reason));
    }

    if alone {
        let s = m.request("real-test", None, Instant::now());
        println!("REMOVE: state={:?} reason={:?} display={:?}", s.state, s.reason, s.display_id);
        if s.reason.as_deref() != Some(reason::ONLY_DISPLAY) {
            failures.push(format!("remove: not refused: {s:?}"));
        }
    } else {
        // Mirroring: the main display's picture, and nothing else changes.
        let s = m.request_in("real-test", 0, Some(desired), VirtualDisplayLayout::Mirror, Instant::now());
        println!("MIRROR: state={:?} layout={:?} actual={:?} display={:?} reason={:?}", s.state, s.layout, s.actual, s.display_id, s.reason);
        if s.state != VirtualDisplayState::Active {
            failures.push(format!("mirror: {s:?}"));
        } else if s.layout == Some(VirtualDisplayLayout::Mirror) {
            if let Some(id) = s.display_id.as_deref() {
                println!("  CAPTURE {id}: {:?}", capture(id));
            }
        }
        if !same_layout(&before, &others()) {
            failures.push(format!("mirror: other displays changed: {:#?}", others()));
        }
    }

    // The visitor leaves: after the grace period only our adapter goes,
    // also when it is the only display.
    m.release("real-test", Instant::now());
    m.tick(Instant::now() + Duration::from_secs(1));
    std::thread::sleep(Duration::from_secs(2));
    let after = others();
    let ours_left = active_outputs(Some(&owned.instance_id)).unwrap().into_iter().any(|o| o.ours);
    println!("CLEANUP ours_left={ours_left} layout_restored={}", same_layout(&before, &after));
    if ours_left {
        failures.push("cleanup: the virtual display is still there".into());
    }
    if !alone && !same_layout(&before, &after) {
        failures.push(format!("cleanup: layout differs: {after:#?}"));
    }
    m.shutdown();
    let _ = std::fs::remove_file(ledger);
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Takes DeskPane's display off the desktop and stops its adapter, as the
/// product's cleanup does. Also recovers a test that stopped half-way.
#[test]
#[ignore = "changes the real display layout; set DESKPANE_REAL_VD=1 and run elevated"]
fn real_detach_and_stop_deskpane_adapter() {
    if std::env::var_os("DESKPANE_REAL_VD").is_none_or(|v| v != "1") {
        return;
    }
    let state = driver::state_dir().expect("service state folder");
    let owned = driver::load_ownership(&state).expect("DeskPane's adapter must be installed");
    let before = others();
    let stopped = deskpane_host::virtual_display::windows::stop_adapter(&owned.instance_id);
    println!("STOP {:?}", stopped.as_ref().map_err(|f| &f.detail));
    let detached = stopped.as_ref().map(|_| ());
    std::thread::sleep(Duration::from_secs(1));
    let ours_left = active_outputs(Some(&owned.instance_id)).unwrap().into_iter().any(|o| o.ours);
    println!("ours_left={ours_left} layout_same={}", same_layout(&before, &others()));
    assert!(detached.is_ok() && stopped.is_ok() && !ours_left);
}

/// What the Host would tell a visitor about having no display, read ten
/// times. Only reads: nothing is woken up, started or changed.
#[test]
#[ignore = "reads the real displays; run with --nocapture"]
fn real_look_for_a_display_changes_nothing() {
    let backend = WindowsBackend::new(driver::state_dir().expect("service state folder"));
    let ledger = std::env::temp_dir().join(format!("deskpane-real-look-{}.json", uuid::Uuid::new_v4()));
    let mut m = Manager::new(Box::new(backend), Box::new(FileLedger(ledger.clone())));
    let before = others();
    println!("other outputs: {before:#?}");
    for _ in 0..10 {
        let s = m.without_display("real-test").expect("readable displays");
        println!("LOOK none={} state={:?} reason={:?}", s.is_some(), s.as_ref().map(|s| s.state), s.and_then(|s| s.reason));
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(same_layout(&before, &others()) && !ledger.exists());
}
