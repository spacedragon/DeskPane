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
    let mut next = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger(true, None)));
    assert!(next.recover().unwrap());
    assert!(!mock.state().enabled);
    // Nothing to do when the last run cleaned up.
    let mut clean = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger(false, None)));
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
    saved: Option<Saved>,
    fail_commits: u32,
    fail_clear: bool,
    /// Attempts to write what the other displays were that fail.
    unsavable: u32,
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
        if !enabled {
            s.saved = None;
        }
        Ok(())
    }

    fn saved(&mut self) -> io::Result<Option<Saved>> {
        Ok(self.get().saved.clone())
    }

    fn save(&mut self, saved: Option<&Saved>) -> io::Result<()> {
        let mut s = self.get();
        if s.unsavable > 0 {
            s.unsavable -= 1;
            return Err(io::Error::other("record unwritable"));
        }
        if saved.is_none() && std::mem::take(&mut s.fail_clear) {
            return Err(io::Error::other("cannot clear the record"));
        }
        if saved.is_some_and(|v| v.applied.is_some()) && s.fail_commits > 0 {
            s.fail_commits -= 1;
            return Err(io::Error::other("cannot commit the record"));
        }
        s.saved = saved.cloned();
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
fn deskpanes_own_adapter_started_outside_deskpane_is_taken_over() {
    let mock = MockBackend::with(|s| {
        s.enabled = true;
        s.appear();
    });
    let mut m = manager(&mock);
    assert_eq!(m.current().state, VirtualDisplayState::Off, "the visitor can ask for it");
    // Until somebody does, it stays as it was turned on.
    m.shutdown();
    assert!(mock.state().enabled);
    let s = m.request("mac", Some(DisplayMode::new(2560, 1440, 120)), Instant::now());
    assert_eq!((s.state, s.reason), (VirtualDisplayState::Active, None));
    assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off);
    assert!(!mock.state().enabled, "from then on it goes like any other");

    // An adapter without DeskPane's mark and record is reported as foreign
    // and stays untouched, also while it is on.
    let mock = MockBackend::with(|s| {
        s.enabled = true;
        s.appear();
        s.adapter = Adapter::Foreign;
    });
    let mut m = manager(&mock);
    let s = m.request("mac", Some(DisplayMode::new(2560, 1440, 120)), Instant::now());
    assert_eq!(s.reason.as_deref(), Some(reason::DRIVER_FOREIGN));
    m.shutdown();
    assert!(mock.state().enabled && mock.state().toggles.is_empty() && mock.state().mode_sets.is_empty());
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

fn replace(m: &mut Manager, mode: DisplayMode) -> VirtualDisplayStatus {
    m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Replace, Instant::now())
}

/// A second monitor, to the right of the first and with its own scale.
fn two_monitors() -> MockBackend {
    MockBackend::with(|s| {
        s.owned_config = true;
        s.physical.push(Output { x: 3840, width: 2560, height: 1440, scale: 100, primary: false, ..monitor() });
        s.database = s.physical.clone();
    })
}

#[test]
fn replacing_is_the_default_and_detaches_only_the_primary_when_mode_is_incompatible() {
    let default: deskpane_protocol::VirtualDisplayRequest = serde_json::from_str(r#"{"mode":null}"#).unwrap();
    assert_eq!(default.layout, VirtualDisplayLayout::Replace);
    let mock = two_monitors();
    let before = physical_before(&mock);
    let secondary = before[1].clone();
    let mut m = manager(&mock);
    // Primary does not support 2560x1440@120 (only 60 Hz): must detach primary,
    // keep secondary untouched, and never silently downgrade or extend.
    let mode = DisplayMode::new(2560, 1440, 120);
    let s = replace(&mut m, mode);
    assert_eq!((s.state, s.layout, s.reason.as_deref()), (VirtualDisplayState::Active, Some(VirtualDisplayLayout::Replace), None));
    assert!(!s.alone, "the monitors are off, not gone: there is a layout to choose");
    assert!(s.actual.unwrap().matches(&mode));
    assert_eq!(s.display_id.as_deref(), Some("DISPLAY46"));
    {
        let s = mock.state();
        assert_eq!(s.physical, vec![secondary.clone()], "unrelated secondary stays untouched");
        assert_eq!(s.off.len(), 1);
        assert!(s.off[0].primary);
        let ours = s.ours.as_ref().unwrap();
        assert!(ours.primary && (ours.x, ours.y) == (0, 0));
    }
    // It stays, and nothing is asked of Windows again.
    for secs in [1, 30, 600] {
        assert!(m.tick(Instant::now() + Duration::from_secs(secs)).is_none());
    }
    assert_eq!(mock.state().layouts, vec![VirtualDisplayLayout::Replace]);
    // The original primary comes back first, so it is not the only display.
    let s = m.request("mac", None, Instant::now());
    assert_eq!((s.state, s.reason), (VirtualDisplayState::Off, None));
    assert_eq!(mock.state().physical, before);
    assert_eq!(mock.state().restores, vec!["record"]);
    assert!(!mock.state().went_dark && !mock.state().enabled);
}

#[test]
fn replacing_mirrors_when_primary_supports_exact_mode_and_falls_back_to_detach_not_extend() {
    let mode = DisplayMode::new(2560, 1440, 60);
    // Compatible: primary supports exact 2560x1440@60 -> clone2 mirror, secondary untouched.
    let mock = two_monitors();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let s = replace(&mut m, mode);
    assert_eq!((s.state, s.layout, s.reason.as_deref()), (VirtualDisplayState::Active, Some(VirtualDisplayLayout::Mirror), None));
    assert!(s.actual.unwrap().matches(&mode));
    assert_eq!(mock.state().physical[1], before[1], "secondary untouched during clone");
    assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off);
    assert_eq!(mock.state().physical, before);

    // Mirror fails (refused or shrinks) -> rolls back and detaches original primary, NEVER extends!
    for fault in ["refused", "shrinks"] {
        let mock = two_monitors();
        if fault == "refused" {
            mock.state().refuses_mirror = true;
        } else {
            mock.state().mirror_shrinks = true;
        }
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let s = replace(&mut m, mode);
        assert_eq!((s.state, s.layout, s.reason.as_deref()), (VirtualDisplayState::Active, Some(VirtualDisplayLayout::Replace), None), "{fault}");
        assert!(s.actual.unwrap().matches(&mode), "{fault}");
        assert_eq!(mock.state().physical, vec![before[1].clone()], "{fault}: secondary untouched");
        assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off, "{fault}");
        assert_eq!(mock.state().physical, before, "{fault}: fully restored");
    }
}

#[test]
fn headless_extension_stays_visible_when_explicit_replacement_is_refused() {
    let mock = headless();
    let mut m = manager(&mock);
    let mode = Some(DisplayMode::new(3840, 2160, 60));
    let active = m.request("mac", mode, Instant::now());
    assert!(active.alone && active.state == VirtualDisplayState::Active);
    let failed = m.request_in("mac", 0, mode, VirtualDisplayLayout::ReplaceOnly, Instant::now());
    assert_eq!((failed.state, failed.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::REPLACE_UNAVAILABLE)));
    assert_eq!(failed.display_id, active.display_id);
    assert_eq!(m.current().layout, Some(VirtualDisplayLayout::Extend));
    assert_eq!(mock.state().toggles, [true]);
}

fn return_primary(mock: &MockBackend) {
    let mut state = mock.state();
    let mut monitor = state.off.remove(0);
    monitor.primary = false;
    monitor.x = -(monitor.width as i32);
    state.physical.push(monitor);
}

fn move_secondary(mock: &MockBackend) {
    mock.state().physical[0].x += 100;
}

#[test]
fn crash_during_final_verification_restores_the_original_primary() {
    let mock = two_monitors();
    let before = physical_before(&mock);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
    let mut m = start();
    mock.state().on_final_read = Some(|mock| {
        move_secondary(mock);
        panic!("simulate exit before rollback");
    });
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)),
            VirtualDisplayLayout::ReplaceOnly, Instant::now());
    }));
    assert!(interrupted.is_err());
    drop(m);
    assert!(mock.state().restores.is_empty());
    assert_eq!(mock.state().physical[0].x, before[1].x + 100);
    let record = FileLedger(path.clone()).saved().unwrap().unwrap();
    assert!(start().recover().unwrap());
    assert_eq!(mock.state().physical, before);
    assert!(!mock.state().enabled);
    assert!(record.applied.is_none());
}

#[test]
fn failed_final_commit_restores_the_monitors_and_keeps_the_existing_lease() {
    let mock = two_monitors();
    let before = physical_before(&mock);
    let ledger = FlakyLedger::default();
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    let now = Instant::now();
    let active = m.request("mac", Some(DisplayMode::new(2560, 1440, 60)), now);
    assert_eq!(active.state, VirtualDisplayState::Active);
    ledger.get().fail_commits = 1;
    let failed = m.request_in("mac", 0, Some(DisplayMode::new(3840, 2160, 60)),
        VirtualDisplayLayout::ReplaceOnly, now);
    assert_eq!((failed.state, failed.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::REPLACE_UNAVAILABLE)));
    assert_eq!((failed.layout, failed.actual), (active.layout, active.actual));
    assert_eq!(mock.state().physical, before);
    assert!(ledger.get().saved.is_none());
    m.shutdown();
    assert_eq!(mock.state().physical, before);
}

#[test]
fn failed_replacement_restores_monitors_before_reporting_failure_and_on_exit() {
    use VirtualDisplayLayout::{Extend, Mirror, Replace, ReplaceOnly};
    for (initial, primary_returns) in [Extend, Mirror, Replace].into_iter()
        .flat_map(|layout| [(layout, false), (layout, true)])
    {
        let mock = two_monitors();
        let before = physical_before(&mock);
        let ledger = FlakyLedger::default();
        let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
        // At 120 Hz Replace must detach the primary instead of mirroring it.
        let mode = DisplayMode::new(2560, 1440, if initial == Replace { 120 } else { 60 });
        let active = m.request_in("mac", 1, Some(mode), initial, Instant::now());
        assert_eq!((active.state, active.layout), (VirtualDisplayState::Active, Some(initial)));
        let extension = mock.state().ours.clone();
        if primary_returns {
            mock.state().on_final_read = Some(return_primary);
        } else {
            mock.state().on_final_read = Some(move_secondary);
        }
        let failed = m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)), ReplaceOnly, Instant::now());
        assert_eq!((failed.state, failed.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::REPLACE_UNAVAILABLE)));
        assert_eq!(mock.state().physical, before, "from {initial:?}, primary returned: {primary_returns}");
        if initial == Extend {
            assert_eq!(mock.state().ours, extension);
        }
        assert_eq!(mock.state().toggles, [true]);
        assert_eq!(m.owner(), Some("mac"));
        assert_eq!((failed.layout, failed.actual), (Some(Extend), active.actual));
        assert_eq!(m.current().requested, Some(mode));
        assert!(ledger.get().saved.is_none());
        m.shutdown();
        assert_eq!(mock.state().physical, before, "after exit from {initial:?}");
        assert!(!mock.state().enabled);
    }
}

#[test]
fn refused_detach_restores_the_previous_mode_before_the_next_tick() {
    for promoted in [false, true] {
        let mock = two_monitors();
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let now = Instant::now();
        let original = DisplayMode::new(2560, 1440, 60);
        let wanted = DisplayMode::new(3840, 2160, 60);
        let active = m.request("mac", Some(original), now);
        assert_eq!(active.state, VirtualDisplayState::Active);
        mock.state().primary_after_mode = promoted;
        mock.state().refuses_replace = true;
        let failed = m.request_in("mac", 0, Some(wanted), VirtualDisplayLayout::ReplaceOnly, now);
        assert_eq!((failed.state, failed.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::REPLACE_UNAVAILABLE)));
        assert_eq!(failed.requested, Some(wanted));
        assert_eq!(failed.actual, active.actual);
        assert_eq!(m.current().requested, Some(original));
        assert!(mock.state().ours.as_ref().unwrap().actual().matches(&original));
        assert_eq!(mock.state().physical, before);
        assert_eq!(mock.state().toggles, [true]);
        assert!(!mock.state().ours.as_ref().unwrap().primary);
        m.shutdown();
        assert_eq!(mock.state().physical, before);
    }
}

#[test]
fn a_failed_ledger_clear_never_replays_restoration_over_later_edits() {
    for (action, failures) in [("shutdown", 0), ("retry", 0), ("restart", 0), ("restart", 1), ("restart", 2), ("restart", 3)] {
        let mock = two_monitors();
        let before = physical_before(&mock);
        let ledger = FlakyLedger::default();
        let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
        let now = Instant::now();
        let active = m.request("mac", Some(DisplayMode::new(2560, 1440, 60)), now);
        assert_eq!(active.state, VirtualDisplayState::Active);
        mock.state().primary_after_mode = true;
        mock.state().refuses_replace = true;
        ledger.get().fail_commits = failures;
        ledger.get().fail_clear = true;
        let failed = m.request_in("mac", 0, Some(DisplayMode::new(3840, 2160, 60)),
            VirtualDisplayLayout::ReplaceOnly, now);
        assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
        assert_eq!(mock.state().physical, before);
        let restores = mock.state().restores.clone();
        mock.state().physical[1].y += 120;
        let edited = physical_before(&mock);
        if failures == 3 {
            // All checkpoint writes and the clear failed. A crash before
            // the next successful write cannot guarantee preservation of
            // later edits. Live cleanup must retry without touching them.
            assert!(ledger.get().saved.as_ref().unwrap().applied.is_none());
            ledger.get().fail_clear = true;
            m.tick(now + CLEANUP_RETRY * 2);
        }
        let checkpoint = ledger.get().saved.clone().unwrap();
        match action {
            "restart" => {
                drop(m);
                let mut restarted = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
                assert!(restarted.recover().unwrap());
            }
            "retry" => {
                m.tick(now + CLEANUP_RETRY * 2);
                assert!(ledger.get().saved.is_none());
                assert_eq!(mock.state().physical, edited);
                m.shutdown();
            }
            _ => m.shutdown(),
        }
        assert_eq!(mock.state().physical, edited);
        assert_eq!(mock.state().restores, restores);
        assert!(!ledger.get().enabled);
        assert_eq!(checkpoint.applied, Some(before));
    }
}

