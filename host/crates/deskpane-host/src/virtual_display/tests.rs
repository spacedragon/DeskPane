use super::mock::{MockBackend, State};
use super::*;

fn manager(mock: &MockBackend) -> Manager {
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    m.appear_timeout = Duration::from_millis(0);
    m
}

fn headless() -> MockBackend {
    MockBackend(Arc::new(Mutex::new(State::headless())))
}

/// A monitor as Windows shows it once connected again: the main display.
fn monitor() -> Output {
    Output {
        id: "DISPLAY1".into(),
        device_path: r"\\?\DISPLAY#JMG0030#7&3907da34&0&UID264#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".into(),
        ours: false,
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
        refresh_millihz: 60_000,
        scale: 150,
        primary: true,
        cloned: false,
    }
}

/// Connects `monitor()`. `beside`: Windows makes it the main display and
/// moves DeskPane's display next to it; otherwise DeskPane's stays main.
fn connect(mock: &MockBackend, beside: bool) {
    let mut s = mock.state();
    let mut m = monitor();
    if let Some(o) = s.ours.as_mut() {
        if beside {
            o.primary = false;
            o.x = 3840;
        } else {
            m.primary = false;
            m.x = -3840;
        }
    }
    s.physical.push(m);
}

fn owned() -> MockBackend {
    MockBackend::with(|s| s.owned_config = true)
}

fn physical_before(mock: &MockBackend) -> Vec<Output> {
    mock.state().physical.clone()
}

#[test]
fn the_four_reference_modes_are_created_and_read_back() {
    for mode in [
        DisplayMode::new(1920, 1080, 60),
        DisplayMode::new(2560, 1440, 120),
        DisplayMode::new(3440, 1440, 100),
        DisplayMode::new(3840, 2160, 60),
    ] {
        let mock = owned();
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let s = m.request("mac", Some(mode), Instant::now());
        assert_eq!(s.state, VirtualDisplayState::Active, "{mode}: {s:?}");
        assert_eq!(s.requested, Some(mode));
        let actual = s.actual.unwrap();
        assert!(actual.matches(&mode), "{mode}: {actual:?}");
        assert_eq!(actual.refresh_millihz, mode.refresh_hz * 1000);
        // The main display and its arrangement are untouched.
        assert_eq!(mock.state().physical, before);
        let ours = mock.state().ours.clone().unwrap();
        assert_eq!(s.display_id.as_deref(), Some(ours.id.as_str()));
        assert!(!ours.primary && ours.x >= 3840);
        // Only the new display ever changed its mode.
        assert!(mock.state().mode_sets.iter().all(|(id, _)| *id == ours.id));
    }
}

#[test]
fn a_mode_missing_from_a_foreign_configuration_is_refused_with_the_offered_modes() {
    // Without a configuration of its own DeskPane must not add modes.
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let s = m.request("mac", Some(DisplayMode::new(3440, 1440, 100)), Instant::now());
    assert_eq!(s.state, VirtualDisplayState::Failed);
    assert_eq!(s.reason.as_deref(), Some(reason::MODE_UNSUPPORTED));
    assert!(s.modes.contains(&DisplayMode::new(2560, 1440, 120)));
    // The display created for this request is gone again.
    assert!(mock.state().ours.is_none());
    assert!(!mock.state().enabled);
    assert_eq!(m.owner(), None);
}

#[test]
fn an_owned_configuration_gains_the_mode_and_the_adapter_restarts() {
    let mock = owned();
    let mut m = manager(&mock);
    let s = m.request("mac", Some(DisplayMode::new(3440, 1440, 100)), Instant::now());
    assert_eq!(s.state, VirtualDisplayState::Active);
    assert_eq!(mock.state().toggles, vec![true, false, true]);
    // The restart renamed the display, which the status reports.
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY57"));
}

#[test]
fn a_mode_change_that_fails_keeps_the_previous_mode() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let first = m.request("mac", Some(DisplayMode::new(2560, 1440, 120)), Instant::now());
    assert_eq!(first.state, VirtualDisplayState::Active);
    let s = m.request("mac", Some(DisplayMode::new(3440, 1440, 100)), Instant::now());
    assert_eq!(s.state, VirtualDisplayState::Failed);
    assert_eq!(s.reason.as_deref(), Some(reason::MODE_UNSUPPORTED));
    assert_eq!(s.display_id, first.display_id);
    assert!(s.actual.unwrap().matches(&DisplayMode::new(2560, 1440, 120)));
    assert!(mock.state().enabled);
}

