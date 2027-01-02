//! The real controller with a Host of this repository, on loopback only.
use std::{
    path::Path,
    prelude::v1::test,
    sync::atomic::{AtomicBool, Ordering},
};

use super::*;
use crate::{
    model::store::{ClientPrefsData, PairedHostRecord},
    platform::TEST_PROFILE,
    transport::{
        client::{Opening, Refusal, shared_runtime},
        code::{
            Way,
            tests::{Desk, Host, Seen},
        },
    },
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

struct App {
    app: TestAppContext,
    ctrl: Entity<AppController>,
    profile: tempfile::TempDir,
    _turn: tokio::sync::SemaphorePermit<'static>,
}

/// Each app opens several endpoints. Reading the network interfaces for one
/// takes a second on some Windows computers, and they wait for each other.
static TURNS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

fn start(app: &mut TestAppContext, profile: &Path) -> Entity<AppController> {
    TEST_PROFILE.set(Some(profile.to_path_buf()));
    let ctrl =
        app.update(|cx| cx.new(|cx| AppController::new(Some("test".into()), None, cx)));
    TEST_PROFILE.set(None);
    ctrl
}

impl App {
    fn new() -> Self {
        let turn = shared_runtime().block_on(TURNS.acquire()).unwrap();
        let profile = tempfile::tempdir().unwrap();
        let prefs = ClientPrefsData { skip_update_check: true, ..Default::default() };
        let text = serde_json::to_vec(&prefs).unwrap();
        std::fs::write(profile.path().join("client_prefs.json"), text).unwrap();
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let ctrl = start(&mut app, profile.path());
        Self { app, ctrl, profile, _turn: turn }
    }

    fn restart(&mut self) {
        self.act(|ctrl, cx| ctrl.exit_desktop_session("test", cx));
        shared_runtime().block_on(self.act(|ctrl, _| ctrl.finish()));
        self.ctrl = start(&mut self.app, self.profile.path());
    }

    fn act<T>(
        &mut self,
        act: impl FnOnce(&mut AppController, &mut Context<AppController>) -> T,
    ) -> T {
        let result = self.ctrl.update(&mut self.app, act);
        self.app.run_until_parked();
        result
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&AppController) -> bool) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(40) {
            // The periodic tasks of the controller wait for this clock.
            self.app.executor().advance_clock(Duration::from_millis(10));
            self.app.run_until_parked();
            if self.ctrl.read_with(&self.app, |ctrl, _| done(ctrl)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let link = self.act(|ctrl, _| {
            let error = ctrl.last_connect_error.as_ref().map(|(_, reason)| reason);
            let visits: Vec<_> = ctrl.visits.iter().map(|visit| &visit.problem).collect();
            format!("{:?} {:?} {error:?} {visits:?}", ctrl.host_link(), ctrl.code_failure)
        });
        panic!("timed out: {what}: {link}");
    }

    fn enter(&mut self, way: Way, code: &str) {
        let code = Zeroizing::new(code.to_owned());
        self.act(|ctrl, _| ctrl.connect_with_code(Plan::New(way), code));
        self.until("an answer to the code", |ctrl| !ctrl.pairing_in_progress);
    }

    fn connected(&mut self) {
        self.until("the desktop", |ctrl| {
            ctrl.host_link().is_connected() && ctrl.session_window.is_some()
        });
    }

    fn files(&self) -> Vec<(String, String)> {
        let mut files: Vec<_> = std::fs::read_dir(self.profile.path())
            .unwrap()
            .map(|file| file.unwrap())
            .filter(|file| file.file_type().unwrap().is_file())
            .map(|file| {
                let name = file.file_name().into_string().unwrap();
                // Windows blocks even an EOF read while MCP holds its policy lock.
                // Keep the sidecar in both snapshots and require it to be empty.
                #[cfg(windows)]
                if name == "mcp_policy.json.lock" {
                    assert_eq!(file.metadata().unwrap().len(), 0, "{name} contains data");
                    return (name, String::new());
                }
                let text = std::fs::read(file.path())
                    .unwrap_or_else(|err| panic!("could not read {name}: {err}"));
                (name, String::from_utf8_lossy(&text).into_owned())
            })
            .collect();
        // The order of a directory is not defined.
        files.sort();
        files
    }

    /// Clicks the button of the question that is shown.
    fn take_over(&mut self) {
        self.act(|ctrl, cx| {
            let question = ctrl.guest_question().or_else(|| ctrl.session_panel());
            let Some(Panel::TakeOver { request, .. }) = question else { panic!("{question:?}") };
            ctrl.take_over(request, cx);
        });
    }

    /// Lets this time pass for automatic reconnects, and for nothing else.
    fn pass(&mut self, time: Duration) {
        self.act(|ctrl, _| ctrl.advance_retry(time));
        self.app.executor().advance_clock(Duration::from_secs(1));
        self.app.run_until_parked();
    }

    fn dials(&mut self) -> u64 {
        self.act(|ctrl, _| ctrl.host_client.dials())
    }

    /// How often the network was tried for that. One dial can need two routes.
    fn tries(&mut self) -> u64 {
        self.act(|ctrl, _| ctrl.codes.device.tries.load(Ordering::SeqCst))
    }

    /// The Hellos since the last call: automatic, and with a takeover.
    fn hellos(&mut self) -> Vec<(bool, bool)> {
        self.act(|ctrl, _| std::mem::take(&mut *ctrl.host_client.hellos.lock()))
    }

    /// The app notices at once that its connection is gone, and the Host does
    /// not. From now on the time of reconnects moves only with `pass`.
    fn notice_loss(&mut self) {
        self.act(|ctrl, _| {
            ctrl.disconnect_host();
            ctrl.manual_disconnect = false;
            ctrl.visit_left();
            ctrl.lifecycle.host_link = HostLink::Error("lost".into());
            ctrl.advance_retry(Duration::ZERO);
            ctrl.last_disconnect_at = Some(ctrl.retry_clock.now());
        });
    }

    fn panel(&mut self) -> Panel {
        self.act(|ctrl, _| ctrl.session_panel()).expect("a panel")
    }
}

fn code(host: &Host, purpose: Purpose) -> String {
    shared_runtime().block_on(host.code(purpose))
}

fn host(name: &str) -> Host {
    // It writes to the disk, which must not stop the network of the app.
    crate::transport::client::host_runtime().block_on(Host::start(name))
}

fn guests(host: &Host) -> usize {
    shared_runtime().block_on(async { host.rt.state.lock().await.temporary.len() })
}

/// A visitor in another app.
fn visitor(host: &Host) -> (Desk, PairedHostRecord) {
    shared_runtime().block_on(async {
        let code = host.code(Purpose::Temporary).await;
        let granted = crate::transport::code::tests::enter(host.way(), &code).await.unwrap();
        (Desk::new(granted.visit.unwrap()), granted.record)
    })
}

fn text(panel: &Panel) -> &str {
    match panel {
        Panel::Visit { text, .. } => text,
        Panel::TakeOver { .. } => panic!("no visit"),
    }
}

#[test]
fn a_visit_opens_the_desktop_returns_within_five_minutes_and_leaves_nothing() {
    let (host, mut app) = (host("Guest room"), App::new());
    let before = app.files();
    app.enter(host.way(), &code(&host, Purpose::Temporary));
    let (id, key, token) = app.act(|ctrl, _| {
        let visit = &ctrl.visits[0].record;
        (visit.host_id.clone(), visit.cert_fingerprint.clone(), visit.auth_token.clone())
    });
    app.connected();
    app.act(|ctrl, _| {
        assert!(ctrl.store_data.hosts.is_empty() && ctrl.pairings.store().load().hosts.is_empty());
        // Only the desktop.
        assert!(ctrl.paired_session_host().is_none() && !ctrl.host_gamepad);
        assert!(!ctrl.desktop_access.clipboard && !ctrl.host_virtual_display);
        assert!(ctrl.unfinished().is_empty());
        ctrl.edit_profile(Surface::Session, |p| p.brightness_percent = 70);
        ctrl.save_preferences();
    });

    app.act(|ctrl, cx| ctrl.exit_desktop_session("test", cx));
    let left = tr::visit_time_left("4:");
    let left = left.split("4:").next().unwrap();
    let Some(Panel::Visit { title, text, over: false, .. }) =
        app.act(|ctrl, _| ctrl.visit_panel(&id))
    else {
        panic!()
    };
    assert!(title.contains("Guest room") && text.starts_with(left), "{title} {text}");
    app.act(|ctrl, cx| ctrl.reconnect_visit(&id, cx));
    app.connected();
    assert_eq!(app.act(|ctrl, _| ctrl.visit_panel(&id).map(|_| ctrl.session_panel())), Some(None));

    // The wall clock counts the time asleep.
    app.act(|ctrl, cx| ctrl.exit_desktop_session("test", cx));
    app.act(|ctrl, _| {
        ctrl.age_visit(&id, LIFE - Duration::from_secs(30));
        ctrl.expire_visits();
        assert!(ctrl.own_transport(&id).is_ok());
        ctrl.age_visit(&id, Duration::from_secs(31));
        ctrl.expire_visits();
        assert!(ctrl.own_transport(&id).is_err() && ctrl.visits[0].record.auth_token.is_empty());
        let Some(Panel::Visit { text, over: true, .. }) = ctrl.visit_panel(&id) else { panic!() };
        assert_eq!(text, tr::visit_time_over());
    });
    app.act(|ctrl, cx| ctrl.end_visit(&id, cx));
    app.act(|ctrl, _| {
        assert!(ctrl.visits.is_empty() && ctrl.selected_host_id.is_none());
        assert!(ctrl.session_history.is_empty());
    });

    let names = |files: &[(String, String)]| {
        files.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>()
    };
    let after = app.files();
    assert_eq!(names(&after), names(&before), "no new file");
    assert!(id.contains(&key));
    for (name, text) in &after {
        for secret in [&key, &token, "Guest room"] {
            assert!(!text.contains(secret), "{name} contains {secret}");
        }
    }
}

#[test]
fn a_new_visit_replaces_the_card_of_an_older_one_at_the_same_host() {
    let (host, mut app) = (host("Guest room"), App::new());
    let present = |app: &mut App| {
        app.act(|ctrl, _| {
            assert_eq!(ctrl.visits.len(), 1);
            let id = ctrl.visits[0].record.host_id.clone();
            assert_eq!(ctrl.selected_host_id.as_ref(), Some(&id));
            assert_eq!(ctrl.session_host_id(), Some(id.as_str()));
            assert!(ctrl.own_transport(&id).is_ok_and(|transport| transport.is_some()));
            id
        })
    };
    let enter = |app: &mut App| {
        app.enter(host.way(), &code(&host, Purpose::Temporary));
        app.connected();
        present(app)
    };
    let mut last = enter(&mut app);

    // The card is in the main window, with some time left and without any.
    for age in [Duration::ZERO, LIFE] {
        app.act(|ctrl, cx| {
            ctrl.exit_desktop_session("test", cx);
            ctrl.age_visit(&last, age);
            ctrl.expire_visits();
            assert_eq!(ctrl.own_transport(&last).is_err(), age == LIFE);
        });
        let new = enter(&mut app);
        assert_ne!(new, last);
        last = new;
    }

    // The card is in the session window, which stays for the new visit.
    let window = app.act(|ctrl, _| {
        ctrl.auto_reconnect = false;
        let window = ctrl.session_window;
        ctrl.disconnect_host();
        ctrl.lifecycle.host_link = HostLink::Error("test".into());
        ctrl.age_visit(&last, LIFE);
        ctrl.expire_visits();
        assert!(matches!(ctrl.session_panel(), Some(Panel::Visit { over: true, .. })));
        window
    });
    let new = enter(&mut app);
    assert_ne!(new, last);
    app.act(|ctrl, _| assert!(window.is_some() && ctrl.session_window == window));

    // Nothing late about the older visit ends the present one.
    app.act(|ctrl, cx| {
        ctrl.end_visit(&last, cx);
        ctrl.expire_visits();
    });
    app.connected();
    assert_eq!(present(&mut app), new);
}

#[test]
fn a_connected_visit_and_a_new_one_at_the_same_host_are_separate() {
    let (host, mut app) = (host("Guest room"), App::new());
    // Both have a code before the first of them opens the desktop.
    let (_, record) = visitor(&host);
    app.enter(host.way(), &code(&host, Purpose::Temporary));
    app.connected();
    let old = app.act(|ctrl, _| ctrl.visits[0].record.host_id.clone());
    app.act(|ctrl, cx| {
        let transport = ctrl.visits[0].transport.clone().unwrap();
        ctrl.add_visit(record.clone(), transport);
        assert!(ctrl.replace_visits(&record.host_id, cx).is_none());
        assert_eq!(ctrl.visits.len(), 2);
        assert!(ctrl.host_link().is_connected() && ctrl.session_window.is_some());
        ctrl.end_visit(&old, cx);
        assert_eq!(ctrl.visits.len(), 1);
        assert_eq!(ctrl.visits[0].record.host_id, record.host_id);
        assert!(ctrl.own_transport(&record.host_id).is_ok_and(|t| t.is_some()));
    });
}

#[test]
fn ending_a_visit_tells_the_host_with_and_without_a_connection() {
    let (host, mut app) = (host("Guest room"), App::new());
    for connected in [true, false] {
        app.enter(host.way(), &code(&host, Purpose::Temporary));
        app.connected();
        assert_eq!(guests(&host), 1);
        if !connected {
            app.act(|ctrl, cx| ctrl.exit_desktop_session("test", cx));
        }
        app.act(|ctrl, cx| {
            let id = ctrl.visits[0].record.host_id.clone();
            ctrl.end_visit(&id, cx);
            assert!(ctrl.session_window.is_none() && ctrl.selected_host_id.is_none());
        });
        app.until("the Host forgot the visit", |_| guests(&host) == 0);
    }
}

#[test]
fn a_long_term_code_saves_the_host_and_a_restarted_app_needs_no_code() {
    let (host, other) = (host("Office"), host("Other"));
    let mut app = App::new();
    app.enter(other.way(), &code(&other, Purpose::LongTerm));
    app.connected();
    let key = |app: &App| std::fs::read(app.profile.path().join("client_iroh.key")).unwrap();
    let before = key(&app);

    // Another desktop is open, so this one waits.
    app.enter(host.way(), &code(&host, Purpose::LongTerm));
    app.act(|ctrl, _| {
        assert_eq!(ctrl.pairing_status, Some(Ok(tr::paired_open_desktop("Office"))));
        assert_eq!(ctrl.session_host().unwrap().host_name, "Other");
        assert_eq!(ctrl.pairings.store().load().hosts.len(), 2);
        assert!(ctrl.codes.pending.list().is_empty() && ctrl.unfinished().is_empty());
    });

    app.restart();
    assert_eq!(key(&app), before);
    for name in ["Office", "Other"] {
        app.act(|ctrl, cx| {
            let id = ctrl.store_data.hosts.iter().find(|h| h.host_name == name);
            let id = id.unwrap().host_id.clone();
            ctrl.select_host(id);
            ctrl.open_or_focus_session_window(ControlState::Controlling, cx);
        });
        app.connected();
        app.act(|ctrl, cx| ctrl.exit_desktop_session("test", cx));
    }
}

#[test]
fn only_a_click_takes_the_desktop_from_a_visitor() {
    let (host, mut app) = (host("Office"), App::new());
    app.enter(host.way(), &code(&host, Purpose::LongTerm));
    app.connected();
    app.act(|ctrl, cx| ctrl.exit_desktop_session("test", cx));
    let (guest, record) = visitor(&host);
    let rt = shared_runtime();
    let open = |opening| rt.block_on(guest.open(&record, opening));
    assert_eq!(open(Opening::default()), Seen::Connected("Office".into()));

    // No window opened yet, so the main window asks.
    let view = |ctrl: &mut AppController, cx: &mut Context<_>| {
        ctrl.open_or_focus_session_window(ControlState::ViewOnly, cx)
    };
    app.act(view);
    app.until("the question", |ctrl| ctrl.guest_question().is_some());
    app.act(|ctrl, cx| {
        assert!(!ctrl.is_session_open() && ctrl.last_connect_error.is_none());
        ctrl.leave_guest(cx);
        assert!(ctrl.guest_question().is_none());
    });
    app.act(view);
    app.until("the question", |ctrl| ctrl.guest_question().is_some());
    app.take_over();
    app.connected();
    app.act(|ctrl, _| {
        assert!(ctrl.guest_question().is_none() && !ctrl.take_over);
        assert_eq!(ctrl.desired_control_state(), ControlState::ViewOnly);
    });
    assert_eq!(rt.block_on(guest.next()), Seen::Refused(Refusal::TakenOver));

    // The desktop is lost for a moment, and the visitor is faster.
    app.act(|ctrl, cx| {
        ctrl.auto_reconnect = true;
        let session = ctrl.session_window;
        ctrl.disconnect_host();
        ctrl.manual_disconnect = false;
        assert!(session.is_some());
        cx.notify();
    });
    rt.block_on(host.free());
    assert_eq!(open(Opening::default()), Seen::Connected("Office".into()));
    app.act(|ctrl, _| ctrl.retry_desktop(false));
    app.until("the question in the session window", |ctrl| {
        matches!(ctrl.session_panel(), Some(Panel::TakeOver { .. }))
    });
    app.act(|ctrl, _| {
        assert!(ctrl.lifecycle.reconnect_delay(true, false).is_none(), "nothing without a click");
        assert!(!ctrl.took_over && ctrl.session_toast.is_none());
    });
    app.take_over();
    app.connected();
}

#[test]
fn a_late_question_never_reaches_another_host() {
    let (office, home) = (host("Office"), host("Home"));
    let mut app = App::new();
    for host in [&home, &office] {
        app.enter(host.way(), &code(host, Purpose::LongTerm));
        app.connected();
        app.act(|ctrl, cx| ctrl.exit_desktop_session("test", cx));
    }
    let id = |app: &mut App, name: &str| {
        let hosts = app.act(|ctrl, _| ctrl.store_data.hosts.clone());
        hosts.into_iter().find(|host| host.host_name == name).unwrap().host_id
    };
    let (at_office, at_home) = (id(&mut app, "Office"), id(&mut app, "Home"));
    let (guest, record) = visitor(&office);
    let rt = shared_runtime();
    rt.block_on(office.free());
    let seen = rt.block_on(guest.open(&record, Opening::default()));
    assert_eq!(seen, Seen::Connected("Office".into()));
    let open = |ctrl: &mut AppController, cx: &mut Context<_>| {
        ctrl.open_or_focus_session_window(ControlState::Controlling, cx);
    };

    // The user looks at the other Host before the answer arrives.
    app.act(|ctrl, cx| {
        open(ctrl, cx);
        ctrl.select_host(at_home.clone());
    });
    app.until("the refusal", |ctrl| !ctrl.awaiting_desktop && !ctrl.is_session_open());
    app.act(|ctrl, _| {
        assert!(ctrl.guest.is_none() && ctrl.guest_question().is_none());
        assert_eq!(ctrl.last_connect_error.as_ref().unwrap().0, at_office);
        ctrl.select_host(at_office.clone());
    });

    // The question names its Host and ends when another one is selected.
    app.act(open);
    app.until("the question", |ctrl| ctrl.guest_question().is_some());
    let old = app.act(|ctrl, _| {
        let Some(Panel::TakeOver { host, request, .. }) = ctrl.guest_question() else { panic!() };
        assert_eq!(host, "Office");
        ctrl.select_host(at_home.clone());
        assert!(ctrl.guest_question().is_none());
        request
    });
    let ignored = |ctrl: &mut AppController, cx: &mut Context<_>| {
        ctrl.take_over(old, cx);
        assert!(!ctrl.awaiting_desktop && !ctrl.host_link().is_connecting());
    };
    app.act(ignored);
    app.act(|ctrl, cx| {
        ctrl.select_host(at_office.clone());
        assert!(ctrl.guest_question().is_none());
        open(ctrl, cx);
    });
    app.until("the question", |ctrl| ctrl.guest_question().is_some());
    // A click on the earlier card does not answer the present question.
    app.act(ignored);
    assert!(app.act(|ctrl, _| ctrl.guest_question().is_some()));
    assert_eq!(guests(&office), 1);
    app.take_over();
    app.connected();
    assert_eq!(app.act(|ctrl, _| ctrl.session_host_id().map(str::to_owned)), Some(at_office));
    assert_eq!(rt.block_on(guest.next()), Seen::Refused(Refusal::TakenOver));
}

#[test]
fn an_expired_visit_is_released_while_its_window_stays_open() {
    let (host, mut app) = (host("Office"), App::new());
    let rt = shared_runtime();
    let (paired, owner, _files) = rt.block_on(async {
        let code = host.code(Purpose::LongTerm).await;
        crate::transport::code::tests::pair(host.way(), &code).await
    });
    app.enter(host.way(), &code(&host, Purpose::Temporary));
    app.connected();
    let take = Opening { take_over: true, ..Default::default() };
    assert_eq!(rt.block_on(owner.open(&paired, take)), Seen::Connected("Office".into()));
    app.until("the takeover", |ctrl| ctrl.session_panel().is_some());
    let held = app.act(|ctrl, _| {
        let id = ctrl.visits[0].record.host_id.clone();
        let held = Arc::downgrade(ctrl.visits[0].transport.as_ref().unwrap());
        ctrl.expire_visits();
        assert!(held.upgrade().is_some());
        ctrl.age_visit(&id, LIFE);
        ctrl.expire_visits();
        held
    });
    app.until("nothing holds the key and the endpoint", |_| held.upgrade().is_none());
    app.act(|ctrl, _| assert!(ctrl.session_window.is_some()));
    assert!(matches!(app.panel(), Panel::Visit { over: true, .. }));
    // That happened once, although the card stays.
    app.act(|ctrl, _| {
        ctrl.lifecycle.begin_dial(true);
        ctrl.expire_visits();
        assert!(ctrl.lifecycle.asked_by_user(), "released again");
        ctrl.lifecycle.on_host_error(true);
    });
}

#[test]
fn a_visit_that_reconnects_by_itself_stops_when_the_desktop_is_in_use() {
    let (host, mut app) = (host("Office"), App::new());
    let rt = shared_runtime();
    let (paired, owner, _files) = rt.block_on(async {
        let code = host.code(Purpose::LongTerm).await;
        crate::transport::code::tests::pair(host.way(), &code).await
    });
    app.enter(host.way(), &code(&host, Purpose::Temporary));
    app.connected();
    app.act(|ctrl, _| {
        ctrl.auto_reconnect = true;
        ctrl.disconnect_host();
        ctrl.manual_disconnect = false;
    });
    rt.block_on(host.free());
    assert_eq!(rt.block_on(owner.open(&paired, Opening::default())), Seen::Connected("Office".into()));
    app.act(|ctrl, _| ctrl.retry_desktop(false));
    app.until("the refusal", |ctrl| ctrl.session_panel().is_some() && !ctrl.visit_waits());
    app.act(|ctrl, _| assert!(ctrl.lifecycle.reconnect_delay(true, false).is_none()));
    let panel = app.panel();
    let Panel::Visit { over: false, problem: None, .. } = &panel else { panic!("{panel:?}") };
    // The button works as long as there is time.
    owner.client.disconnect();
    rt.block_on(host.free());
    app.act(|ctrl, cx| {
        let id = ctrl.visits[0].record.host_id.clone();
        ctrl.reconnect_visit(&id, cx);
    });
    app.connected();
}

#[test]
fn a_host_that_does_not_share_keeps_the_visit() {
    let (host, mut app) = (host("Office"), App::new());
    app.enter(host.way(), &code(&host, Purpose::Temporary));
    app.connected();
    app.act(|ctrl, _| {
        let id = ctrl.visits[0].record.host_id.clone();
        ctrl.disconnect_host();
        ctrl.manual_disconnect = false;
        ctrl.retry_desktop(true);
        let session = (0..).find(|id| ctrl.host_client.is_current_session(*id)).unwrap();
        ctrl.refused(session, Refusal::NotShared("turn on sharing".into()));
        assert!(!ctrl.explain_end(&mut "closed".into()));
        assert!(ctrl.own_transport(&id).is_ok_and(|transport| transport.is_some()));
        let Some(Panel::Visit { problem, over: false, .. }) = ctrl.visit_panel(&id) else { panic!() };
        assert_eq!(problem.as_deref(), Some("turn on sharing"));
    });
}

#[test]
fn a_relay_that_any_connection_found_is_saved() {
    let (host, mut app) = (host("Office"), App::new());
    app.enter(host.way(), &code(&host, Purpose::LongTerm));
    app.connected();
    let relays = |ctrl: &AppController, host: &PairedHostRecord| {
        assert_eq!(ctrl.store_data.hosts.len(), 1);
        let ticket = host.address.strip_prefix(deskpane_iroh::PREFIX).unwrap();
        deskpane_iroh::parse_ticket(ticket).unwrap().relay_urls().cloned().collect::<Vec<_>>()
    };
    let relay: deskpane_iroh::RelayUrl = "https://relay.example.org".parse().unwrap();
    app.until("the pairing on the disk", |ctrl| ctrl.pairings.is_saved());
    // Another program holds the file at first.
    let path = app.act(|ctrl, _| ctrl.pairings.store().path().to_owned());
    let other = crate::model::store::PairingStore::new(path);
    let held = other.lock().unwrap();
    app.act(|ctrl, _| {
        assert!(relays(ctrl, &ctrl.store_data.hosts[0]).is_empty());
        let id = ctrl.store_data.hosts[0].cert_fingerprint.parse().unwrap();
        // An answer alone is not saved, because the Host can still refuse.
        ctrl.codes.directory.answered(id, relay.clone());
    });
    app.app.run_until_parked();
    app.act(|ctrl, _| {
        assert!(ctrl.pairings.is_saved());
        let id = ctrl.store_data.hosts[0].cert_fingerprint.parse().unwrap();
        ctrl.codes.directory.accepted(id, relay.clone());
    });
    app.app.run_until_parked();
    app.act(|ctrl, _| assert!(!ctrl.pairings.is_saved()));
    drop(held);
    app.until("the saved relay", |ctrl| {
        let saved = ctrl.pairings.store().load().hosts;
        relays(ctrl, &saved[0]) == [relay.clone()]
            && relays(ctrl, &ctrl.store_data.hosts[0]) == [relay.clone()]
    });
}

/// A paired app that is saving new routes on a slow disk.
struct SlowDisk {
    host: Host,
    app: App,
    /// The program that writes holds the lock of the file too.
    held: Option<crate::model::store::PairingLock>,
    store: crate::model::store::PairingStore,
}

impl SlowDisk {
    fn new() -> Self {
        let (host, mut app) = (host("Office"), App::new());
        app.enter(host.way(), &code(&host, Purpose::LongTerm));
        app.connected();
        app.until("the first pairing on the disk", |ctrl| ctrl.pairings.is_saved());
        let path = app.act(|ctrl, cx| {
            ctrl.exit_desktop_session("test", cx);
            ctrl.pairings.disk.hold();
            let id = ctrl.store_data.hosts[0].cert_fingerprint.parse().unwrap();
            ctrl.codes.directory.accepted(id, "https://relay.example.org".parse().unwrap());
            ctrl.pairings.store().path().to_owned()
        });
        app.until("the write of the relay", |ctrl| !ctrl.pairings.is_saved());
        let store = crate::model::store::PairingStore::new(path);
        let held = Some(store.lock().unwrap());
        Self { host, app, held, store }
    }

    /// The disk works again.
    fn finish(&mut self) {
        self.held = None;
        self.app.act(|ctrl, _| ctrl.pairings.disk.release());
        self.app.until("the disk", |ctrl| ctrl.pairings.is_saved());
        // The window hears of it right after that.
        self.app.app.run_until_parked();
        self.app.act(|ctrl, _| assert!(ctrl.store_data == ctrl.pairings.store().load()));
    }

    /// The answer of the Host has arrived, but the pairing is not saved.
    fn code_accepted(&mut self, host: &Host) {
        // Leaving the first desktop starts asynchronous Host cleanup. A Host
        // still releasing that session cannot issue another long-term code.
        self.app.until("the Host to release the previous desktop", |_| {
            host.rt.active_session_client_id.try_lock().is_ok_and(|active| active.is_none())
        });
        let (way, code) = (host.way(), Zeroizing::new(code(host, Purpose::LongTerm)));
        let before = self.app.act(|ctrl, _| {
            ctrl.connect_with_code(Plan::New(way), code);
            ctrl.pairings.newest()
        });
        self.app.until("the answer", |ctrl| ctrl.pairings.newest() != before);
        self.app.act(|ctrl, _| assert!(ctrl.pairing_in_progress && !ctrl.is_session_open()));
    }

    fn removal(&mut self) -> Arc<parking_lot::Mutex<Vec<bool>>> {
        let removed = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (ctrl, seen) = (self.app.ctrl.clone(), removed.clone());
        self.app.app.update(|cx| {
            cx.subscribe(&ctrl, move |_, event: &Unpaired, _| seen.lock().push(event.saved)).detach();
        });
        removed
    }

    /// The app ends as soon as it may, and starts again.
    fn restart(&mut self) {
        let end = self.app.act(|ctrl, _| ctrl.finish());
        self.held = None;
        self.app.act(|ctrl, _| ctrl.pairings.disk.release());
        // Nothing runs in the window from here on.
        shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(20), end).await.unwrap();
        });
        self.app.ctrl = start(&mut self.app.app, self.app.profile.path());
        self.app.app.run_until_parked();
    }
}