#[test]
fn retry_keeps_the_snapshot_until_the_last_mode_change_is_verified() {
    edit_during_deferred_rollback(false, 0, None);
}

#[test]
fn restart_after_deferred_mode_rollback_keeps_secondary_edits() {
    edit_during_deferred_rollback(true, 0, None);
}

#[test]
fn a_deferred_mode_checkpoint_survives_transient_write_failures() {
    edit_during_deferred_rollback(true, 2, None);
    edit_during_deferred_rollback(false, 2, None);
}

#[derive(Clone, Copy)]
enum RollbackFault {
    Detached,
    ConnectedAfterMode { failed_reads: usize },
    Read(usize),
}

#[test]
fn deferred_retry_keeps_edits_after_detach() {
    edit_during_deferred_rollback(false, 0, Some(RollbackFault::Detached));
}

#[test]
fn deferred_restart_keeps_edits_after_detach() {
    edit_during_deferred_rollback(true, 0, Some(RollbackFault::Detached));
}

#[test]
fn deferred_retry_keeps_edits_after_unmirror_query() {
    edit_during_deferred_rollback(false, 0, Some(RollbackFault::Read(2)));
}

#[test]
fn deferred_restart_keeps_edits_after_unmirror_query() {
    edit_during_deferred_rollback(true, 0, Some(RollbackFault::Read(2)));
}

#[test]
fn deferred_retry_keeps_edits_after_mode_query() {
    edit_during_deferred_rollback(false, 0, Some(RollbackFault::Read(3)));
}

#[test]
fn deferred_restart_keeps_edits_after_mode_query() {
    edit_during_deferred_rollback(true, 0, Some(RollbackFault::Read(3)));
}

#[test]
fn a_failed_read_while_preparing_the_mode_change_keeps_the_restored_baseline() {
    for restart in [false, true] {
        // Capture the current topology and recheck the virtual output
        // before committing the snapshot for the mode change.
        for query in [4, 5] {
            check_rollback_edit(restart, 2, Some(RollbackFault::Read(query)), false);
        }
    }
}

#[test]
fn retry_keeps_edits_after_the_post_mode_output_query_fails() {
    check_rollback_edit(false, 0, Some(RollbackFault::Read(7)), false);
}

#[test]
fn restart_keeps_edits_after_the_post_mode_output_query_fails() {
    check_rollback_edit(true, 0, Some(RollbackFault::Read(7)), false);
}

#[test]
fn connection_failure_after_mode_readback_keeps_the_observed_layout() {
    for restart in [false, true] {
        for failed_reads in [0, 1] {
            // If the immediate mode readback also fails, recovery must
            // obtain a new observation before querying connections.
            let fault = RollbackFault::ConnectedAfterMode { failed_reads };
            check_rollback_edit(restart, 0, Some(fault), false);
        }
    }
}

// Exhaust the immediate mode readback and all 30 observation retries.
// The first successful read is followed by a failed connection query.
#[test]
fn retry_keeps_edits_after_exhausting_mode_readbacks() {
    let fault = RollbackFault::ConnectedAfterMode { failed_reads: 31 };
    check_rollback_edit(false, 0, Some(fault), false);
}

#[test]
fn restart_keeps_edits_after_exhausting_mode_readbacks() {
    let fault = RollbackFault::ConnectedAfterMode { failed_reads: 31 };
    check_rollback_edit(true, 0, Some(fault), false);
}

#[test]
fn interrupted_mode_verification_preserves_later_edits() {
    for restart in [false, true] {
        // The first mode readback and the final extension check can
        // each fail even though Windows accepted the requested mode.
        for query in [6, 9] {
            check_rollback_edit(restart, 0, Some(RollbackFault::Read(query)), false);
        }
    }
}

