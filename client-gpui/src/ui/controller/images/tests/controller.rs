//! The same through the real controller: ticks, keys and Host messages. Runs
//! in a child process with an empty profile. As in `paste_tests`, the
//! controller gets the bridge without devices, and no system clipboard.
use crate::ui::controller::clipboard_access::TextEvents;
use super::*;
#[cfg(target_os = "macos")]
use crate::bridge::NativeBridge;
use crate::bridge::{BridgeEvent, RawKeyEvent};
use crate::model::state::{ClipboardSyncState, ControlState, HostLink};
use crate::model::clipboard_owner::Turn;
use crate::transport::client::wire_log::{self, Wire};
use crate::ui::controller::AppController;
use core::prelude::v1::test; // not the one of gpui
use deskpane_i18n as tr;
use deskpane_protocol::{ClipboardAck, KeyCode};
use gpui_kit::{AppContext, Entity, TestAppContext};

const CHILD: &str = "DESKPANE_TEST_IMAGE_CHILD";

struct Desk<'a> {
    app: &'a mut TestAppContext,
    ctrl: Entity<AppController>,
    joined: Arc<Joined>,
    events: async_channel::Receiver<HostClientEvent>,
    session: u64,
    local: Fake,
}

/// The user turns to another window. It looks again and again like a real one,
/// because the first look can find the shared files in use for a moment.
fn take_turn(other: &mut ClipboardOwner) {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        match other.check(|| true, Some("other"), true) {
            Turn::Taken { .. } => return,
            Turn::Ours => panic!("this window has the clipboard already"),
            Turn::Theirs => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    panic!("the other window did not get the clipboard");
}

impl<'a> Desk<'a> {
    fn new(app: &'a mut TestAppContext, host: &Host) -> Self {
        let joined = Arc::new(Joined {
            host: Mutex::new(host.runtime.clone()),
            open: watch::channel(true).0,
            pixels: AtomicUsize::new(0),
            cut: Mutex::default(),
        });
        let (client, events) = HostSessionClient::new(joined.clone());
        client.set_local_images(true);
        let local = Fake::default();
        #[cfg(windows)]
        let client = local.bind(client);
        let ctrl = app.new(|cx| AppController::new(None, None, cx));
        ctrl.update(app, |ctrl, _| {
            assert!(ctrl.video_devices.is_empty() && ctrl.current_frame.is_none());
            ctrl.host_client = Arc::new(client);
            ctrl.local_clipboard = Box::new(local.clone());
            ctrl.store_data.client_id = "client".into();
            ctrl.store_data.hosts = vec![record()];
            ctrl.media_host_id = Some("host".into());
            // The user opened the desktop.
            ctrl.lifecycle.session_open = true;
            ctrl.lifecycle.desired_control_state = ControlState::Controlling;
        });
        let mut desk = Self { app, ctrl, joined, events, session: 0, local };
        desk.connect();
        desk
    }

    fn connect(&mut self) {
        self.join();
        self.shares_images();
    }

    /// The way that the application connects again. Fails if the Host refuses.
    fn join(&mut self) {
        // The Host has room for one session, and ours may still be ending.
        let host = self.joined.host.lock().unwrap().clone();
        let began = Instant::now();
        while host.active_session_client_id.try_lock().is_ok_and(|client| client.is_some()) {
            assert!(began.elapsed() < Duration::from_secs(10), "the last session does not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        self.ctrl.update(self.app, |ctrl, _| ctrl.retry_desktop(false));
        self.until(|ctrl| {
            assert!(!matches!(ctrl.lifecycle.host_link, HostLink::Error(_)), "{:?}", ctrl.lifecycle.host_link);
            ctrl.host_link().is_connected()
        });
        self.ctrl.update(self.app, |ctrl, _| {
            let msgs = ctrl.input_controller.set_video_signal_active(true);
            ctrl.send_control(msgs);
            // It says that this transport has no video.
            ctrl.session_toast = None;
        });
        self.focus(true);
    }

    /// The network is gone, and the controller hears of it.
    fn loses_connection(&mut self) {
        self.joined.cut.lock().unwrap().take().unwrap().abort();
        self.until(|ctrl| !ctrl.clipboard_controller.connected);
        assert!(!self.permitted());
    }

    fn allows(&mut self, host: &Host, allowed: bool) {
        let set = host.runtime.set_clipboard_allowed(allowed);
        crate::transport::client::shared_runtime().block_on(set).unwrap();
        self.until(|ctrl| ctrl.access.lease.permitted() == allowed);
    }

    /// Texts, offers of images and transfers of pixels that left so far.
    fn sent(&self) -> [usize; 3] {
        let texts = wire_log::since(0).iter().filter(|(_, wire)| matches!(wire, Wire::Copy { .. })).count();
        [texts, wire_log::image_offers(), self.joined.pixels.load(SeqCst)]
    }

    #[track_caller]
    fn shares_text(&mut self, host: &Host, text: &str) {
        self.local.copy(Some(text), None);
        self.until(|_| host.text().as_deref() == Some(text));
        self.until(|ctrl| !ctrl.clipboard_controller.unconfirmed());
    }

    fn control(&mut self, active: bool) {
        self.ctrl.update(self.app, |ctrl, _| {
            let msgs = ctrl.input_controller.set_user_control_enabled(active);
            ctrl.send_control(msgs);
        });
    }

    #[track_caller]
    fn shares_images(&mut self) {
        self.until(|ctrl| ctrl.clipboard_controller.images == ImageSharing::Yes);
    }

    #[track_caller]
    fn until(&mut self, mut done: impl FnMut(&mut AppController) -> bool) {
        let began = Instant::now();
        while !self.ctrl.update(self.app, |ctrl, _| done(ctrl)) {
            assert!(began.elapsed() < Duration::from_secs(10));
            self.app.run_until_parked();
            self.ctrl.update(self.app, |ctrl, _| ctrl.on_periodic_tick(1));
            while let Ok(event) = self.events.try_recv() {
                if let HostClientEvent::Connected { session_id, .. } = event {
                    self.session = session_id;
                }
                self.ctrl.update(self.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn settle(&mut self) {
        let end = Instant::now() + Duration::from_millis(150);
        self.until(|_| Instant::now() >= end);
    }

    fn copy_image(&mut self, shade: u8) {
        self.local.copy(None, Some(Ok(picture(shade))));
    }

    /// Waits until the pixels of one more image are held up on their way.
    #[track_caller]
    fn holds_up(&mut self, start: impl FnOnce(&mut Self)) {
        self.joined.open.send_replace(false);
        let joined = self.joined.clone();
        let before = joined.pixels.load(SeqCst);
        start(self);
        self.until(|_| joined.pixels.load(SeqCst) == before + 1);
    }

    /// Ctrl+V. Returns whether it waits.
    fn paste(&mut self) -> bool {
        for (key, pressed) in [
            (KeyCode::ControlLeft, true),
            (KeyCode::KeyV, true),
            (KeyCode::KeyV, false),
            (KeyCode::ControlLeft, false),
        ] {
            let key = RawKeyEvent {
                captured: Instant::now(),
                key,
                pressed,
                is_repeat: false,
                modifier_bits: 0,
            };
            self.ctrl.update(self.app, |ctrl, cx| ctrl.handle_bridge_event(BridgeEvent::RawKey(key), cx));
        }
        self.waits()
    }

    fn waits(&mut self) -> bool {
        self.ctrl.read_with(self.app, |ctrl, _| ctrl.input_controller.paste_waiting_since().is_some())
    }

    fn focus(&mut self, focused: bool) {
        self.ctrl.update(self.app, |ctrl, _| ctrl.set_session_window_focused(focused));
    }

    fn permitted(&mut self) -> bool {
        self.ctrl.read_with(self.app, |ctrl, _| ctrl.access.lease.permitted())
    }

    /// What `session_window` shows to the user.
    fn toast(&mut self) -> Option<String> {
        self.ctrl.update(self.app, |ctrl, _| ctrl.session_toast.take().map(|toast| toast.message))
    }

    /// A copy reaches the Host, and a paste waits for it.
    #[track_caller]
    fn pastes_image(&mut self, host: &Host, shade: u8) {
        self.toast();
        self.copy_image(shade);
        assert!(self.paste());
        self.until(|ctrl| ctrl.input_controller.paste_waiting_since().is_none());
        assert!(host.desktop.clipboard_image() == Some(picture(shade)));
        // It may have said that the paste waits.
        assert_ne!(self.toast(), Some(tr::paste_not_delivered().to_string()));
    }
}

fn record() -> PairedHostRecord {
    PairedHostRecord {
        host_id: "host".into(),
        host_name: "host".into(),
        address: "joined".into(),
        port: 1,
        cert_fingerprint: "test".into(),
        auth_token: "token".into(),
        clipboard_enabled: true,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    }
}

#[test]
fn the_controller_carries_images() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    #[cfg(not(deskpane_isolated_tests))]
    let temp = tempfile::tempdir().unwrap();
    #[cfg(not(deskpane_isolated_tests))]
    let profile = temp.path();
    #[cfg(deskpane_isolated_tests)]
    let profile = crate::platform::profile_dir();
    // Received files must never end up in the real Downloads folder.
    let downloads = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "ui::controller::images::tests::controller::child", "--ignored", "--nocapture"])
        .env(CHILD, "1")
        .env(crate::platform::PROFILE_VAR, &profile)
        .env("HOME", &profile)
        .env("DESKPANE_FILE_TRANSFER_DIR", downloads.path())
        .env("DESKPANE_LOOPBACK_ONLY", "1")
        .env_remove("DESKPANE_PASTEBOARD")
        .env(crate::platform::local_host::MOCK_VAR, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && text.contains("1 passed"), "{text}");
}

#[test]
#[ignore = "started by the_controller_carries_images"]
fn child() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    #[cfg(target_os = "macos")]
    assert!(!NativeBridge::clipboard_supported());
    #[cfg(windows)]
    assert!(crate::platform::local_host::mock());
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    both_ways_and_the_user_learns_why_not(&mut app);
    access_that_returned_starts_afresh(&mut app);
    a_closed_host_gets_nothing_after_a_new_connection(&mut app);
    an_old_answer_releases_no_paste(&mut app);
    another_process_takes_over(&mut app);
    an_accepted_image_stays_here_while_the_window_is_busy(&mut app);
    #[cfg(windows)]
    downloads_keep_the_selection_from_arrival_or_click(&mut app);
    fetched_files_never_replace_something_newer(&mut app);
    copied_files_move_only_while_the_offer_is_good(&mut app);
    files_that_the_host_replaced_are_not_sent(&mut app);
    an_offer_of_files_from_before_a_handover_is_void(&mut app);
    a_busy_clipboard_pastes_nothing_older(&mut app);
    a_paste_after_an_outage_is_not_older_than_the_last_copy(&mut app);
    returning_to_a_paired_host_remembers_its_own_copies(&mut app);
}

fn both_ways_and_the_user_learns_why_not(app: &mut TestAppContext) {
    let host = Host::new();
    let mut desk = Desk::new(app, &host);
    desk.pastes_image(&host, 1);

    host.desktop.simulate_local_clipboard_image_copy(picture(2));
    let local = desk.local.clone();
    desk.until(|_| local.images_written() == 1);
    desk.ctrl.read_with(desk.app, |ctrl, _| {
        assert!(matches!(ctrl.clipboard_state, ClipboardSyncState::On { last_synced_at: Some(_) }));
    });

    desk.local.copy(None, Some(Err(ImageError::TooLarge)));
    desk.until(|ctrl| ctrl.session_toast.is_some());
    assert_eq!(desk.toast().unwrap(), tr::copied_image_too_large().to_string());
    assert!(!desk.paste());
    assert_eq!(desk.toast().unwrap(), tr::paste_image_too_large().to_string());
    desk.pastes_image(&host, 3);
}

/// The Host turns the clipboard off and on, or the session ends and starts
/// again, with an image on its way in either direction.
fn access_that_returned_starts_afresh(app: &mut TestAppContext) {
    for reconnect in [false, true] {
        for outgoing in [true, false] {
            let what = format!("reconnect={reconnect}, outgoing={outgoing}");
            let host = Host::new();
            let mut desk = Desk::new(app, &host);
            desk.holds_up(|desk| {
                if outgoing {
                    desk.copy_image(1);
                } else {
                    host.desktop.simulate_local_clipboard_image_copy(picture(1));
                }
            });
            let allow = |allowed| {
                let set = host.runtime.set_clipboard_allowed(allowed);
                crate::transport::client::shared_runtime().block_on(set).unwrap();
            };
            if reconnect {
                desk.loses_connection();
            } else {
                allow(false);
                desk.until(|ctrl| !ctrl.access.lease.permitted());
            }
            desk.copy_image(9);
            if reconnect {
                desk.connect();
            } else {
                allow(true);
                desk.shares_images();
            }
            desk.joined.open.send_replace(true);
            desk.settle();
            assert_eq!((desk.joined.pixels.load(SeqCst), desk.local.images_written()), (1, 0), "{what}");
            assert_eq!(host.desktop.clipboard_image().is_none(), outgoing, "{what}");
            // The first copy after that is news.
            desk.pastes_image(&host, 5);
        }
    }
}

/// The Host closed its clipboard for everybody before the connection was lost,
/// and opens it again later. The user is in control all the time.
fn a_closed_host_gets_nothing_after_a_new_connection(app: &mut TestAppContext) {
    for image_last in [false, true] {
        let host = Host::new();
        let mut desk = Desk::new(app, &host);
        desk.shares_text(&host, "DP-before");
        let before = desk.sent();
        desk.allows(&host, false);
        desk.loses_connection();
        desk.join();
        for image in [!image_last, image_last] {
            if image {
                desk.copy_image(9);
            } else {
                desk.local.copy(Some("DP-closed"), None);
            }
            desk.settle();
            assert!(!desk.permitted());
            desk.ctrl.read_with(desk.app, |ctrl, _| {
                assert!(ctrl.host_control_enabled && ctrl.input_controller.has_control());
                assert_ne!(ctrl.clipboard_controller.images, ImageSharing::Yes);
            });
            assert_eq!(desk.sent(), before, "image={image}");
        }
        desk.allows(&host, true);
        desk.shares_images();
        desk.settle();
        assert_eq!(desk.sent(), before, "nothing is sent later");
        assert_eq!(host.text().as_deref(), Some("DP-before"));
        assert!(host.desktop.clipboard_image().is_none());

        // The first copy of either kind arrives, exactly once.
        let [texts, offers, pixels] = before;
        if image_last {
            desk.pastes_image(&host, 5);
            desk.settle();
            assert_eq!(desk.sent(), [texts, offers + 1, pixels + 1]);
        } else {
            desk.shares_text(&host, "DP-new");
            desk.settle();
            assert_eq!(desk.sent(), [texts + 1, offers, pixels]);
        }
    }
}

fn an_old_answer_releases_no_paste(app: &mut TestAppContext) {
    let host = Host::new();
    let mut desk = Desk::new(app, &host);
    desk.holds_up(|desk| desk.copy_image(1));
    let old = desk.ctrl.read_with(desk.app, |ctrl, _| {
        ctrl.images.outgoing.as_ref().unwrap().update_id.clone()
    });
    desk.holds_up(|desk| desk.copy_image(2));
    assert!(desk.paste());
    let ack = ClipboardImageAck {
        update_id: old,
        host_seq: 1,
        stage: ClipboardImageStage::Applied,
        reason: None,
    };
    let session = desk.session;
    desk.ctrl.update(desk.app, |ctrl, cx| {
        ctrl.handle_host_event(HostClientEvent::ClipboardImageAck(session, ack), cx);
    });
    desk.settle();
    assert!(desk.waits(), "the paste is for the second image");
    desk.joined.open.send_replace(true);
    desk.until(|ctrl| ctrl.input_controller.paste_waiting_since().is_none());
    assert!(host.desktop.clipboard_image() == Some(picture(2)));
}

fn another_process_takes_over(app: &mut TestAppContext) {
    for outgoing in [true, false] {
        let host = Host::new();
        let mut desk = Desk::new(app, &host);
        let mut other = ClipboardOwner::open_default();
        desk.holds_up(|desk| {
            if outgoing {
                desk.copy_image(1);
            } else {
                host.desktop.simulate_local_clipboard_image_copy(picture(1));
            }
        });
        desk.focus(false);
        take_turn(&mut other);
        desk.joined.open.send_replace(true);
        desk.settle();
        assert!(!desk.permitted());
        assert_eq!(desk.local.images_written(), 0);
        assert_eq!(host.desktop.clipboard_image().is_none(), outgoing);
        desk.local.copy(Some("for the other"), None);
        desk.settle();

        // Looking on without control does not take the clipboard back.
        desk.control(false);
        desk.focus(true);
        desk.settle();
        assert!(matches!(other.check(|| true, Some("other"), false), Turn::Ours));

        desk.toast();
        desk.control(true);
        assert!(!desk.paste());
        assert_eq!(desk.toast().unwrap(), tr::paste_not_delivered().to_string());
        desk.settle();
        assert_eq!(host.text(), None);
        desk.shares_images();
        desk.pastes_image(&host, 5);
    }
}

/// The Host accepted the image, another process takes the clipboard, and the
/// controller has no time to look before the pixels could leave.
fn an_accepted_image_stays_here_while_the_window_is_busy(app: &mut TestAppContext) {
    for taken in [false, true] {
        let host = Host::new();
        let mut desk = Desk::new(app, &host);
        desk.holds_up(|desk| desk.copy_image(1));
        desk.focus(false);
        let mut other = ClipboardOwner::open_default();
        if taken {
            take_turn(&mut other);
        }
        desk.joined.open.send_replace(true);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(host.desktop.clipboard_image().is_none(), taken);
        desk.settle();
        assert_eq!(host.desktop.clipboard_image().is_none(), taken);
        assert_eq!(desk.permitted(), !taken);
    }
}

#[cfg(windows)]
fn downloads_keep_the_selection_from_arrival_or_click(app: &mut TestAppContext) {
    use ClipboardImageStage::{Applied, Rejected};

    // Take the event from the real transport queue, leaving dispatch to the caller.
    fn queued(desk: &mut Desk, host: &Host, shade: u8) -> (HostClientEvent, String) {
        host.desktop.simulate_local_clipboard_image_copy(picture(shade));
        let began = Instant::now();
        loop {
            assert!(began.elapsed() < Duration::from_secs(10));
            let Ok(event) = desk.events.try_recv() else {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            };
            if let HostClientEvent::ClipboardImageOffer(_, arrival, offer) = &event {
                assert_eq!(arrival.selection.is_none(), desk.local.board().unknown_baseline);
                let id = offer.update_id.clone();
                return (event, id);
            }
            desk.ctrl.update(desk.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
        }
    }

    fn answers(update: &str) -> Vec<ClipboardImageStage> {
        wire_log::since(0).into_iter().filter_map(|(_, wire)| match wire {
            Wire::ImageAnswered { id, stage } if id == update => Some(stage),
            _ => None,
        }).collect()
    }

    let host = Host::new();
    let mut desk = Desk::new(app, &host);
    desk.settle();
    let before = desk.sent();
    let count = desk.local.count();
    let reads = desk.local.board().reads;
    for refresh in [false, true] {
        desk.local.board().unknown_baseline = true;
        let (event, id) = queued(&mut desk, &host, if refresh { 2 } else { 1 });
        desk.ctrl.update(desk.app, |ctrl, cx| {
            // Exhaust the pending paste budget while the event waits in the UI.
            for _ in 0..64 {
                ctrl.on_periodic_tick(1);
            }
            assert!(ctrl.clipboard_controller.wants_host_image(Some(u64::MAX)));
            desk.local.board().copy_on_hold = true;
            if refresh {
                ctrl.on_periodic_tick(1);
            }
            ctrl.handle_host_event(event, cx);
            assert!(ctrl.images.incoming.is_none());
            assert_eq!(ctrl.local_clipboard.download_count(), Some(count));
        });
        desk.until(|_| !answers(&id).is_empty());
        assert_eq!(answers(&id), [Rejected]);
        assert_eq!(desk.local.text().as_deref(), Some("new local baseline"));
        assert_eq!(desk.local.board().reads, reads);
        assert_eq!(desk.local.images_written(), 0);
        assert_eq!(desk.sent(), before);
    }

    // A known arrival also loses to a later copy, even with no format to send.
    let (event, id) = queued(&mut desk, &host, 3);
    desk.local.copy(None, None);
    desk.ctrl.update(desk.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
    desk.until(|_| !answers(&id).is_empty());
    assert_eq!(answers(&id), [Rejected]);
    assert_eq!(desk.sent(), before);

    let (event, id) = queued(&mut desk, &host, 4);
    desk.ctrl.update(desk.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
    desk.until(|_| !answers(&id).is_empty());
    assert_eq!(answers(&id), [Applied]);
    assert_eq!(desk.local.images_written(), 1);
    assert_eq!(desk.local.count(), count + 2);
    let (event, id) = queued(&mut desk, &host, 5);
    desk.allows(&host, false);
    desk.allows(&host, true);
    desk.shares_images();
    assert!(matches!(&event, HostClientEvent::ClipboardImageOffer(_, old, _) if !old.grant.is_live()));
    desk.ctrl.update(desk.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
    desk.settle();
    assert!(!answers(&id).contains(&Applied));
    assert_eq!(desk.local.images_written(), 1);
    assert_eq!(desk.joined.pixels.load(SeqCst), before[2] + 1);
    drop(desk);

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("original.txt");
    std::fs::write(&file, "original").unwrap();
    let host = host_with_files();
    let mut desk = Desk::new(app, &host);
    desk.until(|ctrl| ctrl.file_clipboard_controller.is_authorized());
    desk.settle();
    host.desktop.simulate_local_clipboard_files_copy(vec![file]);
    desk.until(|ctrl| ctrl.file_clipboard_controller.remote_offer.is_some());
    let offer = |ctrl: &AppController| ctrl.file_clipboard_controller.remote_offer.clone().unwrap();
    let original = desk.ctrl.read_with(desk.app, |ctrl, _| offer(ctrl));
    let before = desk.sent();
    let count = desk.local.count();
    desk.toast();
    desk.local.board().unknown_baseline = true;
    desk.local.board().copy_on_hold = true;
    desk.ctrl.update(desk.app, |ctrl, cx| ctrl.fetch_remote_clipboard_files(cx));
    assert_eq!(desk.local.text().as_deref(), Some("new local baseline"));
    desk.settle();
    assert_eq!(desk.sent(), before);
    assert_eq!(desk.local.board().files_written, 0);
    assert_eq!(desk.local.count(), count);
    assert!(desk.toast().is_none());
    desk.ctrl.update(desk.app, |ctrl, cx| {
        assert_eq!(offer(ctrl), original);
        ctrl.fetch_remote_clipboard_files(cx);
    });
    desk.until(|ctrl| ctrl.session_toast.is_some());
    assert_eq!(desk.toast(), Some(tr::ft_clipboard_ready().to_string()));
    assert_eq!(desk.joined.pixels.load(SeqCst), before[2] + 1);
    assert_eq!(desk.local.board().files_written, 1);
    assert_eq!(desk.local.count(), count + 1);
}

/// The files arrive after something else happened.
fn fetched_files_never_replace_something_newer(app: &mut TestAppContext) {
    for meanwhile in [
        "nothing",
        "a copy",
        "a copy at the last moment",
        "a copy right after",
        "a failure",
        "another process",
        "there and back",
    ] {
        let written = ["nothing", "a copy right after"].contains(&meanwhile);
        let host = Host::new();
        let mut desk = Desk::new(app, &host);
        let allowed = crate::model::file_clipboard::FileSource::new();
        let grant = allowed.subscribe();
        let fetch = desk.ctrl.update(desk.app, |ctrl, _| {
            let held = ctrl.hold_clipboard().unwrap();
            let count = ctrl.local_clipboard.change_count();
            drop(held);
            ctrl.file_clipboard_controller.confirm(grant, count);
            let offer = deskpane_protocol::FileClipboardUpdate {
                update_id: "files".into(),
                source_device_id: "host".into(),
                host_seq: Some(1),
                items: Vec::new(),
                total_bytes: 0,
            };
            ctrl.file_clipboard_controller.handle_remote_update(&offer).unwrap();
            let claim = ctrl.clipboard_owner.claim().unwrap();
            ctrl.file_clipboard_controller.begin_fetch(&ctrl.access.lease, claim, count).unwrap()
        });
        let mut other = ClipboardOwner::open_default();
        desk.local.board().during_files = meanwhile;
        match meanwhile {
            "nothing" | "a copy at the last moment" | "a copy right after" | "a failure" => {}
            "a copy" => {
                desk.local.copy(Some("newer"), None);
            }
            _ => {
                desk.focus(false);
                take_turn(&mut other);
                if meanwhile == "there and back" {
                    desk.focus(true);
                }
            }
        }
        let mut place = || {
            desk.ctrl.update(desk.app, |ctrl, _| ctrl.place_fetched_files(&fetch, &["file".into()]))
        };
        let placed = [place(), place()];
        assert_eq!(placed, [written, false], "{meanwhile}");
        // It has the clipboard again, but not from before.
        assert_eq!(desk.permitted(), meanwhile != "another process");
        assert_eq!(desk.local.board().files_written, usize::from(written), "{meanwhile}");
        let newer = meanwhile.starts_with("a copy");
        assert_eq!(desk.local.text().as_deref(), newer.then_some("newer"), "{meanwhile}");

        // Files of the Host are not offered back to it. Anything else is new.
        let count = desk.local.count();
        let looked = desk.ctrl.update(desk.app, |ctrl, _| {
            let files = &mut ctrl.file_clipboard_controller;
            assert!(files.remote_offer.is_none() || !written);
            let mut looked = false;
            files.poll_local_files(count, || {
                looked = true;
                None
            });
            looked
        });
        assert_eq!(looked, newer || meanwhile == "a failure", "{meanwhile}");
        if newer {
            desk.until(|_| host.text().as_deref() == Some("newer"));
        }
    }
}

/// A Host that shares files as well.
fn host_with_files() -> Host {
    let host = Host::new();
    let set = host.runtime.set_file_transfer_enabled("client", true);
    crate::transport::client::shared_runtime().block_on(set).unwrap();
    host
}

/// The buttons still show an offer when the user clicks them.
fn copied_files_move_only_while_the_offer_is_good(app: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for (send, meanwhile, moves) in [
        (true, "nothing", true),
        (true, "a copy", false),
        (true, "another process", false),
        (false, "nothing", true),
        // The user copied something, and then asked for the files.
        (false, "a copy", true),
        (false, "another process", false),
    ] {
        let what = format!("send={send}, {meanwhile}");
        let name = format!("{}.txt", uuid::Uuid::new_v4());
        let file = dir.path().join(&name);
        std::fs::write(&file, &what).unwrap();
        let host = host_with_files();
        let mut desk = Desk::new(app, &host);
        desk.settle();
        desk.until(|ctrl| ctrl.file_clipboard_controller.is_authorized());
        if send {
            desk.local.copy_files(&[file]);
            desk.until(|ctrl| ctrl.file_clipboard_controller.local_offer_paths.len() == 1);
        } else {
            host.desktop.simulate_local_clipboard_files_copy(vec![file]);
            desk.until(|ctrl| ctrl.file_clipboard_controller.remote_offer.is_some());
        }
        let connections = desk.joined.pixels.load(SeqCst);
        let mut other = ClipboardOwner::open_default();
        match meanwhile {
            "a copy" => {
                desk.local.copy(Some("newer"), None);
            }
            "another process" => {
                desk.focus(false);
                take_turn(&mut other);
            }
            _ => {}
        }
        desk.toast();
        desk.ctrl.update(desk.app, |ctrl, cx| {
            if send { ctrl.send_local_clipboard_files(cx) } else { ctrl.fetch_remote_clipboard_files(cx) }
        });
        if !moves {
            let why = if send { tr::ft_clipboard_ended() } else { tr::ft_clipboard_failed() };
            assert_eq!(desk.toast(), Some(why.to_string()), "{what}");
            desk.settle();
            assert_eq!(desk.joined.pixels.load(SeqCst), connections, "{what}: connected");
            assert_eq!(desk.local.board().files_written, 0, "{what}");
            continue;
        }
        desk.until(|ctrl| ctrl.session_toast.is_some());
        let done = if send { tr::ft_status_verifying() } else { tr::ft_clipboard_ready() };
        assert_eq!(desk.toast(), Some(done.to_string()), "{what}");
        let arrived = if send {
            deskpane_host::file_transfer::path_safety::default_transfer_dir().join(&name)
        } else {
            desk.local.board().files.clone().unwrap().remove(0)
        };
        assert_eq!(std::fs::read_to_string(arrived).unwrap(), what);
        assert_eq!(desk.joined.pixels.load(SeqCst), connections + 1);
    }
}

/// The user copied files, and then something of the Host replaced them. The
/// button is still there, since the window was not drawn again.
fn files_that_the_host_replaced_are_not_sent(app: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, name).unwrap();
        file
    };
    let (ours, theirs) = (file("ours.txt"), file("theirs.txt"));
    let mut wrong = Vec::new();
    for replaced in ["files", "a failure", "text", "an image"] {
        let host = host_with_files();
        let mut desk = Desk::new(app, &host);
        desk.settle();
        desk.until(|ctrl| ctrl.file_clipboard_controller.is_authorized());
        desk.local.copy_files(&[ours.clone()]);
        desk.until(|ctrl| ctrl.file_clipboard_controller.local_offer_paths.len() == 1);
        let sends = |desk: &mut Desk| {
            desk.toast();
            let connections = desk.joined.pixels.load(SeqCst);
            desk.ctrl.update(desk.app, |ctrl, cx| ctrl.send_local_clipboard_files(cx));
            let toast = desk.toast();
            desk.settle();
            (desk.joined.pixels.load(SeqCst) - connections, toast)
        };
        let refused = (0, Some(tr::ft_clipboard_ended().to_string()));
        match replaced {
            "text" | "an image" => {
                if replaced == "text" {
                    host.desktop.simulate_local_clipboard_copy("theirs");
                } else {
                    host.desktop.simulate_local_clipboard_image_copy(picture(2));
                }
                // Handle what the Host sent, but do not look at the clipboard.
                let began = Instant::now();
                let count = desk.local.count();
                while desk.local.count() == count {
                    assert!(began.elapsed() < Duration::from_secs(10));
                    if let Ok(event) = desk.events.try_recv() {
                        desk.ctrl.update(desk.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            _ => {
                host.desktop.simulate_local_clipboard_files_copy(vec![theirs.clone()]);
                desk.until(|ctrl| ctrl.file_clipboard_controller.remote_offer.is_some());
                desk.local.board().during_files = replaced;
                desk.toast();
                desk.ctrl.update(desk.app, |ctrl, cx| ctrl.fetch_remote_clipboard_files(cx));
                let count = desk.local.count();
                let began = Instant::now();
                while desk.local.count() == count {
                    assert!(began.elapsed() < Duration::from_secs(10));
                    desk.app.run_until_parked();
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        // At once, and after the next looks at the clipboard.
        for when in ["at once", "later"] {
            let sent = sends(&mut desk);
            if sent != refused {
                wrong.push(format!("{replaced}, {when}: {sent:?}"));
            }
        }
        if replaced == "a failure" {
            // The user can ask again.
            desk.local.board().during_files = "";
            desk.ctrl.update(desk.app, |ctrl, cx| ctrl.fetch_remote_clipboard_files(cx));
            let local = desk.local.clone();
            desk.until(|_| local.board().files_written == 1);
        }
        // Files that are copied now can go.
        desk.settle();
        desk.local.copy_files(&[ours.clone()]);
        desk.until(|ctrl| ctrl.file_clipboard_controller.local_offer_paths.len() == 1);
        assert_eq!(sends(&mut desk).0, 1, "{replaced}");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn an_offer_of_files_from_before_a_handover_is_void(app: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("theirs.txt");
    std::fs::write(&file, "theirs").unwrap();
    for taken in [false, true] {
        let host = host_with_files();
        let mut desk = Desk::new(app, &host);
        desk.until(|ctrl| ctrl.file_clipboard_controller.is_authorized());
        desk.settle();
        // It gets here while the window is busy.
        host.desktop.simulate_local_clipboard_files_copy(vec![file.clone()]);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!desk.events.is_empty());
        if taken {
            desk.focus(false);
            let mut other = ClipboardOwner::open_default();
            take_turn(&mut other);
            desk.focus(true);
        }
        desk.settle();
        desk.ctrl.read_with(desk.app, |ctrl, _| {
            assert!(ctrl.file_clipboard_controller.is_authorized());
            assert_eq!(ctrl.file_clipboard_controller.remote_offer.is_none(), taken);
        });
        // The next one counts.
        let next = dir.path().join("next.txt");
        std::fs::write(&next, "next").unwrap();
        host.desktop.simulate_local_clipboard_files_copy(vec![next]);
        desk.until(|ctrl| {
            ctrl.file_clipboard_controller.remote_offer.as_ref().is_some_and(|offer| offer.items[0].name == "next.txt")
        });
        // Fetch the first new offer without another focus or control change.
        let before = desk.joined.pixels.load(SeqCst);
        assert_eq!(desk.local.board().files_written, 0);
        desk.ctrl.update(desk.app, |ctrl, cx| ctrl.fetch_remote_clipboard_files(cx));
        let local = desk.local.clone();
        desk.until(|_| local.board().files_written == 1);
        desk.settle();
        assert_eq!(desk.joined.pixels.load(SeqCst), before + 1);
        let board = local.board();
        assert_eq!(board.files_written, 1);
        let paths = board.files.as_ref().unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), "next");
    }
}

fn a_busy_clipboard_pastes_nothing_older(app: &mut TestAppContext) {
    let host = Host::new();
    let mut desk = Desk::new(app, &host);
    desk.local.copy(Some("new"), None);
    let claim = desk.ctrl.read_with(desk.app, |ctrl, _| ctrl.clipboard_owner.claim().unwrap().clone());
    let busy = claim.hold().unwrap();
    desk.toast();
    assert!(!desk.paste());
    assert_eq!(desk.toast().unwrap(), tr::paste_not_delivered().to_string());
    assert_eq!(host.text(), None);
    drop(busy);
    desk.until(|_| host.text().as_deref() == Some("new"));
}

/// The user copies something that the Host never got, and pastes before
/// copying anything else.
fn a_paste_after_an_outage_is_not_older_than_the_last_copy(app: &mut TestAppContext) {
    let mut wrong = Vec::new();
    for (case, allowed) in [
        ("nothing", true),
        ("text", false),
        ("image", false),
        ("text while the Host is closed", false),
        ("text, and pastes at once", false),
        ("unconfirmed", false),
        ("text before two outages", false),
        ("nothing, but nobody counts", false),
        ("text before another Host", true),
        ("unconfirmed before another Host", true),
    ] {
        let (host, second) = (Host::new(), Host::new());
        let mut desk = Desk::new(app, &host);
        desk.local.board().stops_counting = case.contains("nobody counts");
        desk.shares_text(&host, "DP-old");
        let start = wire_log::since(0).len();
        let closed = case.contains("closed");
        if closed {
            desk.allows(&host, false);
        }
        let mut late = None;
        if case.starts_with("unconfirmed") {
            // The Host has it. Its answer waits for the user interface, and
            // is handled only in the next session.
            desk.local.copy(Some("DP-unsure"), None);
            desk.ctrl.update(desk.app, |ctrl, _| ctrl.on_periodic_tick(1));
            late = Some(desk.take_answer());
            desk.ctrl.update(desk.app, |ctrl, _| ctrl.disconnect_host());
        } else {
            desk.loses_connection();
        }
        if closed {
            desk.join();
        }
        if case.starts_with("text") {
            desk.local.copy(Some("DP-missed"), None);
        } else if case == "image" {
            desk.copy_image(7);
        }
        if case.contains("two outages") {
            desk.connect();
            desk.loses_connection();
        }
        let mut host = host;
        if case.contains("another Host") {
            second.desktop.set_clipboard_text("DP-theirs").unwrap();
            host = second;
            *desk.joined.host.lock().unwrap() = host.runtime.clone();
            desk.ctrl.update(desk.app, |ctrl, _| {
                ctrl.store_data.hosts.push(PairedHostRecord { host_id: "other".into(), ..record() });
                ctrl.media_host_id = Some("other".into());
            });
        }
        if closed {
            desk.settle();
            desk.allows(&host, true);
            desk.shares_images();
            desk.settle();
        } else if case.contains("at once") {
            desk.join();
        } else {
            desk.connect();
            desk.settle();
        }
        let pressed = |wire: &Wire| matches!(wire, Wire::Key(KeyCode::KeyV, true));
        if let Some((session, ack)) = late {
            desk.answer(session, ack);
        }
        // Insisting does not help.
        for press in 1..=3 {
            desk.toast();
            let before = wire_log::since(0).len();
            let waits = desk.paste();
            desk.settle();
            let pasted = wire_log::since(before).iter().filter(|(_, wire)| pressed(wire)).count();
            let toast = desk.toast();
            let told = toast == Some(tr::paste_not_delivered().to_string());
            if (pasted, waits, told) != (usize::from(allowed), false, !allowed) {
                wrong.push(format!("{case}, press {press}: pasted {pasted}, waits={waits}, {toast:?}"));
            }
        }
        let missed = |wire: &Wire| matches!(wire, Wire::Copy { name, .. } if name == "DP-missed");
        assert!(!wire_log::since(start).iter().any(|(_, wire)| missed(wire)), "{case}: sent later");

        // A new copy works in any case.
        let start = wire_log::since(0).len();
        desk.local.copy(Some("DP-fresh"), None);
        desk.paste();
        desk.until(|_| wire_log::since(start).iter().any(|(_, wire)| pressed(wire)));
        assert_eq!(host.text().as_deref(), Some("DP-fresh"));
        desk.settle();
        let log = wire_log::since(start);
        assert_eq!(log.iter().filter(|(_, wire)| pressed(wire)).count(), 1);
        let place = |found: &dyn Fn(&Wire) -> bool| log.iter().position(|(_, wire)| found(wire)).unwrap();
        assert!(place(&|wire| matches!(wire, Wire::Answer { applied: true, .. })) < place(&pressed));

        // So does one of this Host, whatever another Host has counted.
        host.desktop.simulate_local_clipboard_copy("DP-host");
        desk.settle();
        desk.settle();
        if desk.local.board().text.as_deref() != Some("DP-host") {
            wrong.push(format!("{case}: the copy of the Host is missing"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

impl Desk<'_> {
    /// Stop at the real answer, before the controller hears it.
    fn take_answer(&mut self) -> (u64, ClipboardAck) {
        let runtime = crate::transport::client::shared_runtime();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = runtime.block_on(async {
                tokio::time::timeout_at(deadline, self.events.recv()).await.unwrap().unwrap()
            });
            if let HostClientEvent::ClipboardAck(session, ack) = event {
                assert_eq!(session, self.session);
                assert!(ack.applied);
                return (session, ack);
            }
            self.ctrl.update(self.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
        }
    }

    fn answer(&mut self, session: u64, ack: ClipboardAck) {
        self.ctrl.update(self.app, |ctrl, cx| {
            ctrl.handle_host_event(HostClientEvent::ClipboardAck(session, ack), cx);
        });
    }

    /// Input has priority over this marker, which also follows earlier
    /// clipboard frames in FIFO order. The Host ignores client answers.
    fn presses_since(&mut self, start: usize) -> usize {
        let marker = wire_log::since(0).len();
        self.ctrl.read_with(self.app, |ctrl, _| {
            ctrl.host_client.send(WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
                update_id: "fence".into(), host_seq: 0, applied: false, reason: None,
            })));
        });
        self.until(|_| wire_log::since(marker).iter().any(|(_, w)| {
            matches!(w, Wire::Answered { id, .. } if id == "fence")
        }));
        wire_log::since(start).iter().filter(|(_, w)| matches!(w, Wire::Key(KeyCode::KeyV, true))).count()
    }
}

fn returning_to_a_paired_host_remembers_its_own_copies(app: &mut TestAppContext) {
    let mut wrong = Vec::new();
    for fails in [false, true] {
        for case in ["unchanged", "text", "image", "unconfirmed", "uncounted"] {
            let (a, b) = (Host::new(), Host::new());
            let mut desk = Desk::new(app, &a);
            desk.local.board().stops_counting = case == "uncounted";
            desk.shares_text(&a, "DP-old");
            let late = if case == "unconfirmed" {
                desk.local.copy(Some("DP-unsure"), None);
                desk.ctrl.update(desk.app, |ctrl, _| ctrl.on_periodic_tick(1));
                let answer = desk.take_answer();
                assert!(desk.ctrl.read_with(desk.app, |ctrl, _| ctrl.clipboard_controller.unconfirmed()));
                desk.ctrl.update(desk.app, |ctrl, _| ctrl.disconnect_host());
                Some(answer)
            } else {
                desk.loses_connection();
                None
            };
            match case {
                "text" => { desk.local.copy(Some("DP-offline"), None); }
                "image" => desk.copy_image(7),
                _ => {}
            }
            let sent = desk.sent();
            b.desktop.set_clipboard_text("DP-theirs").unwrap();
            *desk.joined.host.lock().unwrap() = b.runtime.clone();
            desk.ctrl.update(desk.app, |ctrl, _| {
                ctrl.store_data.hosts.push(PairedHostRecord {
                    host_id: "other".into(),
                    address: if fails { "unavailable".into() } else { "joined".into() },
                    ..record()
                });
                ctrl.media_host_id = Some("other".into());
            });
            if fails {
                desk.ctrl.update(desk.app, |ctrl, _| ctrl.retry_desktop(false));
                desk.until(|ctrl| matches!(&ctrl.lifecycle.host_link, HostLink::Error(e) if e.contains("unavailable")));
                assert!(!desk.permitted());
            } else {
                desk.connect();
                assert!(desk.permitted());
                let start = wire_log::since(0).len();
                assert!(!desk.paste());
                assert_eq!(desk.presses_since(start), 1);
                assert!(desk.toast().is_none());
                assert_eq!(b.text().as_deref(), Some("DP-theirs"));
                desk.loses_connection();
            }

            *desk.joined.host.lock().unwrap() = a.runtime.clone();
            desk.ctrl.update(desk.app, |ctrl, _| ctrl.media_host_id = Some("host".into()));
            desk.connect();
            assert!(desk.permitted());
            let allowed = case == "unchanged";
            for attempt in 1..=3 {
                if attempt == 2 && let Some((session, ack)) = &late {
                    assert_ne!(*session, desk.session);
                    desk.answer(*session, ack.clone());
                    assert_eq!(desk.ctrl.read_with(desk.app, |ctrl, _| ctrl.clipboard_controller.last_confirmed_host_seq), 0);
                }
                let start = wire_log::since(0).len();
                let waits = desk.paste();
                let presses = desk.presses_since(start);
                let refused = desk.toast() == Some(tr::paste_not_delivered().to_string());
                if (presses, waits, refused) != (usize::from(allowed), false, !allowed) {
                    wrong.push(format!("{case} dial_failed={fails} attempt={attempt} V={presses} wait={waits} refused={refused}"));
                }
            }
            assert_eq!(desk.sent(), sent, "no replay, image offer or pixel transfer");

            let start = wire_log::since(0).len();
            desk.local.copy(Some("DP-fresh"), None);
            assert!(desk.paste());
            let (session, ack) = desk.take_answer();
            if let Some((old, previous)) = late {
                assert_ne!(previous.update_id, ack.update_id);
                desk.answer(old, previous);
            }
            assert_eq!(desk.presses_since(start), 0);
            assert!(desk.waits());
            desk.answer(session, ack.clone());
            assert_eq!(desk.presses_since(start), 1, "the matching answer releases the paste");
            assert!(!desk.waits());
            desk.answer(session, ack.clone());
            assert_eq!(desk.presses_since(start), 1, "a duplicate answer releases nothing");
            assert_eq!(a.text().as_deref(), Some("DP-fresh"));
            assert_eq!(desk.sent(), [sent[0] + 1, sent[1], sent[2]]);
            assert!(wire_log::since(start).iter().any(|(_, w)| {
                matches!(w, Wire::Copy { id, name } if id == &ack.update_id && name == "DP-fresh")
            }));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[cfg(all(deskpane_isolated_tests, target_os = "macos"))]
mod refusal;