#[test]
fn changes_during_a_slow_write_are_saved_together() {
    let mut test = SlowDisk::new();
    let office = test.app.act(|ctrl, _| ctrl.store_data.hosts[0].clone());
    let id = office.host_id.clone();
    let clipboard = |ctrl: &AppController| ctrl.store_data.hosts[0].clipboard_enabled;
    test.app.act(|ctrl, _| {
        for on in [false, true, false] {
            ctrl.set_clipboard_sync(&id, on);
            assert_eq!(clipboard(ctrl), on, "a click counts at once");
        }
        assert!(!ctrl.clipboard_off_unsaved(&id), "nothing has failed");
    });
    let other = host("Studio");
    test.code_accepted(&other);
    assert!(test.store.load().hosts == [office.clone()], "nothing is saved yet");
    test.app.act(|ctrl, _| assert_eq!(ctrl.store_data.hosts.len(), 1, "shown too early"));
    test.finish();
    test.app.connected();
    test.app.until("the disk", |ctrl| ctrl.pairings.is_saved());
    let saved = test.store.load();
    let names: Vec<_> = saved.hosts.iter().map(|host| host.host_name.as_str()).collect();
    assert_eq!(names, ["Office", "Studio"]);
    assert!(saved.hosts[0].address != office.address && !saved.hosts[0].clipboard_enabled);
    test.app.act(|ctrl, _| {
        assert!(ctrl.unfinished().is_empty() && !ctrl.pairing_in_progress);
        assert!(ctrl.is_host_connected_for(&saved.hosts[1].host_id));
    });
}