#[test]
fn reconnect_finds_the_renamed_display_and_restores_its_mode() {
    // Measured: DISPLAY46 became DISPLAY57 and fell back to 1080p60.
    let mock = owned();
    let mut m = manager(&mock);
    let start = Instant::now();
    let mode = DisplayMode::new(3840, 2160, 60);
    assert_eq!(m.request("mac", Some(mode), start).display_id.as_deref(), Some("DISPLAY46"));
    m.release("mac", start);
    {
        let mut s = mock.state();
        s.bounce();
        assert_eq!(s.ours.as_ref().unwrap().id, "DISPLAY57");
        assert_eq!(s.ours.as_ref().unwrap().width, 1920);
    }
    // Followed under its new name, but the mode waits for the visitor:
    // nobody has control while the visitor is away.
    let s = m.tick(start + Duration::from_secs(3)).expect("changed");
    assert_eq!(s.state, VirtualDisplayState::Active);
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY57"));
    assert_eq!(s.actual.unwrap().width, 1920, "{s:?}");
    // The visitor comes back within the grace period and gets it again,
    // in its mode.
    let back = m.resume("mac", 0, Instant::now()).expect("kept");
    assert_eq!(back.display_id.as_deref(), Some("DISPLAY57"));
    let s = m.tick(start + Duration::from_secs(6)).expect("restored");
    assert!(s.actual.unwrap().matches(&mode), "{s:?}");
    assert!(m.tick(start + Duration::from_secs(120)).is_none());
    assert!(mock.state().enabled);
}

#[test]
fn a_display_windows_took_off_the_desktop_is_reported_and_never_fought_over() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    mock.state().detach();
    let s = m.tick(t + Duration::from_secs(1)).expect("changed");
    assert_eq!(s.state, VirtualDisplayState::Active);
    assert_eq!(s.reason.as_deref(), Some(reason::DETACHED));
    assert_eq!((s.display_id, s.actual, s.layout), (None, None, None));
    // However long it takes: neither removed nor put back by force.
    for secs in [2, 30, 31, 600] {
        assert!(m.tick(t + Duration::from_secs(secs)).is_none());
    }
    assert!(mock.state().enabled);
    assert_eq!(mock.state().toggles, vec![true]);
    assert!(mock.state().layouts.is_empty());
    // Back when Windows shows it again, under its new name.
    mock.state().appear();
    let s = m.tick(t + Duration::from_secs(601)).expect("changed");
    assert_eq!((s.state, s.reason), (VirtualDisplayState::Active, None));
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY57"));
}

#[test]
fn waking_from_sleep_with_no_display_at_all_keeps_the_display() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    let mode = DisplayMode::new(2560, 1440, 120);
    m.request("mac", Some(mode), t);
    let physical = mock.state().physical.clone();
    {
        // For a moment Windows shows nothing.
        let mut s = mock.state();
        s.physical.clear();
        s.detach();
    }
    let s = m.tick(t + Duration::from_secs(1)).expect("changed");
    assert_eq!(s.reason.as_deref(), Some(reason::DETACHED));
    assert!(m.tick(t + Duration::from_secs(40)).is_none());
    {
        let mut s = mock.state();
        s.physical = physical;
        s.appear();
    }
    // Found again and, with the visitor in control, back in its mode.
    let s = m.tick(t + Duration::from_secs(41)).expect("restored");
    assert!(s.actual.unwrap().matches(&mode), "{s:?}");
    assert!(mock.state().enabled);
}

#[test]
fn the_display_is_removed_after_the_grace_period_without_a_reconnect() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    m.release("mac", t);
    assert!(m.tick(t + GRACE - Duration::from_secs(1)).is_none());
    let s = m.tick(t + GRACE).unwrap();
    assert_eq!(s.state, VirtualDisplayState::Off);
    assert!(!mock.state().enabled);
    assert_eq!(mock.state().physical, State::default().physical);
}

#[test]
fn another_visitor_leaving_does_not_start_the_grace_period() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    m.release("someone-else", t);
    assert!(m.tick(t + GRACE * 2).is_none());
    assert!(mock.state().enabled);
    assert!(m.resume("someone-else", 0, Instant::now()).is_none());
}

#[test]
fn removal_and_shutdown_only_disable_the_adapter_of_deskpane() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    let s = m.request("mac", None, t);
    assert_eq!(s.state, VirtualDisplayState::Off);
    assert_eq!(mock.state().toggles, vec![true, false]);
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    m.shutdown();
    assert_eq!(mock.state().toggles, vec![true, false, true, false]);
    // Shutting down without a display changes nothing.
    m.shutdown();
    assert_eq!(mock.state().toggles.len(), 4);
    // The adapter stays installed: removal is not uninstallation.
    assert_eq!(mock.state().adapter, Adapter::Disabled);
}