fn edit_during_deferred_rollback(restart: bool, fail_readbacks: usize, fault: Option<RollbackFault>) {
    check_rollback_edit(restart, fail_readbacks, fault, true);
    // With control the virtual queries still run after physical recovery.
    if fault.is_some() {
        check_rollback_edit(restart, fail_readbacks, fault, false);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimaryChange {
    DuringMode,
    DriverRestart,
    RestartAfterRelease,
    UserSelectedSecondary,
    UserSelectedVirtual,
}

#[test]
fn retry_after_an_output_error_and_driver_promotion_keeps_secondary_edits() {
    check_primary_change(false, RollbackFault::Read(7), PrimaryChange::DriverRestart);
}

#[test]
fn recovery_after_an_output_error_and_driver_promotion_keeps_secondary_edits() {
    check_primary_change(true, RollbackFault::Read(7), PrimaryChange::DriverRestart);
}

#[test]
fn retry_after_a_connection_error_and_driver_promotion_keeps_secondary_edits() {
    let fault = RollbackFault::ConnectedAfterMode { failed_reads: 0 };
    check_primary_change(false, fault, PrimaryChange::DriverRestart);
}

#[test]
fn recovery_after_a_connection_error_and_driver_promotion_keeps_secondary_edits() {
    let fault = RollbackFault::ConnectedAfterMode { failed_reads: 0 };
    check_primary_change(true, fault, PrimaryChange::DriverRestart);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtensionEvent {
    RenamedBeforeSelection,
    ReusedBeforeSelection,
    ReusedOnRestart,
    SelectedBeforeResize { block_save: bool },
}

#[test]
fn a_renamed_extension_can_be_selected_as_primary_before_retry() {
    check_extension_recovery(ExtensionEvent::RenamedBeforeSelection, false, false, 1080);
}

#[test]
fn a_renamed_extension_can_be_selected_as_primary_before_recovery() {
    check_extension_recovery(ExtensionEvent::RenamedBeforeSelection, true, false, 1080);
}

#[test]
fn a_renamed_extension_after_a_connection_error_can_be_selected_before_retry() {
    check_extension_recovery(ExtensionEvent::RenamedBeforeSelection, false, true, 1080);
}

#[test]
fn a_renamed_extension_after_a_connection_error_can_be_selected_before_recovery() {
    check_extension_recovery(ExtensionEvent::RenamedBeforeSelection, true, true, 1080);
}

#[test]
fn a_renamed_extension_keeps_the_selected_primary_across_mode_recovery() {
    for restart in [false, true] {
        for connection in [false, true] {
            check_extension_recovery(ExtensionEvent::RenamedBeforeSelection, restart, connection, 1440);
        }
    }
}

#[test]
fn retry_detects_a_mode_reset_even_if_windows_reuses_the_source_name() {
    for connection in [false, true] {
        check_extension_recovery(ExtensionEvent::ReusedOnRestart, false, connection, 1440);
    }
}

#[test]
fn recovery_detects_a_mode_reset_even_if_windows_reuses_the_source_name() {
    for connection in [false, true] {
        check_extension_recovery(ExtensionEvent::ReusedOnRestart, true, connection, 1440);
    }
}

#[test]
fn reusing_a_name_with_an_observed_resize_respects_a_later_selection() {
    for restart in [false, true] {
        check_extension_recovery(ExtensionEvent::ReusedBeforeSelection, restart, false, 1440);
    }
}

#[test]
fn a_selected_primary_survives_resize_after_an_output_error_on_retry() {
    check_extension_recovery(ExtensionEvent::SelectedBeforeResize { block_save: false }, false, false, 1440);
}

#[test]
fn a_selected_primary_survives_resize_after_a_connection_error_on_retry() {
    check_extension_recovery(ExtensionEvent::SelectedBeforeResize { block_save: false }, false, true, 1440);
}

#[test]
fn a_selected_primary_survives_resize_after_an_output_error_on_recovery() {
    check_extension_recovery(ExtensionEvent::SelectedBeforeResize { block_save: false }, true, false, 1440);
}

#[test]
fn a_selected_primary_survives_resize_after_a_connection_error_on_recovery() {
    check_extension_recovery(ExtensionEvent::SelectedBeforeResize { block_save: false }, true, true, 1440);
}

#[test]
fn a_selection_checkpoint_is_retried_even_after_the_selected_display_resizes() {
    for restart in [false, true] {
        for connection in [false, true] {
            check_extension_recovery(ExtensionEvent::SelectedBeforeResize { block_save: true }, restart, connection, 1440);
        }
    }
}

#[test]
fn a_legacy_record_cannot_infer_a_restart_from_a_missing_size_or_name() {
    for keep_name in [false, true] {
        let mock = two_monitors();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("virtual_display.json");
        let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
        let mut m = start();
        let mode = DisplayMode::new(2560, 1440, 60);
        assert_eq!(m.request("mac", Some(mode), Instant::now()).state, VirtualDisplayState::Active);
        let mut saved = m.capture_topology(VirtualDisplayLayout::ReplaceOnly).unwrap();
        saved.observe(&m.backend.outputs().unwrap());
        let mut old = serde_json::json!({ "enabled": true, "saved": saved });
        let fields = old["saved"].as_object_mut().unwrap();
        fields.remove("awaiting_observation");
        fields.remove("fallback_extension_size");
        if !keep_name {
            fields.remove("fallback_extension_id");
        }
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        drop(m);
        let record = FileLedger(path.clone()).saved().unwrap().unwrap();
        assert!(!record.awaiting_observation);
        assert_eq!(record.fallback_extension_id.is_some(), keep_name);
        assert!(record.fallback_extension_size.is_none());
        {
            let mut s = mock.state();
            s.next_gdi = 46;
            s.becomes_primary = true;
            s.bounce();
            s.physical[1].y = 240;
        }
        let edited = physical_before(&mock);
        assert!(start().recover().unwrap());
        assert_eq!(mock.state().physical, edited);
        assert!(!mock.state().enabled);
        assert!(!mock.state().went_dark);
        assert!(FileLedger(path).saved().unwrap().is_none());
    }
}

fn check_extension_recovery(event: ExtensionEvent, restart: bool, connection: bool, height: u32) {
    let mock = two_monitors();
    let mut expected = physical_before(&mock);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
    let mut m = start();
    let now = Instant::now();
    let mode = DisplayMode::new(if height == 1440 { 2560 } else { 1920 }, height, 60);
    let active = m.request("mac", Some(mode), now);
    assert_eq!(active.state, VirtualDisplayState::Active);
    {
        let mut s = mock.state();
        s.primary_after_mode = true;
        s.refuses_replace = true;
        s.fail_restore = 2;
        s.fail_database = 1;
    }
    let failed = m.request_in("mac", 0, Some(DisplayMode::new(3840, 2160, 60)), VirtualDisplayLayout::ReplaceOnly, now);
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    {
        let mut s = mock.state();
        s.primary_after_mode = false;
        s.fail_connected_after_mode = connection;
        s.fail_after_restore = (!connection).then_some(7);
    }
    let retry = m.restore_retry.unwrap();
    m.tick(retry);
    assert_eq!(m.current().actual, active.actual);
    assert_eq!(mock.state().physical, expected);
    let checkpoint = FileLedger(path.clone()).saved().unwrap().unwrap();
    assert_eq!(checkpoint.fallback_extension_id.as_deref(), Some("DISPLAY46"));
    let selected = event != ExtensionEvent::ReusedOnRestart;
    let renamed = event == ExtensionEvent::RenamedBeforeSelection;
    let mut interim = retry + Duration::from_secs(2);
    if matches!(event, ExtensionEvent::SelectedBeforeResize { .. }) {
        let mut s = mock.state();
        let ours = s.ours.as_mut().unwrap();
        (ours.width, ours.height) = (1920, 1080);
        interim = retry + Duration::from_secs(1);
    } else {
        let mut s = mock.state();
        s.becomes_primary = !selected;
        if !renamed {
            s.next_gdi = 46;
        }
        s.bounce();
    }
    if selected {
        if event == ExtensionEvent::ReusedBeforeSelection {
            // A failed save must be retried even on a steady source.
            let blocked = path.with_extension("json.tmp");
            std::fs::create_dir(&blocked).unwrap();
            m.tick(interim - Duration::from_secs(1));
            std::fs::remove_dir(blocked).unwrap();
            assert_eq!(FileLedger(path.clone()).saved().unwrap().unwrap(), checkpoint);
        }
        m.tick(interim);
        let current = m.current();
        assert_eq!(current.display_id.as_deref(), Some(if renamed { "DISPLAY57" } else { "DISPLAY46" }));
        let updated = FileLedger(path.clone()).saved().unwrap().unwrap();
        assert_eq!(updated.fallback_extension_id, current.display_id);
        assert_eq!(updated.fallback_extension_size, Some((1920, 1080)));
        assert_eq!(updated.fallback, checkpoint.fallback);
        assert_eq!(current.layout, Some(VirtualDisplayLayout::Extend));
        assert_eq!(mock.state().physical, expected);
        let mut s = mock.state();
        let ours = s.ours.as_mut().unwrap();
        assert!(!ours.primary);
        (ours.primary, ours.x) = (true, 0);
        s.physical[0].primary = false;
        s.physical[0].x = -3840;
        expected = s.physical.clone();
    }
    mock.state().physical[1].y = 240;
    expected[1].y = 240;
    if let ExtensionEvent::SelectedBeforeResize { block_save } = event {
        let blocked = path.with_extension("json.tmp");
        if block_save {
            std::fs::create_dir(&blocked).unwrap();
        }
        m.tick(retry + Duration::from_secs(3));
        let selected = &m.lease.as_ref().unwrap().output;
        assert_eq!(selected.id, "DISPLAY46");
        assert!(selected.primary);
        assert_eq!((selected.width, selected.height), (1920, 1080));
        let at_selection = FileLedger(path.clone()).saved().unwrap().unwrap();
        assert_eq!(at_selection.fallback, checkpoint.fallback);
        if block_save {
            std::fs::remove_dir(blocked).unwrap();
            assert_eq!(at_selection.fallback_extension_size, Some((1920, 1080)));
        } else {
            assert_eq!(at_selection.fallback_extension_id, None);
            assert_eq!(at_selection.fallback_extension_size, None);
        }
        {
            let mut s = mock.state();
            let ours = s.ours.as_mut().unwrap();
            (ours.width, ours.height) = (2560, 1440);
        }
        interim = retry + Duration::from_secs(4);
        m.tick(interim);
        assert_eq!(m.current().actual, active.actual);
        assert!(m.lease.as_ref().unwrap().output.primary);
        let resized = FileLedger(path.clone()).saved().unwrap().unwrap();
        assert_eq!(resized.fallback_extension_id, None);
        assert_eq!(resized.fallback_extension_size, None);
        assert_eq!(resized.fallback, checkpoint.fallback);
    }
    if restart {
        drop(m);
        assert!(start().recover().unwrap());
    } else {
        assert!(m.resume("mac", 1, interim).is_some());
        m.tick(retry + CLEANUP_RETRY);
        assert_eq!(m.current().actual, active.actual);
        assert_eq!(mock.state().physical, expected);
        assert_eq!(mock.state().ours.as_ref().unwrap().primary, selected);
        assert!(FileLedger(path.clone()).saved().unwrap().is_none());
        m.shutdown();
    }
    assert_eq!(mock.state().physical, expected);
    assert!(!mock.state().enabled);
    assert!(!mock.state().went_dark);
    assert!(!FileLedger(path.clone()).enabled().unwrap());
    assert!(FileLedger(path).saved().unwrap().is_none());
}

#[test]
fn a_new_physical_primary_chosen_during_recovery_is_preserved() {
    for restart in [false, true] {
        for fault in [RollbackFault::Read(7), RollbackFault::ConnectedAfterMode { failed_reads: 0 }] {
            check_primary_change(restart, fault, PrimaryChange::UserSelectedSecondary);
        }
    }
}

#[test]
fn selecting_the_same_virtual_source_as_primary_is_not_a_driver_restart() {
    for restart in [false, true] {
        check_primary_change(restart, RollbackFault::Read(7), PrimaryChange::UserSelectedVirtual);
    }
}

#[test]
fn an_extension_restart_does_not_authorize_a_mode_change_after_release() {
    check_primary_change(false, RollbackFault::Read(7), PrimaryChange::RestartAfterRelease);
    let fault = RollbackFault::ConnectedAfterMode { failed_reads: 31 };
    check_primary_change(false, fault, PrimaryChange::RestartAfterRelease);
}

fn check_primary_change(restart: bool, fault: RollbackFault, change: PrimaryChange) {
    check_rollback(restart, 0, Some(fault), false, change);
}

fn check_rollback_edit(restart: bool, fail_readbacks: usize, fault: Option<RollbackFault>, release: bool) {
    check_rollback(restart, fail_readbacks, fault, release, PrimaryChange::DuringMode);
}

fn check_rollback(restart: bool, fail_readbacks: usize, fault: Option<RollbackFault>, release: bool, change: PrimaryChange) {
    let mock = two_monitors();
    let mut expected = physical_before(&mock);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
    let mut m = start();
    let now = Instant::now();
    let active = m.request("mac", Some(DisplayMode::new(2560, 1440, 60)), now);
    assert_eq!(active.state, VirtualDisplayState::Active);
    {
        let mut s = mock.state();
        s.primary_after_mode = true;
        s.refuses_replace = true;
        s.fail_restore = 2;
        s.fail_database = 1;
    }
    let failed = m.request_in("mac", 0, Some(DisplayMode::new(3840, 2160, 60)), VirtualDisplayLayout::ReplaceOnly, now);
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert!(FileLedger(path.clone()).saved().unwrap().is_some());
    // The physical desktop returns before the virtual mode can change.
    if release {
        m.release("mac", now);
    }
    if fail_readbacks > 0 {
        m.ledger = Box::new(RestoreLedger {
            file: FileLedger(path.clone()), fail_readbacks, block_pending: None,
        });
    }
    mock.state().primary_after_mode = change == PrimaryChange::DuringMode;
    match fault {
        Some(RollbackFault::Detached) => mock.state().detach(),
        Some(RollbackFault::Read(n)) => mock.state().fail_after_restore = Some(n),
        Some(RollbackFault::ConnectedAfterMode { failed_reads }) => {
            let mut s = mock.state();
            s.fail_connected_after_mode = true;
            s.fail_reads_before_connection = failed_reads;
        }
        None => {}
    }
    let sets = mock.state().mode_sets.len();
    let retry = m.restore_retry.unwrap();
    m.tick(retry);
    let after_mode = matches!(fault, Some(RollbackFault::Read(6..) | RollbackFault::ConnectedAfterMode { .. }));
    let sets = sets + usize::from(after_mode);
    let restored = physical_before(&mock);
    if after_mode {
        assert_eq!(m.current().actual, active.actual);
        if change == PrimaryChange::DuringMode
            && matches!(fault, Some(RollbackFault::Read(7) | RollbackFault::ConnectedAfterMode { .. }))
        {
            // The virtual display took over before the physical restore.
            assert!(mock.state().ours.as_ref().unwrap().primary);
            assert!(!restored[0].primary);
        } else {
            assert_eq!(restored, expected);
        }
    } else {
        assert_eq!(restored, expected);
        assert_ne!(m.current().actual, active.actual);
    }
    assert_eq!(mock.state().mode_sets.len(), sets);
    let checkpoint = FileLedger(path.clone()).saved().unwrap().unwrap();
    if change != PrimaryChange::DuringMode {
        let mut s = mock.state();
        let ours = s.ours.as_mut().unwrap();
        assert_eq!(ours.height, 1440);
        assert_eq!(checkpoint.fallback_extension_id.as_ref(), Some(&ours.id));
        if change == PrimaryChange::UserSelectedVirtual {
            (ours.primary, ours.x) = (true, 0);
            s.physical[0].primary = false;
            s.physical[0].x = -3840;
            expected = s.physical.clone();
        } else {
            s.becomes_primary = true;
            s.bounce();
            assert!(s.ours.as_ref().unwrap().primary);
            assert_eq!(s.ours.as_ref().unwrap().height, 1080);
            assert!(!s.physical[0].primary);
        }
        if change == PrimaryChange::UserSelectedSecondary {
            let ours = s.ours.as_mut().unwrap();
            (ours.primary, ours.x) = (false, 2560);
            s.physical[1].primary = true;
            s.physical[1].x = 0;
            s.physical[0].y = 240;
            expected = s.physical.clone();
        }
    }
    if change != PrimaryChange::UserSelectedSecondary {
        mock.state().physical[1].y = 240;
        expected[1].y = 240;
    }
    if matches!(change, PrimaryChange::UserSelectedSecondary | PrimaryChange::UserSelectedVirtual) {
        // Interrupt the retry right after it accepts the user's layout.
        // A repeated restore must not reinterpret that decision as stale.
        m.restore_physical(Some(DisplayMode::new(2560, 1440, 60))).unwrap();
        assert_eq!(mock.state().physical, expected);
    }
    if restart {
        drop(m);
        assert!(start().recover().unwrap());
        assert_eq!(mock.state().mode_sets.len(), sets);
    } else {
        let mut resume = retry;
        if change == PrimaryChange::RestartAfterRelease {
            m.release("mac", retry);
            resume += CLEANUP_RETRY;
            m.tick(resume);
            assert_eq!(mock.state().physical, expected);
            assert_eq!(mock.state().mode_sets.len(), sets);
            assert_eq!(mock.state().ours.as_ref().unwrap().height, 1080);
        }
        if release && fail_readbacks > 0 {
            // Clearing a checkpoint while still disconnected must not
            // consume the pending mode or undo the edit.
            resume += CLEANUP_RETRY;
            m.tick(resume);
            assert_eq!(mock.state().mode_sets.len(), sets);
            assert_eq!(mock.state().physical, expected);
        }
        if matches!(fault, Some(RollbackFault::Detached)) {
            mock.state().bounce();
        }
        assert!(m.resume("mac", 1, resume).is_some());
        m.tick(resume + CLEANUP_RETRY);
        assert_eq!(m.current().actual, active.actual);
        assert_eq!(mock.state().physical, expected);
        assert_eq!(mock.state().ours.as_ref().unwrap().primary, change == PrimaryChange::UserSelectedVirtual);
        assert!(mock.state().enabled);
        assert!(FileLedger(path.clone()).saved().unwrap().is_none());
        m.shutdown();
    }
    assert_eq!(mock.state().physical, expected);
    assert!(!mock.state().enabled);
    assert!(!mock.state().went_dark);
    assert!(!FileLedger(path.clone()).enabled().unwrap());
    assert!(FileLedger(path).saved().unwrap().is_none());
    if release {
        assert_eq!(checkpoint.layout, VirtualDisplayLayout::Extend);
        assert_eq!(checkpoint.applied, Some(restored));
        assert!(checkpoint.fallback.is_none());
    } else {
        assert_eq!(checkpoint.fallback, Some(restored));
        assert!(checkpoint.applied.is_none());
    }
}

#[test]
fn refused_replacement_keeps_the_effective_mirror_mode_during_reconciliation() {
    use VirtualDisplayLayout::{Extend, Mirror, ReplaceOnly};
    let effective = DisplayMode::new(2560, 1440, 60);
    let requested = DisplayMode::new(3840, 2160, 60);
    let mock = MockBackend::with(|s| s.main_modes = vec![effective]);
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let now = Instant::now();
    let active = m.request_in("mac", 1, Some(requested), Mirror, now);
    assert_eq!(active.layout, Some(Mirror));
    assert!(active.actual.unwrap().matches(&effective));
    mock.state().refuses_replace = true;
    let failed = m.request_in("mac", 1, Some(requested), ReplaceOnly, now);
    assert_eq!(failed.reason.as_deref(), Some(reason::REPLACE_UNAVAILABLE));
    assert_eq!((failed.layout, failed.actual), (Some(Extend), active.actual));
    assert_eq!(m.current().requested, Some(requested));
    m.tick(now + RESTORE_INTERVAL);
    assert_eq!(m.current().actual, active.actual);
    // Another refusal before reconciliation must not adopt the driver's
    // temporary 1080p mode as the new recovery target.
    mock.state().bounce();
    assert_eq!(mock.state().ours.as_ref().unwrap().height, 1080);
    let again = m.request_in("mac", 1, Some(requested), ReplaceOnly, now + RESTORE_INTERVAL);
    assert_eq!(again.reason.as_deref(), Some(reason::REPLACE_UNAVAILABLE));
    assert_eq!((again.layout, again.actual), (Some(Extend), active.actual));
    m.tick(now + RESTORE_INTERVAL * 2);
    assert_eq!(m.current().actual, active.actual);
    assert_eq!(mock.state().physical, before);
    // A real driver reset must still trigger recovery to the visible mode.
    mock.state().primary_after_mode = true;
    mock.state().bounce();
    m.tick(now + RESTORE_INTERVAL * 3);
    assert_eq!(m.current().actual, active.actual);
    assert_eq!(mock.state().physical, before);
    m.shutdown();
    assert_eq!(mock.state().physical, before);
}

fn cloned_primary() -> MockBackend {
    MockBackend::with(|s| {
        s.physical[0].cloned = true;
        let twin = Output { device_path: monitor().device_path, ..s.physical[0].clone() };
        s.physical.push(twin);
        s.database = s.physical.clone();
    })
}

#[test]
fn extension_recovers_its_mode_beside_a_cloned_physical_primary() {
    for promoted in [false, true] {
        let mock = cloned_primary();
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let mode = DisplayMode::new(2560, 1440, 60);
        let now = Instant::now();
        let active = m.request("mac", Some(mode), now);
        assert_eq!(active.layout, Some(VirtualDisplayLayout::Extend));
        assert!(active.actual.unwrap().matches(&mode));
        mock.state().primary_after_mode = promoted;
        mock.state().bounce();
        assert_eq!(mock.state().ours.as_ref().unwrap().height, 1080);
        m.tick(now);
        assert_eq!(m.current().actual, active.actual);
        assert_eq!(mock.state().physical, before);
        assert!(!mock.state().ours.as_ref().unwrap().primary);
        assert!(!mock.state().ours.as_ref().unwrap().cloned);
        assert_eq!(mock.state().restores.len(), usize::from(promoted));
        m.shutdown();
        assert_eq!(mock.state().physical, before);
    }
}

#[test]
fn a_connection_query_failure_during_extension_recovery_keeps_later_edits() {
    // After 32 failures the status poll sees the first usable layout.
    // After 33 it is the reconnect or startup cleanup that sees it.
    for (restart, failed_reads) in [(false, 0), (true, 0), (false, 32), (false, 33), (true, 33)] {
        let mock = two_monitors();
        let mut expected = physical_before(&mock);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("virtual_display.json");
        let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
        let mut m = start();
        let now = Instant::now();
        let active = m.request("mac", Some(DisplayMode::new(2560, 1440, 60)), now);
        assert_eq!(active.state, VirtualDisplayState::Active);
        {
            let mut s = mock.state();
            s.bounce();
            s.primary_after_mode = true;
            s.fail_connected_after_mode = true;
            s.fail_reads_before_connection = failed_reads;
        }
        m.tick(now);
        if failed_reads == 33 {
            assert!(FileLedger(path.clone()).saved().unwrap().unwrap().awaiting_observation);
            if restart {
                drop(m);
                m = start();
                assert!(m.recover().is_err());
            } else {
                m.release("mac", now);
                assert_eq!(m.resume("mac", 1, now).unwrap().actual, active.actual);
            }
        } else {
            assert_eq!(m.current().actual, active.actual);
        }
        assert!(mock.state().ours.as_ref().unwrap().primary);
        let pending = FileLedger(path.clone()).saved().unwrap().unwrap();
        assert!(!pending.awaiting_observation);
        assert_eq!(pending.fallback, Some(physical_before(&mock)));
        assert!(pending.applied.is_none());

        mock.state().physical[1].y = 240;
        expected[1].y = 240;
        if restart {
            drop(m);
            assert!(start().recover().unwrap());
        } else {
            if failed_reads >= 32 {
                // The connection error is still pending until the next retry.
                m.tick(now + CLEANUP_RETRY);
                assert_eq!(FileLedger(path.clone()).saved().unwrap(), Some(pending));
            }
            m.tick(now + CLEANUP_RETRY * 2);
            assert_eq!(m.current().actual, active.actual);
            assert_eq!(mock.state().physical, expected);
            assert!(FileLedger(path.clone()).saved().unwrap().is_none());
            m.shutdown();
        }
        assert_eq!(mock.state().physical, expected);
        assert!(!mock.state().enabled);
        assert!(!mock.state().went_dark);
        assert!(!FileLedger(path.clone()).enabled().unwrap());
        assert!(FileLedger(path).saved().unwrap().is_none());
    }
}

#[test]
fn a_partial_clone_restore_is_retried_before_forgetting_the_group() {
    for split in [true, false] {
        let mock = cloned_primary();
        let before = physical_before(&mock);
        let ledger = FlakyLedger::default();
        let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
        let now = Instant::now();
        let mode = DisplayMode::new(2560, 1440, 60);
        let active = m.request("mac", Some(mode), now);
        assert_eq!(active.layout, Some(VirtualDisplayLayout::Extend));
        {
            let mut s = mock.state();
            s.bounce();
            s.primary_after_mode = true;
            s.fail_restore = 2;
            // Windows has an older layout for the same pair of monitors.
            if split {
                s.database[0].cloned = false;
                s.database[1].cloned = false;
                s.database[1].primary = false;
                s.database[1].x = 3840;
                s.database[1].id = "DISPLAY2".into();
            } else {
                for o in &mut s.database {
                    (o.width, o.height) = (1920, 1080);
                }
            }
        }
        m.tick(now);
        assert_eq!(m.current().actual, active.actual);
        assert_ne!(mock.state().physical, before);
        assert!(ledger.get().saved.as_ref().unwrap().applied.is_none());
        m.tick(now + CLEANUP_RETRY * 2);
        assert_eq!(mock.state().physical, before);
        assert!(ledger.get().saved.is_none());
        m.shutdown();
        assert_eq!(mock.state().physical, before);
    }
}

#[test]
fn replacement_still_requires_a_unique_physical_primary() {
    let mock = cloned_primary();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let failed = m.request_in("mac", 1, Some(DisplayMode::new(2560, 1440, 60)),
        VirtualDisplayLayout::ReplaceOnly, Instant::now());
    assert_eq!(failed.reason.as_deref(), Some(reason::REPLACE_UNAVAILABLE));
    assert!(mock.state().toggles.is_empty());
    assert_eq!(mock.state().physical, before);
}

#[test]
fn mode_recovery_protects_the_current_layout_and_requires_a_durable_snapshot() {
    for action in ["unchanged", "retry", "shutdown", "restart"] {
        let mock = two_monitors();
        let ledger = FlakyLedger::default();
        let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
        let mode = DisplayMode::new(2560, 1440, 60);
        let now = Instant::now();
        assert_eq!(m.request("mac", Some(mode), now).state, VirtualDisplayState::Active);
        // The visitor moved a secondary after the original request.
        mock.state().physical[1].y = 120;
        let mut current = physical_before(&mock);
        mock.state().primary_after_mode = true;
        mock.state().bounce();
        let sets = mock.state().mode_sets.len();
        ledger.get().unsavable = 1;
        m.tick(now);
        assert_eq!(mock.state().mode_sets.len(), sets);
        assert_eq!(mock.state().physical, current);
        mock.state().fail_restore = 2;
        m.tick(now + RESTORE_INTERVAL);
        assert!(m.current().actual.unwrap().matches(&mode));
        assert_eq!(mock.state().physical[1].y, 0);
        assert_eq!(mock.state().restores, ["record", "record", "database"]);
        assert!(ledger.get().saved.as_ref().is_some_and(|s| s.applied.is_none()));
        if action != "unchanged" {
            mock.state().physical[1].y = 240;
            current[1].y = 240;
        }
        match action {
            "restart" => {
                drop(m);
                let mut restarted = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
                assert!(restarted.recover().unwrap());
            }
            "shutdown" => m.shutdown(),
            _ => {
                m.tick(now + RESTORE_INTERVAL + CLEANUP_RETRY);
                assert_eq!(mock.state().physical, current);
                assert!(ledger.get().saved.is_none());
                m.shutdown();
            }
        }
        assert_eq!(mock.state().physical, current);
        assert!(!mock.state().enabled);
    }
}

#[test]
fn a_rollback_mode_change_is_not_an_edit_to_the_fallback_layout() {
    for edited in [false, true] {
        let mock = two_monitors();
        mock.state().physical[1].y = 120;
        let mut expected = physical_before(&mock);
        let mut m = manager(&mock);
        let now = Instant::now();
        let active = m.request("mac", Some(DisplayMode::new(2560, 1440, 60)), now);
        mock.state().primary_after_mode = true;
        mock.state().refuses_replace = true;
        mock.state().fail_restore = 2;
        let failed = m.request_in("mac", 0, Some(DisplayMode::new(3840, 2160, 60)),
            VirtualDisplayLayout::ReplaceOnly, now);
        assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
        assert_eq!(mock.state().physical[1].y, 0);
        if edited {
            mock.state().physical[1].y = 240;
            expected[1].y = 240;
        }
        m.tick(now + CLEANUP_RETRY * 2);
        assert_eq!(m.current().actual, active.actual);
        assert_eq!(mock.state().physical, expected);
        m.shutdown();
        assert_eq!(mock.state().physical, expected);
    }
}

#[test]
fn an_inexact_database_restore_on_exit_keeps_the_original_secondary_mode_for_retry() {
    let mock = two_monitors();
    mock.state().physical[1].refresh_millihz = 59_951;
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let now = Instant::now();
    let mode = Some(DisplayMode::new(2560, 1440, 60));
    let active = m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, now);
    assert_eq!(active.state, VirtualDisplayState::Active);
    mock.state().fail_restore = 2;
    let failed = m.request("mac", None, now);
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert_eq!(mock.state().physical[1].refresh_millihz, 60_000);
    m.tick(now + CLEANUP_RETRY * 2);
    assert_eq!(mock.state().physical, before);
    assert!(!mock.state().enabled);
}

#[test]
fn failed_ledger_clear_after_unmirroring_keeps_the_negotiated_mode() {
    use VirtualDisplayLayout::{Extend, Mirror, ReplaceOnly};
    let effective = DisplayMode::new(2560, 1440, 60);
    let requested = DisplayMode::new(3840, 2160, 60);
    let mock = MockBackend::with(|s| s.main_modes = vec![effective]);
    let before = physical_before(&mock);
    let ledger = FlakyLedger::default();
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    let now = Instant::now();
    let active = m.request_in("mac", 1, Some(requested), Mirror, now);
    assert_eq!(active.layout, Some(Mirror));
    assert!(active.actual.unwrap().matches(&effective));
    ledger.get().unsavable = 1;
    let failed = m.request_in("mac", 1, Some(requested), ReplaceOnly, now);
    assert_eq!(failed.state, VirtualDisplayState::Failed);
    assert_eq!((failed.layout, failed.actual), (Some(Extend), active.actual));
    m.tick(now + RESTORE_INTERVAL);
    assert_eq!(m.current().actual, active.actual);
    assert_eq!(m.current().requested, Some(requested));
    assert_eq!(mock.state().physical, before);
    // A reset before the outstanding clear finishes must use a fresh
    // snapshot for the new mode change, not the old mirror record.
    mock.state().primary_after_mode = true;
    mock.state().bounce();
    m.tick(now + CLEANUP_RETRY * 2);
    assert_eq!(m.current().actual, active.actual);
    assert_eq!(mock.state().physical, before);
    assert!(ledger.get().saved.is_none());
    m.shutdown();
    assert_eq!(mock.state().physical, before);
}

#[test]
fn interrupted_switch_still_restores_the_primary_when_rollback_needs_a_retry() {
    let mock = two_monitors();
    let before = physical_before(&mock);
    let ledger = FlakyLedger::default();
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    let mode = Some(DisplayMode::new(3840, 2160, 60));
    let now = Instant::now();
    assert_eq!(m.request("mac", mode, now).state, VirtualDisplayState::Active);
    mock.state().on_final_read = Some(move_secondary);
    mock.state().fail_restore = 2;
    mock.state().fail_database = 1;
    let failed = m.request_in("mac", 0, mode, VirtualDisplayLayout::ReplaceOnly, now);
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert!(ledger.get().saved.as_ref().unwrap().applied.is_none());
    m.tick(now + CLEANUP_RETRY);
    assert_eq!(m.current().layout, Some(VirtualDisplayLayout::Extend));
    assert_eq!(mock.state().physical, before);
    assert_eq!(mock.state().toggles, [true]);
    assert!(ledger.get().saved.is_none());
}

#[test]
fn an_accepted_replacement_survives_the_previous_rollback_deadline() {
    use VirtualDisplayLayout::ReplaceOnly;
    let mock = two_monitors();
    let before = physical_before(&mock);
    let ledger = FlakyLedger::default();
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    let mode = Some(DisplayMode::new(3840, 2160, 60));
    let now = Instant::now();
    assert_eq!(m.request("mac", mode, now).state, VirtualDisplayState::Active);
    mock.state().on_final_read = Some(move_secondary);
    mock.state().fail_restore = 2;
    mock.state().fail_database = 1;
    let failed = m.request_in("mac", 0, mode, ReplaceOnly, now);
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    // Windows moved the secondary back. The layout now looks complete,
    // but the previous change still has an unfinished recovery record.
    mock.state().physical[0].x = before[1].x;
    let accepted = m.request_in("mac", 0, mode, ReplaceOnly, now + CLEANUP_RETRY / 2);
    assert_eq!((accepted.state, accepted.layout), (VirtualDisplayState::Active, Some(ReplaceOnly)));
    m.tick(now + CLEANUP_RETRY * 2);
    assert_eq!(m.current().layout, Some(ReplaceOnly));
    assert_eq!(mock.state().physical, before[1..]);
    assert!(ledger.get().saved.as_ref().unwrap().applied.is_some());
    m.shutdown();
    assert_eq!(mock.state().physical, before);
}

#[test]
fn replace_only_rejects_a_primary_that_returns_on_the_final_read() {
    let mock = MockBackend::default();
    let before = physical_before(&mock);
    let ledger = FlakyLedger::default();
    mock.state().on_final_read = Some(return_primary);
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    let s = m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)),
        VirtualDisplayLayout::ReplaceOnly, Instant::now());
    assert!(mock.state().on_final_read.is_none());
    assert_eq!((s.state, s.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::REPLACE_UNAVAILABLE)));
    assert!(m.owner().is_none());
    assert!(!mock.state().enabled);
    assert_eq!(mock.state().physical, before);
}

