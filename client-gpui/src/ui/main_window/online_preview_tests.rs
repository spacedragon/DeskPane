//! From "a Host comes online" to the picture on its device page. The main
//! window, its presence check, the pairing, the desktop session and QUIC are
//! real. The desktop of the Host exists only in memory, and every process has
//! a temporary profile and binds to loopback only.
use super::{AppController, MainWindowView, Reach};
use crate::{
    bridge::NativeBridge, model::state::ControlState, platform::local_host::LocalHostControl,
    transport::client::shared_runtime, ui::local_host::LocalHostPanel,
};
use deskpane_host::{
    config::HostStore, desktop::mock::MockDesktopBackend, iroh_server::IrohServer,
    preview::frost_bgra, session::HostRuntime,
};
use gpui_kit::{AppContext as _, Entity, RenderImage, TestAppContext, VisualTestContext};
use std::{
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

const PHASE: &str = "DESKPANE_TEST_PREVIEW_PHASE";

// Exercise StartStream / StopStream over QUIC, but never capture a display.
#[derive(Default)]
struct Video {
    starts: AtomicUsize,
    modes: Arc<std::sync::Mutex<Vec<deskpane_protocol::StreamCursorMode>>>,
    stops: Arc<AtomicUsize>,
}

struct Producer {
    modes: Arc<std::sync::Mutex<Vec<deskpane_protocol::StreamCursorMode>>>,
    stops: Arc<AtomicUsize>,
    sink: deskpane_host::video_stream::VideoSink,
}

impl deskpane_host::video_stream::VideoStreamProducerHandle for Producer {
    fn request_idr(&self) {}
    fn set_cursor_mode(&self, mode: deskpane_protocol::StreamCursorMode) {
        self.modes.lock().unwrap().push(mode);
        self.sink.push(deskpane_media_win::StreamPipelineEvent::CursorMode(mode));
    }
    fn stop(&self) {
        self.stops.fetch_add(1, SeqCst);
    }
}

impl deskpane_host::video_stream::VideoStreamProvider for Video {
    fn supports_local_synced_cursor(&self) -> bool {
        true
    }

    fn start_stream(
        &self,
        config: deskpane_media_win::StreamPipelineConfig,
        sink: deskpane_host::video_stream::VideoSink,
    ) -> Result<Box<dyn deskpane_host::video_stream::VideoStreamProducerHandle>, String> {
        self.modes.lock().unwrap().push(config.cursor_mode);
        self.starts.fetch_add(1, SeqCst);
        sink.push(deskpane_media_win::StreamPipelineEvent::Started {
            cursor_mode: config.cursor_mode,
            stream_id: config.stream_id,
            codec: deskpane_protocol::VideoCodec::Hevc,
            tier: deskpane_media_win::EncoderTier::Nvenc,
            width: 1280,
            height: 720,
            fps: 30,
        });
        Ok(Box::new(Producer { modes: self.modes.clone(), stops: self.stops.clone(), sink }))
    }
}

struct Host {
    video: Option<Arc<Video>>,
    store: HostStore,
    desktop: Arc<MockDesktopBackend>,
    /// Captures so far.
    taken: Arc<AtomicUsize>,
    running: Option<(Arc<HostRuntime>, IrohServer)>,
}

impl Host {
    fn new(dir: &Path) -> Self {
        let (desktop, taken) =
            (Arc::new(MockDesktopBackend::default()), Arc::new(AtomicUsize::new(0)));
        let host = Self {
            video: None,
            store: HostStore::new(dir).unwrap(),
            desktop,
            taken,
            running: None,
        };
        host.locked(false);
        host
    }

    fn locked(&self, locked: bool) {
        let taken = self.taken.clone();
        *self.desktop.preview.lock().unwrap() = Some(Box::new(move || {
            if locked {
                return Err("locked".into());
            }
            // Each picture has another shade.
            let shade = 60 + 40 * taken.fetch_add(1, SeqCst) as u8;
            Ok(frost_bgra(128, 80, 512, &[shade; 128 * 80 * 4]).unwrap())
        }));
    }

    /// Returns its address.
    fn start(&mut self) -> String {
        shared_runtime().block_on(async {
            let state = self.store.load_state().unwrap();
            use deskpane_host::virtual_display::{
                Manager, MemoryLedger, VirtualDisplays, mock::MockBackend,
            };
            let mut runtime =
                HostRuntime::new(self.store.clone(), state, self.desktop.clone(), None);
            if let Some(video) = self.video.clone() {
                runtime.video_stream_provider = Some(video);
            }
            runtime.file_transfer_root = Some(self.store.dir().join("test-files"));
            std::fs::create_dir_all(runtime.file_transfer_root.as_ref().unwrap()).unwrap();
            // Like the Windows service, the Host can open a desktop without
            // an active display. The test controls when an output appears.
            runtime.virtual_display = Some(VirtualDisplays::new(Manager::new(
                Box::new(MockBackend::with(|s| s.owned_config = true)),
                Box::new(MemoryLedger::default()),
            )));
            let host = Arc::new(runtime);
            let server =
                IrohServer::start_with_options(host.clone(), 0, true).await.unwrap().unwrap();
            while server.status().ticket.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let ticket = server.status().ticket.unwrap();
            self.running = Some((host, server));
            format!("iroh:{ticket}")
        })
    }

    fn stop(&mut self) {
        let (_, server) = self.running.take().unwrap();
        shared_runtime().block_on(server.shutdown());
    }

    fn runtime(&self) -> &Arc<HostRuntime> {
        &self.running.as_ref().unwrap().0
    }
}

struct Page<'a> {
    view: Entity<MainWindowView>,
    ctrl: Entity<AppController>,
    cx: &'a mut VisualTestContext,
}