#[test]
fn a_crash_leaves_a_record_that_the_next_run_cleans_up() {
    let mock = MockBackend::default();
    let ledger = MemoryLedger::default();
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger));
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    // The agent dies here. A new one starts with the same record.
    drop(m);
    let mut next = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger(true)));
    assert!(next.recover().unwrap());
    assert!(!mock.state().enabled);
    // Nothing to do when the last run cleaned up.
    let mut clean = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger(false)));
    assert!(!clean.recover().unwrap());
    assert_eq!(mock.state().toggles, vec![true, false]);
}

#[test]
fn file_ledger_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    let mut ledger = FileLedger(path.clone());
    assert!(!ledger.enabled().unwrap());
    ledger.record(true).unwrap();
    assert!(FileLedger(path.clone()).enabled().unwrap());
    ledger.record(false).unwrap();
    assert!(!FileLedger(path.clone()).enabled().unwrap());
    // Content that cannot be read never counts as off.
    std::fs::write(&path, b"{\"enab").unwrap();
    assert!(FileLedger(path.clone()).enabled().is_err());
    std::fs::write(&path, b"{}").unwrap();
    assert!(FileLedger(path).enabled().is_err());
}

/// A record that can be made unreadable or unwritable for a few calls.
#[derive(Clone, Default)]
struct FlakyLedger(Arc<Mutex<FlakyState>>);

#[derive(Default)]
struct FlakyState {
    enabled: bool,
    unreadable: u32,
    unwritable: u32,
}

impl FlakyLedger {
    fn get(&self) -> std::sync::MutexGuard<'_, FlakyState> {
        self.0.lock().unwrap()
    }
}

impl Ledger for FlakyLedger {
    fn enabled(&mut self) -> io::Result<bool> {
        let mut s = self.get();
        if s.unreadable > 0 {
            s.unreadable -= 1;
            return Err(io::Error::other("record unreadable"));
        }
        Ok(s.enabled)
    }

    fn record(&mut self, enabled: bool) -> io::Result<()> {
        let mut s = self.get();
        if s.unwritable > 0 {
            s.unwritable -= 1;
            return Err(io::Error::other("record unwritable"));
        }
        s.enabled = enabled;
        Ok(())
    }
}

#[test]
fn an_unreadable_record_at_startup_is_cleaned_up_once_it_can_be_read() {
    let mock = MockBackend::with(|s| s.enabled = true);
    mock.state().appear();
    let ledger = FlakyLedger::default();
    {
        let mut l = ledger.get();
        l.enabled = true;
        // Temporarily inaccessible: neither read nor written.
        l.unreadable = 1;
        l.unwritable = 1;
    }
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    m.appear_timeout = Duration::from_millis(0);
    assert!(m.recover().is_err(), "nothing is confirmed yet");
    let s = m.current();
    assert_eq!(s.reason.as_deref(), Some(reason::CLEANUP_PENDING), "{s:?}");
    assert!(ledger.get().enabled, "the record still holds the display");
    let s = m.tick(Instant::now() + CLEANUP_RETRY).expect("retried");
    assert_eq!(s.state, VirtualDisplayState::Off, "{s:?}");
    assert!(!mock.state().enabled);
    assert!(!ledger.get().enabled);
    assert_eq!(m.current().state, VirtualDisplayState::Off);
    assert!(m.tick(Instant::now() + CLEANUP_RETRY * 3).is_none());
}

#[test]
fn an_unreadable_record_is_never_taken_as_a_display_that_is_off() {
    // At startup, with the adapter still on.
    let mock = MockBackend::with(|s| s.enabled = true);
    mock.state().appear();
    let ledger = FlakyLedger::default();
    ledger.get().unreadable = 1;
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    assert!(m.recover().unwrap());
    assert!(!mock.state().enabled, "stopped although the record could not tell");
    assert!(!ledger.get().enabled);
    assert_eq!(ledger.get().unreadable, 0);

    // With the adapter off already, nothing is switched; the record is
    // rewritten so it can be read again.
    let mock = MockBackend::default();
    let ledger = FlakyLedger::default();
    ledger.get().unreadable = 1;
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    assert!(m.recover().unwrap());
    assert!(mock.state().toggles.is_empty());

    // While a display is in use, its removal does not depend on the record.
    let mock = MockBackend::default();
    let ledger = FlakyLedger::default();
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    m.appear_timeout = Duration::from_millis(0);
    let t = Instant::now();
    assert_eq!(m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t).state, VirtualDisplayState::Active);
    ledger.get().unreadable = 1;
    let s = m.request("mac", None, t);
    assert_eq!(s.state, VirtualDisplayState::Off, "{s:?}");
    assert!(!mock.state().enabled);
    assert!(!ledger.get().enabled);
}

#[test]
fn a_request_is_refused_while_the_record_cannot_be_read() {
    let mock = MockBackend::default();
    let ledger = FlakyLedger::default();
    ledger.get().unreadable = 1;
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    m.appear_timeout = Duration::from_millis(0);
    let s = m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    assert_eq!(s.state, VirtualDisplayState::Failed, "{s:?}");
    assert!(mock.state().toggles.is_empty());
    assert!(!ledger.get().enabled);
}