#[test]
fn replace_only_uses_the_primary_from_before_enable_and_mode_change() {
    for on_enable in [true, false] {
        let mock = MockBackend::with(|s| {
            let main = &mut s.physical[0];
            (main.width, main.height, main.refresh_millihz) = (2560, 1440, 59_951);
            s.becomes_primary = on_enable;
            s.primary_after_mode = !on_enable;
        });
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let layout = VirtualDisplayLayout::ReplaceOnly;
        let s = m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)), layout, Instant::now());
        assert_eq!((s.state, s.layout, s.reason), (VirtualDisplayState::Active, Some(layout), None));
        assert!(mock.state().physical.is_empty());
        assert!(mock.state().ours.as_ref().unwrap().primary);
        m.shutdown();
        assert_eq!(mock.state().physical, before);
    }
}

#[test]
fn promoted_virtual_display_does_not_replace_an_unrelated_secondary() {
    let mock = two_monitors();
    mock.state().becomes_primary = true;
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let layout = VirtualDisplayLayout::ReplaceOnly;
    let s = m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)), layout, Instant::now());
    assert_eq!(s.layout, Some(layout));
    assert_eq!(mock.state().physical, before[1..]);
    m.shutdown();
    assert_eq!(mock.state().physical, before);
}

#[test]
fn replace_only_keeps_the_snapshot_through_a_driver_restart() {
    let mock = owned();
    mock.state().becomes_primary = true;
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let layout = VirtualDisplayLayout::ReplaceOnly;
    let mode = DisplayMode::new(3440, 1440, 100);
    let s = m.request_in("mac", 1, Some(mode), layout, Instant::now());
    assert_eq!(mock.state().toggles, [true, false, true]);
    assert_eq!(s.layout, Some(layout));
    assert!(mock.state().physical.is_empty());
    m.shutdown();
    assert_eq!(mock.state().physical, before);
}