impl Page<'_> {
    fn preview(&mut self) -> Option<Arc<RenderImage>> {
        self.ctrl.read_with(self.cx, |ctrl, _| ctrl.home_preview().map(|(image, _)| image))
    }

    /// What the clock of the window does every three seconds.
    fn tick(&mut self) {
        self.ctrl.update(self.cx, |ctrl, cx| {
            ctrl.fetch_previews(cx);
        });
        // The clock of the controller, which also drops images.
        self.cx.executor().advance_clock(Duration::from_millis(200));
        self.cx.run_until_parked();
    }

    #[track_caller]
    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let start = Instant::now();
        while !done(self) {
            assert!(start.elapsed() < Duration::from_secs(40), "timed out: {what}");
            self.tick();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// One whole round of the presence check.
    fn check(&mut self) {
        self.view.update(self.cx, |view, cx| view.check_presence(cx));
        self.until("presence", |p| {
            p.view.read_with(p.cx, |view, _| !view.presence.checking && !view.presence.again)
        });
    }

    fn reach(&mut self) -> Option<Reach> {
        self.view
            .read_with(self.cx, |view, _| view.presence.answers.0.values().next().map(|(r, _)| *r))
    }

    /// The Host answers at another port after it was started again. In real
    /// life its announcement on the LAN says so.
    fn moved(&mut self, address: String) {
        self.ctrl.update(self.cx, |ctrl, _| {
            let store = crate::model::store::PairingStore::open_default();
            let mut saved = store.load();
            let mut record = saved.hosts[0].clone();
            record.address = address;
            saved = store.upsert_host(record, &saved).unwrap();
            ctrl.store_data = saved;
        });
    }

    fn previews(&mut self, on: bool) {
        self.ctrl.update(self.cx, |ctrl, _| ctrl.set_keeps_last_picture(on).unwrap());
        self.tick();
    }
}

fn files(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if entry.file_type().unwrap().is_dir() {
            files(&entry.path(), found);
        } else {
            found.push(entry.path());
        }
    }
}

#[test]
fn a_paired_host_shows_one_preview_each_time_it_is_online() {
    let (profile, host) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let user = tempfile::tempdir().unwrap();
    // The client is a new process each time, with the same profile.
    for phase in [
        "first",
        "cursor",
        "headless",
        "legacy",
        "desktop-live",
        "terminal-live",
        "files-live",
        "terminal",
        "files",
        "again",
        "revoked",
        "settings",
        "settings-restart",
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ui::main_window::presence::online_preview_tests::client"])
            .args(["--ignored", "--nocapture"])
            .env(PHASE, phase)
            .env("DESKPANE_TEST_PREVIEW_HOST", host.path())
            .env(crate::platform::PROFILE_VAR, profile.path())
            .env("HOME", user.path())
            // No user shell or startup files. The PTY receives no input.
            .env("SHELL", "/bin/cat")
            .env("DESKPANE_LOOPBACK_ONLY", "1")
            .env_remove("DESKPANE_PASTEBOARD")
            .output()
            .unwrap();
        let text =
            String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && text.contains("1 passed"), "{phase}: {text}");
        let mut found = Vec::new();
        files(profile.path(), &mut found);
        files(host.path(), &mut found);
        for file in found {
            let bytes = std::fs::read(&file).unwrap();
            let image = [&b"\xff\xd8\xff"[..], b"\x89PNG", b"BM", b"RIFF"];
            assert!(!image.iter().any(|magic| bytes.starts_with(magic)), "{file:?}");
            assert!(!bytes.windows(7).any(|w| w == b"frost1:"), "{file:?}");
        }
    }
}