#[test]
fn a_reconnect_never_reports_a_display_that_disappeared_as_shown() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    let mode = DisplayMode::new(1920, 1080, 60);
    assert_eq!(m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Extend, t).state, VirtualDisplayState::Active);
    m.release("mac", t);
    // Gone between the disconnect and the reconnect, unseen by `tick`.
    mock.state().detach();
    let s = m.resume("mac", 2, t + Duration::from_secs(1)).expect("kept");
    assert_eq!(s.reason.as_deref(), Some(reason::DETACHED), "{s:?}");
    assert_eq!(s.display_id, None);
    assert_eq!(s.actual, None);
    // Back under a new name: reported under that one.
    mock.state().appear();
    let s = m.tick(t + Duration::from_secs(2)).expect("changed");
    assert_eq!(s.state, VirtualDisplayState::Active);
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY57"));
}

#[test]
fn a_reconnect_reports_a_renumbered_display_under_its_new_name() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    let s = m.request_in("mac", 1, Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Extend, t);
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY46"));
    m.release("mac", t);
    mock.state().bounce();
    let s = m.resume("mac", 2, t).expect("kept");
    assert_eq!(s.state, VirtualDisplayState::Active, "{s:?}");
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY57"));
}

#[test]
fn a_display_that_disappears_after_a_mode_change_is_not_reported_active() {
    // A new display: removed.
    let mock = MockBackend::with(|s| s.vanishes_after_mode = true);
    let mut m = manager(&mock);
    let t = Instant::now();
    let s = m.request("mac", Some(DisplayMode::new(2560, 1440, 120)), t);
    assert_eq!(s.state, VirtualDisplayState::Failed, "{s:?}");
    assert_eq!(s.display_id, None);
    assert!(!mock.state().enabled);

    // The display of an earlier request: no longer reported under its name.
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    assert_eq!(m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t).state, VirtualDisplayState::Active);
    mock.state().vanishes_after_mode = true;
    let s = m.request("mac", Some(DisplayMode::new(2560, 1440, 120)), t);
    assert_eq!(s.state, VirtualDisplayState::Failed, "{s:?}");
    assert_eq!(s.display_id, None);
    assert_eq!(s.reason.as_deref(), Some(reason::MODE_FAILED));
}
#[test]
fn a_display_that_never_appears_times_out_and_is_cleaned() {
    let mock = MockBackend::with(|s| s.never_appears = true);
    let mut m = manager(&mock);
    let s = m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    assert_eq!(s.reason.as_deref(), Some(reason::TIMEOUT));
    assert!(!mock.state().enabled);
}

#[test]
fn a_mode_that_does_not_stick_is_reported_not_claimed() {
    let mock = MockBackend::with(|s| s.ignores_mode = true);
    let mut m = manager(&mock);
    let s = m.request("mac", Some(DisplayMode::new(2560, 1440, 120)), Instant::now());
    assert_eq!(s.state, VirtualDisplayState::Failed);
    assert_eq!(s.reason.as_deref(), Some(reason::MODE_FAILED));
    assert!(!mock.state().enabled);
}

#[test]
fn a_failed_start_is_cleaned_and_reported() {
    let mock = MockBackend::with(|s| s.fail_enable = true);
    let mut m = manager(&mock);
    let s = m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    assert_eq!(s.state, VirtualDisplayState::Failed);
    assert_eq!(s.reason.as_deref(), Some(reason::FAILED));
    assert_eq!(m.owner(), None);
}

#[test]
fn missing_foreign_or_broken_drivers_are_explained_and_never_touched() {
    for (adapter, expected) in [
        (Adapter::Missing, reason::DRIVER_MISSING),
        (Adapter::Foreign, reason::DRIVER_FOREIGN),
        (Adapter::Broken, reason::DRIVER_BROKEN),
    ] {
        let mock = MockBackend::with(|s| s.adapter = adapter);
        let mut m = manager(&mock);
        let current = m.current();
        assert_eq!(current.state, VirtualDisplayState::Unavailable);
        assert_eq!(current.reason.as_deref(), Some(expected));
        let s = m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
        assert_eq!(s.reason.as_deref(), Some(expected));
        assert!(mock.state().toggles.is_empty(), "{adapter:?}");
    }
}

#[test]
fn an_adapter_started_outside_deskpane_is_not_claimed() {
    let mock = MockBackend::with(|s| {
        s.enabled = true;
        s.appear();
    });
    let mut m = manager(&mock);
    assert_eq!(m.current().reason.as_deref(), Some(reason::IN_USE));
    let s = m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    assert_eq!(s.reason.as_deref(), Some(reason::IN_USE));
    assert!(mock.state().toggles.is_empty());
    m.shutdown();
    assert!(mock.state().enabled);
}