#[test]
fn replace_only_refuses_an_unknown_or_ambiguous_original_primary_before_enabling() {
    for fault in ["missing", "unknown", "duplicate", "multiple"] {
        let mock = two_monitors();
        {
            let mut s = mock.state();
            match fault {
                "missing" => s.physical[0].primary = false,
                "unknown" => s.physical[0].device_path.clear(),
                "duplicate" => s.physical[1].device_path = s.physical[0].device_path.clone(),
                _ => s.physical[1].primary = true,
            }
        }
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let s = m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)),
            VirtualDisplayLayout::ReplaceOnly, Instant::now());
        assert_eq!((s.state, s.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::REPLACE_UNAVAILABLE)));
        assert!(mock.state().toggles.is_empty());
        assert_eq!(mock.state().physical, before);
        assert!(m.owner().is_none());
    }
}

#[test]
fn replace_only_always_detaches_primary_even_when_compatible() {
    let mock = two_monitors();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let mode = DisplayMode::new(1920, 1080, 60);
    let s = m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::ReplaceOnly, Instant::now());
    assert_eq!((s.state, s.layout, s.reason.as_deref()), (VirtualDisplayState::Active, Some(VirtualDisplayLayout::ReplaceOnly), None));
    assert!(s.actual.unwrap().matches(&mode));
    assert_eq!(mock.state().layouts, vec![VirtualDisplayLayout::ReplaceOnly], "never tried mirror");
    assert_eq!(mock.state().physical, vec![before[1].clone()], "secondary stays on");
    let s = m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)), VirtualDisplayLayout::ReplaceOnly, Instant::now());
    assert_eq!(s.layout, Some(VirtualDisplayLayout::ReplaceOnly));
    assert_eq!(mock.state().physical, vec![before[1].clone()]);
    assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off);
    assert_eq!(mock.state().physical, before);
}

#[test]
fn resizing_a_replacement_keeps_a_moved_or_unplugged_secondary() {
    let layout = VirtualDisplayLayout::ReplaceOnly;
    let hd = DisplayMode::new(1920, 1080, 60);
    let uhd = DisplayMode::new(3840, 2160, 60);
    for unplugged in [false, true] {
        let mock = two_monitors();
        let original = physical_before(&mock);
        let ledger = FlakyLedger::default();
        let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
        let now = Instant::now();
        let active = m.request_in("mac", 1, Some(hd), layout, now);
        assert_eq!(active.state, VirtualDisplayState::Active);
        let recovery = ledger.get().saved.clone().unwrap();
        if unplugged {
            mock.state().physical.clear();
        } else {
            mock.state().physical[0].y = 120;
        }
        let current = physical_before(&mock);
        let resized = m.request_in("mac", 1, Some(uhd), layout, now);
        assert_eq!((resized.state, resized.layout, resized.reason), (VirtualDisplayState::Active, Some(layout), None));
        assert!(resized.actual.unwrap().matches(&uhd));
        m.tick(now + RESTORE_INTERVAL);
        assert!(m.current().actual.unwrap().matches(&uhd));
        assert_eq!(m.current().requested, Some(uhd));
        assert_eq!(mock.state().physical, current);
        assert_eq!(mock.state().off, original[..1]);
        assert_eq!(mock.state().layouts, [layout]);
        assert_eq!(ledger.get().saved.as_ref(), Some(&recovery));
        m.shutdown();
        assert!(!mock.state().enabled);
        assert_eq!(mock.state().physical, [original[..1].to_vec(), current].concat());
    }
}

#[test]
fn resizing_a_replacement_still_rejects_a_returning_primary_or_a_new_output() {
    let layout = VirtualDisplayLayout::ReplaceOnly;
    for primary in [true, false] {
        let mock = two_monitors();
        let mut m = manager(&mock);
        let now = Instant::now();
        let hd = DisplayMode::new(1920, 1080, 60);
        let active = m.request_in("mac", 1, Some(hd), layout, now);
        assert_eq!(active.state, VirtualDisplayState::Active);
        let mut returned = mock.state().off[0].clone();
        if !primary {
            returned.device_path = "new".into();
        }
        returned.primary = false;
        returned.x = -3840;
        mock.state().monitor_after_mode = Some(returned);
        let failed = m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)), layout, now);
        assert_eq!((failed.state, failed.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::REPLACE_UNAVAILABLE)));
        assert_eq!(m.current().requested, Some(hd));
    }
}

#[test]
fn every_way_a_visit_ends_puts_the_displays_back_first() {
    let t = Instant::now();
    let mode = DisplayMode::new(1920, 1080, 60);
    for layout in [VirtualDisplayLayout::ReplaceOnly, VirtualDisplayLayout::Replace, VirtualDisplayLayout::Mirror] {
        for how in ["removed", "a minute after leaving", "shutdown", "extend", "crash"] {
            let mock = two_monitors();
            let before = physical_before(&mock);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("virtual_display.json");
            let start = || {
                let mut m = Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
                m.appear_timeout = Duration::ZERO;
                m
            };
            let mut m = start();
            let s = m.request_in("mac", 1, Some(mode), layout, t);
            let expected_layout = if layout == VirtualDisplayLayout::Replace {
                VirtualDisplayLayout::Mirror
            } else {
                layout
            };
            assert_eq!((s.layout, s.reason), (Some(expected_layout), None), "{layout:?}, {how}");
            assert_ne!(mock.state().physical, before);
            match how {
                "removed" => assert_eq!(m.request("mac", None, t).state, VirtualDisplayState::Off),
                "a minute after leaving" => {
                    m.release("mac", t);
                    assert!(m.tick(t + GRACE - Duration::from_secs(1)).is_none());
                    assert_ne!(mock.state().physical, before, "a reconnect finds everything as it was");
                    assert_eq!(m.tick(t + GRACE).unwrap().state, VirtualDisplayState::Off);
                }
                "shutdown" => m.shutdown(),
                "extend" => {
                    let s = m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Extend, t);
                    assert_eq!((s.layout, s.reason), (Some(VirtualDisplayLayout::Extend), None));
                    assert!(s.actual.unwrap().matches(&mode));
                    assert_eq!(FileLedger(path.clone()).saved().unwrap(), None);
                }
                _ => {
                    // The process is gone; the next one reads the record.
                    drop(m);
                    assert!(start().recover().unwrap());
                }
            }
            assert_eq!(mock.state().physical, before, "{layout:?}, {how}");
            assert_eq!(mock.state().enabled, how == "extend", "{layout:?}, {how}");
            assert!(!mock.state().went_dark, "{layout:?}, {how}");
            assert_eq!(FileLedger(path).enabled().unwrap(), how == "extend");
        }
    }
}

#[test]
fn nothing_changes_unless_the_displays_are_recorded() {
    for layout in [VirtualDisplayLayout::Replace, VirtualDisplayLayout::ReplaceOnly, VirtualDisplayLayout::Mirror] {
        let mock = two_monitors();
        let before = physical_before(&mock);
        let ledger = FlakyLedger::default();
        ledger.get().unsavable = 1;
        let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
        m.appear_timeout = Duration::ZERO;
        let s = m.request_in("mac", 1, Some(DisplayMode::new(1920, 1080, 60)), layout, Instant::now());
        if layout == VirtualDisplayLayout::Mirror {
            assert_eq!((s.state, s.layout), (VirtualDisplayState::Active, Some(VirtualDisplayLayout::Extend)), "{s:?}");
            assert!(s.reason.is_some());
        } else {
            // Replace / ReplaceOnly never silently switch to Extend.
            assert_eq!(s.state, VirtualDisplayState::Failed, "{layout:?}: {s:?}");
            assert_eq!(s.reason.as_deref(), Some(reason::REPLACE_UNAVAILABLE));
        }
        assert_eq!(mock.state().physical, before);
        assert!(mock.state().layouts.is_empty() && mock.state().restores.is_empty());
    }
}

#[test]
fn a_change_of_the_resolution_leaves_the_other_displays_off() {
    let mock = two_monitors();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let mode_lo = DisplayMode::new(1920, 1080, 60);
    let s = m.request_in("mac", 1, Some(mode_lo), VirtualDisplayLayout::ReplaceOnly, Instant::now());
    assert_eq!(s.layout, Some(VirtualDisplayLayout::ReplaceOnly));
    let s = m.request_in("mac", 1, Some(DisplayMode::new(3840, 2160, 60)), VirtualDisplayLayout::ReplaceOnly, Instant::now());
    assert_eq!(s.layout, Some(VirtualDisplayLayout::ReplaceOnly));
    assert_eq!(mock.state().layouts.len(), 1);
    assert!(mock.state().restores.is_empty());
    // One the driver does not offer yet restarts the adapter. The monitors
    // are on meanwhile, or nothing would show a picture.
    let mode = DisplayMode::new(3440, 1440, 100);
    let s = replace(&mut m, mode);
    assert_eq!((s.layout, s.reason.as_deref()), (Some(VirtualDisplayLayout::Replace), None), "{s:?}");
    assert!(s.actual.unwrap().matches(&mode));
    assert!(!mock.state().went_dark);
    assert_eq!(mock.state().restores.len(), 1);
    m.shutdown();
    assert_eq!(mock.state().physical, before);
}

#[test]
fn if_the_primary_cannot_be_replaced_it_fails_cleanly_without_extending() {
    for refuses in [true, false] {
        let mock = MockBackend::with(|s| {
            s.refuses_replace = refuses;
            s.ignores_replace = !refuses;
        });
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let mode = DisplayMode::new(2560, 1440, 120);
        let s = replace(&mut m, mode);
        assert_eq!(s.state, VirtualDisplayState::Failed);
        assert_eq!(s.reason.as_deref(), Some(reason::REPLACE_UNAVAILABLE));
        assert_eq!(mock.state().physical, before, "original primary restored, never extended");
        assert!(!mock.state().enabled, "cleaned up after failed initial request");
    }
}

#[test]
fn a_layout_the_user_made_meanwhile_is_kept() {
    let mock = two_monitors();
    let mut m = manager(&mock);
    replace(&mut m, DisplayMode::new(2560, 1440, 120));
    // The user turns the original primary back on in another resolution.
    let theirs = {
        let mut s = mock.state();
        let mut o = s.off.remove(0);
        (o.x, o.width, o.height, o.primary) = (0, 1920, 1080, true);
        s.physical.insert(0, o);
        s.physical.clone()
    };
    let s = m.tick(Instant::now()).expect("changed");
    assert_eq!(s.layout, Some(VirtualDisplayLayout::Extend));
    assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off);
    assert_eq!(mock.state().physical, theirs);
    assert!(mock.state().restores.is_empty());

    // The same while it mirrors.
    let mock = two_monitors();
    let mut m = manager(&mock);
    mirror(&mut m, DisplayMode::new(1920, 1080, 60));
    mock.state().physical[0].scale = 125;
    let theirs = physical_before(&mock);
    m.shutdown();
    assert_eq!(mock.state().physical, theirs);
}

#[test]
fn monitors_that_came_or_went_meanwhile_are_not_forced_into_the_old_layout() {
    // The main one was unplugged: the other comes back, now as the main one.
    let mock = two_monitors();
    let mut m = manager(&mock);
    let mode = DisplayMode::new(2560, 1440, 120);
    replace(&mut m, mode);
    let gone = mock.state().off.remove(0);
    assert!(gone.primary);
    assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off);
    {
        let s = mock.state();
        assert_eq!(s.physical.len(), 1);
        let left = &s.physical[0];
        assert_eq!((left.x, left.y, left.width, left.primary), (0, 0, 2560, true));
        assert!(!s.went_dark);
    }
    // All were unplugged: the virtual display is the only one now.
    let mock = two_monitors();
    let mut m = manager(&mock);
    replace(&mut m, mode);
    mock.state().off.clear();
    mock.state().physical.clear();
    assert!(m.tick(Instant::now()).expect("changed").alone);
    let s = m.request("mac", None, Instant::now());
    assert_eq!(s.reason.as_deref(), Some(reason::ONLY_DISPLAY));
    assert!(mock.state().enabled);
    // Another one was connected instead: Windows knows the layout for it.
    let mock = MockBackend::default();
    let mut m = manager(&mock);
    replace(&mut m, mode);
    mock.state().off = vec![monitor()];
    assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off);
    assert_eq!(mock.state().restores, vec!["database"]);
    assert_eq!(mock.state().physical.len(), 1);
}

#[test]
fn a_moved_secondary_survives_database_fallback_when_rejoining_the_primary() {
    for action in ["retry", "restart", "later edit", "extend"] {
        let mock = two_monitors();
        let mut expected = physical_before(&mock);
        let ledger = FlakyLedger::default();
        let start = || Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
        let mut m = start();
        let now = Instant::now();
        let mode = Some(DisplayMode::new(2560, 1440, 60));
        let active = m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, now);
        assert_eq!(active.state, VirtualDisplayState::Active);
        mock.state().physical[0].y = 120;
        expected[1].y = 120;
        mock.state().fail_restore = 2;
        let failed = m.request("mac", if action == "extend" { mode } else { None }, now);
        assert_eq!(mock.state().restores, ["record", "record", "database"]);
        assert_eq!(mock.state().physical[1].y, 0);
        assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
        let pending = ledger.get().saved.clone().unwrap();
        assert_eq!(pending.displays[1].output.y, 120);
        assert_eq!(pending.fallback.unwrap()[1].y, 0);
        if action == "later edit" {
            mock.state().physical[1].y = 240;
            expected[1].y = 240;
        }
        if action == "restart" {
            drop(m);
            assert!(start().recover().unwrap());
        } else {
            m.tick(now + CLEANUP_RETRY * 2);
        }
        assert_eq!(mock.state().physical, expected);
        assert_eq!(mock.state().enabled, action == "extend");
        assert!(!mock.state().went_dark);
        assert!(ledger.get().saved.is_none());
    }
}

#[test]
fn database_readback_timeout_preserves_later_edits_on_retry_and_restart() {
    for failed_reads in 31..=33 {
        for restart in [false, true] {
            check_database_readback(failed_reads, restart);
        }
    }
}