#[test]
fn a_late_pairing_opens_nothing_and_leaves_the_users_choice_alone() {
    for hidden in [true, false] {
        let mut test = SlowDisk::new();
        let other = host("Studio");
        test.code_accepted(&other);
        let office = test.app.act(|ctrl, cx| {
            if hidden { ctrl.main_window_hidden(cx) } else { ctrl.cancel_pairing() }
            let office = ctrl.store_data.hosts[0].host_id.clone();
            ctrl.select_host(office.clone());
            ctrl.last_connect_error = Some((office.clone(), "no answer".into()));
            office
        });
        test.finish();
        assert_eq!(test.store.load().hosts.len(), 2);
        test.app.act(|ctrl, _| {
            assert!(!ctrl.is_session_open() && !ctrl.pairing_in_progress);
            assert!(ctrl.pairing_status.is_none() && ctrl.unfinished().is_empty());
            assert_eq!(ctrl.selected_host_id.as_ref(), Some(&office));
            assert!(ctrl.last_connect_error.is_some());
        });
    }
}

#[test]
fn a_new_pairing_keeps_what_was_chosen_while_the_disk_was_slow() {
    let mut test = SlowDisk::new();
    let office = test.app.act(|ctrl, _| {
        let office = ctrl.store_data.hosts[0].clone();
        assert!(office.clipboard_enabled);
        ctrl.set_clipboard_sync(&office.host_id, false);
        ctrl.pairings.set_display(&office.host_id, "second".into());
        office
    });
    let host = std::mem::replace(&mut test.host, host("Studio"));
    test.code_accepted(&host);
    // A choice after that means the same device too.
    test.app.act(|ctrl, _| ctrl.pairings.set_display(&office.host_id, "third".into()));
    test.finish();
    let saved = test.store.load().hosts;
    assert_eq!(saved.len(), 1);
    assert!(saved[0].auth_token != office.auth_token, "not paired again");
    assert!(!saved[0].clipboard_enabled);
    assert_eq!(saved[0].selected_display_id.as_deref(), Some("third"));
}

#[test]
fn an_unpair_during_a_slow_write_spares_a_newer_pairing() {
    for again in [false, true] {
        let mut test = SlowDisk::new();
        let removed = test.removal();
        let old = test.app.act(|ctrl, _| ctrl.store_data.hosts[0].clone());
        if again {
            let host = std::mem::replace(&mut test.host, host("Studio"));
            test.code_accepted(&host);
            test.host = host;
        }
        // The user still sees the old pairing.
        test.app.act(|ctrl, cx| ctrl.remove_host(&old.host_id, cx));
        assert!(removed.lock().is_empty());
        test.finish();
        assert_eq!(*removed.lock(), [!again]);
        let left = test.store.load().hosts;
        assert_eq!(left.len(), usize::from(again));
        assert!(left.iter().all(|host| host.auth_token != old.auth_token));
    }
}

#[test]
fn a_pairing_that_was_saved_at_the_end_is_not_unfinished_after_a_restart() {
    let mut test = SlowDisk::new();
    let other = host("Studio");
    test.code_accepted(&other);
    test.app.act(|ctrl, _| {
        assert_eq!(ctrl.codes.pending.list().len(), 1);
        assert!(!ctrl.everything_is_saved()(), "the app would end too early");
    });
    test.restart();
    test.app.act(|ctrl, cx| {
        assert_eq!(ctrl.store_data.hosts.len(), 2);
        ctrl.refresh_unfinished(cx);
    });
    test.app.act(|ctrl, _| {
        assert!(ctrl.unfinished().is_empty() && ctrl.codes.pending.list().is_empty());
        assert!(ctrl.everything_is_saved()());
    });
}

#[test]
fn a_device_that_was_removed_at_the_end_comes_back_without_its_old_settings() {
    let mut test = SlowDisk::new();
    let id = test.app.act(|ctrl, cx| {
        let id = ctrl.store_data.hosts[0].host_id.clone();
        ctrl.prefs.host_profiles.get_mut(&id).unwrap().auto_reconnect = true;
        ctrl.save_preferences();
        ctrl.set_clipboard_sync(&id, false);
        ctrl.remove_host(&id, cx);
        id
    });
    test.restart();
    test.app.act(|ctrl, _| {
        assert!(ctrl.store_data.hosts.is_empty());
        assert!(!ctrl.prefs.host_profiles.contains_key(&id));
    });
    let host = std::mem::replace(&mut test.host, host("Studio"));
    test.app.enter(host.way(), &code(&host, Purpose::LongTerm));
    test.app.connected();
    test.app.act(|ctrl, _| {
        assert!(ctrl.store_data.hosts[0].clipboard_enabled && ctrl.store_data.hosts[0].host_id == id);
        assert!(!ctrl.prefs.host_profiles[&id].auto_reconnect);
    });
}

#[test]
fn the_user_decides_how_long_the_app_waits_for_the_disk() {
    use crate::ui::quit_window::Answer;
    for saved in [true, false] {
        let mut test = SlowDisk::new();
        let (answers, answered) = async_channel::unbounded();
        let quit = test.app.act(|ctrl, cx| {
            let id = ctrl.store_data.hosts[0].host_id.clone();
            ctrl.set_clipboard_sync(&id, false);
            let (pairings, end) = (ctrl.pairings.clone(), ctrl.pairings.finish());
            let answers = (answers.clone(), answered);
            cx.spawn(async move |_, cx| {
                super::super::pairings::saved_or_given_up(pairings, end, answers, cx).await
            })
        });
        let windows = |test: &mut SlowDisk| test.app.app.update(|cx| cx.windows().len());
        let before = windows(&mut test);
        let pass = |test: &mut SlowDisk, seconds| {
            test.app.app.executor().advance_clock(Duration::from_secs(seconds));
            test.app.app.run_until_parked();
            assert!(!quit.is_ready());
            windows(test) - before
        };
        assert_eq!(pass(&mut test, 2), 0, "a short wait needs no question");
        assert_eq!(pass(&mut test, 2), 1);
        // Waiting much longer than any limit loses nothing.
        assert_eq!(pass(&mut test, 60), 1, "asked twice at a time");
        answers.try_send(Answer::Wait).unwrap();
        assert_eq!(pass(&mut test, 1), 0);
        assert_eq!(pass(&mut test, 30), 1, "never asked again");
        assert!(test.store.load().hosts[0].clipboard_enabled);
        if saved {
            test.held = None;
            test.app.act(|ctrl, _| ctrl.pairings.disk.release());
            test.app.until("the end", |_| quit.is_ready());
            assert!(!test.store.load().hosts[0].clipboard_enabled);
        } else {
            answers.try_send(Answer::Quit).unwrap();
            test.app.app.run_until_parked();
        }
        assert_eq!(shared_runtime().block_on(quit), saved);
        test.app.act(|ctrl, _| ctrl.pairings.disk.release());
    }
}