#[test]
#[ignore = "started by a_paired_host_shows_one_preview_each_time_it_is_online"]
fn client() {
    NativeBridge::isolate_test_process();
    let Ok(phase) = std::env::var(PHASE) else {
        return;
    };
    let profile = crate::platform::profile_dir();
    // This computer is no Host itself.
    let own = HostStore::new(profile.join("Host")).unwrap();
    let mut state = own.load_state().unwrap();
    state.control_enabled = false;
    own.save_state(&state).unwrap();

    let mut host = Host::new(Path::new(&std::env::var_os("DESKPANE_TEST_PREVIEW_HOST").unwrap()));
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    let panel = app.new(|cx| LocalHostPanel::new(Arc::new(LocalHostControl::default()), cx));
    let (view, cx) = {
        let ctrl = ctrl.clone();
        app.add_window_view(move |window, cx| MainWindowView::new(ctrl, panel, window, cx))
    };
    let mut page = Page { view, ctrl, cx };
    page.cx.run_until_parked();
    assert!(page.preview().is_none(), "nothing from an earlier process");

    match phase.as_str() {
        "first" => first(&mut page, &mut host),
        "cursor" => cursor_handoffs(&mut page, &mut host),
        "headless" => headless(&mut page, &mut host),
        "legacy" => legacy(&mut page, &mut host),
        "settings" => settings(&mut page, &profile),
        "settings-restart" => page.ctrl.read_with(page.cx, |c, _| {
            assert!(!c.keeps_last_picture() && !c.prefs_store.preview_save_pending());
        }),
        "desktop-live" | "terminal-live" | "files-live" => withdrawn(&mut page, &mut host, &phase),
        "terminal" | "files" => refused(&mut page, &mut host, &phase),
        "again" => again(&mut page, &mut host),
        "revoked" => {
            let address = host.start();
            page.moved(address);
            page.check();
            assert_eq!(page.reach(), Some(Reach::Online));
            wait(&mut page, Duration::from_secs(3));
            assert!(page.preview().is_none());
            assert_eq!(host.taken.load(SeqCst), 0, "the desktop was not even looked at");
        }
        other => panic!("{other}"),
    }
    page.ctrl.update(page.cx, |ctrl, _| shared_runtime().block_on(ctrl.shutdown()));
}

fn wait(page: &mut Page, time: Duration) {
    let end = Instant::now() + time;
    page.until("time", |_| Instant::now() >= end);
}

fn first(page: &mut Page, host: &mut Host) {
    // Just paired: the preview comes by itself, without opening the desktop.
    host.start();
    // Use the loopback address exchange to obtain the actual QUIC pairing.
    // Nearby approval requires a private LAN interface.
    let identity = host.store.load_or_generate_tls("Test").unwrap();
    let tls = shared_runtime()
        .block_on(deskpane_host::server::start_tls_server(
            "127.0.0.1:0",
            &identity,
            host.runtime().clone(),
        ))
        .unwrap();
    let code = shared_runtime()
        .block_on(host.runtime().create_code(deskpane_code::Purpose::LongTerm, false))
        .unwrap();
    page.ctrl.update(page.cx, |ctrl, _| ctrl.pair_without_opening(tls.local_addr.port(), code));
    shared_runtime().block_on(tls.shutdown());
    page.until("a preview after pairing", |p| p.preview().is_some());
    let shown = page.preview().unwrap();
    let link = page.ctrl.read_with(page.cx, |ctrl, _| ctrl.host_link().clone());
    assert!(!link.is_connected() && !link.is_connecting(), "no session");
    assert!(host.desktop.recorded_inputs().is_empty() && host.desktop.wakes() == 0);

    // Not again while it stays online, also when it is locked meanwhile.
    host.locked(true);
    for _ in 0..3 {
        page.check();
    }
    assert_eq!(page.reach(), Some(Reach::Online));

    // An open desktop keeps it, and so does the end of the session.
    let same = |p: &mut Page| p.preview().is_some_and(|image| Arc::ptr_eq(&image, &shown));
    assert!(same(page));
    page.ctrl
        .update(page.cx, |ctrl, cx| ctrl.open_or_focus_session_window(ControlState::ViewOnly, cx));
    page.until("a session", |p| p.ctrl.read_with(p.cx, |ctrl, _| ctrl.host_link().is_connected()));
    page.check();
    wait(page, Duration::from_secs(1));
    assert!(same(page), "during a session");
    page.ctrl.update(page.cx, |ctrl, cx| ctrl.exit_desktop_session("test", cx));
    page.until("the end", |p| p.ctrl.read_with(p.cx, |ctrl, _| !ctrl.host_link().is_connected()));
    page.check();
    assert!(same(page), "after a session");
    assert_eq!(host.taken.load(SeqCst), 1);

    // Turning previews off hides it at once. On again asks once more, and
    // while the Host is locked there is none, not the old one.
    page.previews(false);
    assert!(page.preview().is_none());
    page.previews(true);
    wait(page, Duration::from_secs(2));
    assert!(page.preview().is_none());
    host.locked(false);
    page.until("a preview after the unlock", |p| p.preview().is_some());
    assert_eq!(host.taken.load(SeqCst), 2);
    assert!(!same(page));

    // Gone with the Host, and a new one when it is back.
    host.stop();
    page.until("offline", |p| {
        p.check();
        p.reach() == Some(Reach::NotFound)
    });
    assert!(page.preview().is_none());
    let address = host.start();
    page.moved(address);
    page.check();
    page.until("a preview after the return", |p| p.preview().is_some());
    assert_eq!(host.taken.load(SeqCst), 3);
}