fn pending_database_cleanup(mock: &MockBackend, m: &mut Manager, failed_reads: usize) -> Vec<Output> {
    // The database does not have the original primary's exact refresh rate.
    // Recovery still has work to do after merging the secondary edit.
    mock.state().physical[0].refresh_millihz = 59_951;
    let expected = physical_before(mock);
    let now = Instant::now();
    let mode = Some(DisplayMode::new(2560, 1440, 60));
    let active = m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, now);
    assert_eq!(active.state, VirtualDisplayState::Active);
    {
        let mut s = mock.state();
        s.fail_restore = 2;
        s.fail_after_database = Some(mock::ReadFailure::Connected);
        s.fail_reads_before_connection = failed_reads;
    }
    let failed = m.request("mac", None, now);
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert_eq!(m.owner(), None);
    let waiting = m.ledger.saved().unwrap().unwrap();
    assert!(waiting.awaiting_observation);
    assert!(waiting.fallback.is_none());
    assert!(waiting.applied.is_none());
    expected
}

fn check_database_readback(failed_reads: usize, restart: bool) {
    let mock = two_monitors();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
    let mut m = start();
    let mut expected = pending_database_cleanup(&mock, &mut m, failed_reads);
    // The database loop uses 30 reads and the pending status uses one.
    // Each failed cleanup retry also polls once to report its status.
    if failed_reads > 31 {
        assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Failed);
    }
    let failed = m.tick(m.cleanup_retry.unwrap()).unwrap();
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert_eq!(mock.state().restores, ["record", "record", "database"]);
    assert!(mock.state().enabled);
    let observed = physical_before(&mock);
    assert_eq!(observed[0].refresh_millihz, 60_000);
    let pending = FileLedger(path.clone()).saved().unwrap().unwrap();
    assert!(!pending.awaiting_observation);
    assert_eq!(pending.fallback, Some(observed));
    assert!(pending.applied.is_none());
    mock.state().physical[1].y = 240;
    expected[1].y = 240;
    if restart {
        drop(m);
        assert!(start().recover().unwrap());
    } else {
        assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Off);
    }
    assert_eq!(mock.state().physical, expected, "failed reads: {failed_reads}, restart: {restart}");
    assert_eq!(mock.state().restores, ["record", "record", "database", "record"]);
    assert!(!mock.state().enabled);
    assert!(!mock.state().went_dark);
    assert!(!FileLedger(path.clone()).enabled().unwrap());
    assert!(FileLedger(path).saved().unwrap().is_none());
}

fn interrupt_cleanup(mock: &MockBackend, m: &mut Manager, layout: VirtualDisplayLayout) {
    // The virtual output appears. The layout query, undo and status
    // poll all fail before the secondary moves.
    mock.state().output_failures = [false, true, true, true].into();
    let mode = Some(DisplayMode::new(2560, 1440, 60));
    let failed = m.request_in("new", 2, mode, layout, Instant::now());
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert_eq!(m.owner(), None);
    assert!(mock.state().output_failures.is_empty());
}

#[test]
fn a_new_request_during_cleanup_keeps_the_first_read_on_retry_and_restart() {
    for layout in [VirtualDisplayLayout::Extend, VirtualDisplayLayout::Mirror] {
        for restart in [false, true] {
            let mock = two_monitors();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("virtual_display.json");
            let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
            let mut m = start();
            let mut expected = pending_database_cleanup(&mock, &mut m, 31);
            interrupt_cleanup(&mock, &mut m, layout);
            mock.state().physical[1].y = 240;
            expected[1].y = 240;
            // The first connection query after the timeout still fails.
            if restart {
                drop(m);
                m = start();
                assert!(m.recover().is_err());
            } else {
                assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Failed);
            }
            assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Off);
            assert_eq!(mock.state().physical, expected, "{layout:?}, restart: {restart}");
            assert!(!mock.state().enabled);
            assert!(!mock.state().went_dark);
            assert!(!FileLedger(path.clone()).enabled().unwrap());
            assert!(FileLedger(path).saved().unwrap().is_none());
        }
    }
}

#[test]
fn a_new_request_retries_saving_the_first_read_without_absorbing_a_later_edit() {
    for layout in [VirtualDisplayLayout::Extend, VirtualDisplayLayout::Mirror] {
        // Fail just the first save, or every save until the next cleanup tick.
        for failures in [1, u32::MAX] {
            let mock = two_monitors();
            let ledger = FlakyLedger::default();
            let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
            let mut expected = pending_database_cleanup(&mock, &mut m, 31);
            let observed = physical_before(&mock);
            ledger.get().unsavable = failures;
            interrupt_cleanup(&mock, &mut m, layout);
            assert!(ledger.get().unsavable < failures);
            assert_eq!(m.saved.as_ref().unwrap().fallback.as_ref(), Some(&observed));
            if failures == 1 {
                assert_eq!(ledger.get().saved.as_ref().unwrap().fallback.as_ref(), Some(&observed));
            } else {
                assert!(ledger.get().saved.as_ref().unwrap().awaiting_observation);
            }

            mock.state().physical[1].y = 240;
            expected[1].y = 240;
            ledger.get().unsavable = 0;
            // The pending connection error lets us inspect the saved observation before cleanup.
            assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Failed);
            let pending = ledger.get().saved.clone().unwrap();
            assert!(!pending.awaiting_observation);
            assert_eq!(pending.fallback, Some(observed));
            assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Off);
            assert_eq!(mock.state().physical, expected);
            assert!(!mock.state().enabled);
            assert!(!mock.state().went_dark);
            assert!(!ledger.get().enabled);
            assert!(ledger.get().saved.is_none());
        }
    }
}

#[test]
fn restart_loses_the_first_observation_if_the_ledger_stays_unwritable_through_shutdown() {
    let mock = two_monitors();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
    let mut m = start();
    let original = pending_database_cleanup(&mock, &mut m, 31);
    let observed = physical_before(&mock);
    // Block atomic writes without making the last successful record unreadable.
    let blocked = path.with_extension("json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert_eq!(m.current().state, VirtualDisplayState::Failed);
    mock.state().physical[1].y = 240;
    let edited = physical_before(&mock);
    m.shutdown();
    assert_eq!(m.saved.as_ref().unwrap().fallback.as_ref(), Some(&observed));
    assert_eq!(mock.state().physical, edited);
    assert!(mock.state().enabled);
    assert!(FileLedger(path.clone()).enabled().unwrap());
    let waiting = FileLedger(path.clone()).saved().unwrap().unwrap();
    assert!(waiting.awaiting_observation);
    assert!(waiting.fallback.is_none());
    drop(m);

    std::fs::remove_dir(blocked).unwrap();
    let mut restarted = start();
    // The first connection query still fails. The new process has only
    // the edited layout as a baseline, so it cannot recognize the move.
    assert!(restarted.recover().is_err());
    let pending = FileLedger(path.clone()).saved().unwrap().unwrap();
    assert!(!pending.awaiting_observation);
    assert_eq!(pending.fallback, Some(edited));
    assert_eq!(restarted.tick(restarted.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Off);
    assert_eq!(mock.state().physical, original);
    assert!(!mock.state().enabled);
    assert!(!mock.state().went_dark);
    assert!(!FileLedger(path.clone()).enabled().unwrap());
    assert!(FileLedger(path).saved().unwrap().is_none());
}

#[test]
fn cleanup_retries_the_first_observation_until_the_ledger_is_writable() {
    let mock = two_monitors();
    let ledger = FlakyLedger::default();
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(ledger.clone()));
    let mut expected = pending_database_cleanup(&mock, &mut m, 31);
    let observed = physical_before(&mock);
    ledger.get().unsavable = u32::MAX;
    ledger.get().unwritable = u32::MAX;
    assert_eq!(m.current().state, VirtualDisplayState::Failed);
    mock.state().physical[1].y = 240;
    expected[1].y = 240;
    for _ in 0..2 {
        assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Failed);
        assert!(ledger.get().saved.as_ref().unwrap().awaiting_observation);
        assert!(mock.state().enabled);
        assert_eq!(mock.state().restores, ["record", "record", "database"]);
    }
    ledger.get().unsavable = 0;
    ledger.get().unwritable = 0;
    // Persistence recovers before the connection query does.
    assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Failed);
    assert_eq!(ledger.get().saved.as_ref().unwrap().fallback.as_ref(), Some(&observed));
    assert_eq!(m.tick(m.cleanup_retry.unwrap()).unwrap().state, VirtualDisplayState::Off);
    assert_eq!(mock.state().physical, expected);
    assert!(!mock.state().enabled);
    assert!(!mock.state().went_dark);
    assert!(!ledger.get().enabled);
    assert!(ledger.get().saved.is_none());
}

#[test]
fn a_refused_database_restore_preserves_later_edits_to_the_secondary() {
    for action in ["retry", "restart", "second failure", "extend"] {
        retry_after_secondary_edit(action, true);
    }
}

#[test]
fn a_later_edit_to_another_monitor_does_not_cancel_the_pending_restore() {
    for action in ["retry", "restart", "second failure", "extend"] {
        retry_after_secondary_edit(action, false);
    }
}

fn retry_after_secondary_edit(action: &str, refuse_database: bool) {
    let mock = two_monitors();
    if !refuse_database {
        let mut s = mock.state();
        s.physical.push(Output {
            device_path: "third".into(), id: "DISPLAY3".into(), primary: false, x: 6400, ..monitor()
        });
        s.database = s.physical.clone();
    }
    let mut expected = physical_before(&mock);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
    let mut m = start();
    let now = Instant::now();
    let mode = Some(DisplayMode::new(2560, 1440, 60));
    let active = m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, now);
    assert_eq!(active.state, VirtualDisplayState::Active);
    {
        let mut s = mock.state();
        s.physical[0].y = 120;
        expected[1].y = 120;
        s.fail_restore = 2;
        s.fail_database = u32::from(refuse_database);
    }
    let failed = m.request("mac", if action == "extend" { mode } else { None }, now);
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert_eq!(mock.state().restores, ["record", "record", "database"]);
    let after = physical_before(&mock);
    assert_eq!(after[0].primary, !refuse_database);
    let secondary = after.iter().find(|o| o.device_path == expected[1].device_path).unwrap();
    assert_eq!(secondary.y, if refuse_database { 120 } else { 0 });
    let pending = FileLedger(path.clone()).saved().unwrap().unwrap();
    mock.state().physical.last_mut().unwrap().y = 240;
    expected.last_mut().unwrap().y = 240;
    if action == "second failure" {
        mock.state().fail_restore = 2;
        m.tick(now + CLEANUP_RETRY * 2);
        let target = FileLedger(path.clone()).saved().unwrap().unwrap().displays;
        assert!(target.iter().map(|d| &d.output).eq(&expected));
    }
    if matches!(action, "restart" | "second failure") {
        drop(m);
        assert!(start().recover().unwrap());
    } else {
        m.tick(now + CLEANUP_RETRY * 2);
        assert_eq!(mock.state().physical, expected, "{action}");
        assert_eq!(mock.state().enabled, action == "extend");
        if action == "extend" {
            // A repeated request after automatic recovery has no old snapshot.
            mock.state().primary_after_mode = true;
            let mode = DisplayMode::new(3840, 2160, 60);
            let extended = m.request("mac", Some(mode), now + CLEANUP_RETRY * 3);
            assert_eq!(extended.state, VirtualDisplayState::Active);
            assert!(extended.actual.unwrap().matches(&mode));
            assert_eq!(mock.state().physical, expected);
        }
        m.shutdown();
    }
    assert_eq!(mock.state().physical, expected, "{action}");
    assert_eq!(pending.fallback, Some(after));
    assert!(!mock.state().enabled);
    assert!(!mock.state().went_dark);
    assert!(FileLedger(path).saved().unwrap().is_none());
}

#[test]
fn switching_to_extend_keeps_the_physical_primary_after_setting_the_mode() {
    let mock = two_monitors();
    let mut expected = physical_before(&mock);
    let mut m = manager(&mock);
    let now = Instant::now();
    let active = m.request_in("mac", 1, Some(DisplayMode::new(2560, 1440, 60)),
        VirtualDisplayLayout::ReplaceOnly, now);
    assert_eq!(active.state, VirtualDisplayState::Active);
    mock.state().physical[0].y = 120;
    expected[1].y = 120;
    mock.state().primary_after_mode = true;
    let mode = DisplayMode::new(3840, 2160, 60);
    let extended = m.request("mac", Some(mode), now);
    assert_eq!(extended.state, VirtualDisplayState::Active);
    assert_eq!(extended.layout, Some(VirtualDisplayLayout::Extend));
    assert!(extended.actual.unwrap().matches(&mode));
    assert_eq!(mock.state().physical, expected);
    m.shutdown();
    assert_eq!(mock.state().physical, expected);
}

#[test]
fn a_new_monitor_does_not_erase_an_edit_when_database_restore_is_refused() {
    for extend in [false, true] {
        for restart in [false, true] {
            let mock = two_monitors();
            let mut expected = physical_before(&mock);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("virtual_display.json");
            let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
            let mut m = start();
            let now = Instant::now();
            let mode = Some(DisplayMode::new(2560, 1440, 60));
            let active = m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, now);
            assert_eq!(active.state, VirtualDisplayState::Active);
            let third = Output {
                device_path: "third".into(), id: "DISPLAY3".into(), primary: false, x: 6400, ..monitor()
            };
            {
                let mut s = mock.state();
                s.physical[0].y = 120;
                s.physical.push(third.clone());
                s.fail_restore = 2;
                s.fail_database = 1;
            }
            expected[1].y = 120;
            expected.push(third);
            let failed = m.request("mac", if extend { mode } else { None }, now);
            assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
            let pending = FileLedger(path.clone()).saved().unwrap().unwrap();
            if restart {
                drop(m);
                assert!(start().recover().unwrap());
            } else {
                m.tick(now + CLEANUP_RETRY * 2);
                assert_eq!(mock.state().enabled, extend);
                assert_eq!(mock.state().physical, expected);
                m.shutdown();
            }
            assert_eq!(mock.state().physical, expected);
            assert_eq!(pending.displays[1].output, expected[1]);
            assert!(!mock.state().enabled);
            assert!(!mock.state().went_dark);
            assert!(FileLedger(path).saved().unwrap().is_none());
        }
    }
}