/// How many windows are open after this time.
fn pass(test: &mut SlowDisk, seconds: u64) -> usize {
    test.app.app.executor().advance_clock(Duration::from_secs(seconds));
    test.app.app.run_until_parked();
    test.app.app.update(|cx| cx.windows().len())
}

/// The user closes the main window, and without a tray icon that quits. Waits
/// until the app asks what to do.
fn quit_by_closing_the_window(test: &mut SlowDisk) {
    use gpui_kit::{AnyWindowHandle, Empty};
    let old = test.app.app.update(|cx| cx.windows());
    let ctrl = test.app.ctrl.clone();
    let main: AnyWindowHandle = test.app.app.add_window(|_, _| Empty).into();
    test.app.app.update(|cx| {
        let (client, saved) = ctrl.read_with(cx, |c, _| (c.host_client.clone(), c.everything_is_saved()));
        let closed = ctrl.clone();
        AppController::watch_last_window(cx, client, saved, || true, move |cx| {
            closed.update(cx, AppController::last_window_closed)
        });
        for window in old.into_iter().chain([main]) {
            let _ = window.update(cx, |_, window, _| window.remove_window());
        }
    });
    assert_eq!(pass(test, 0), 0);
    test.app.act(|ctrl, _| assert!(ctrl.quitting.is_some()));
    // The connections end first, in real time.
    let start = Instant::now();
    while pass(test, 1) == 0 {
        assert!(start.elapsed() < Duration::from_secs(20), "no question");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Without a tray icon the question is the last window.
#[test]
fn waiting_longer_keeps_the_question_away_for_20_seconds() {
    use crate::ui::quit_window::Answer;
    let mut test = SlowDisk::new();
    quit_by_closing_the_window(&mut test);
    for _ in 0..2 {
        test.app.act(|ctrl, _| {
            ctrl.quitting.as_ref().unwrap().try_send(Answer::Wait).unwrap();
        });
        for _ in 0..19 {
            assert_eq!(pass(&mut test, 1), 0, "asked again at once");
        }
        assert_eq!(pass(&mut test, 2), 1);
    }
    // Whoever asks to quit once more sees it at once.
    test.app.act(|ctrl, _| ctrl.quitting.as_ref().unwrap().try_send(Answer::Wait).unwrap());
    assert_eq!(pass(&mut test, 0), 0);
    test.app.act(|ctrl, cx| ctrl.quit(cx));
    assert_eq!(pass(&mut test, 0), 1);
    test.finish();
}

#[test]
fn a_screen_that_could_not_be_saved_before_is_not_lost_when_the_app_quits() {
    let mut test = SlowDisk::new();
    let id = test.app.act(|ctrl, _| ctrl.store_data.hosts[0].host_id.clone());
    // Another program keeps the file busy, and all tries fail.
    test.app.act(|ctrl, _| {
        let screen = ctrl.cached_displays_by_host[&id][0].clone();
        let display = |name: &str| DisplayInfo { id: name.into(), ..screen.clone() };
        let displays = vec![display("first"), display("second")];
        ctrl.cached_displays_by_host.insert(id.clone(), displays);
        ctrl.select_remote_display(&id, "second".into());
        ctrl.pairings.disk.release();
        ctrl.pairings.wait_idle();
    });
    let chosen = |hosts: &[PairedHostRecord]| hosts[0].selected_display_id.clone();
    test.app.act(|ctrl, _| {
        assert_eq!(chosen(&ctrl.store_data.hosts).as_deref(), Some("second"));
        assert!(!ctrl.everything_is_saved()());
    });
    assert_eq!(chosen(&test.store.load().hosts), None);
    quit_by_closing_the_window(&mut test);
    // Saving works again while the question is there.
    test.finish();
    assert_eq!(chosen(&test.store.load().hosts).as_deref(), Some("second"));
}

#[test]
fn a_slow_approval_spares_an_attempt_that_began_after_it() {
    let mut test = SlowDisk::new();
    let office = test.app.act(|ctrl, _| ctrl.store_data.hosts[0].clone());
    let lost = |attempt| Pending::new([attempt; 16], Place::Quic(office.address.clone()));
    test.app.act(|ctrl, cx| {
        ctrl.codes.pending.add(lost(1)).unwrap();
        ctrl.refresh_unfinished(cx);
    });
    test.app.until("the earlier attempt", |ctrl| ctrl.unfinished().len() == 1);
    test.app.act(|ctrl, cx| {
        // The owner approves, and the user leaves the dialog meanwhile.
        ctrl.save_pairing(PairedHostRecord { auth_token: "approved".into(), ..office.clone() }, None);
        ctrl.cancel_pairing();
        // A long-term code follows, and its answer is lost.
        ctrl.pair_generation += 1;
        ctrl.pairing_in_progress = true;
        ctrl.codes.pending.add(lost(2)).unwrap();
        let (failure, saved) = (Failure::Unfinished(Box::new(lost(2).into())), ctrl.codes.pending.list());
        ctrl.code_finished(ctrl.pair_generation, Err(failure), Some(saved), cx);
        assert_eq!(ctrl.unfinished()[0].attempt, [2; 16]);
    });
    test.finish();
    let offered = |ctrl: &mut AppController, _: &mut Context<_>| -> Vec<_> {
        assert_eq!(ctrl.store_data.hosts[0].auth_token, "approved");
        let on_disk = ctrl.codes.pending.list();
        let left: Vec<_> = on_disk.iter().map(|entry| (entry.attempt[0], entry.superseded)).collect();
        assert_eq!(left, [(2, false), (1, true)]);
        ctrl.unfinished().iter().map(|lost| lost.attempt[0]).collect()
    };
    assert_eq!(test.app.act(offered), [2]);
    // It can still be repeated after a restart.
    test.app.restart();
    test.app.act(|ctrl, cx| ctrl.refresh_unfinished(cx));
    test.app.until("the later attempt", |ctrl| !ctrl.unfinished().is_empty());
    assert_eq!(test.app.act(offered), [2]);
}

/// While an update replaces the app, both processes run for a moment.
#[test]
fn a_slow_approval_spares_an_attempt_of_another_process() {
    let mut test = SlowDisk::new();
    let office = test.app.act(|ctrl, _| ctrl.store_data.hosts[0].clone());
    let lost = |attempt| Pending::new([attempt; 16], Place::Quic(office.address.clone()));
    let newer = crate::model::pending::PendingStore::new(test.app.profile.path().join("client_pending.json"));
    // The old process has not read the first one either, but it was there.
    newer.add(lost(1)).unwrap();
    test.app.act(|ctrl, _| {
        ctrl.save_pairing(PairedHostRecord { auth_token: "approved".into(), ..office.clone() }, None);
    });
    // The new process loses the network after a code.
    newer.add(lost(2)).unwrap();
    test.finish();
    let state: Vec<_> = newer.list().iter().map(|entry| (entry.attempt[0], entry.superseded)).collect();
    assert_eq!(state, [(2, false), (1, true)]);
    test.app.restart();
    test.app.act(|ctrl, cx| ctrl.refresh_unfinished(cx));
    test.app.until("the later attempt", |ctrl| !ctrl.unfinished().is_empty());
    test.app.act(|ctrl, _| {
        assert_eq!(ctrl.unfinished().iter().map(|lost| lost.attempt[0]).collect::<Vec<_>>(), [2]);
    });
}

#[test]
fn a_newer_pairing_hides_only_earlier_long_term_attempts() {
    let (host, mut app) = (host("Office"), App::new());
    let (_, record) = visitor(&host);
    let lost = |attempt| Pending::new([attempt; 16], Place::Quic(record.address.clone()));
    app.act(|ctrl, cx| {
        ctrl.codes.pending.add(lost(1)).unwrap();
        ctrl.refresh_unfinished(cx);
    });
    app.until("the earlier attempt", |ctrl| ctrl.unfinished().len() == 1);
    app.enter(host.way(), &code(&host, Purpose::LongTerm));
    // The disk was first, so a restart would not offer it either.
    app.act(|ctrl, _| {
        assert!(ctrl.unfinished().is_empty());
        assert!(ctrl.codes.pending.list().iter().all(|entry| entry.superseded));
    });
    // It ends by itself, and a later one is offered again.
    app.act(|ctrl, cx| {
        assert_eq!(ctrl.codes.pending.list().len(), 1);
        ctrl.codes.pending.add(lost(2)).unwrap();
        ctrl.refresh_unfinished(cx);
    });
    app.until("the later attempt", |ctrl| ctrl.unfinished().len() == 1);
    app.act(|ctrl, _| assert_eq!(ctrl.unfinished()[0].attempt, [2; 16]));
}

#[test]
fn what_was_read_before_a_pairing_brings_no_attempt_back() {
    let addr = |key| deskpane_iroh::EndpointAddr::new(key).with_ip_addr("192.0.2.20:39450".parse().unwrap());
    let host = deskpane_iroh::SecretKey::generate().public();
    let address = format!("{}{}", deskpane_iroh::PREFIX, deskpane_iroh::EndpointTicket::new(addr(host)));
    let lost = |attempt| Pending::new([attempt; 16], Place::Quic(address.clone()));
    let offered = |list: &Unfinished| list.list.iter().map(|lost| lost.attempt[0]).collect::<Vec<_>>();
    let mut list = Unfinished::default();
    let first = list.next_revision();
    list.read(first, vec![lost(1)]);
    assert_eq!(offered(&list), [1]);

    // Two reads begin before attempt 2 pairs the Host, the second one ends
    // while the disk is still unchanged.
    let early = list.next_revision();
    let answer = list.next_revision();
    list.read(answer, vec![lost(2), lost(1)]);
    list.paired(&host.to_string(), Some(&[2; 16]), &[[1; 16], [2; 16]]);
    assert!(offered(&list).is_empty());
    let cleanup = list.next_revision();
    list.read(early, vec![lost(1)]);
    assert!(offered(&list).is_empty());

    // Attempt 3 fails before the older cleanup answers.
    let failed = list.next_revision();
    list.read(failed, vec![lost(3), lost(2), lost(1)]);
    assert_eq!(offered(&list), [3]);
    list.read(cleanup, vec![Pending { superseded: true, ..lost(1) }]);
    list.read(early, vec![lost(1)]);
    assert_eq!(offered(&list), [3]);

    // Repeating an older attempt leaves a newer one alone.
    let next = list.next_revision();
    list.read(next, vec![lost(5), lost(4)]);
    list.drop_attempt(&[4; 16]);
    list.paired(&host.to_string(), Some(&[4; 16]), &[[4; 16], [5; 16]]);
    assert_eq!(offered(&list), [5]);
}

#[test]
fn a_returning_visitor_stops_after_12_seconds_behind_another_device() {
    let (host, mut app) = (host("Office"), App::new());
    let rt = shared_runtime();
    let (paired, owner, _files) = rt.block_on(async {
        let code = host.code(Purpose::LongTerm).await;
        crate::transport::code::tests::pair(host.way(), &code).await
    });
    app.enter(host.way(), &code(&host, Purpose::Temporary));
    app.connected();
    // The visitor loses its connection, and the owner is faster.
    app.act(|ctrl, _| {
        ctrl.advance_retry(Duration::ZERO);
        ctrl.disconnect_host();
        ctrl.manual_disconnect = false;
    });
    rt.block_on(host.free());
    let opened = rt.block_on(owner.open(&paired, Opening::default()));
    assert_eq!(opened, Seen::Connected("Office".into()));
    let refused = |app: &mut App| {
        app.until("an answer", |ctrl| {
            matches!(ctrl.host_link(), HostLink::Error(_))
                && ctrl.last_disconnect_at == Some(ctrl.retry_clock.now())
        });
    };
    app.act(|ctrl, _| ctrl.retry_desktop(false));
    refused(&mut app);
    for second in 1..=12 {
        app.act(|ctrl, _| {
            // It says why, and offers to stop or to try at once.
            let panel = ctrl.session_panel().unwrap();
            assert!(matches!(panel, Panel::Visit { waiting: true, .. }), "{second}: {panel:?}");
            assert_eq!(text(&panel), tr::desktop_in_use_retrying());
            assert!(ctrl.session_toast.is_none());
        });
        app.pass(Duration::from_millis(900));
        app.act(|ctrl, _| assert!(ctrl.visit_waits(), "too early: {second}"));
        app.pass(Duration::from_millis(100));
        // At the end nothing is dialled any more.
        if second < 12 {
            refused(&mut app);
        }
    }
    let in_use = tr::desktop_in_use_time("4:");
    let in_use = in_use.split("4:").next().unwrap();
    let stopped = |ctrl: &AppController| {
        assert!(!ctrl.visit_waits() && matches!(ctrl.host_link(), HostLink::Error(_)));
        assert!(ctrl.lifecycle.reconnect_delay(true, false).is_none());
        let panel = ctrl.session_panel().unwrap();
        assert!(text(&panel).starts_with(in_use), "{panel:?}");
    };
    app.act(|ctrl, _| stopped(ctrl));

    // It does not return by itself when the other device leaves.
    owner.client.disconnect();
    rt.block_on(host.free());
    for _ in 0..60 {
        app.pass(Duration::from_secs(5));
        app.act(|ctrl, _| stopped(ctrl));
    }
    assert!(rt.block_on(async { host.rt.active_session_client_id.lock().await.is_none() }));
    app.act(|ctrl, _| ctrl.retry_host_connection());
    app.connected();
}

/// A visit whose first automatic reconnect found the desktop in use. The time
/// of reconnects moves only with `pass`.
struct Behind {
    host: Host,
    app: App,
    owner: Desk,
    _files: tempfile::TempDir,
}

/// No dial ends by itself.
struct Silent;

impl HostTransport for Silent {
    fn name(&self) -> &'static str {
        "silent"
    }

    fn connect<'a>(
        &'a self,
        _: &'a crate::transport::TransportTarget,
    ) -> crate::transport::BoxFuture<
        'a,
        Result<crate::transport::ConnectedTransport, crate::transport::TransportError>,
    > {
        Box::pin(std::future::pending())
    }
}