#[test]
fn invalid_modes_never_reach_the_driver() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let s = m.request("mac", Some(DisplayMode::new(1921, 1080, 60)), Instant::now());
    assert_eq!(s.reason.as_deref(), Some(reason::INVALID));
    assert!(mock.state().toggles.is_empty());
}

#[test]
fn a_new_controller_takes_over_the_existing_display() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    let s = m.request("pc", Some(DisplayMode::new(2560, 1440, 120)), t);
    assert_eq!(s.state, VirtualDisplayState::Active);
    assert_eq!(m.owner(), Some("pc"));
    // Still the same display, not a second one.
    assert_eq!(mock.state().toggles, vec![true]);
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY46"));
}

#[tokio::test]
async fn shared_manager_publishes_updates_to_sessions() {
    let mock = MockBackend::default();
    let shared = VirtualDisplays::new(manager(&mock));
    let mut updates = shared.subscribe();
    assert_eq!(updates.borrow().status.state, VirtualDisplayState::Off);
    let s = shared.request("mac".into(), Some(DisplayMode::new(1920, 1080, 60))).await;
    assert_eq!(s.state, VirtualDisplayState::Active);
    updates.changed().await.unwrap();
    assert_eq!(updates.borrow().owner.as_deref(), Some("mac"));
    mock.state().bounce();
    shared.tick().await;
    updates.changed().await.unwrap();
    assert_eq!(updates.borrow().status.display_id.as_deref(), Some("DISPLAY57"));
    shared.shutdown().await;
    assert!(!mock.state().enabled);
}

#[test]
fn updates_reach_only_the_sessions_they_concern() {
    let s = status(VirtualDisplayState::Active, None);
    let owned = Update { owner: Some("mac".into()), requester: None, status: s.clone() };
    assert!(owned.concerns("mac") && !owned.concerns("pc"));
    let refused = Update { owner: Some("mac".into()), requester: Some("pc".into()), status: s.clone() };
    assert!(refused.concerns("pc") && refused.concerns("mac"));
    let failed = Update { owner: None, requester: Some("pc".into()), status: s.clone() };
    assert!(failed.concerns("pc") && !failed.concerns("mac"));
    let general = Update { owner: None, requester: None, status: s };
    assert!(general.concerns("mac") && general.concerns("pc"));
}
/// Another program's driver with its own display and configuration, and
/// DeskPane's separate adapter on it.
fn shared() -> MockBackend {
    MockBackend::with(|s| {
        s.owned_config = false;
        s.physical.push(Output {
            id: "DISPLAY12".into(),
            device_path: r"\\?\DISPLAY#MTT1337#1&1a2b3c4d&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".into(),
            ours: false,
            x: 3840,
            y: 0,
            width: 2560,
            height: 1440,
            refresh_millihz: 60_000,
            scale: 100,
            primary: false,
            cloned: false,
        });
        s.offered = vec![DisplayMode::new(1920, 1080, 60), DisplayMode::new(2560, 1440, 60)];
    })
}