fn again(page: &mut Page, host: &mut Host) {
    page.check();
    assert!(page.preview().is_none(), "the Host is offline");
    let address = host.start();
    page.moved(address);
    page.check();
    page.until("a preview", |p| p.preview().is_some());
    assert_eq!(host.taken.load(SeqCst), 1);

    // The Host ends the pairing. The next contact, here an attempt to open the
    // desktop, takes the preview away for good.
    let runtime = host.runtime().clone();
    let id = shared_runtime()
        .block_on(async { runtime.state.lock().await.paired_clients[0].client_id.clone() });
    assert!(shared_runtime().block_on(runtime.revoke_client(&id)).unwrap());
    page.ctrl
        .update(page.cx, |ctrl, cx| ctrl.open_or_focus_session_window(ControlState::ViewOnly, cx));
    page.until("the refusal", |p| p.preview().is_none());
    page.check();
    page.previews(false);
    page.previews(true);
    wait(page, Duration::from_secs(3));
    assert!(page.preview().is_none());
    assert_eq!(host.taken.load(SeqCst), 1);
}

/// Capture requests observed by the Host after main-window actions.
fn cursor_handoffs(page: &mut Page, host: &mut Host) {
    use crate::{bridge::VideoDeviceInfo, model::state::CursorMode, ui::preferences::Surface};
    use deskpane_protocol::StreamCursorMode::{LocalSynced, RemoteOnly};

    let video = Arc::new(Video::default());
    host.video = Some(video.clone());
    page.moved(host.start());
    page.check();
    let expect = |page: &mut Page, modes: &[_]| {
        let stage = format!("cursor handoff {} to {:?}", modes.len(), modes.last().unwrap());
        page.until(&stage, |_| video.modes.lock().unwrap().len() >= modes.len());
        assert_eq!(video.modes.lock().unwrap().as_slice(), modes);
        page.ctrl.read_with(page.cx, |c, _| {
            // This mock sends statuses without pictures. No request or
            // acknowledgement proves a Host cursor has been displayed.
            assert_eq!(c.cursor_state.mode, CursorMode::LocalSynced);
        });
    };
    let open = |page: &mut Page, mode| {
        page.ctrl.update(page.cx, |c, cx| c.open_or_focus_session_window(mode, cx));
    };
    open(page, ControlState::ViewOnly);
    page.until("connected", |p| p.ctrl.read_with(p.cx, |c, _| c.host_link().is_connected()));
    page.ctrl.update(page.cx, |c, _| c.set_display_hz(60, true));
    expect(page, &[RemoteOnly]);
    open(page, ControlState::Controlling);
    expect(page, &[RemoteOnly, LocalSynced]);
    open(page, ControlState::ViewOnly);
    expect(page, &[RemoteOnly, LocalSynced, RemoteOnly]);
    open(page, ControlState::Controlling);
    expect(page, &[RemoteOnly, LocalSynced, RemoteOnly, LocalSynced]);
    // Register a competing single window on this same Host. The desktop
    // receives the actual revocation over QUIC and changes the live cursor.
    let registry = &host.runtime().remote_apps;
    let (_app, grant, _cancel) = registry.register_app(
        "window".into(), "other".into(), "win:2".into(), Some(29),
    ).unwrap();
    assert!(grant.borrow().read_only);
    registry.takeover("other").unwrap();
    expect(page, &[RemoteOnly, LocalSynced, RemoteOnly, LocalSynced, RemoteOnly]);
    page.ctrl.read_with(page.cx, |c, _| {
        assert!(!c.host_control_enabled && c.input_controller.user_control_enabled);
    });
    open(page, ControlState::ViewOnly);
    let viewer = page.ctrl.read_with(page.cx, |c, _| c.session_window.unwrap().window_id());
    open(page, ControlState::Controlling);
    page.ctrl.update(page.cx, |c, _| {
        assert_eq!(c.session_window.unwrap().window_id(), viewer);
        assert_eq!(c.desired_control_state(), ControlState::ViewOnly);
        assert!(!c.input_controller.user_control_enabled && !c.input_controller.video_signal_active);
        assert_eq!(c.session_toast.as_ref().unwrap().message, deskpane_i18n::waiting_frame());
    });
    // The first health report establishes the video epoch and invalidates
    // earlier signals. This producer sends no pictures, so model one only
    // after the controller has processed that boundary.
    page.until("initial video epoch", |p| p.ctrl.read_with(p.cx, |c, _| c.stream.health.is_some()));
    page.ctrl.update(page.cx, |c, _| {
        assert!(c.start_control_waits_for_picture());
        assert!(c.input_controller.set_video_signal_active(true).is_empty());
        c.sync_native_control_hooks();
    });
    // A subsequent health report must leave the picture usable without
    // transferring control to this viewer.
    let presented = Instant::now();
    page.until("video health after presentation", |p| {
        p.ctrl.read_with(p.cx, |c, _| c.stream.health.is_some_and(|(_, at)| at > presented))
    });
    page.ctrl.read_with(page.cx, |c, _| {
        assert!(c.input_controller.video_signal_active);
        assert_eq!(c.desired_control_state(), ControlState::ViewOnly);
        assert!(!c.host_control_enabled && !c.input_controller.user_control_enabled);
        assert!(c.session_toast.is_none(), "{:?}", c.session_toast);
    });
    assert!(!grant.borrow().read_only);
    assert_eq!(registry.controller_client_id().as_deref(), Some("other"));
    open(page, ControlState::Controlling);
    expect(page, &[RemoteOnly, LocalSynced, RemoteOnly, LocalSynced, RemoteOnly, LocalSynced]);
    assert!(grant.borrow().read_only);
    page.ctrl.read_with(page.cx, |c, _| {
        assert!(c.host_control_enabled);
        assert!(c.session_toast.is_none(), "{:?}", c.session_toast);
    });
    assert_eq!(video.starts.load(SeqCst), 1);
    assert_eq!(video.stops.load(SeqCst), 0);

    page.ctrl.update(page.cx, |c, cx| {
        c.update_video_devices(vec![VideoDeviceInfo { id: "card".into(), ..Default::default() }]);
        c.choose_source(Surface::Session, Some("card"));
        assert!(!c.network_video_active());
        assert_eq!(c.cursor_state.mode, CursorMode::RemoteOnly);
        c.set_relative_mouse_mode(true, cx);
        c.set_relative_mouse_mode(false, cx);
        assert_eq!(c.cursor_state.mode, CursorMode::RemoteOnly);
        c.choose_source(Surface::Session, None);
    });
    expect(page, &[RemoteOnly, LocalSynced, RemoteOnly, LocalSynced, RemoteOnly, LocalSynced, LocalSynced]);
    page.ctrl.update(page.cx, |c, cx| c.exit_desktop_session("test", cx));
}