impl Behind {
    fn new() -> Self {
        let (host, mut app) = (host("Office"), App::new());
        let rt = shared_runtime();
        let (paired, owner, files) = rt.block_on(async {
            let code = host.code(Purpose::LongTerm).await;
            crate::transport::code::tests::pair(host.way(), &code).await
        });
        app.enter(host.way(), &code(&host, Purpose::Temporary));
        app.connected();
        app.act(|ctrl, _| {
            ctrl.advance_retry(Duration::ZERO);
            ctrl.disconnect_host();
            ctrl.manual_disconnect = false;
        });
        rt.block_on(host.free());
        let opened = rt.block_on(owner.open(&paired, Opening::default()));
        assert_eq!(opened, Seen::Connected("Office".into()));
        app.act(|ctrl, _| ctrl.retry_desktop(false));
        app.until("the refusal", |ctrl| {
            matches!(ctrl.host_link(), HostLink::Error(_)) && ctrl.visit_waits()
        });
        Self { host, app, owner, _files: files }
    }

    /// From now on nothing answers this visit, until this transport returns.
    fn no_network(&mut self) -> Arc<dyn HostTransport> {
        let silent: Arc<dyn HostTransport> = Arc::new(Silent);
        self.app.act(|ctrl, _| ctrl.visits[0].transport.replace(silent).unwrap())
    }

    fn network_fails(&mut self) {
        self.app.act(|ctrl, cx| {
            assert!(ctrl.host_link().is_connecting());
            let session_id = (0..).find(|id| ctrl.host_client.is_current_session(*id)).unwrap();
            let reason = "no route".to_owned();
            ctrl.handle_host_event(HostClientEvent::Disconnected { session_id, reason }, cx);
        });
    }

    fn leave(&self) {
        self.owner.client.disconnect();
        shared_runtime().block_on(self.host.free());
    }

    /// The desktop is free, but only a click opens it.
    fn stays_stopped(&mut self) {
        for _ in 0..20 {
            self.app.pass(Duration::from_secs(1));
            self.app.act(|ctrl, _| {
                assert!(matches!(ctrl.host_link(), HostLink::Error(_)) && !ctrl.visit_waits());
                let panel = ctrl.session_panel();
                let stopped = matches!(panel, Some(Panel::Visit { waiting: false, over: false, .. }));
                assert!(stopped, "{panel:?}");
            });
        }
        assert_eq!(guests(&self.host), 1);
        let rt = &self.host.rt;
        let owner = shared_runtime().block_on(async { rt.active_session_client_id.lock().await.clone() });
        assert!(owner.is_none());
        self.app.act(|ctrl, cx| {
            let id = ctrl.visits[0].record.host_id.clone();
            ctrl.reconnect_visit(&id, cx);
        });
        self.app.connected();
    }
}

#[test]
fn a_visit_that_waited_through_a_sleep_does_not_connect_by_itself() {
    let mut test = Behind::new();
    test.leave();
    // Only the clock of the wall goes on, as on systems that stop the other.
    test.app.act(|ctrl, _| ctrl.sleep_retry(Duration::from_secs(15)));
    let panel = test.app.panel();
    assert!(matches!(panel, Panel::Visit { waiting: false, problem: None, .. }), "{panel:?}");
    test.stays_stopped();
}

#[test]
fn a_dial_on_its_way_ends_with_the_time_for_reconnects() {
    let mut test = Behind::new();
    let network = test.no_network();
    test.app.pass(Duration::from_secs(1));
    for second in 1..12 {
        test.app.act(|ctrl, _| {
            let link = ctrl.host_link().clone();
            assert!(link.is_connecting(), "{second}: {link:?}");
        });
        let panel = test.app.panel();
        assert!(matches!(panel, Panel::Visit { waiting: true, .. }), "{second}: {panel:?}");
        test.app.pass(Duration::from_secs(1));
    }
    let panel = test.app.panel();
    assert!(matches!(panel, Panel::Visit { waiting: false, problem: None, .. }), "{panel:?}");
    test.leave();
    test.app.act(|ctrl, _| ctrl.visits[0].transport = Some(network));
    test.stays_stopped();
}

#[test]
fn a_failing_network_does_not_prolong_the_time_for_reconnects() {
    let mut test = Behind::new();
    let network = test.no_network();
    test.app.pass(Duration::from_secs(1));
    test.network_fails();
    let panel = test.app.panel();
    let Panel::Visit { waiting: true, problem, text, .. } = panel else { panic!("{panel:?}") };
    assert_eq!((problem.as_deref(), &*text), (Some("no route"), tr::visit_retrying()));
    // The next dial comes 8 seconds later and also fails.
    test.app.pass(Duration::from_secs(8));
    test.network_fails();
    test.leave();
    test.app.act(|ctrl, _| ctrl.visits[0].transport = Some(network));
    test.app.pass(Duration::from_secs(2));
    test.app.act(|ctrl, _| assert!(ctrl.visit_waits()));
    test.app.pass(Duration::from_secs(1));
    let panel = test.app.panel();
    let Panel::Visit { waiting: false, problem, .. } = panel else { panic!("{panel:?}") };
    assert_eq!(problem.as_deref(), Some("no route"));
    test.stays_stopped();
}

#[test]
fn the_user_can_stop_the_reconnects_of_a_visit_or_dial_at_once() {
    let mut test = Behind::new();
    test.leave();
    test.app.act(|ctrl, _| ctrl.stop_waiting());
    test.stays_stopped();

    let mut test = Behind::new();
    test.leave();
    test.app.act(|ctrl, cx| {
        let id = ctrl.visits[0].record.host_id.clone();
        ctrl.reconnect_visit(&id, cx);
        assert!(!ctrl.visit_waits() && ctrl.session_panel().is_none());
    });
    test.app.connected();
}

#[test]
fn a_visit_that_the_host_forgot_is_released_while_its_window_stays_open() {
    let mut test = Behind::new();
    test.leave();
    // The Host has restarted, or its user has ended the visit.
    shared_runtime().block_on(async {
        let id = test.host.rt.state.lock().await.temporary[0].client_id.clone();
        test.host.rt.end_session(Some(&id)).await;
    });
    assert_eq!(guests(&test.host), 0);
    let held = test.app.act(|ctrl, _| {
        Arc::downgrade(ctrl.visits[0].transport.as_ref().unwrap())
    });
    test.app.pass(Duration::from_secs(1));
    test.app.until("the end of the visit", |ctrl| {
        matches!(ctrl.session_panel(), Some(Panel::Visit { over: true, .. }))
    });
    test.app.act(|ctrl, _| {
        assert!(ctrl.session_window.is_some() && ctrl.visits[0].record.auth_token.is_empty());
        assert!(matches!(ctrl.host_link(), HostLink::Error(_)));
        assert!(ctrl.last_disconnect_at.is_some(), "the end was handled");
    });
    test.app.until("nothing holds the key and the endpoint", |_| held.upgrade().is_none());
}

#[test]
fn a_repeated_pairing_that_cannot_be_saved_stays_unfinished() {
    let (host, mut app) = (host("Office"), App::new());
    let (_, record) = visitor(&host);
    let entry = Pending::new([1; 16], Place::Quic(record.address.clone()));
    let key = entry.place.identity().unwrap();
    let paired = PairedHostRecord {
        host_id: format!("{}{key}", deskpane_iroh::PREFIX),
        cert_fingerprint: key,
        ..record
    };
    app.act(|ctrl, cx| {
        ctrl.codes.pending.add(entry.clone()).unwrap();
        ctrl.refresh_unfinished(cx);
    });
    app.until("the attempt", |ctrl| ctrl.unfinished().len() == 1);
    // The Host answers with the result, as after `connect_with_code`.
    let answer = |ctrl: &mut AppController, cx: &mut Context<_>| {
        ctrl.pair_generation += 1;
        ctrl.pairing_in_progress = true;
        ctrl.retried = Some((entry.attempt, None));
        ctrl.pending_pair_target = Some(PendingPair::new(String::new()));
        let granted = Granted { attempt: entry.attempt, record: paired.clone(), visit: None };
        ctrl.code_finished(ctrl.pair_generation, Ok(granted), None, cx);
    };
    let path = app.act(|ctrl, _| ctrl.pairings.store().path().to_owned());
    let other = crate::model::store::PairingStore::new(path);
    let full = other.lock().unwrap();
    app.act(answer);
    app.until("the failure", |ctrl| !ctrl.pairing_in_progress);
    app.act(|ctrl, _| {
        assert!(matches!(ctrl.pairing_status, Some(Err(_))) && ctrl.store_data.hosts.is_empty());
        assert_eq!(ctrl.unfinished().len(), 1);
    });
    drop(full);
    app.act(answer);
    app.until("the pairing", |ctrl| !ctrl.pairing_in_progress);
    app.act(|ctrl, _| {
        assert!(ctrl.unfinished().is_empty() && ctrl.codes.pending.list().is_empty());
        assert_eq!(ctrl.store_data.hosts.len(), 1);
    });
}