#[test]
fn a_shared_driver_offers_only_its_configured_modes_and_never_changes_the_other_display() {
    let mock = shared();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    for mode in [
        DisplayMode::new(2560, 1440, 120),
        DisplayMode::new(3440, 1440, 100),
        DisplayMode::new(3840, 2160, 60),
    ] {
        let s = m.request("mac", Some(mode), Instant::now());
        assert_eq!(s.state, VirtualDisplayState::Failed, "{mode}");
        assert_eq!(s.reason.as_deref(), Some(reason::MODE_UNSUPPORTED), "{mode}");
        // The client hears what is possible instead of getting a substitute.
        assert_eq!(s.modes, mock.state().offered, "{mode}");
        assert_eq!(s.actual, None, "{mode}");
        assert!(mock.state().ours.is_none(), "{mode}");
    }
    // Only DeskPane's adapter was ever started and stopped, never restarted
    // to pick up a new mode.
    assert_eq!(mock.state().toggles, vec![true, false, true, false, true, false]);
    let s = m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    assert_eq!(s.state, VirtualDisplayState::Active);
    assert_ne!(s.display_id.as_deref(), Some("DISPLAY12"));
    assert!(mock.state().mode_sets.iter().all(|(id, _)| id != "DISPLAY12"));
    m.request("mac", None, Instant::now());
    m.shutdown();
    assert_eq!(mock.state().physical, before);
}
#[test]
fn a_failed_mode_change_keeps_reporting_the_display_that_is_still_there() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let first = m.request("mac", Some(DisplayMode::new(2560, 1440, 120)), Instant::now());
    let s = m.request("mac", Some(DisplayMode::new(3440, 1440, 100)), Instant::now());
    assert_eq!(s.state, VirtualDisplayState::Failed);
    // Still attached: the client keeps offering Remove from these fields.
    assert_eq!(s.display_id, first.display_id);
    assert!(s.actual.is_some());
    assert!(mock.state().enabled);
}
#[test]
fn a_failed_removal_is_retried_and_can_be_asked_for_again() {
    let mock = owned();
    let mut m = manager(&mock);
    m.grace = Duration::ZERO;
    let t0 = Instant::now();
    let active = m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t0);
    m.release("mac", t0);
    // The first attempt fails: the display stays known and removable.
    mock.state().fail_disable = 1;
    let s = m.tick(t0).expect("a status");
    assert_eq!((s.state, s.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::CLEANUP_PENDING)));
    assert_eq!(s.display_id, active.display_id, "the client keeps Remove");
    assert_eq!(m.current().reason.as_deref(), Some(reason::CLEANUP_PENDING));
    assert!(mock.state().enabled);
    // Not before the retry is due, then it succeeds.
    assert!(m.tick(t0 + CLEANUP_RETRY / 2).is_none());
    let s = m.tick(Instant::now() + CLEANUP_RETRY).expect("a status");
    assert_eq!(s.state, VirtualDisplayState::Off);
    assert!(!mock.state().enabled);
    assert_eq!(m.current().state, VirtualDisplayState::Off);

    // The visitor's Remove fails once and works when asked again.
    let mock = owned();
    let mut m = manager(&mock);
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    mock.state().fail_disable = 1;
    let s = m.request("mac", None, Instant::now());
    assert_eq!(s.reason.as_deref(), Some(reason::CLEANUP_PENDING));
    assert!(s.display_id.is_some());
    assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off);
    assert!(!mock.state().enabled);
}

#[test]
fn the_end_of_an_older_session_does_not_release_a_display_taken_back() {
    let mock = owned();
    let mut m = manager(&mock);
    m.grace = Duration::ZERO;
    m.request_in("mac", 1, Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Extend, Instant::now());
    assert!(m.resume("mac", 2, Instant::now()).is_some());
    m.release_session("mac", 1, Instant::now());
    assert!(m.tick(Instant::now()).is_none_or(|s| s.state == VirtualDisplayState::Active));
    assert!(mock.state().enabled, "session 2 is responsible now");
    m.release_session("mac", 2, Instant::now());
    m.tick(Instant::now());
    assert!(!mock.state().enabled);
}
#[test]
fn the_mode_is_not_restored_while_the_visitor_has_no_control() {
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    let t = Instant::now();
    let mode = DisplayMode::new(2560, 1440, 120);
    m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Extend, t);
    let control = Arc::new(std::sync::atomic::AtomicBool::new(false));
    m.watch_control(1, control.clone());
    let sets = mock.state().mode_sets.len();
    mock.state().bounce();
    m.tick(t + Duration::from_secs(1));
    m.tick(t + Duration::from_secs(4));
    assert_eq!(mock.state().mode_sets.len(), sets, "paused: Windows' state is not changed");
    control.store(true, std::sync::atomic::Ordering::SeqCst);
    m.tick(t + Duration::from_secs(7));
    assert_eq!(mock.state().mode_sets.len(), sets + 1);
    assert!(mock.state().ours.as_ref().unwrap().actual().matches(&mode));
}

fn mirror(m: &mut Manager, mode: DisplayMode) -> VirtualDisplayStatus {
    m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Mirror, Instant::now())
}

#[test]
fn mirroring_is_the_default_and_never_changes_the_main_display() {
    let default: deskpane_protocol::VirtualDisplayRequest = serde_json::from_str(r#"{"mode":null}"#).unwrap();
    assert_eq!(default.layout, VirtualDisplayLayout::Mirror);
    let mock = owned();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let s = mirror(&mut m, DisplayMode::new(2560, 1440, 120));
    assert_eq!(s.state, VirtualDisplayState::Active, "{s:?}");
    assert_eq!((s.layout, s.alone, s.reason.as_deref()), (Some(VirtualDisplayLayout::Mirror), false, None));
    // It shows the main display at the main display's resolution, and the
    // chosen mode is kept for when the display extends the desktop.
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY5"));
    assert_eq!(s.requested, Some(DisplayMode::new(2560, 1440, 120)));
    assert_eq!((s.actual.unwrap().width, s.actual.unwrap().height), (3840, 2160));
    assert_eq!(mock.state().physical, before);
    // Windows would shrink the main display to the size of a smaller virtual
    // one, so that takes the main display's size first. Nothing else is set.
    assert_eq!(mock.state().mode_sets, vec![("DISPLAY46".into(), DisplayMode::new(3840, 2160, 60))]);
}

#[test]
fn switching_between_mirror_and_extend_applies_the_chosen_mode_only_when_extending() {
    let mock = owned();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let mode = DisplayMode::new(2560, 1440, 120);
    mirror(&mut m, mode);
    let s = m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Extend, Instant::now());
    assert_eq!(s.layout, Some(VirtualDisplayLayout::Extend), "{s:?}");
    assert!(s.actual.unwrap().matches(&mode));
    assert_ne!(s.display_id.as_deref(), Some("DISPLAY5"));
    let s = mirror(&mut m, mode);
    assert_eq!(s.layout, Some(VirtualDisplayLayout::Mirror), "{s:?}");
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY5"));
    // One display all along, and the others never changed.
    assert_eq!(mock.state().toggles, vec![true]);
    assert_eq!(mock.state().physical, before);
    // A mirroring display has no mode of its own to restore.
    let sets = mock.state().mode_sets.len();
    for secs in [1, 4, 7] {
        m.tick(Instant::now() + Duration::from_secs(secs));
    }
    assert_eq!(mock.state().mode_sets.len(), sets);
}