/// No display at startup. A session makes one available, then hides
/// long enough for streaming to stop and the virtual output to go away.
fn headless(page: &mut Page, host: &mut Host) {
    use deskpane_host::desktop::DesktopBackend;
    let displays = host.desktop.list_displays().unwrap();
    host.desktop.set_displays(Vec::new());
    let video = Arc::new(Video::default());
    host.video = Some(video.clone());
    page.moved(host.start());
    page.check();
    wait(page, Duration::from_secs(1));
    assert_eq!(page.reach(), Some(Reach::Online));
    assert!(page.preview().is_none());
    assert_eq!(host.taken.load(SeqCst), 0);
    assert_eq!(host.desktop.wakes(), 0);
    assert!(host.desktop.list_displays().unwrap().is_empty());
    page.ctrl
        .update(page.cx, |ctrl, cx| ctrl.open_or_focus_session_window(ControlState::ViewOnly, cx));
    page.until("a headless session", |p| {
        p.ctrl.read_with(p.cx, |ctrl, _| ctrl.host_link().is_connected())
    });
    assert_eq!(video.starts.load(SeqCst), 0);
    page.ctrl.update(page.cx, |c, _| {
        assert!(c.host_without_display());
        c.set_display_hz(60, true);
    });
    host.desktop.set_displays(displays);
    page.until("the Host starts the session stream", |_| video.starts.load(SeqCst) == 1);
    // Use the controller's own 3-second timer, without a manual fetch.
    let start = Instant::now();
    while page.preview().is_none() {
        assert!(start.elapsed() < Duration::from_secs(35), "no automatic preview");
        page.cx.executor().advance_clock(Duration::from_millis(200));
        page.cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(20));
    }
    let shown = page.preview().unwrap();
    page.ctrl.update(page.cx, |ctrl, _| {
        assert!(ctrl.network_video_active());
        ctrl.set_session_visible(false);
    });
    page.until("the Host stops hidden video", |_| video.stops.load(SeqCst) > 0);
    assert_eq!(video.starts.load(SeqCst), 1);
    host.desktop.set_displays(Vec::new());
    page.cx.executor().advance_clock(Duration::from_secs(41));
    page.cx.run_until_parked();
    assert!(Arc::ptr_eq(&shown, &page.preview().unwrap()));
    page.ctrl.update(page.cx, |ctrl, cx| ctrl.exit_desktop_session("return", cx));
    page.until("return", |p| p.ctrl.read_with(p.cx, |ctrl, _| !ctrl.host_link().is_connected()));
    page.check();
    assert!(Arc::ptr_eq(&shown, &page.preview().unwrap()));
    assert_eq!(host.taken.load(SeqCst), 1);
}

fn settings(page: &mut Page, profile: &Path) {
    let file = profile.join("client_prefs.json");
    let marker = file.with_extension("previews-off");
    if file.is_file() {
        std::fs::rename(&file, profile.join("previous.json")).unwrap();
    }
    std::fs::create_dir(&file).unwrap();
    std::fs::create_dir(&marker).unwrap();
    page.ctrl.update(page.cx, |c, _| {
        assert!(c.keeps_last_picture());
        assert!(c.set_keeps_last_picture(false).is_err());
        assert!(!c.keeps_last_picture() && c.prefs_store.preview_save_pending());
    });
    std::fs::remove_dir(&file).unwrap();
    std::fs::remove_dir(&marker).unwrap();
    // No second click, preference edit or explicit retry.
    page.until("the preference retry timer", |p| {
        p.ctrl.read_with(p.cx, |c, _| !c.prefs_store.preview_save_pending())
    });
    assert!(file.is_file());
    page.ctrl.read_with(page.cx, |c, _| assert!(!c.keeps_last_picture()));
}