/// Inject faults at the pending write or the first readback with a primary.
struct RestoreLedger {
    file: FileLedger,
    fail_readbacks: usize,
    block_pending: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}

impl Ledger for RestoreLedger {
    fn enabled(&mut self) -> io::Result<bool> {
        self.file.enabled()
    }

    fn record(&mut self, enabled: bool) -> io::Result<()> {
        self.file.record(enabled)
    }

    fn saved(&mut self) -> io::Result<Option<Saved>> {
        self.file.saved()
    }

    fn save(&mut self, saved: Option<&Saved>) -> io::Result<()> {
        let readback = saved.and_then(|s| match s.layout {
            VirtualDisplayLayout::Extend if s.applied.is_some() => s.applied.as_ref(),
            _ => s.fallback.as_ref(),
        });
        if self.fail_readbacks > 0 && readback.is_some_and(|all| all.iter().any(|o| o.primary)) {
            self.fail_readbacks -= 1;
            return Err(io::Error::other("cannot store the new readback"));
        }
        self.file.save(saved)?;
        if saved.is_some_and(|s| s.applied.is_none() && s.fallback.is_none()) {
            if let Some((entered, resume)) = self.block_pending.take() {
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
        Ok(())
    }
}

#[test]
fn cancelling_a_retry_during_invalidation_preserves_the_last_observation() {
    for restart in [false, true] {
        let mock = two_monitors();
        let mut expected = physical_before(&mock);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("virtual_display.json");
        let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
        let mut m = start();
        let now = Instant::now();
        let mode = Some(DisplayMode::new(2560, 1440, 60));
        let active = m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, now);
        assert_eq!(active.state, VirtualDisplayState::Active);
        mock.state().physical[0].y = 120;
        mock.state().fail_restore = 2;
        mock.state().fail_database = 1;
        let failed = m.request("mac", mode, now);
        assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
        let observed = physical_before(&mock);
        let grant = DisplayGrant::default();
        grant.set(true);
        m.request = Some(RequestState { control: grant.control.clone(), epoch: grant.epoch.clone(), at: 0 });
        let (entered, writing) = std::sync::mpsc::channel();
        let (resume, blocked) = std::sync::mpsc::channel();
        m.ledger = Box::new(RestoreLedger {
            file: FileLedger(path.clone()), fail_readbacks: 0, block_pending: Some((entered, blocked)),
        });
        std::thread::scope(|scope| {
            let retry = scope.spawn(|| m.request("mac", mode, now));
            writing.recv_timeout(Duration::from_secs(5)).unwrap();
            grant.set(false);
            resume.send(()).unwrap();
            assert_eq!(retry.join().unwrap().state, VirtualDisplayState::Failed);
        });
        m.request = None;
        assert_eq!(mock.state().restores, ["record", "record", "database"]);
        assert_eq!(physical_before(&mock), observed);
        let pending = FileLedger(path.clone()).saved().unwrap().unwrap();
        mock.state().physical[0].y = 240;
        expected[1].y = 240;
        if restart {
            drop(m);
            assert!(start().recover().unwrap());
        } else {
            m.tick(now + CLEANUP_RETRY * 2);
            assert_eq!(physical_before(&mock), expected);
            assert!(FileLedger(path.clone()).saved().unwrap().is_none());
            m.shutdown();
        }
        assert_eq!(physical_before(&mock), expected);
        assert_eq!(pending.fallback, Some(observed));
        assert!(!mock.state().enabled);
        assert!(FileLedger(path).saved().unwrap().is_none());
    }
}

#[test]
fn a_transient_read_failure_after_a_complete_restore_does_not_replay_it() {
    for restart in [false, true] {
        let mock = two_monitors();
        let mut expected = physical_before(&mock);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("virtual_display.json");
        let start = || Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
        let mut m = start();
        let now = Instant::now();
        let mode = Some(DisplayMode::new(2560, 1440, 60));
        assert_eq!(m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, now).state, VirtualDisplayState::Active);
        mock.state().fail_restore = 2;
        mock.state().fail_after_database = Some(mock::ReadFailure::Outputs);
        let removed = m.request("mac", None, now);
        assert_eq!(physical_before(&mock), expected);
        mock.state().physical[1].y = 240;
        expected[1].y = 240;
        if restart {
            drop(m);
            start().recover().unwrap();
        } else {
            m.tick(now + CLEANUP_RETRY * 2);
        }
        assert_eq!(physical_before(&mock), expected);
        assert_eq!(removed.state, VirtualDisplayState::Off);
        assert!(!mock.state().enabled);
        assert!(FileLedger(path).saved().unwrap().is_none());
    }
}

#[test]
fn unavailable_output_readback_does_not_reuse_the_previous_fallback() {
    retry_with_missing_baseline(Some(mock::ReadFailure::Outputs), false);
}

#[test]
fn unavailable_connection_readback_does_not_reuse_the_previous_fallback() {
    retry_with_missing_baseline(Some(mock::ReadFailure::Connected), false);
}

#[test]
fn a_failed_fallback_write_cannot_revive_the_old_baseline_after_a_crash() {
    retry_with_missing_baseline(None, false);
}

#[test]
fn a_failed_connection_query_preserves_a_later_edit_to_a_third_monitor() {
    retry_with_missing_baseline(Some(mock::ReadFailure::Connected), true);
}

#[test]
fn a_transient_fallback_write_failure_preserves_a_later_edit_across_restart() {
    retry_with_missing_baseline(None, true);
}

fn retry_with_missing_baseline(read: Option<mock::ReadFailure>, edit_third: bool) {
    for restart in [true, false] {
        let mock = two_monitors();
        if edit_third {
            let mut s = mock.state();
            s.physical.push(Output {
                device_path: "third".into(), id: "DISPLAY3".into(), primary: false, x: 6400, ..monitor()
            });
            s.database = s.physical.clone();
        }
        let mut expected = physical_before(&mock);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("virtual_display.json");
        let ledger = FileLedger(path.clone());
        let ledger: Box<dyn Ledger> = if read.is_some() { Box::new(ledger) } else {
            let fail_readbacks = if edit_third { 1 } else { usize::MAX };
            Box::new(RestoreLedger { file: ledger, fail_readbacks, block_pending: None })
        };
        let mut m = Manager::new(Box::new(mock.clone()), ledger);
        let now = Instant::now();
        let mode = Some(DisplayMode::new(2560, 1440, 60));
        let active = m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, now);
        assert_eq!(active.state, VirtualDisplayState::Active);
        {
            let mut s = mock.state();
            s.physical[0].y = 120;
            s.fail_restore = 4;
            s.fail_database = 1;
            s.fail_after_database = read;
        }
        expected[1].y = 120;
        let first = m.request("mac", None, now);
        assert_eq!(first.reason.as_deref(), Some(reason::RESTORE_FAILED));
        let first = FileLedger(path.clone()).saved().unwrap().unwrap();
        assert_eq!(first.fallback.as_deref(), Some(&expected[1..]));
        if !restart {
            // If invalidating the baseline fails, no display may change yet.
            let blocked = path.with_extension("json.tmp");
            std::fs::create_dir(&blocked).unwrap();
            let retry = m.tick(m.cleanup_retry.unwrap()).expect("retry");
            std::fs::remove_dir(blocked).unwrap();
            assert_eq!(retry.reason.as_deref(), Some(reason::RESTORE_FAILED));
            assert_eq!(mock.state().restores, ["record", "record", "database"]);
            assert_eq!(FileLedger(path.clone()).saved().unwrap(), Some(first));
        }
        m.tick(now + CLEANUP_RETRY * 2);
        assert_eq!(mock.state().physical[1].y, 0);
        assert!(mock.state().physical[0].primary);
        let pending = FileLedger(path.clone()).saved().unwrap().unwrap();
        let observed = physical_before(&mock);
        if edit_third {
            mock.state().physical[2].y = 240;
            expected[2].y = 240;
        }
        if restart {
            drop(m);
            let mut fresh = Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
            assert!(fresh.recover().unwrap());
        } else {
            m.tick(now + CLEANUP_RETRY * 4);
        }
        assert_eq!(mock.state().physical, expected);
        assert!(pending.applied.is_none());
        if read.is_some() || edit_third {
            assert_eq!(pending.fallback, Some(observed));
        } else {
            // A persistent write failure can only leave the pending target.
            assert!(pending.fallback.is_none());
        }
        assert!(!mock.state().enabled);
        assert!(!mock.state().went_dark);
        assert!(FileLedger(path).saved().unwrap().is_none());
    }
}

#[test]
fn resizing_an_existing_extension_keeps_the_physical_primary() {
    let mock = two_monitors();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(FileLedger(path.clone())));
    let now = Instant::now();
    let active = m.request("mac", Some(DisplayMode::new(2560, 1440, 60)), now);
    assert_eq!(active.state, VirtualDisplayState::Active);
    mock.state().physical[1].y = 120;
    let expected = physical_before(&mock);
    mock.state().primary_after_mode = true;
    let mode = DisplayMode::new(3840, 2160, 60);
    let resized = m.request("mac", Some(mode), now);
    assert_eq!(resized.state, VirtualDisplayState::Active);
    assert!(resized.actual.unwrap().matches(&mode));
    assert_eq!(mock.state().physical, expected);
    m.shutdown();
    assert_eq!(mock.state().physical, expected);
    assert!(FileLedger(path).saved().unwrap().is_none());
}

#[test]
fn adding_a_monitor_during_replacement_does_not_block_adapter_shutdown() {
    for (refusals, moved_during_visit) in [(0, false), (2, false), (0, true), (2, true)] {
        let mock = two_monitors();
        if !moved_during_visit {
            mock.state().physical[1].y = 120;
        }
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let mode = Some(DisplayMode::new(2560, 1440, 60));
        let active = m.request_in("mac", 1, mode, VirtualDisplayLayout::ReplaceOnly, Instant::now());
        assert_eq!(active.state, VirtualDisplayState::Active);
        let third = Output {
            device_path: "new".into(), id: "DISPLAY3".into(), primary: false, x: 6400, ..monitor()
        };
        if moved_during_visit {
            mock.state().physical[0].y = 120;
        }
        mock.state().physical.push(third.clone());
        mock.state().fail_restore = refusals;
        m.shutdown();
        assert!(!mock.state().enabled);
        assert!(!mock.state().went_dark);
        assert!(mock.state().physical.contains(&before[0]));
        assert!(mock.state().physical.contains(&third));
        let mut expected = before[1].clone();
        expected.y = 120;
        if refusals == 2 {
            assert_eq!(mock.state().restores, ["record", "record", "database"]);
            expected.y = 0;
        }
        assert!(mock.state().physical.contains(&expected));
    }
}

#[test]
fn if_the_recorded_layout_is_refused_the_one_saved_in_windows_is_used() {
    let mock = two_monitors();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    replace(&mut m, DisplayMode::new(2560, 1440, 120));
    mock.state().fail_restore = 9;
    assert_eq!(m.request("mac", None, Instant::now()).state, VirtualDisplayState::Off);
    assert_eq!(mock.state().restores, vec!["record", "record", "database"]);
    assert_eq!(mock.state().physical, before);
    assert!(!mock.state().went_dark);
}

#[test]
fn if_nothing_brings_the_displays_back_the_virtual_display_stays_and_it_is_tried_again() {
    let mode = DisplayMode::new(2560, 1440, 120);
    for how in ["remove", "leave", "extend"] {
        let mock = two_monitors();
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let t = Instant::now();
        let shown = replace(&mut m, mode).display_id;
        {
            let mut s = mock.state();
            (s.fail_restore, s.fail_database) = (2, 1);
        }
        let s = match how {
            "remove" => m.request("mac", None, t),
            "leave" => {
                m.release("mac", t);
                m.tick(t + GRACE).expect("a status")
            }
            _ => m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Extend, t),
        };
        assert_eq!((s.state, s.reason.as_deref()), (VirtualDisplayState::Failed, Some(reason::RESTORE_FAILED)), "{how}");
        assert_eq!(s.display_id, shown, "{how}: there is a picture, and it can be removed again");
        assert!(mock.state().enabled && !mock.state().went_dark, "{how}");
        // Windows accepts it later.
        if how == "extend" {
            let s = m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Extend, t);
            assert_eq!((s.state, s.layout), (VirtualDisplayState::Active, Some(VirtualDisplayLayout::Extend)));
        } else {
            let s = m.tick(Instant::now() + GRACE + CLEANUP_RETRY).expect("tried again");
            assert_eq!(s.state, VirtualDisplayState::Off, "{how}");
        }
        assert_eq!(mock.state().physical, before, "{how}");
        assert!(!mock.state().went_dark, "{how}");
    }
}

#[test]
fn a_retry_during_restore_failure_identifies_the_requested_mode() {
    let mock = two_monitors();
    let mut m = manager(&mock);
    let mode = DisplayMode::new(2560, 1440, 120);
    let shown = replace(&mut m, mode).display_id;
    assert!(shown.is_some());
    mock.state().fail_restore = 20;
    mock.state().fail_database = 10;
    let failed = m.request("mac", None, Instant::now());
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert_eq!(failed.requested, None);
    let retry = DisplayMode::new(1920, 1080, 60);
    let failed = m.request("mac", Some(retry), Instant::now());
    assert_eq!(failed.reason.as_deref(), Some(reason::RESTORE_FAILED));
    assert_eq!(failed.display_id, shown);
    assert_eq!(failed.requested, Some(retry));
}