#[test]
fn a_mirror_windows_refuses_or_that_changes_other_displays_extends_instead() {
    for fault in ["refused", "moves", "scales"] {
        let mock = MockBackend::with(|s| match fault {
            "refused" => s.refuses_mirror = true,
            "moves" => s.mirror_moves_others = true,
            _ => s.mirror_scales_others = true,
        });
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let mode = DisplayMode::new(2560, 1440, 120);
        let s = mirror(&mut m, mode);
        assert_eq!(s.state, VirtualDisplayState::Active, "{fault}: {s:?}");
        assert_eq!(s.layout, Some(VirtualDisplayLayout::Extend), "{fault}");
        assert_eq!(s.reason.as_deref(), Some(reason::MIRROR_UNAVAILABLE), "{fault}");
        assert!(s.actual.unwrap().matches(&mode), "{fault}");
        assert_eq!(mock.state().physical, before, "{fault}");
    }
}

#[test]
fn another_display_that_could_not_be_put_back_is_reported() {
    let mock = MockBackend::with(|s| s.restore_fails = true);
    let mut m = manager(&mock);
    let mode = DisplayMode::new(2560, 1440, 120);
    let s = mirror(&mut m, mode);
    assert_eq!((s.state, s.layout), (VirtualDisplayState::Active, Some(VirtualDisplayLayout::Extend)), "{s:?}");
    assert_eq!(s.reason.as_deref(), Some(reason::RESTORE_FAILED));
}

#[test]
fn mirroring_a_main_display_of_an_unusual_size_adds_that_size_or_extends() {
    for owned_config in [true, false] {
        let mock = MockBackend::with(|s| {
            s.owned_config = owned_config;
            (s.physical[0].width, s.physical[0].height) = (3440, 1440);
        });
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let mode = DisplayMode::new(1920, 1080, 60);
        let s = mirror(&mut m, mode);
        assert_eq!(s.state, VirtualDisplayState::Active, "{s:?}");
        let expected = if owned_config {
            (Some(VirtualDisplayLayout::Mirror), None)
        } else {
            // Another program's configuration is never changed.
            (Some(VirtualDisplayLayout::Extend), Some(reason::MIRROR_UNAVAILABLE))
        };
        assert_eq!((s.layout, s.reason.as_deref()), expected);
        assert_eq!(mock.state().physical, before);
    }
}

#[test]
fn why_it_does_not_mirror_is_still_said_after_a_mode_was_added() {
    let mock = MockBackend::with(|s| {
        s.owned_config = true;
        s.refuses_mirror = true;
    });
    let mut m = manager(&mock);
    let mode = DisplayMode::new(3440, 1440, 100);
    let s = mirror(&mut m, mode);
    assert_eq!(s.layout, Some(VirtualDisplayLayout::Extend), "{s:?}");
    assert!(s.actual.unwrap().matches(&mode));
    assert_eq!(s.reason.as_deref(), Some(reason::MIRROR_UNAVAILABLE));
}

#[test]
fn a_restart_that_fails_while_preparing_to_mirror_leaves_nothing_behind() {
    let mock = owned();
    let mut m = manager(&mock);
    let t = Instant::now();
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    {
        let mut s = mock.state();
        (s.physical[0].width, s.physical[0].height) = (3440, 1440);
        s.never_appears = true;
    }
    let s = mirror(&mut m, DisplayMode::new(1920, 1080, 60));
    assert_eq!((s.state, s.display_id), (VirtualDisplayState::Failed, None));
    assert!(!mock.state().enabled);
    assert_eq!(m.owner(), None);
}