fn legacy(page: &mut Page, host: &mut Host) {
    use crate::transport::HostClientEvent;
    use deskpane_protocol::{VideoHealth, VideoStreamState, VideoStreamStatus};

    host.video = Some(Default::default());
    *host.desktop.preview.lock().unwrap() = None;
    page.moved(host.start());
    page.check();
    page.until("legacy preview negotiation", |p| {
        p.ctrl.read_with(p.cx, |c, _| c.legacy_preview(c.selected_host().unwrap()))
    });
    page.ctrl.update(page.cx, |c, cx| c.open_or_focus_session_window(ControlState::ViewOnly, cx));
    page.until("legacy desktop", |p| p.ctrl.read_with(p.cx, |c, _| c.host_link().is_connected()));
    let report = |c: &mut AppController,
                  cx: &mut gpui_kit::Context<AppController>,
                  seq,
                  ordinary,
                  shade: Option<u8>| {
        c.input_controller.set_video_signal_active(true);
        let health = VideoHealth {
            epoch: 7,
            latest: Some(seq),
            input_epoch: Some(3),
            window: None,
            repair: false,
            ordinary,
            preview: shade.and_then(|s| frost_bgra(128, 80, 512, &[s; 128 * 80 * 4])),
        };
        c.handle_host_event(
            HostClientEvent::VideoHealth(Box::new(health), Instant::now(), 0, 1),
            cx,
        );
    };
    page.ctrl.update(page.cx, |c, cx| {
        assert!(c.desktop_access.frosted_preview && c.host_client.is_current_session(1));
        c.set_display_hz(60, true);
        // The first health report resets video for the new epoch. Model
        // decoder readiness before the eligible report that follows it.
        report(c, cx, 7, None, None);
        report(c, cx, 8, None, Some(60));
        let old = c.home_preview().unwrap().0;
        report(c, cx, 8, Some(false), None);
        assert!(c.home_preview().is_none() && c.desktop_access.frosted_preview);
        report(c, cx, 8, None, Some(60));
        assert!(c.home_preview().is_none());
        report(c, cx, 9, None, Some(110));
        assert!(!Arc::ptr_eq(&old, &c.home_preview().unwrap().0));
        for state in [VideoStreamState::SecureDesktopProtected, VideoStreamState::Running] {
            let status = VideoStreamStatus {
                media_restart: false,
                window_epoch: None,
                stream_id: 0,
                state,
                codec: None,
                encoder_name: None,
                width: None,
                height: None,
                fps: None,
                reason: None,
                chroma: None,
                chroma_reason: None,
                encoder_diagnostics: None,
                cursor_mode: None,
            };
            c.handle_host_event(HostClientEvent::VideoStreamStatus(status), cx);
            assert!(c.home_preview().is_none() && c.desktop_access.frosted_preview);
        }
        report(c, cx, 9, None, Some(110));
        assert!(c.home_preview().is_none());
        report(c, cx, 10, None, None);
        assert!(c.home_preview().is_none());
        report(c, cx, 11, None, Some(180));
        assert!(c.home_preview().is_some());
        report(c, cx, 11, None, Some(180));
        assert!(c.home_preview().is_some(), "a fresh static frame may be renewed");
        report(c, cx, 12, None, None);
        report(c, cx, 12, Some(false), None);
        report(c, cx, 12, None, Some(180));
        assert!(c.home_preview().is_none(), "a protected sequence cannot be replayed");
        for seq in (12..=39992).step_by(10) {
            report(c, cx, seq, Some(false), None);
        }
        report(c, cx, 40002, None, Some(90));
        assert!(c.home_preview().is_some());
        report(c, cx, 65535, Some(false), None);
        report(c, cx, 0, None, Some(120));
        assert!(c.home_preview().is_some());
        // Keep video moving for more than one complete 16-bit wrap while
        // the Host sends no fields. The next eligible one must still work.
        for seq in (1000..110_000).step_by(1000) {
            report(c, cx, seq as u16, None, None);
        }
        report(c, cx, 110_000u32 as u16, None, Some(60));
        assert!(c.home_preview().is_some());
    });
    let (record, client, name, transport) = page.ctrl.read_with(page.cx, |c, _| {
        (
            c.store_data.hosts[0].clone(),
            c.store_data.client_id.clone(),
            c.store_data.client_name.clone(),
            c.host_client.transport(),
        )
    });
    // A second QUIC connection fails the Host's disk check. The original
    // desktop stays open throughout. No new desktop or snapshot is requested.
    let id = host.store.load_state().unwrap().paired_clients[0].client_id.clone();
    shared_runtime().block_on(host.runtime().set_file_transfer_enabled(&id, true)).unwrap();
    shared_runtime().block_on(host.runtime().set_terminal_enabled(&id, true)).unwrap();
    use crate::transport::{
        FileTransferClientEvent as FileEvent, FileTransferConnection,
        TerminalClientEvent as ShellEvent, TerminalConnection,
    };
    for (terminal, base) in [(false, 110_000u32 as u16), (true, 110_010u32 as u16)] {
        let old = page.preview().unwrap();
        let attempt = |page: &mut Page, accepted: bool| {
            if terminal {
                let (shell, events) = TerminalConnection::new(
                    record.clone(),
                    client.clone(),
                    name.clone(),
                    transport.clone(),
                );
                shell.connect((80, 24), None);
                page.until("terminal verification", |_| {
                    events.try_recv().is_ok_and(|e| match e.event {
                        ShellEvent::Ready(_) => accepted,
                        ShellEvent::Disconnected {
                            code: Some(deskpane_protocol::ErrorCode::Unauthorized),
                            ..
                        } => !accepted,
                        _ => false,
                    })
                });
            } else {
                let (files, events) = FileTransferConnection::new(
                    record.clone(),
                    client.clone(),
                    name.clone(),
                    transport.clone(),
                    Default::default(),
                );
                files.connect(None);
                page.until("file verification", |_| {
                    events.try_recv().is_ok_and(|e| match e.event {
                        FileEvent::Ready(_) => accepted,
                        FileEvent::Disconnected {
                            code: Some(deskpane_protocol::ErrorCode::Unauthorized),
                            ..
                        } => !accepted,
                        _ => false,
                    })
                });
            }
        };
        let stale = Instant::now();
        let state = host.store.dir().join("host_state.json");
        let saved = state.with_extension("saved");
        std::fs::rename(&state, &saved).unwrap();
        std::fs::create_dir(&state).unwrap();
        attempt(page, false);
        page.until("discard after failed verification", |p| {
            p.ctrl.read_with(p.cx, |c, _| c.preview_unverified())
        });
        assert!(page.preview().is_none());
        page.ctrl.update(page.cx, |c, cx| {
            assert!(c.desktop_access.frosted_preview && c.host_client.is_current_session(1));
            report(c, cx, base + 1, None, Some(60));
            assert!(c.home_preview().is_none(), "a queued report must not restore the image");
        });
        std::fs::remove_dir(&state).unwrap();
        std::fs::rename(&saved, &state).unwrap();
        transport.pairing_verified(&record, stale);
        page.tick();
        assert!(page.ctrl.read_with(page.cx, |c, _| c.preview_unverified()));
        attempt(page, true);
        page.until("verified without reconnecting the desktop", |p| {
            p.ctrl.read_with(p.cx, |c, _| !c.preview_unverified())
        });
        assert!(page.preview().is_none(), "no preview until a fresh report arrives");
        page.ctrl.update(page.cx, |c, cx| {
            assert!(c.host_link().is_connected() && c.host_client.is_current_session(1));
            report(c, cx, base + 1, None, Some(60));
            assert!(c.home_preview().is_none());
            // A later report can carry identical colors until the original
            // Host sample expires. Expiry is conveyed by an absent field.
            report(c, cx, base + 2, None, Some(60));
            assert!(!Arc::ptr_eq(&old, &c.home_preview().unwrap().0));
            report(c, cx, base + 3, None, None);
            assert!(c.home_preview().is_none());
            report(c, cx, base + 10, None, Some(60));
            assert!(c.home_preview().is_some());
        });
    }
    transport.refusal(
        &record,
        &deskpane_protocol::ErrorMessage {
            code: deskpane_protocol::ErrorCode::Unauthorized,
            message: "deskpane:revoked".into(),
            fatal: true,
        },
    );
    page.until("confirmed revocation", |p| {
        p.ctrl.read_with(p.cx, |c, _| !c.desktop_access.frosted_preview)
    });
    transport.pairing_verified(&record, Instant::now());
    page.tick();
    page.ctrl.update(page.cx, |c, cx| {
        report(c, cx, 110_021u32 as u16, None, Some(190));
        assert!(c.home_preview().is_none());
        c.exit_desktop_session("return", cx);
    });
    assert_eq!(host.taken.load(SeqCst), 0);
}