#[test]
fn what_a_failed_change_left_behind_is_put_back_by_itself_during_the_visit() {
    // Windows shrinks both displays and then refuses to undo it.
    let mock = MockBackend::with(|s| {
        s.mirror_shrinks = true;
        (s.fail_restore, s.fail_database) = (2, 1);
    });
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let s = mirror(&mut m, DisplayMode::new(1920, 1080, 60));
    assert_eq!((s.state, s.reason.as_deref()), (VirtualDisplayState::Active, Some(reason::RESTORE_FAILED)), "{s:?}");
    assert_ne!(mock.state().physical, before);
    let s = m.tick(Instant::now() + CLEANUP_RETRY).expect("changed");
    assert_eq!((s.reason, s.layout), (None, Some(VirtualDisplayLayout::Extend)));
    assert_eq!(mock.state().physical, before);
}

#[test]
fn the_end_of_a_change_is_planned_from_what_is_there_now() {
    let main = State::default().physical.remove(0);
    let second = Output { x: 3840, primary: false, ..monitor() };
    let display = |o: &Output| SavedDisplay { output: o.clone(), native: serde_json::Value::Null };
    let paths = |all: &[&Output]| all.iter().map(|o| o.device_path.clone()).collect::<Vec<_>>();
    let mut saved = Saved {
        layout: VirtualDisplayLayout::Replace,
        displays: vec![display(&main), display(&second)],
        applied: None,
        fallback: None,
        awaiting_observation: false,
        fallback_extension_id: None,
        fallback_extension_size: None,
    };
    let both = paths(&[&main, &second]);
    // Cut off before anything changed, and in the middle of the change.
    assert_eq!(saved.plan(&[main.clone(), second.clone()], &both), Restore::Leave);
    assert_eq!(saved.plan(&[], &both), Restore::Put(saved.displays.clone()));
    let half = Output { width: 1280, height: 720, ..main.clone() };
    assert_eq!(saved.plan(&[half, second.clone()], &both), Restore::Put(saved.displays.clone()));
    // Done, and nobody touched it.
    saved.applied = Some(Vec::new());
    assert_eq!(saved.plan(&[], &both), Restore::Put(saved.displays.clone()));
    // Someone turned one on.
    assert_eq!(saved.plan(std::slice::from_ref(&second), &both), Restore::Leave);
    // One of them is gone.
    let Restore::Put(left) = saved.plan(&[], &paths(&[&second])) else { panic!("put") };
    assert_eq!((left.len(), left[0].output.x, left[0].output.primary), (1, 0, true));
    // Nothing to put back on, and a monitor nobody recorded.
    assert_eq!(saved.plan(&[], &[]), Restore::Leave);
    let new = Output { device_path: "new".into(), ..main.clone() };
    assert_eq!(saved.plan(std::slice::from_ref(&new), &paths(&[&new])), Restore::TopologyChanged);
    assert_eq!(saved.plan(&[], &paths(&[&new])), Restore::TopologyChanged);
}

#[test]
fn a_record_from_before_layouts_were_saved_is_still_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("virtual_display.json");
    std::fs::write(&path, br#"{"enabled":true}"#).unwrap();
    let mut ledger = FileLedger(path);
    assert!(ledger.enabled().unwrap());
    assert_eq!(ledger.saved().unwrap(), None);
}

#[test]
fn mirroring_gives_the_main_display_the_chosen_resolution_for_the_visit() {
    let mock = two_monitors();
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let mode = DisplayMode::new(2560, 1440, 120);
    let s = mirror(&mut m, mode);
    assert_eq!((s.state, s.layout, s.reason.as_deref()), (VirtualDisplayState::Active, Some(VirtualDisplayLayout::Mirror), None));
    assert_eq!((s.requested, s.display_id.as_deref()), (Some(mode), Some("DISPLAY5")));
    assert_eq!((s.actual.unwrap().width, s.actual.unwrap().height), (2560, 1440));
    {
        let s = mock.state();
        assert_eq!((s.physical[0].width, s.physical[0].height), (2560, 1440));
        assert_eq!(s.physical[1], before[1], "only the main display takes part");
    }
    // The display has no mode of its own to restore.
    let sets = mock.state().mode_sets.len();
    for secs in [1, 4, 7] {
        m.tick(Instant::now() + Duration::from_secs(secs));
    }
    assert_eq!(mock.state().mode_sets.len(), sets);
    // Another size while mirroring, starting again from the original.
    let s = mirror(&mut m, DisplayMode::new(1920, 1080, 60));
    assert_eq!((s.layout, s.actual.unwrap().width), (Some(VirtualDisplayLayout::Mirror), 1920));
    let s = m.request_in("mac", 1, Some(mode), VirtualDisplayLayout::Extend, Instant::now());
    assert_eq!(s.layout, Some(VirtualDisplayLayout::Extend));
    assert!(s.actual.unwrap().matches(&mode));
    assert_ne!(s.display_id.as_deref(), Some("DISPLAY5"));
    assert_eq!(mock.state().physical, before);
    assert_eq!(mock.state().toggles, vec![true], "one display all along");
}

#[test]
fn mirroring_at_the_present_size_changes_no_mode_of_the_main_display() {
    let mock = MockBackend::default();
    mock.state().physical[0].refresh_millihz = 59_940;
    let before = physical_before(&mock);
    let mut m = manager(&mock);
    let s = mirror(&mut m, DisplayMode::new(3840, 2160, 120));
    assert_eq!((s.layout, s.reason), (Some(VirtualDisplayLayout::Mirror), None));
    assert_eq!(mock.state().physical, before);
}

#[test]
fn mirroring_uses_the_closest_mode_that_both_displays_support() {
    for (owned_config, main_modes, wanted, expected) in [
        // The monitor has no 21:9 mode.
        (true, vec![(3840, 2160, 60), (2560, 1440, 60)], (3440, 1440), Some((2560, 1440))),
        // Its closest one is added to DeskPane's own configuration.
        (true, vec![(3440, 1440, 100), (1280, 720, 60)], (3440, 1440), Some((3440, 1440))),
        // Another program's configuration is never changed.
        (false, vec![(3440, 1440, 100), (2560, 1440, 60)], (3440, 1440), Some((2560, 1440))),
        (false, vec![(3440, 1440, 100)], (1920, 1080), None),
    ] {
        let mock = MockBackend::with(|s| {
            s.owned_config = owned_config;
            s.main_modes = main_modes.into_iter().map(|(w, h, hz)| DisplayMode::new(w, h, hz)).collect();
        });
        let before = physical_before(&mock);
        let mut m = manager(&mock);
        let s = mirror(&mut m, DisplayMode::new(wanted.0, wanted.1, 60));
        assert_eq!(s.state, VirtualDisplayState::Active, "{s:?}");
        match expected {
            Some(size) => {
                assert_eq!((s.layout, s.reason), (Some(VirtualDisplayLayout::Mirror), None));
                assert_eq!(s.actual.map(|a| (a.width, a.height)), Some(size), "the real mode is reported");
            }
            None => {
                assert_eq!(s.layout, Some(VirtualDisplayLayout::Extend));
                assert_eq!(s.reason.as_deref(), Some(reason::MIRROR_UNAVAILABLE));
            }
        }
        m.shutdown();
        assert_eq!(mock.state().physical, before);
    }
}

#[test]
fn a_mirror_windows_refuses_or_does_differently_is_undone_and_extends() {
    for fault in ["refused", "shrinks", "scales"] {
        let mock = MockBackend::with(|s| match fault {
            "refused" => s.refuses_mirror = true,
            "shrinks" => s.mirror_shrinks = true,
            _ => {
                s.mirror_scales_others = true;
                s.physical.push(Output { x: 3840, primary: false, ..monitor() });
            }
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
        s.main_modes = vec![DisplayMode::new(3440, 1440, 60)];
        s.never_appears = true;
    }
    let s = mirror(&mut m, DisplayMode::new(1920, 1080, 60));
    assert_eq!((s.state, s.display_id), (VirtualDisplayState::Failed, None));
    assert!(!mock.state().enabled);
    assert_eq!(m.owner(), None);
}

#[test]
fn without_another_display_it_is_used_on_its_own() {
    for layout in [VirtualDisplayLayout::Replace, VirtualDisplayLayout::Mirror] {
        let mock = headless();
        let mut m = manager(&mock);
        let mode = DisplayMode::new(2560, 1440, 120);
        let s = m.request_in("mac", 1, Some(mode), layout, Instant::now());
        assert_eq!(s.state, VirtualDisplayState::Active, "{s:?}");
        assert!(s.alone);
        assert_eq!((s.layout, s.reason.as_deref()), (Some(VirtualDisplayLayout::Extend), None));
        assert!(s.actual.unwrap().matches(&mode));
        assert!(mock.state().layouts.is_empty(), "nothing to replace or mirror, nothing asked of Windows");
        assert!(mock.state().ours.as_ref().unwrap().primary);
    }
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
    let mut next = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger(true, None)));
    assert!(next.recover().unwrap());
    assert!(!mock.state().enabled);
    assert_eq!(next.current().state, VirtualDisplayState::Off);
}

fn tell(m: &mut Manager) -> Option<VirtualDisplayStatus> {
    m.without_display("mac").unwrap()
}

#[test]
fn no_display_means_no_monitor_of_any_kind() {
    // Windows' placeholder output is no display, and neither is nothing.
    let mock = headless();
    let mut m = manager(&mock);
    let s = tell(&mut m).expect("no display");
    assert!(s.state == VirtualDisplayState::Off && s.alone, "{s:?}");
    mock.state().physical.clear();
    assert!(tell(&mut m).is_some());

    // A monitor, on or only connected, and a display of another program are.
    connect(&mock, false);
    assert_eq!(tell(&mut m), None);
    let monitor = mock.state().physical.pop().unwrap();
    mock.state().off.push(monitor);
    assert_eq!(tell(&mut m), None);
    mock.state().off.clear();
    mock.state().physical.push(Output {
        device_path: r"\\?\DISPLAY#GVD0000#1&2a3b4c5d&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".into(),
        ..monitor_of_another_program()
    });
    assert_eq!(tell(&mut m), None);
    assert!(mock.state().toggles.is_empty(), "looking changes nothing");
}

fn monitor_of_another_program() -> Output {
    Output { id: "DISPLAY70".into(), ..monitor() }
}

#[test]
fn a_host_without_display_and_driver_says_both() {
    let mock = headless();
    mock.state().adapter = Adapter::Missing;
    let s = tell(&mut manager(&mock)).unwrap();
    assert!(s.state == VirtualDisplayState::Unavailable && s.alone);
    assert_eq!(s.reason.as_deref(), Some(reason::DRIVER_MISSING));
}

#[test]
fn the_display_of_a_visitor_who_left_does_not_count_for_the_next_one() {
    let mock = headless();
    let mut m = manager(&mock);
    let (mode, now) = (DisplayMode::new(1920, 1080, 60), Instant::now());
    m.request("mac", Some(mode), now);
    assert_eq!(tell(&mut m), None, "it is there for the one who has it");
    m.release("mac", now);
    assert_eq!(tell(&mut m), None, "a reconnect finds it again");
    let s = m.without_display("pc").unwrap().expect("it goes soon");
    assert!(s.state == VirtualDisplayState::Off && s.alone);
    // The next visitor takes it over instead of losing it a minute later.
    assert_eq!(m.request("pc", Some(mode), now).state, VirtualDisplayState::Active);
    assert_eq!(m.tick(now + GRACE * 2), None);
    assert_eq!(mock.state().toggles, [true]);
}

fn watched(mock: &MockBackend, settle: Duration) -> Arc<VirtualDisplays> {
    let mut m = manager(mock);
    m.settle = settle;
    VirtualDisplays::new(m)
}

#[tokio::test]
async fn a_sleeping_monitor_is_woken_up_and_is_a_display() {
    // Asleep it looks unplugged, with no display path at all.
    let mock = headless();
    let vd = watched(&mock, Duration::from_secs(5));
    let woken = std::sync::atomic::AtomicUsize::new(0);
    let wake = || {
        woken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        connect(&mock, false);
    };
    assert_eq!(vd.without_display("mac".into(), wake).await, None);
    assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn no_display_is_only_reported_once_it_stays_that_way() {
    let mock = headless();
    let vd = watched(&mock, Duration::from_millis(700));
    let began = Instant::now();
    assert!(vd.without_display("mac".into(), || {}).await.unwrap().alone);
    assert!(began.elapsed() >= Duration::from_millis(700));
    // A display that is there answers at once, and nothing is woken up.
    connect(&mock, false);
    assert_eq!(vd.without_display("mac".into(), || panic!("woken")).await, None);
}

#[tokio::test]
async fn explicit_remove_before_disconnect_cleans_up_without_waiting_for_grace() {
    let mock = MockBackend::with(|s| s.owned_config = true);
    let mut m = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    m.grace = Duration::from_secs(60);
    m.appear_timeout = Duration::ZERO;
    let vd = VirtualDisplays::new(m);
    let session = SessionRequests::new(vd.clone(), "mac".into());
    session.control(true);
    assert!(session.submit(Some(DisplayMode::new(2560, 1440, 120)), VirtualDisplayLayout::Replace));
    for _ in 0..50 {
        if vd.subscribe().borrow().status.state == VirtualDisplayState::Active {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(mock.state().enabled);
    session.exit();
    for _ in 0..100 {
        if !mock.state().enabled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!mock.state().enabled, "explicit removal should finish without waiting 60s");
    assert_eq!(mock.state().physical, State::default().physical, "original primary restored");
}