#[test]
fn a_mirroring_display_goes_like_any_other() {
    let t = Instant::now();
    let mode = DisplayMode::new(2560, 1440, 120);
    for how in ["removed", "released", "shutdown"] {
        let mock = owned();
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        assert_eq!(mirror(&mut m, mode).layout, Some(VirtualDisplayLayout::Mirror));
        match how {
            "removed" => assert_eq!(m.request("mac", None, t).state, VirtualDisplayState::Off),
            "released" => {
                m.release("mac", t);
                assert_eq!(m.tick(t + GRACE).unwrap().state, VirtualDisplayState::Off);
            }
            _ => m.shutdown(),
        }
        assert!(!mock.state().enabled, "{how}");
        assert_eq!(mock.state().physical, before, "{how}");
    }
}

#[test]
fn without_another_display_it_is_used_on_its_own() {
    let mock = headless();
    let mut m = manager(&mock);
    let mode = DisplayMode::new(2560, 1440, 120);
    let s = mirror(&mut m, mode);
    assert_eq!(s.state, VirtualDisplayState::Active, "{s:?}");
    assert!(s.alone);
    assert_eq!((s.layout, s.reason.as_deref()), (Some(VirtualDisplayLayout::Extend), None));
    assert!(s.actual.unwrap().matches(&mode));
    assert!(mock.state().layouts.is_empty(), "nothing to mirror, nothing asked of Windows");
    assert!(mock.state().ours.as_ref().unwrap().primary);
}

#[test]
fn monitors_and_layout_changes_never_remove_the_display() {
    let mock = headless();
    let mut m = manager(&mock);
    let t = Instant::now();
    let mode = DisplayMode::new(1920, 1080, 60);
    assert!(m.request("mac", Some(mode), t).alone);
    // A monitor arrives and becomes the main display.
    connect(&mock, true);
    let s = m.tick(t + Duration::from_secs(1)).expect("changed");
    assert_eq!((s.state, s.alone), (VirtualDisplayState::Active, false));
    // The user makes DeskPane's display the main display and moves the
    // monitor; Windows renumbers it; the monitor changes its resolution.
    {
        let mut s = mock.state();
        let ours = s.ours.as_mut().unwrap();
        (ours.x, ours.primary) = (0, true);
        let monitor = s.physical.last_mut().unwrap();
        (monitor.x, monitor.primary, monitor.width) = (-2560, false, 2560);
    }
    m.tick(t + Duration::from_secs(2));
    mock.state().bounce();
    m.tick(t + Duration::from_secs(3));
    // The monitor goes again.
    mock.state().physical.clear();
    let s = m.tick(t + Duration::from_secs(4)).expect("changed");
    assert_eq!((s.state, s.alone), (VirtualDisplayState::Active, true));
    for secs in [5, 60, 600] {
        m.tick(t + Duration::from_secs(secs));
    }
    assert!(mock.state().enabled);
    assert_eq!(mock.state().toggles, vec![true]);
    assert!(mock.state().layouts.is_empty(), "nothing Windows or the user did was undone");
}

#[test]
fn the_display_goes_a_minute_after_the_visitor_left_even_as_the_only_display() {
    let mock = headless();
    let mut m = manager(&mock);
    let t = Instant::now();
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    m.release("mac", t);
    assert!(m.tick(t + GRACE - Duration::from_secs(1)).is_none());
    let s = m.tick(t + GRACE).expect("removed");
    assert_eq!(s.state, VirtualDisplayState::Off);
    assert!(!mock.state().enabled);
    assert_eq!(m.owner(), None);
}

#[test]
fn the_only_display_is_not_removed_on_request() {
    let mock = headless();
    let mut m = manager(&mock);
    let t = Instant::now();
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), t);
    let s = m.request("mac", None, t);
    assert_eq!((s.state, s.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::ONLY_DISPLAY)));
    assert!(s.display_id.is_some(), "still there and reported");
    assert!(mock.state().enabled);
    // With another display it goes, also while it mirrors that display.
    connect(&mock, true);
    m.request_in("mac", 0, Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Mirror, t);
    assert_eq!(m.request("mac", None, t).state, VirtualDisplayState::Off);
    assert!(!mock.state().enabled);
}

#[test]
fn stopping_and_restarting_the_service_remove_the_display_whatever_else_is_there() {
    let mock = headless();
    let mut m = manager(&mock);
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    m.shutdown();
    assert!(!mock.state().enabled);
    // A run that ended without cleaning up: the next one removes it.
    let mock = headless();
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    m.appear_timeout = Duration::ZERO;
    m.request("mac", Some(DisplayMode::new(1920, 1080, 60)), Instant::now());
    drop(m);
    let mut next = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger(true)));
    assert!(next.recover().unwrap());
    assert!(!mock.state().enabled);
    assert_eq!(next.current().state, VirtualDisplayState::Off);
}