/// Revoking just one feature leaves the still; removing the pairing while
/// that feature is open must dismiss it without waiting for a periodic check.
fn withdrawn(page: &mut Page, host: &mut Host, kind: &str) {
    use crate::transport::{
        FileTransferClientEvent as FileEvent, FileTransferConnection,
        TerminalClientEvent as ShellEvent, TerminalConnection,
    };

    let saved = host.store.load_state().unwrap();
    let id = &saved.paired_clients[0].client_id;
    page.moved(host.start());
    page.check();
    page.until("preview before live withdrawal", |p| p.preview().is_some());
    let still = page.preview().unwrap();
    let (record, client, name, transport) = page.ctrl.read_with(page.cx, |ctrl, _| {
        (
            ctrl.store_data.hosts[0].clone(),
            ctrl.store_data.client_id.clone(),
            ctrl.store_data.client_name.clone(),
            ctrl.host_client.transport(),
        )
    });
    let runtime = host.runtime();
    let revoke = |page: &mut Page, drain: &mut dyn FnMut()| {
        assert!(shared_runtime().block_on(runtime.revoke_client(id)).unwrap());
        let start = Instant::now();
        page.until("live revocation", |p| {
            drain();
            assert!(start.elapsed() < Duration::from_secs(8), "late revocation: {kind}");
            p.preview().is_none()
        });
    };
    match kind {
        "desktop-live" => {
            page.ctrl.update(page.cx, |ctrl, cx| {
                ctrl.open_or_focus_session_window(ControlState::ViewOnly, cx)
            });
            page.until("active desktop", |p| {
                p.ctrl.read_with(p.cx, |ctrl, _| ctrl.host_link().is_connected())
            });
            revoke(page, &mut || {});
            page.ctrl.update(page.cx, |ctrl, cx| ctrl.exit_desktop_session("return", cx));
        }
        "terminal-live" => {
            for unpair in [false, true] {
                shared_runtime().block_on(runtime.set_terminal_enabled(id, true)).unwrap();
                let (shell, events) = TerminalConnection::new(
                    record.clone(),
                    client.clone(),
                    name.clone(),
                    transport.clone(),
                );
                shell.connect((80, 24), None);
                page.until("active terminal", |_| {
                    events.try_recv().is_ok_and(|e| matches!(e.event, ShellEvent::Ready(_)))
                });
                if unpair {
                    revoke(page, &mut || {});
                } else {
                    shared_runtime().block_on(runtime.set_terminal_enabled(id, false)).unwrap();
                    page.until("terminal permission", |_| {
                        events
                            .try_recv()
                            .is_ok_and(|e| matches!(e.event, ShellEvent::Disconnected { .. }))
                    });
                    page.tick();
                    assert!(Arc::ptr_eq(&still, &page.preview().unwrap()));
                }
            }
        }
        _ => {
            for unpair in [false, true] {
                shared_runtime().block_on(runtime.set_file_transfer_enabled(id, true)).unwrap();
                let (files, events) = FileTransferConnection::new(
                    record.clone(),
                    client.clone(),
                    name.clone(),
                    transport.clone(),
                    Default::default(),
                );
                files.connect(None);
                page.until("active files", |_| {
                    events.try_recv().is_ok_and(|e| matches!(e.event, FileEvent::Ready(_)))
                });
                use crate::transport::FileTransferCommand;
                let file = runtime.file_transfer_root.as_ref().unwrap().join("synthetic");
                std::fs::File::create(&file).unwrap().set_len(64 * 1024 * 1024).unwrap();
                let dest = tempfile::tempdir().unwrap();
                assert!(files.send(FileTransferCommand::Download {
                    transfer_id: "in-flight".into(),
                    remote_source_path: file.to_string_lossy().into_owned(),
                    local_dest_dir: dest.path().to_owned(),
                    conflict_policy: deskpane_protocol::ConflictPolicy::Ask,
                    resume_token: None,
                }));
                page.until("download in flight", |_| {
                    events.try_recv().is_ok_and(|e| {
                        let FileEvent::TransferProgress { bytes_transferred, total_bytes, .. } =
                            e.event
                        else {
                            return false;
                        };
                        assert_eq!(
                            bytes_transferred,
                            deskpane_protocol::FILE_TRANSFER_MAX_CHUNK_BYTES as u64
                        );
                        assert_eq!(total_bytes, 64 * 1024 * 1024);
                        true
                    })
                });
                if unpair {
                    revoke(page, &mut || while events.try_recv().is_ok() {});
                } else {
                    shared_runtime()
                        .block_on(runtime.set_file_transfer_enabled(id, false))
                        .unwrap();
                    page.until("file permission", |_| {
                        std::iter::from_fn(|| events.try_recv().ok())
                            .any(|e| matches!(e.event, FileEvent::Disconnected { .. }))
                    });
                    page.tick();
                    assert!(Arc::ptr_eq(&still, &page.preview().unwrap()));
                }
                std::fs::remove_file(file).unwrap();
            }
        }
    }
    // Put the original Host credentials back. A fresh online period alone
    // must not make this client forget that the credential was revoked.
    host.stop();
    host.store.save_state(&saved).unwrap();
    page.ctrl.update(page.cx, |c, _| c.host_offline(&record.host_id));
    page.moved(host.start());
    page.check();
    wait(page, Duration::from_secs(1));
    assert!(page.preview().is_none());
    assert_eq!(host.taken.load(SeqCst), 1);
}