#[test]
fn a_pairing_over_tls_opens_no_empty_desktop_and_replaces_its_own_record() {
    let mut app = App::new();
    let place = |host_id: &str, certificate: &str| PairedHostRecord {
        host_id: host_id.into(),
        host_name: "Office".into(),
        address: "127.0.0.1".into(),
        port: 9,
        cert_fingerprint: certificate.repeat(32),
        auth_token: "old".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    let answer = |ctrl: &mut AppController, cx: &mut Context<_>, host_id: &str, certificate: &str| {
        ctrl.pair_generation += 1;
        ctrl.pairing_in_progress = true;
        ctrl.pending_pair_target = Some(PendingPair::new(String::new()));
        let record = PairedHostRecord {
            auth_token: "new".into(),
            client_id: Some("tls:device".into()),
            wake_interfaces: Vec::new(),
            power_capable: None,
            ..place(host_id, certificate)
        };
        let granted = Granted { attempt: [1; 16], record, visit: None };
        ctrl.code_finished(ctrl.pair_generation, Ok(granted), None, cx);
    };
    app.act(|ctrl, _| {
        // Paired in the old way, with the certificate that is proven now.
        ctrl.save_pairing(place("office", "ab"), None);
        ctrl.save_pairing(place("other", "ef"), None);
        ctrl.pairings.set_clipboard("office", false);
    });
    app.until("the old pairings", |ctrl| ctrl.store_data.hosts.len() == 2);
    app.act(|ctrl, cx| {
        ctrl.open_file_transfer_window(Some("office".into()), cx);
        ctrl.open_file_transfer_window(Some("other".into()), cx);
    });
    let open = |ctrl: &AppController| {
        let mut open: Vec<_> = ctrl.file_transfer_windows.keys().cloned().collect();
        open.sort();
        open
    };
    app.act(move |ctrl, _| assert_eq!(open(ctrl), ["office", "other"]));
    for (host_id, certificate) in [("tls:ab", "ab"), ("tls:cd", "cd")] {
        app.act(|ctrl, cx| answer(ctrl, cx, host_id, certificate));
        app.until("the pairing", |ctrl| !ctrl.pairing_in_progress);
        app.act(|ctrl, _| {
            let status = &ctrl.pairing_status;
            assert!(matches!(status, Some(Ok(text)) if text == tr::paired_without_picture()));
            assert!(!ctrl.is_session_open());
        });
    }
    app.act(|ctrl, _| {
        let hosts: Vec<_> = ctrl
            .store_data
            .hosts
            .iter()
            .map(|h| (h.host_id.as_str(), h.auth_token.as_str(), h.clipboard_enabled))
            .collect();
        let other = ("other", "old", true);
        assert_eq!(hosts, [("office", "new", false), other, ("tls:cd", "new", true)]);
        assert_eq!(ctrl.selected_host_id.as_deref(), Some("tls:cd"));
        // It would go on with the old token.
        assert_eq!(open(ctrl), ["other"]);
        assert!(!ctrl.file_transfer_views.contains_key("office"));
        ctrl.notices.clear();
    });

    // The user has left the dialog before this one is saved.
    app.act(|ctrl, cx| {
        answer(ctrl, cx, "tls:cd", "cd");
        ctrl.leave_dialog();
    });
    app.until("the pairing", |ctrl| ctrl.pairings.is_saved() && !ctrl.notices.is_empty());
    app.act(|ctrl, _| {
        let texts: Vec<_> = ctrl.notices.iter().map(|notice| notice.message.as_str()).collect();
        assert_eq!(texts, [tr::paired_without_picture()]);
        assert!(ctrl.pairing_status.is_none() && !ctrl.is_session_open());
    });

    // Its page leads to the terminal and files, unless a capture card is there.
    app.act(|ctrl, _| {
        let devices = |external| {
            let id = if external { "card" } else { "camera" };
            vec![VideoDeviceInfo { id: id.into(), is_external: external, ..Default::default() }]
        };
        for (devices, bare) in [(vec![], true), (devices(false), true), (devices(true), false)] {
            ctrl.video_devices = devices;
            ctrl.reconcile_standby_preview_for_selected_host();
            assert_eq!(ctrl.has_no_picture(), bare);
        }
        let chosen = VideoSourcePreference::LocalDevice { device_id: "unplugged".into() };
        ctrl.edit_profile(Surface::Settings, |profile| profile.source = chosen);
        ctrl.video_devices.clear();
        ctrl.reconcile_standby_preview_for_selected_host();
        assert!(!ctrl.has_no_picture() && ctrl.missing_source(Surface::Settings).is_some());
    });
}

#[test]
fn a_visitor_sees_who_took_over_and_how_long_it_can_return() {
    let (host, mut app) = (host("Office"), App::new());
    let rt = shared_runtime();
    let (paired, owner, _files) = rt.block_on(async {
        let code = host.code(Purpose::LongTerm).await;
        crate::transport::code::tests::pair(host.way(), &code).await
    });
    app.enter(host.way(), &code(&host, Purpose::Temporary));
    app.connected();
    let take = Opening { take_over: true, ..Default::default() };
    assert_eq!(rt.block_on(owner.open(&paired, take)), Seen::Connected("Office".into()));
    app.until("the takeover", |ctrl| ctrl.session_panel().is_some());
    let panel = app.panel();
    let Panel::Visit { title, over: false, .. } = &panel else { panic!("{panel:?}") };
    assert_eq!(title, tr::desktop_taken_over());
    assert!(text(&panel).contains("4:"), "{panel:?}");
    app.act(|ctrl, _| assert!(ctrl.lifecycle.reconnect_delay(true, false).is_none()));

    // Still in use. The time runs on.
    app.act(|ctrl, _| {
        let id = ctrl.visits[0].record.host_id.clone();
        ctrl.age_visit(&id, Duration::from_secs(60));
        ctrl.retry_host_connection();
    });
    app.until("the refusal", |ctrl| ctrl.session_panel().is_some());
    let panel = app.panel();
    let expected = tr::desktop_in_use_time("3:");
    let expected = expected.split("3:").next().unwrap();
    assert!(text(&panel).starts_with(expected) && text(&panel).contains("3:"), "{panel:?}");

    owner.client.disconnect();
    rt.block_on(host.free());
    app.act(|ctrl, _| ctrl.retry_host_connection());
    app.connected();
    app.act(|ctrl, _| assert!(ctrl.session_panel().is_none()));
}

/// Carries the datagrams between one client and the Host until it is cut.
struct Cable {
    near: std::net::SocketAddr,
    cut: Arc<AtomicBool>,
    /// Ends the forwarding in both directions with this value.
    _work: tokio::task::JoinSet<()>,
}

impl Cable {
    fn new(host: std::net::SocketAddr) -> Self {
        let cut = Arc::new(AtomicBool::new(false));
        let broken = cut.clone();
        shared_runtime().block_on(async move {
            let near = Arc::new(tokio::net::UdpSocket::bind("[::1]:0").await.unwrap());
            let addr = near.local_addr().unwrap();
            let cut = broken.clone();
            let mut work = tokio::task::JoinSet::new();
            work.spawn(async move {
                let mut far = HashMap::new();
                // Ends together with this task.
                let mut back = tokio::task::JoinSet::new();
                let mut data = [0; 2048];
                loop {
                    // Windows reports an unreachable client here.
                    let Ok((size, client)) = near.recv_from(&mut data).await else { continue };
                    if !far.contains_key(&client) {
                        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
                        socket.connect(host).await.unwrap();
                        let socket = Arc::new(socket);
                        far.insert(client, socket.clone());
                        let (near, broken) = (near.clone(), broken.clone());
                        back.spawn(async move {
                            let mut data = [0; 2048];
                            loop {
                                let Ok(size) = socket.recv(&mut data).await else { continue };
                                if !broken.load(Ordering::SeqCst) {
                                    let _ = near.send_to(&data[..size], client).await;
                                }
                            }
                        });
                    }
                    if !broken.load(Ordering::SeqCst) {
                        let _ = far[&client].send(&data[..size]).await;
                    }
                }
            });
            Self { near: addr, cut, _work: work }
        })
    }

    fn set(&self, cut: bool) {
        self.cut.store(cut, Ordering::SeqCst);
    }
}

impl App {
    /// Lets the controller run until this work is done.
    fn join<T>(&mut self, what: &str, work: tokio::task::JoinHandle<T>) -> T {
        self.until(what, |_| work.is_finished());
        shared_runtime().block_on(work).unwrap()
    }

    fn freed(&mut self, host: &Host) {
        self.until("the free desktop", |_| owner(&host.rt).is_none());
    }

    /// Nothing measured before counts as an answer after the loss.
    fn forget_quality(&mut self) {
        self.act(|ctrl, _| {
            if let HostLink::Connected { quality, .. } = &mut ctrl.lifecycle.host_link {
                *quality = Default::default();
            }
        });
    }

    fn restore(&mut self, cable: &Cable) {
        self.forget_quality();
        cable.set(false);
    }

    /// The app has the desktop, and the Host answered its heartbeat. After a
    /// loss, a link that only looks connected gets no such answer.
    fn returned(&mut self, host: &Host, id: &str) {
        self.until("an answer in the desktop", |ctrl| {
            let answered = matches!(ctrl.host_link(),
                HostLink::Connected { quality, .. } if quality.rtt_ms.is_some());
            answered && ctrl.is_host_connected_for(id) && owner(&host.rt).is_some()
        });
    }
}

/// A paired app behind a cable, with a visitor who wants the same desktop.
struct Loss {
    host: Host,
    app: App,
    cable: Cable,
    id: String,
    guest: Arc<Desk>,
    record: PairedHostRecord,
}

impl Loss {
    fn new() -> Self {
        let (host, mut app) = (host("Office"), App::new());
        app.enter(host.way(), &code(&host, Purpose::LongTerm));
        app.connected();
        app.act(|ctrl, cx| ctrl.exit_desktop_session("test", cx));
        // The paired connection must be gone at the Host before opening
        // the one through the cable. Otherwise it can refuse our own dial
        // as busy before the loss under test has even begun.
        app.freed(&host);
        let cable = Cable::new(host.quic());
        let address = host.behind(cable.near);
        let id = app.act(|ctrl, cx| {
            let _ = ctrl.codes.device.clone().only_v6();
            ctrl.store_data.hosts[0].address = address;
            ctrl.edit_profile(Surface::Settings, |p| p.auto_reconnect = true);
            ctrl.open_or_focus_session_window(ControlState::Controlling, cx);
            ctrl.store_data.hosts[0].host_id.clone()
        });
        app.connected();
        let (guest, record) = visitor(&host);
        Self { host, app, cable, id, guest: Arc::new(guest), record }
    }

    /// The visitor asks for the desktop, also while the app has no network.
    fn visitor_asks(&mut self) -> Seen {
        self.visitor()(&mut self.app)
    }

    fn visitor(&self) -> impl Fn(&mut App) -> Seen + use<> {
        let (guest, record) = (self.guest.clone(), self.record.clone());
        move |app| {
            let (guest, record) = (guest.clone(), record.clone());
            let asking = async move { guest.open(&record, Opening::default()).await };
            app.join("the visitor", shared_runtime().spawn(asking))
        }
    }

    /// Asks from now on, and with `patient` until the desktop is free.
    fn visitor_until_answered(&self, patient: bool) -> tokio::task::JoinHandle<Seen> {
        let (guest, record) = (self.guest.clone(), self.record.clone());
        shared_runtime().spawn(async move {
            loop {
                let seen = guest.open(&record, Opening::default()).await;
                if !patient || seen != Seen::Refused(Refusal::InUse) {
                    return seen;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
    }

    fn owner(&self) -> Option<String> {
        owner(&self.host.rt)
    }

    /// The Host notices the loss and gives the desktop free.
    fn freed(&mut self) {
        self.app.freed(&self.host);
    }

    /// The app notices the loss too and dials without an answer.
    fn dialling(&mut self) {
        let before = self.app.dials();
        self.app.until("a new dial", |ctrl| ctrl.host_client.dials() > before);
    }

    fn restore(&mut self) {
        self.app.restore(&self.cable);
    }

    fn returned(&mut self) {
        self.app.returned(&self.host, &self.id);
    }
}

fn owner(rt: &deskpane_host::session::HostRuntime) -> Option<String> {
    shared_runtime().block_on(async { rt.active_session_client_id.lock().await.clone() })
}

const BY_ITSELF: (bool, bool) = (true, false);
const TAKEOVER: (bool, bool) = (false, true);

/// Both sides give up a connection after this many seconds of silence.
const SILENCE: u64 = deskpane_protocol::DEFAULT_HEARTBEAT_TIMEOUT_MS as u64 / 1000;
/// A dial without an answer fails after this many seconds.
const DIAL: u64 = 12;

/// What happened, each with its second. The network fails at 0.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// The app and the Host have noticed.
    Lost,
    Visitor(Seen),
    Dial,
    DialFailed,
    NetworkBack,
    /// Whether it was automatic, and whether it asked for a takeover.
    Hello((bool, bool)),
    /// The app has the desktop, and the Host answers in it.
    Desktop,
    Question,
}

/// The timetable of the app around a loss, in simulated time: it passes second
/// by second, and only here. What needs real time, like a dial, comes to its end
/// within the second in which it is due. The cable is cut in between, but not
/// for this long. `lose_until` is about the real time.
fn without_network(
    app: &mut App,
    (host, cable): (&Host, &Cable),
    seconds: u64,
    visitor: Option<&dyn Fn(&mut App) -> Seen>,
) -> Vec<(u64, Step)> {
    let id = app.act(|ctrl, _| ctrl.session_host_id().unwrap().to_owned());
    let mut steps = Vec::new();
    // After the Host has freed the desktop, or else just before the end.
    let asks = if seconds > SILENCE { SILENCE + 1 } else { seconds - 1 };
    let mut dials = app.dials();
    let mut dialled = None;
    app.pass(Duration::ZERO);
    app.hellos();
    cable.set(true);
    for now in 1..=seconds + 60 {
        app.pass(Duration::from_secs(1));
        for _ in dials..app.dials() {
            steps.push((now, Step::Dial));
            assert!(dialled.replace(now).is_none(), "two dials at once");
        }
        dials = app.dials();
        let away = now <= seconds;
        if away && now == SILENCE {
            app.until("the loss", |ctrl| matches!(ctrl.host_link(), HostLink::Error(_)));
            app.freed(host);
            steps.push((now, Step::Lost));
        }
        if away && dialled.is_some_and(|at| now == at + DIAL) {
            app.until("the end of a dial without network", |ctrl| {
                matches!(ctrl.host_link(), HostLink::Error(_))
            });
            dialled = None;
            steps.push((now, Step::DialFailed));
        }
        if let Some(visitor) = visitor.filter(|_| now == asks) {
            steps.push((now, Step::Visitor(visitor(app))));
        }
        if now == seconds {
            steps.extend(app.hellos().into_iter().map(|hello| (now, Step::Hello(hello))));
            app.restore(cable);
            steps.push((now, Step::NetworkBack));
        }
        let connected = now == seconds && seconds < SILENCE;
        if connected || now >= seconds && dialled.take().is_some() {
            app.until("the desktop or a question", |ctrl| {
                let asked = matches!(ctrl.session_panel(), Some(Panel::TakeOver { .. }));
                ctrl.host_link().is_connected() || asked && !ctrl.host_link().is_connecting()
            });
            let asked = app.act(|ctrl, _| ctrl.session_panel().is_some());
            if !asked {
                app.returned(host, &id);
            }
            steps.extend(app.hellos().into_iter().map(|hello| (now, Step::Hello(hello))));
            steps.push((now, if asked { Step::Question } else { Step::Desktop }));
        }
    }
    steps.extend(app.hellos().into_iter().map(|hello| (seconds + 60, Step::Hello(hello))));
    steps
}

impl Loss {
    fn without_network(&mut self, seconds: u64, visitor: bool) -> Vec<(u64, Step)> {
        let asks = self.visitor();
        let asks: Option<&dyn Fn(&mut App) -> Seen> = if visitor { Some(&asks) } else { None };
        without_network(&mut self.app, (&self.host, &self.cable), seconds, asks)
    }
}

/// Without a visitor the app has its desktop at the end, by itself.
fn returns_after(seconds: u64, expected: &[(u64, Step)]) {
    let mut test = Loss::new();
    let owner = test.owner();
    assert_eq!(test.without_network(seconds, false), expected);
    assert_eq!(test.owner(), owner);
    test.app.act(|ctrl, _| assert!(!ctrl.took_over && ctrl.session_panel().is_none()));
}

/// A visitor has the desktop at the end, until the user clicks.
fn asks_after(seconds: u64, expected: &[(u64, Step)]) {
    let mut test = Loss::new();
    let owner = test.owner();
    assert_eq!(test.without_network(seconds, true), expected);
    assert_ne!(test.owner(), owner);
    let dials = test.app.dials();
    test.app.take_over();
    test.app.connected();
    assert_eq!(test.app.hellos(), [TAKEOVER]);
    assert_eq!(test.app.dials(), dials + 1);
    assert_eq!(test.owner(), owner);
}

/// Nobody has noticed the loss yet, so nothing is dialled.
#[test]
fn a_paired_app_keeps_its_desktop_after_3_seconds_without_network() {
    returns_after(3, &[(3, Step::NetworkBack), (3, Step::Desktop)]);
}

#[test]
fn a_paired_app_keeps_its_desktop_after_3_seconds_with_a_visitor_waiting() {
    let mut test = Loss::new();
    let owner = test.owner();
    let expected = [
        (2, Step::Visitor(Seen::Refused(Refusal::InUse))),
        (3, Step::NetworkBack),
        (3, Step::Desktop),
    ];
    assert_eq!(test.without_network(3, true), expected);
    assert_eq!(test.owner(), owner);
}

/// The first dial comes 4 seconds after the loss was noticed.
#[test]
fn a_paired_app_returns_after_8_seconds_without_network() {
    returns_after(8, &[
        (6, Step::Lost),
        (8, Step::NetworkBack),
        (10, Step::Dial),
        (10, Step::Hello(BY_ITSELF)),
        (10, Step::Desktop),
    ]);
}

#[test]
fn a_paired_app_asks_after_8_seconds_when_a_visitor_was_faster() {
    asks_after(8, &[
        (6, Step::Lost),
        (7, Step::Visitor(Seen::Connected("Office".into()))),
        (8, Step::NetworkBack),
        (10, Step::Dial),
        (10, Step::Hello(BY_ITSELF)),
        (10, Step::Question),
    ]);
}

/// The first dial is still waiting for an answer and gets it.
#[test]
fn a_paired_app_returns_after_20_seconds_without_network() {
    returns_after(20, &[
        (6, Step::Lost),
        (10, Step::Dial),
        (20, Step::NetworkBack),
        (20, Step::Hello(BY_ITSELF)),
        (20, Step::Desktop),
    ]);
}

#[test]
fn a_paired_app_asks_after_20_seconds_when_a_visitor_was_faster() {
    asks_after(20, &[
        (6, Step::Lost),
        (7, Step::Visitor(Seen::Connected("Office".into()))),
        (10, Step::Dial),
        (20, Step::NetworkBack),
        (20, Step::Hello(BY_ITSELF)),
        (20, Step::Question),
    ]);
}

/// The first dial has failed, and the next one comes 8 seconds after that.
#[test]
fn a_paired_app_returns_after_25_seconds_without_network() {
    returns_after(25, &[
        (6, Step::Lost),
        (10, Step::Dial),
        (22, Step::DialFailed),
        (25, Step::NetworkBack),
        (30, Step::Dial),
        (30, Step::Hello(BY_ITSELF)),
        (30, Step::Desktop),
    ]);
}

#[test]
fn a_paired_app_asks_after_25_seconds_when_a_visitor_was_faster() {
    asks_after(25, &[
        (6, Step::Lost),
        (7, Step::Visitor(Seen::Connected("Office".into()))),
        (10, Step::Dial),
        (22, Step::DialFailed),
        (25, Step::NetworkBack),
        (30, Step::Dial),
        (30, Step::Hello(BY_ITSELF)),
        (30, Step::Question),
    ]);
}

/// How far the app is when the network comes back.
#[derive(Clone, Copy, PartialEq)]
enum Back {
    BeforeAnyoneNotices,
    /// The app and the Host have given up the connection.
    Noticed,
    DuringDial,
    DialFailed,
}

/// Every wait of the app and the Host runs in real time here. The network comes
/// back as soon as they are that far, however long it takes them on a busy
/// computer. `without_network` tells what is due after how many seconds.
fn lose_until(back: Back) {
    let mut test = Loss::new();
    let app = test.owner();
    test.app.hellos();
    // Returns what the visitor saw, and the dials and tries from before the loss.
    let lose = |test: &mut Loss, visitor: bool| {
        let noticed = back != Back::BeforeAnyoneNotices;
        let (dials, tries) = (test.app.dials(), test.app.tries());
        let start = Instant::now();
        test.cable.set(true);
        let visitor = visitor.then(|| test.visitor_until_answered(noticed));
        let seen = visitor.map(|visitor| test.app.join("the visitor", visitor));
        if noticed {
            test.app.until("the loss", |ctrl| !ctrl.host_link().is_connected());
        } else {
            test.app.until("a short loss", |_| start.elapsed() >= Duration::from_secs(2));
        }
        if seen.is_none() && noticed {
            test.freed();
        }
        println!("noticed, if at all, {:?} after the loss", start.elapsed());
        if matches!(back, Back::DuringDial | Back::DialFailed) {
            test.app.until("a dial without network", |ctrl| {
                ctrl.host_client.dials() == dials + 1 && ctrl.host_link().is_connecting()
            });
            let dial = Instant::now();
            // Shown only if the test fails.
            println!("the dial starts {:?} after the loss", start.elapsed());
            test.app.until("its end", |ctrl| {
                let failed = matches!(ctrl.host_link(), HostLink::Error(_));
                assert!(!failed || back == Back::DialFailed, "the dial ended early");
                failed || back == Back::DuringDial && dial.elapsed() >= Duration::from_secs(4)
            });
            // It was only one dial, and nothing else took long.
            assert!(dial.elapsed() < Duration::from_secs(2 * DIAL - 4), "{:?}", dial.elapsed());
        }
        println!("the network comes back {:?} after the loss", start.elapsed());
        test.restore();
        (seen, (dials, tries))
    };
    // The next dial finds the Host, or the one on its way does. A Host that is
    // reached gets one Hello, also if a visitor has the desktop.
    let found = |test: &mut Loss, (dials, tries)| {
        let expected = match back {
            Back::BeforeAnyoneNotices => 0,
            Back::Noticed | Back::DuringDial => 1,
            Back::DialFailed => 2,
        };
        // A dial is counted a moment before it tries the network.
        test.app.until("one try for each dial", |ctrl| {
            let tried = ctrl.codes.device.tries.load(Ordering::SeqCst) - tries;
            tried == ctrl.host_client.dials() - dials
        });
        assert_eq!(test.app.dials() - dials, expected, "dials since the loss");
        let hellos = if back == Back::BeforeAnyoneNotices { &[][..] } else { &[BY_ITSELF] };
        assert_eq!(test.app.hellos(), hellos);
    };
    let (_, before) = lose(&mut test, false);
    test.returned();
    assert_eq!(test.owner(), app);
    test.app.act(|ctrl, _| assert!(!ctrl.took_over && ctrl.session_panel().is_none()));
    found(&mut test, before);

    let (seen, before) = lose(&mut test, true);
    if back == Back::BeforeAnyoneNotices {
        assert_eq!(seen, Some(Seen::Refused(Refusal::InUse)));
        test.returned();
        assert_eq!(test.owner(), app);
    } else {
        assert_eq!(seen, Some(Seen::Connected("Office".into())));
        test.app.until("the question", |ctrl| {
            matches!(ctrl.session_panel(), Some(Panel::TakeOver { .. }))
        });
        assert_ne!(test.owner(), app);
    }
    // Whatever the app did by itself, it never asked for a takeover.
    found(&mut test, before);
    test.app.act(|ctrl, _| assert!(!ctrl.took_over));
    if back != Back::BeforeAnyoneNotices {
        test.app.take_over();
        test.returned();
        assert_eq!(test.owner(), app);
        assert_eq!(test.app.hellos(), [TAKEOVER]);
    }
}

#[test]
fn releasing_the_previous_window_cannot_disconnect_a_reopened_desktop() {
    let (host, mut app) = (host("Office"), App::new());
    app.enter(host.way(), &code(&host, Purpose::LongTerm));
    app.connected();
    let old = app.act(|ctrl, cx| {
        let old = ctrl.session_window.unwrap();
        ctrl.exit_desktop_session("test", cx);
        old
    });
    app.freed(&host);
    app.act(|ctrl, cx| ctrl.open_or_focus_session_window(ControlState::Controlling, cx));
    // Delayed GPUI disposal can arrive after the next dial has begun.
    app.app.update(|cx| {
        old.update(cx, |_, window, _| window.remove_window()).unwrap();
    });
    app.act(|ctrl, _| assert!(ctrl.is_session_open(), "{:?}", ctrl.host_link()));
    app.connected();
}

#[test]
fn a_real_loss_before_anyone_notices() {
    lose_until(Back::BeforeAnyoneNotices);
}

#[test]
fn a_real_loss_until_both_sides_noticed() {
    lose_until(Back::Noticed);
}

#[test]
fn a_real_loss_that_ends_during_a_dial() {
    lose_until(Back::DuringDial);
}

#[test]
fn a_real_loss_until_a_dial_has_failed() {
    lose_until(Back::DialFailed);
}

/// A visitor whose app is stuck before it can ask holds up nothing: the network
/// returns in time, and so does the app.
#[test]
fn a_real_loss_with_a_visitor_who_is_held_up() {
    let mut test = Loss::new();
    let app = test.owner();
    test.app.hellos();
    let (go, held) = tokio::sync::oneshot::channel();
    let (guest, record) = (test.guest.clone(), test.record.clone());
    let visitor = shared_runtime().spawn(async move {
        held.await.unwrap();
        guest.open(&record, Opening::default()).await
    });
    test.cable.set(true);
    test.freed();
    test.restore();
    test.returned();
    assert!(!visitor.is_finished());
    go.send(()).unwrap();
    assert_eq!(test.app.join("the visitor", visitor), Seen::Refused(Refusal::InUse));
    assert_eq!(test.owner(), app);
    let hellos = test.app.hellos();
    assert!(!hellos.is_empty() && hellos.iter().all(|hello| *hello == BY_ITSELF), "{hellos:?}");
    test.app.act(|ctrl, _| assert!(!ctrl.took_over && ctrl.session_panel().is_none()));
}

/// The first connection to a Host with another relay finds the new route. All
/// later ones use it, without asking the directory again.
#[test]
fn a_new_relay_serves_files_then_the_question_and_the_takeover() {
    use crate::transport::{
        FileTransferConnection,
        code::tests::relay,
        directory::{
            TEST_DIRECTORY,
            tests::{http, record, serve},
        },
        file_transfer::FileTransferClientEvent as File,
    };

    let rt = shared_runtime();
    let ((old_server, old), (_new_server, new)) = rt.block_on(async { (relay().await, relay().await) });
    let (mut host, mut app) = (host("Office"), App::new());
    app.enter(host.way(), &code(&host, Purpose::LongTerm));
    app.connected();
    let key = host.key();
    let ticket = |url: &deskpane_iroh::RelayUrl| {
        let addr = deskpane_iroh::EndpointAddr::new(key.public()).with_relay_url(url.clone());
        format!("{}{}", deskpane_iroh::PREFIX, deskpane_iroh::EndpointTicket::new(addr))
    };
    // The saved pairing knows only the relay from before.
    app.act(|ctrl, cx| {
        ctrl.exit_desktop_session("test", cx);
        let known = PairedHostRecord { address: ticket(&old), ..ctrl.store_data.hosts[0].clone() };
        ctrl.pairings.pair(known, None, 0);
    });
    crate::transport::client::host_runtime().block_on(host.use_relay(&new));
    drop(old_server);
    // A directory names only encrypted relays. Tests read this as the local one.
    let named = new.to_string().replacen("http:", "https:", 1);
    let answer = http(200, "", &format!(r#"{{"record":"{}"}}"#, record(&key, 1, &named)));
    let (directory, asked) = rt.block_on(serve(answer));
    TEST_DIRECTORY.set(Some(directory));
    app.restart();
    TEST_DIRECTORY.set(None);

    let (files, events) = app.act(|ctrl, _| {
        FileTransferConnection::new(
            ctrl.store_data.hosts[0].clone(),
            ctrl.store_data.client_id.clone(),
            "Client".into(),
            ctrl.host_client.transport(),
            Default::default(),
        )
    });
    files.connect(None);
    app.until("the files over the new relay", |_| {
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| match event.event {
            File::Ready(_) => true,
            File::Disconnected { reason, .. } => panic!("{reason}"),
            _ => false,
        })
    });
    let relays = |host: &PairedHostRecord| {
        let ticket = host.address.strip_prefix(deskpane_iroh::PREFIX).unwrap();
        deskpane_iroh::parse_ticket(ticket).unwrap().relay_urls().cloned().collect::<HashSet<_>>()
    };
    let both = HashSet::from([old, new]);
    app.until("the saved relay", |ctrl| {
        relays(&ctrl.store_data.hosts[0]) == both && relays(&ctrl.pairings.store().load().hosts[0]) == both
    });
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    let (guest, visit) = visitor(&host);
    let seen = rt.block_on(guest.open(&visit, Opening::default()));
    assert_eq!(seen, Seen::Connected("Office".into()));
    app.act(|ctrl, cx| ctrl.open_or_focus_session_window(ControlState::Controlling, cx));
    app.until("the question", |ctrl| ctrl.guest_question().is_some());
    app.take_over();
    app.connected();
    assert_eq!(rt.block_on(guest.next()), Seen::Refused(Refusal::TakenOver));
    assert_eq!(app.hellos(), [(false, false), TAKEOVER]);
    // Neither of the two desktops asked for a way to the Host.
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event.event, File::Disconnected { .. }), "{event:?}");
    }
}

/// The Host gives the desktop free during the loss. The app notices the loss
/// too, or only hears of it afterwards.
fn lose_desktop(app_notices: bool) {
    let mut test = Loss::new();
    let lose = |test: &mut Loss| {
        test.cable.set(true);
        test.freed();
        if app_notices {
            test.dialling();
        }
    };
    let app = test.owner();
    let dials = test.app.dials();
    lose(&mut test);
    test.restore();
    if !app_notices {
        // Its own old connection does not refuse the first dial, or the next
        // one would come only 8 seconds later.
        test.app.until("its desktop after one dial", |ctrl| {
            assert!(ctrl.host_client.dials() <= dials + 1);
            ctrl.host_link().is_connected() && ctrl.host_client.dials() == dials + 1
        });
    }
    test.returned();
    assert_eq!(test.owner(), app);
    test.app.act(|ctrl, _| assert!(!ctrl.took_over));

    lose(&mut test);
    assert_eq!(test.visitor_asks(), Seen::Connected("Office".into()));
    let visitor = test.owner();
    assert!(visitor.is_some() && visitor != app);
    test.restore();
    let question = |ctrl: &AppController| {
        matches!(ctrl.session_panel(), Some(Panel::TakeOver { .. }))
            && matches!(ctrl.host_link(), HostLink::Error(_))
    };
    test.app.until("the question", question);
    // It stays with the visitor until somebody clicks, however long it takes.
    test.app.act(|ctrl, _| {
        assert!(ctrl.lifecycle.reconnect_delay(true, false).is_none());
        ctrl.last_disconnect_at = Some(Instant::now() - Duration::from_secs(60));
    });
    for _ in 0..60 {
        test.app.app.executor().advance_clock(Duration::from_secs(1));
        test.app.app.run_until_parked();
        test.app.act(|ctrl, _| assert!(question(ctrl) && !ctrl.took_over));
    }
    assert_eq!(test.owner(), visitor);
    test.app.take_over();
    let guest = test.guest.clone();
    let ended = shared_runtime().spawn(async move { guest.next().await });
    let ended = test.app.join("the end of the visit", ended);
    assert_eq!(ended, Seen::Refused(Refusal::TakenOver));
    test.returned();
    assert_eq!(test.owner(), app);
    test.app.act(|ctrl, _| assert!(ctrl.took_over));
}

#[test]
fn a_paired_app_returns_after_the_host_gave_its_desktop_free() {
    lose_desktop(false);
}

#[test]
fn a_paired_app_returns_after_it_dialled_without_network() {
    lose_desktop(true);
}

/// A visitor with the desktop, behind a cable.
struct Away {
    host: Host,
    app: App,
    cable: Cable,
    visit: crate::transport::IrohTransport,
}

impl Away {
    fn new(host: Host) -> Self {
        let (cable, mut app) = (Cable::new(host.quic()), App::new());
        let code = code(&host, Purpose::Temporary);
        let granted = crate::transport::code::tests::enter(host.way(), &code);
        let granted = shared_runtime().block_on(granted).unwrap();
        let visit = granted.visit.unwrap().only_v6();
        app.act(|ctrl, cx| {
            let record = PairedHostRecord { address: host.behind(cable.near), ..granted.record };
            let id = record.host_id.clone();
            ctrl.add_visit(record, Arc::new(visit.clone()));
            ctrl.reconnect_visit(&id, cx);
        });
        app.connected();
        Self { host, app, cable, visit }
    }

    /// Cuts the cable. The app notices it at once and the Host does not. From
    /// now on the time of reconnects moves only with `pass`.
    fn lose(&mut self) {
        self.cable.set(true);
        self.app.notice_loss();
        assert!(owner(&self.host.rt).is_some());
    }

    fn freed(&mut self) {
        self.app.freed(&self.host);
    }
}

#[test]
fn a_visitor_returns_from_another_network_after_3_seconds() {
    // Slower than usual, so that the visitor surely meets its old connection.
    let host = Host::start_with("Guest room", |rt| rt.heartbeat_timeout = Duration::from_secs(15));
    let mut test = Away::new(crate::transport::client::host_runtime().block_on(host));
    test.lose();
    test.app.pass(Duration::from_secs(3));
    test.app.act(|ctrl, _| assert!(matches!(ctrl.host_link(), HostLink::Error(_))));

    // The old way never works again, so nothing tells the Host.
    let other = Cable::new(test.host.quic());
    let address = test.host.behind(other.near);
    let transport = Arc::new(test.visit.clone().only_v6());
    test.app.act(|ctrl, _| {
        ctrl.visits[0].record.address = address;
        ctrl.visits[0].transport = Some(transport);
    });
    test.app.pass(Duration::from_secs(1));
    test.app.until("its old connection", |ctrl| ctrl.visit_waits());
    assert!(owner(&test.host.rt).is_some());
    test.freed();
    test.app.act(|ctrl, _| assert!(ctrl.visit_waits()));
    test.app.pass(Duration::from_secs(1));
    test.app.connected();
    // The usual time of the Host fits well into the time of the retries.
    let usual = Duration::from_millis(deskpane_protocol::DEFAULT_HEARTBEAT_TIMEOUT_MS.into());
    assert!(usual + Duration::from_secs(4) < OWN_CONNECTION);
}

#[test]
fn a_visitor_returns_after_8_seconds_without_network() {
    let mut test = Away::new(host("Guest room"));
    let expected = [
        (6, Step::Lost),
        (8, Step::NetworkBack),
        (10, Step::Dial),
        (10, Step::Hello(BY_ITSELF)),
        (10, Step::Desktop),
    ];
    let line = (&test.host, &test.cable);
    assert_eq!(without_network(&mut test.app, line, 8, None), expected);
}

#[test]
fn a_visitor_returns_after_a_short_loss_of_the_network() {
    let mut test = Away::new(host("Guest room"));
    test.cable.set(true);
    test.app.until("the end", |ctrl| matches!(ctrl.host_link(), HostLink::Error(_)));
    let panel = test.app.panel();
    assert!(matches!(&panel, Panel::Visit { over: false, problem: None, .. }), "{panel:?}");
    test.cable.set(false);
    test.app.connected();
}

#[cfg(windows)]
#[test]
fn dxgi_static_desktop_waits_for_the_ninth_sample_before_enabling_input() {
    use crate::transport::media::EMBEDDED_CURSOR_TAG;
    use gpui_d3d11::video::PresentQueue;
    use std::{cell::Cell, rc::Rc};

    struct Viewer {
        ctrl: Entity<AppController>,
        redraws: Rc<Cell<u32>>,
    }
    impl gpui_kit::Render for Viewer {
        fn render(
            &mut self, _: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            // Track controller changes just like SessionWindowView. Count
            // software redraws without generating any more DXGI submissions.
            let _ = self.ctrl.read(cx);
            self.redraws.set(self.redraws.get() + 1);
            gpui_kit::div()
        }
    }

    let mut app = App::new();
    let mut queue = PresentQueue::default();
    let redraws = Rc::new(Cell::new(0));
    let _viewer = app.app.add_window(|_, _| Viewer {
        ctrl: app.ctrl.clone(),
        redraws: redraws.clone(),
    });
    let health = deskpane_protocol::VideoHealth {
        epoch: 7,
        latest: Some(1),
        ordinary: Some(true),
        input_epoch: Some(55),
        repair: false,
        preview: None,
        window: None,
    };
    app.act(|ctrl, _| {
        ctrl.video_router.network_video_active = true;
        ctrl.stream.legacy = false;
        ctrl.stream.desktop_input = true;
        ctrl.hud_visible = true; // Keep native keyboard capture off in this headless test.
        ctrl.input_controller.set_host_state(true, true);
        ctrl.input_controller.set_user_control_enabled(true);
        ctrl.input_controller.set_window_focused(true);
        ctrl.input_controller.set_video_signal_active(false);
        ctrl.stream.update(health, Instant::now(), 0);
        ctrl.stream.picked(1);
        let trace = ctrl.stream.surface_trace(
            EMBEDDED_CURSOR_TAG | (7 << 16) | 1, 0, 0.,
            &ctrl.host_client, &ctrl.av_sync, &ctrl.bridge,
            ctrl.shared_video.frame_wakeup_tx.clone(),
        ).unwrap();
        queue.submitted(Some(8), trace);
    });
    // Exercise the controller's real 200 ms timer and UI notification.
    // The host renews health but sends no new picture.
    for sample in 1..=9 {
        app.act(|ctrl, _| ctrl.stream.update(health, Instant::now(), 0));
        let matched = sample == 9;
        assert_eq!(queue.displayed(matched.then_some(8), sample as f64), !matched);
        let before = redraws.get();
        app.app.executor().advance_clock(Duration::from_millis(200));
        app.app.run_until_parked();
        assert!(redraws.get() > before);
        app.act(|ctrl, _| {
            assert!(ctrl.stream.caught_up());
            assert_eq!(ctrl.stream.presentation_delayed(), sample == 8);
            assert_eq!(ctrl.stream.receipt().map(|f| (f.epoch, f.seq)), matched.then_some((7, 1)));
            assert_eq!(ctrl.stream.presented_cursor(), matched);
            assert_eq!(ctrl.input_controller.video_epoch, matched.then_some(55));
            assert_eq!(ctrl.input_controller.video_signal_active, matched);
            assert_eq!(ctrl.input_controller.is_forwarding_active(), matched);
        });
    }
}