fn refused(page: &mut Page, host: &mut Host, kind: &str) {
    use crate::transport::{FileTransferConnection, TerminalConnection};
    page.moved(host.start());
    page.check();
    page.until("still before revocation", |p| p.preview().is_some());
    let saved = host.store.load_state().unwrap();
    let id = &saved.paired_clients[0].client_id;
    assert!(shared_runtime().block_on(host.runtime().revoke_client(id)).unwrap());
    let (record, client, name, transport) = page.ctrl.read_with(page.cx, |ctrl, _| {
        (
            ctrl.store_data.hosts[0].clone(),
            ctrl.store_data.client_id.clone(),
            ctrl.store_data.client_name.clone(),
            ctrl.host_client.transport(),
        )
    });
    if kind == "terminal" {
        let (shell, _events) = TerminalConnection::new(record, client, name, transport);
        shell.connect((80, 24), None);
        page.until("terminal refused", |p| p.preview().is_none());
    } else {
        let (files, _events) =
            FileTransferConnection::new(record, client, name, transport, Default::default());
        files.connect(None);
        page.until("transfer refused", |p| p.preview().is_none());
    }
    page.check();
    assert_eq!(page.reach(), Some(Reach::Online));
    assert!(page.preview().is_none());
    assert_eq!(host.taken.load(SeqCst), 1);
    host.stop();
    host.store.save_state(&saved).unwrap();
}
