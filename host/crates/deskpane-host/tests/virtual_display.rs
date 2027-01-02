//! The virtual display through a real session, against the simulated
//! driver: only the visitor with control may change it, it follows Windows
//! renaming it, survives a reconnect and is removed after the visitor left.
//! A Host left without any display still takes visitors who add it again.

use std::sync::Arc;
use std::time::Duration;

use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::DesktopBackend;
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::session::{handle_connection, HostRuntime};
use deskpane_host::virtual_display::mock::MockBackend;
use deskpane_host::virtual_display::{reason, Manager, MemoryLedger, VirtualDisplays};
use deskpane_protocol::{
    read_message, write_message, Capabilities, ControlState, DisplayMode, Hello, MessageBody,
    VirtualDisplayLayout, VirtualDisplayRequest, VirtualDisplayState, VirtualDisplayStatus, WireMessage,
};
use tokio::io::DuplexStream;

struct Host {
    runtime: Arc<HostRuntime>,
    vd: Arc<VirtualDisplays>,
    mock: MockBackend,
    desktop: Arc<MockDesktopBackend>,
    _dir: tempfile::TempDir,
}

fn host() -> Host {
    host_with_grace(Duration::ZERO)
}

fn host_with_grace(grace: Duration) -> Host {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: "mac".into(),
        client_name: "Mac".into(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        terminal_enabled: false,
        file_transfer_enabled: false,
        gamepad_enabled: false,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let mock = MockBackend::with(|s| s.owned_config = true);
    let mut manager = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    manager.grace = grace;
    manager.appear_timeout = Duration::ZERO;
    manager.settle = Duration::ZERO;
    let vd = VirtualDisplays::new(manager);
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut rt = HostRuntime::new(store, state, desktop.clone(), None);
    rt.virtual_display = Some(vd.clone());
    rt.display_poll_interval = Duration::from_millis(50);
    Host { runtime: Arc::new(rt), vd, mock, desktop, _dir: dir }
}

async fn connect(host: &Host, virtual_display: bool) -> (DuplexStream, tokio::task::JoinHandle<()>) {
    connect_with_control_state(host, virtual_display, true).await
}

async fn connect_with_control_state(host: &Host, virtual_display: bool, control_state: bool) -> (DuplexStream, tokio::task::JoinHandle<()>) {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let task = tokio::spawn(handle_connection(server, host.runtime.clone()));
    let hello = WireMessage::v1(MessageBody::Hello(Hello {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        auth_token: "token".into(),
        capabilities: Capabilities {
            virtual_display,
            control_state,
            desktop_input: false,
            diagnostic_ids: true,
            ..Default::default()
        },
        session: None,
    }));
    write_message(&mut client, &hello).await.unwrap();
    let MessageBody::Welcome(welcome) = next(&mut client, |_| true).await else {
        panic!("no welcome")
    };
    assert_eq!(welcome.capabilities.virtual_display, virtual_display);
    (client, task)
}

async fn next(client: &mut DuplexStream, want: impl Fn(&MessageBody) -> bool) -> MessageBody {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = read_message(client).await.unwrap().expect("session ended");
            if want(&msg.body) {
                return msg.body;
            }
        }
    })
    .await
    .expect("timed out")
}

async fn status(client: &mut DuplexStream, want: impl Fn(&VirtualDisplayStatus) -> bool) -> VirtualDisplayStatus {
    match next(client, |b| matches!(b, MessageBody::VirtualDisplayStatus(s) if want(s))).await {
        MessageBody::VirtualDisplayStatus(s) => s,
        _ => unreachable!(),
    }
}

async fn send(client: &mut DuplexStream, body: MessageBody) {
    write_message(client, &WireMessage::v1(body)).await.unwrap();
}

/// Extends the desktop, so the display takes the requested mode.
async fn request(client: &mut DuplexStream, mode: Option<DisplayMode>) {
    request_as(client, mode, VirtualDisplayLayout::Extend).await;
}

async fn request_as(client: &mut DuplexStream, mode: Option<DisplayMode>, layout: VirtualDisplayLayout) {
    send(client, MessageBody::VirtualDisplay(VirtualDisplayRequest { mode, layout, exit: false })).await;
}

async fn take_control(client: &mut DuplexStream) {
    send(client, MessageBody::ControlState(ControlState { text_control_epoch: None, active: true, reason: "ready".into() })).await;
}

#[tokio::test]
async fn only_the_visitor_with_control_can_add_the_display() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    let first = status(&mut client, |_| true).await;
    assert_eq!(first.state, VirtualDisplayState::Off);
    // Watching only: the request is refused and the driver is untouched.
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    let refused = status(&mut client, |s| s.state == VirtualDisplayState::Failed).await;
    assert_eq!(refused.reason.as_deref(), Some(reason::CONTROLLER_ONLY));
    assert!(host.mock.state().toggles.is_empty());

    take_control(&mut client).await;
    let mode = DisplayMode::new(2560, 1440, 120);
    request(&mut client, Some(mode)).await;
    let active = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    assert!(active.actual.unwrap().matches(&mode));
    assert_eq!(active.display_id.as_deref(), Some("DISPLAY46"));

    request(&mut client, None).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Off).await;
    assert!(!host.mock.state().enabled);
}

#[tokio::test]
async fn the_four_reference_modes_and_an_unsupported_request() {
    let host = host();
    host.mock.state().owned_config = false;
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    for mode in [
        DisplayMode::new(1920, 1080, 60),
        DisplayMode::new(2560, 1440, 120),
        DisplayMode::new(3840, 2160, 60),
    ] {
        request(&mut client, Some(mode)).await;
        let s = status(&mut client, |s| matches!(s.state, VirtualDisplayState::Active | VirtualDisplayState::Failed)).await;
        assert_eq!(s.state, VirtualDisplayState::Active, "{mode}");
        assert!(s.actual.unwrap().matches(&mode), "{mode}");
    }
    // Not offered without a configuration of DeskPane: refused clearly, and
    // the display keeps its mode.
    request(&mut client, Some(DisplayMode::new(3440, 1440, 100))).await;
    let s = status(&mut client, |s| s.state == VirtualDisplayState::Failed).await;
    assert_eq!(s.reason.as_deref(), Some(reason::MODE_UNSUPPORTED));
    assert!(s.actual.unwrap().matches(&DisplayMode::new(3840, 2160, 60)));
    assert!(!s.modes.is_empty());
    // With its own configuration DeskPane adds the mode.
    host.mock.state().owned_config = true;
    request(&mut client, Some(DisplayMode::new(3440, 1440, 100))).await;
    let s = status(&mut client, |s| matches!(s.state, VirtualDisplayState::Active | VirtualDisplayState::Failed)).await;
    assert_eq!(s.state, VirtualDisplayState::Active);
    assert!(s.actual.unwrap().matches(&DisplayMode::new(3440, 1440, 100)));
}

#[tokio::test]
async fn reconnect_finds_the_renamed_display_restores_the_mode_and_cleanup_follows() {
    let host = host();
    let (mut client, task) = connect(&host, true).await;
    take_control(&mut client).await;
    let mode = DisplayMode::new(3440, 1440, 100);
    request(&mut client, Some(mode)).await;
    let created = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;

    // The connection drops. The display stays for the grace period.
    drop(client);
    task.await.unwrap();
    let (mut client, task) = connect(&host, true).await;
    let resumed = status(&mut client, |_| true).await;
    assert_eq!(resumed.state, VirtualDisplayState::Active);
    assert_eq!(resumed.display_id, created.display_id);
    // The mode is only restored for a visitor with control.
    take_control(&mut client).await;

    // Windows renumbers the display and resets its mode, as measured.
    host.mock.state().bounce();
    // The control message is handled by the session in its own time.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        host.vd.tick().await;
        if host.mock.state().ours.as_ref().is_some_and(|o| o.actual().matches(&mode)) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the mode was not restored");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let followed = status(&mut client, |s| {
        s.display_id != created.display_id && s.actual.as_ref().is_some_and(|a| a.matches(&mode))
    })
    .await;
    assert_ne!(followed.display_id, created.display_id);
    assert!(followed.actual.unwrap().matches(&mode), "{followed:?}");

    // The visitor leaves for good: only DeskPane's display goes away.
    drop(client);
    task.await.unwrap();
    host.vd.tick().await;
    let s = host.mock.state();
    assert!(!s.enabled && s.ours.is_none());
    assert_eq!(s.physical, deskpane_host::virtual_display::mock::State::default().physical);
}

#[tokio::test]
async fn older_clients_never_see_the_capability() {
    let host = host();
    let (mut client, _task) = connect(&host, false).await;
    take_control(&mut client).await;
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    let MessageBody::Error(e) = next(&mut client, |b| matches!(b, MessageBody::Error(_))).await else {
        unreachable!()
    };
    assert!(!e.fatal);
    assert!(host.mock.state().toggles.is_empty());
}

/// The display is removed once the grace period of a session that ended
/// without its normal cleanup is over. The guard releases on another
/// thread if a request holds the manager, so wait a little.
async fn eventually_removed(host: &Host) {
    for _ in 0..50 {
        host.vd.tick().await;
        if !host.mock.state().enabled {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the display stayed: {:?}", host.mock.state().ours);
}

#[tokio::test]
async fn a_cancelled_session_still_starts_the_grace_period() {
    let host = host();
    let (mut client, task) = connect(&host, true).await;
    take_control(&mut client).await;
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    // The session future is dropped without reaching its end.
    task.abort();
    let _ = task.await;
    eventually_removed(&host).await;
}

#[tokio::test]
async fn a_session_ending_on_a_write_error_still_starts_the_grace_period() {
    let host = host();
    let (mut client, task) = connect(&host, true).await;
    take_control(&mut client).await;
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    // The peer goes away while the Host still has updates to write.
    drop(client);
    host.mock.state().bounce();
    host.vd.tick().await;
    tokio::time::timeout(Duration::from_secs(10), task).await.expect("session ended").unwrap();
    eventually_removed(&host).await;
}

#[tokio::test]
async fn waiting_requests_are_void_once_control_ends() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    // Hold the manager so the requests wait in the queue.
    let blocker = {
        let vd = host.vd.clone();
        tokio::spawn(async move { vd.request("other".into(), None).await })
    };
    let _ = blocker.await;
    for mode in [DisplayMode::new(1920, 1080, 60), DisplayMode::new(2560, 1440, 120)] {
        request(&mut client, Some(mode)).await;
    }
    send(&mut client, MessageBody::ControlState(ControlState { text_control_epoch: None, active: false, reason: "paused".into() })).await;
    // Whatever had not run yet is refused; nothing runs afterwards.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let toggles = host.mock.state().toggles.len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(host.mock.state().toggles.len(), toggles);
    request(&mut client, Some(DisplayMode::new(3840, 2160, 60))).await;
    let refused = status(&mut client, |s| s.reason.as_deref() == Some(reason::CONTROLLER_ONLY)).await;
    assert_eq!(refused.state, VirtualDisplayState::Failed);
}

#[tokio::test]
async fn the_queue_of_one_session_is_bounded() {
    use deskpane_host::virtual_display::{SessionRequests, QUEUE};
    let host = host();
    let requests = SessionRequests::new(host.vd.clone(), "mac".into());
    requests.control(true);
    // Keep the simulated driver busy so the first request runs and waits.
    let held = hold(&host.mock);
    assert!(requests.submit(Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Extend));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let accepted = (0..QUEUE + 3)
        .take_while(|_| requests.submit(Some(DisplayMode::new(2560, 1440, 120)), VirtualDisplayLayout::Extend))
        .count();
    drop(held);
    assert_eq!(accepted, QUEUE);
}

#[tokio::test]
async fn requests_waiting_when_control_ends_never_run() {
    use deskpane_host::virtual_display::SessionRequests;
    let host = host();
    let requests = SessionRequests::new(host.vd.clone(), "mac".into());
    requests.control(true);
    let held = hold(&host.mock);
    // The first starts and waits for the driver; the others wait in line.
    assert!(requests.submit(Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Extend));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(requests.submit(Some(DisplayMode::new(2560, 1440, 120)), VirtualDisplayLayout::Extend));
    assert!(requests.submit(Some(DisplayMode::new(3840, 2160, 60)), VirtualDisplayLayout::Extend));
    requests.invalidate();
    drop(held);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let modes = host.mock.state().mode_sets.clone();
    assert!(modes.iter().all(|(_, m)| m.width == 1920), "a waiting request ran: {modes:?}");
    let now = host.vd.subscribe().borrow().status.clone();
    assert_eq!(now.reason.as_deref(), Some(reason::CONTROLLER_ONLY));
    // The one that was already running gives its display back at once.
    eventually_removed(&host).await;
}

/// Keeps the simulated driver busy, on its own thread, until the returned
/// sender is dropped.
fn hold(mock: &MockBackend) -> std::sync::mpsc::Sender<()> {
    let state = mock.0.clone();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (ready, held) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _busy = state.lock().unwrap();
        ready.send(()).unwrap();
        let _ = wait.recv();
    });
    held.recv().unwrap();
    release
}

#[tokio::test]
async fn a_reconnect_cancelled_while_resuming_still_gives_the_display_back() {
    use deskpane_host::virtual_display::SessionRequests;
    let mock = MockBackend::with(|s| s.owned_config = true);
    let mut manager = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    manager.grace = Duration::from_millis(300);
    manager.appear_timeout = Duration::ZERO;
    let vd = VirtualDisplays::new(manager);
    let first = SessionRequests::new(vd.clone(), "mac".into());
    first.control(true);
    assert!(first.submit(Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Extend));
    for _ in 0..50 {
        if vd.subscribe().borrow().status.state == VirtualDisplayState::Active {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(first);
    // The visitor reconnects; the resume waits for the busy driver, and the
    // new session is cancelled before it finishes.
    let held = hold(&mock);
    let second = SessionRequests::new(vd.clone(), "mac".into());
    assert!(tokio::time::timeout(Duration::from_millis(100), second.resume()).await.is_err());
    drop(second);
    drop(held);
    tokio::time::sleep(Duration::from_millis(500)).await;
    for _ in 0..50 {
        vd.tick().await;
        if !mock.state().enabled {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the display stayed after the cancelled reconnect");
}

#[tokio::test]
async fn input_paused_for_a_display_change_keeps_control_of_the_display() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    let mode = DisplayMode::new(3440, 1440, 100);
    request(&mut client, Some(mode)).await;
    let created = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;

    // The displays change, as when the virtual display changes its mode or
    // a monitor comes back: the Host pauses input until the visitor confirms.
    let mut displays = deskpane_host::desktop::DesktopBackend::list_displays(host.desktop.as_ref()).unwrap();
    displays[0].width += 1;
    host.desktop.set_displays(displays);
    next(&mut client, |b| matches!(b, MessageBody::ControlState(c) if !c.active && c.reason == "display_changed")).await;

    // The visitor still controls the display: a reset mode is restored
    // without confirming control again.
    host.mock.state().bounce();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        host.vd.tick().await;
        if host.mock.state().ours.as_ref().is_some_and(|o| o.actual().matches(&mode)) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the mode was not restored during the input pause");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let s = status(&mut client, |s| s.display_id != created.display_id && s.actual.as_ref().is_some_and(|a| a.matches(&mode))).await;
    assert_eq!(s.state, VirtualDisplayState::Active);
}

/// The list the simulated desktop shows, with the virtual display as `id`.
fn show(host: &Host, id: &str, width: u32, height: u32) {
    let mut displays = deskpane_host::desktop::DesktopBackend::list_displays(host.desktop.as_ref()).unwrap();
    displays.truncate(1);
    let mut ours = displays[0].clone();
    (ours.id, ours.x, ours.width, ours.height, ours.is_primary) = (id.into(), displays[0].width as i32, width, height, false);
    displays.push(ours);
    host.desktop.set_displays(displays);
}

#[tokio::test]
async fn a_new_mode_updates_the_display_list_without_a_reconnect() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    for (width, height) in [(1920, 1080), (2560, 1440)] {
        // The display keeps its name; only its size changes.
        show(&host, "DISPLAY46", width, height);
        request(&mut client, Some(DisplayMode::new(width, height, 60))).await;
        // Usually the result brings the list. The Host's regular look at the
        // displays may be first.
        let (mut listed, mut active) = (None, false);
        while listed.is_none() || !active {
            match next(&mut client, |_| true).await {
                MessageBody::DisplayState(d) => {
                    let size = d.displays.iter().find(|d| d.id == "DISPLAY46").map(|d| (d.width, d.height));
                    if size == Some((width, height)) {
                        listed = Some(d);
                    }
                }
                MessageBody::VirtualDisplayStatus(s) => active |= s.state == VirtualDisplayState::Active,
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn a_display_change_or_a_stopped_picture_does_not_keep_the_visitor_from_removing_the_display() {
    for lost_picture in [false, true] {
        let host = host();
        let (mut client, _task) = connect(&host, true).await;
        take_control(&mut client).await;
        request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
        status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
        show(&host, "DISPLAY7", 1280, 720);
        next(&mut client, |b| matches!(b, MessageBody::ControlState(c) if !c.active && c.reason == "display_changed")).await;
        if lost_picture {
            // The client restarts its picture and says so.
            send(&mut client, MessageBody::ControlState(ControlState { text_control_epoch: None, active: false, reason: "signal_lost".into() })).await;
        }
        request(&mut client, None).await;
        let s = status(&mut client, |s| matches!(s.state, VirtualDisplayState::Off | VirtualDisplayState::Failed)).await;
        assert_eq!(s.state, VirtualDisplayState::Off, "{s:?}");
        assert!(!host.mock.state().enabled);
    }
}

#[tokio::test]
async fn without_control_the_display_cannot_be_removed_whatever_the_picture_does() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    // The visitor only watches now. A picture that stops changes nothing.
    for reason in ["user_toggle", "signal_lost"] {
        send(&mut client, MessageBody::ControlState(ControlState { text_control_epoch: None, active: false, reason: reason.into() })).await;
        request(&mut client, None).await;
        let s = status(&mut client, |s| matches!(s.state, VirtualDisplayState::Off | VirtualDisplayState::Failed)).await;
        assert_eq!(s.reason.as_deref(), Some(reason::CONTROLLER_ONLY));
    }
    // In control again, but the Host takes it away.
    take_control(&mut client).await;
    host.runtime.set_control_enabled(false).await.unwrap();
    next(&mut client, |b| matches!(b, MessageBody::ControlState(c) if !c.active && c.reason == "host_paused")).await;
    request(&mut client, None).await;
    let s = status(&mut client, |s| matches!(s.state, VirtualDisplayState::Off | VirtualDisplayState::Failed)).await;
    assert_eq!(s.reason.as_deref(), Some(reason::CONTROLLER_ONLY));
    assert!(host.mock.state().enabled);
}

#[tokio::test]
async fn losing_control_still_stops_restoring_the_mode() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    let mode = DisplayMode::new(3440, 1440, 100);
    request(&mut client, Some(mode)).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    send(&mut client, MessageBody::ControlState(ControlState { text_control_epoch: None, active: false, reason: "paused".into() })).await;
    // Give the session time to handle the message, then provoke a reset.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sets = host.mock.state().mode_sets.len();
    host.mock.state().bounce();
    for _ in 0..5 {
        host.vd.tick().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(host.mock.state().mode_sets.len(), sets, "no change to Windows without control");
}

#[tokio::test]
async fn the_display_replaces_the_main_display_unless_asked_to_extend() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    // Omitted layout defaults to Replace: incompatible 120 Hz detaches primary without downgrading.
    let mode_120 = DisplayMode::new(2560, 1440, 120);
    send(&mut client, MessageBody::VirtualDisplay(serde_json::from_str(r#"{"mode":{"width":2560,"height":1440,"refresh_hz":120}}"#).unwrap())).await;
    let s = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    assert_eq!(s.layout, Some(VirtualDisplayLayout::Replace), "{s:?}");
    assert_eq!(s.requested, Some(mode_120));
    assert!(s.actual.unwrap().matches(&mode_120));
    // Compatible 60 Hz under default Replace mirrors the primary directly.
    let mode_60 = DisplayMode::new(2560, 1440, 60);
    send(&mut client, MessageBody::VirtualDisplay(serde_json::from_str(r#"{"mode":{"width":2560,"height":1440,"refresh_hz":60}}"#).unwrap())).await;
    let s = status(&mut client, |s| s.layout == Some(VirtualDisplayLayout::Mirror)).await;
    assert!(s.actual.unwrap().matches(&mode_60));
    // Switching to Extend restores the original primary untouched.
    request_as(&mut client, Some(mode_120), VirtualDisplayLayout::Extend).await;
    let s = status(&mut client, |s| s.layout == Some(VirtualDisplayLayout::Extend)).await;
    assert!(s.actual.unwrap().matches(&mode_120));
    assert_eq!(host.mock.state().physical, deskpane_host::virtual_display::mock::State::default().physical);
}

/// The display is removed a minute after the visitor left, even if it was
/// the only display. The next visitor must still get in, take control, add
/// the display again and get its picture.
#[tokio::test]
async fn a_host_left_without_any_display_takes_the_next_visitor() {
    let host = host();
    host.mock.state().physical.clear();
    let (mut client, task) = connect(&host, true).await;
    take_control(&mut client).await;
    request_as(&mut client, Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Mirror).await;
    let s = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    assert!(s.alone, "{s:?}");
    drop(client);
    task.await.unwrap();
    eventually_removed(&host).await;

    // Nothing left to show or capture.
    host.desktop.set_displays(Vec::new());
    let (mut client, _task) = connect(&host, true).await;
    let first = status(&mut client, |_| true).await;
    assert_eq!(first.state, VirtualDisplayState::Off);
    take_control(&mut client).await;
    request_as(&mut client, Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Mirror).await;
    let s = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    let id = s.display_id.clone().expect("display");
    // Windows shows the display: the session offers it and selects it.
    let displays = vec![deskpane_protocol::DisplayInfo {
        id: id.clone(),
        name: "DeskPane Virtual Display".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: 1.0,
        is_primary: true,
    }];
    host.desktop.set_displays(displays);
    let MessageBody::DisplayState(state) =
        next(&mut client, |b| matches!(b, MessageBody::DisplayState(d) if !d.displays.is_empty())).await
    else {
        unreachable!()
    };
    assert_eq!(state.displays[0].id, id);
    assert_eq!(state.selected_display_id.as_deref(), Some(id.as_str()));
}

/// What the client sends when it takes control before there is a picture.
async fn await_picture(client: &mut DuplexStream) {
    send(client, MessageBody::ControlState(ControlState { text_control_epoch: None, active: false, reason: "awaiting_picture".into() })).await;
}

/// Everything the Host says about the display within a moment.
async fn said(client: &mut DuplexStream) -> Vec<VirtualDisplayStatus> {
    let mut all = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(1500), async {
        loop {
            all.push(status(client, |_| true).await);
        }
    })
    .await;
    all
}

fn unplug(host: &Host) {
    host.mock.state().physical.clear();
    host.desktop.set_displays(Vec::new());
}

#[tokio::test]
async fn a_host_without_a_display_says_so_and_gets_one_before_there_is_a_picture() {
    let host = host();
    unplug(&host);
    let (mut client, task) = connect(&host, true).await;
    // The first status says nothing about other displays.
    let first = status(&mut client, |_| true).await;
    assert!(first.state == VirtualDisplayState::Off && !first.alone, "{first:?}");
    await_picture(&mut client).await;
    let none = status(&mut client, |s| s.alone).await;
    assert_eq!(none.state, VirtualDisplayState::Off);
    assert_eq!(host.desktop.wakes(), 1);

    let mode = DisplayMode::new(2560, 1440, 120);
    request(&mut client, Some(mode)).await;
    let s = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    assert!(s.actual.unwrap().matches(&mode));
    let id = s.display_id.unwrap();
    host.desktop.set_displays(vec![deskpane_protocol::DisplayInfo {
        id: id.clone(),
        name: "DeskPane Virtual Display".into(),
        x: 0,
        y: 0,
        width: 2560,
        height: 1440,
        dpi_scale: 1.0,
        is_primary: true,
    }]);
    next(&mut client, |b| {
        matches!(b, MessageBody::DisplayState(d) if d.selected_display_id.as_deref() == Some(id.as_str()))
    })
    .await;

    // A monitor comes on: both stay, and the picture stays on this one.
    let monitor = deskpane_host::virtual_display::mock::State::default().physical;
    host.mock.state().physical = monitor.clone();
    host.vd.tick().await;
    let s = status(&mut client, |s| s.state == VirtualDisplayState::Active && !s.alone).await;
    assert_eq!(s.display_id.as_deref(), Some(id.as_str()));
    assert!(host.mock.state().physical == monitor && host.mock.state().off.is_empty());

    // Removing it now works, and the Host does not mention it again, also
    // when the monitor goes.
    request(&mut client, None).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Off).await;
    unplug(&host);
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
    assert_eq!(host.mock.state().toggles, [true, false]);
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn a_host_with_any_display_says_nothing_until_it_disappears() {
    // One monitor, or only the display of another program.
    for path in [None, Some(r"\\?\DISPLAY#GVD0000#1&2a3b4c5d&0&UID256")] {
        let host = host();
        if let Some(path) = path {
            host.mock.state().physical[0].device_path = path.into();
        }
        let (mut client, _task) = connect(&host, true).await;
        take_control(&mut client).await;
        assert!(said(&mut client).await.iter().all(|s| !s.alone));
        assert_eq!(host.desktop.wakes(), 0);
        // When it disappears during the visit, the Host detects the empty topology
        // and reports `alone: true` exactly once.
        unplug(&host);
        let statuses: Vec<_> = said(&mut client).await.into_iter().filter(|s| s.alone).collect();
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        assert_eq!(statuses[0].state, VirtualDisplayState::Off);
        assert_eq!(host.desktop.wakes(), 1);
        assert!(host.mock.state().toggles.is_empty());
    }
}

#[tokio::test]
async fn mid_session_placeholder_display_loss_reports_alone_once_and_recovers() {
    let host = host();
    let (mut client, task) = connect(&host, true).await;
    take_control(&mut client).await;
    assert!(said(&mut client).await.iter().all(|s| !s.alone));

    // Physical monitor vanishes and Windows replaces it with a 1024x768 placeholder
    // (empty device_path) rather than an empty list.
    host.mock.state().physical = deskpane_host::virtual_display::mock::State::headless().physical;
    host.desktop.set_displays(vec![deskpane_protocol::DisplayInfo {
        id: "DISPLAY5".into(),
        name: "Generic Non-PnP Monitor".into(),
        x: 0,
        y: 0,
        width: 1024,
        height: 768,
        dpi_scale: 1.0,
        is_primary: true,
    }]);

    let alone = status(&mut client, |s| s.alone).await;
    assert_eq!(alone.state, VirtualDisplayState::Off);
    // Does not spam repeated alone reports before a request arrives.
    assert!(said(&mut client).await.iter().all(|s| !s.alone));

    let mode = DisplayMode::new(3840, 2160, 144);
    request(&mut client, Some(mode)).await;
    let active = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    assert!(active.actual.unwrap().matches(&mode));
    assert_eq!(host.mock.state().toggles, [true]);
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn static_screen_with_present_or_connected_display_never_triggers_virtual_display() {
    // 1) Active physical monitor with no video updates at all.
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
    assert_eq!(host.desktop.wakes(), 0);
    assert!(host.mock.state().toggles.is_empty());

    // 2) Monitor still reported connected in QDC_ALL_PATHS (powered off / HPD kept),
    //    even if desktop display list becomes empty: must NOT assume headless.
    let monitor = host.mock.state().physical.pop().unwrap();
    host.mock.state().off.push(monitor);
    host.desktop.set_displays(Vec::new());
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
    assert_eq!(host.desktop.wakes(), 0);
    assert!(host.mock.state().toggles.is_empty());
}

#[tokio::test]
async fn mid_session_topology_recheck_catches_delayed_target_disconnect() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    assert!(said(&mut client).await.iter().all(|s| !s.alone));

    // GDI switches to a placeholder first. The target stays connected for
    // more than the old three extra polls, then disappears without a new list.
    let monitor = host.mock.state().physical.pop().unwrap();
    host.mock.state().off.push(monitor);
    host.mock.state().physical = deskpane_host::virtual_display::mock::State::headless().physical;
    let mut placeholder = host.desktop.list_displays().unwrap().remove(0);
    placeholder.width = 1024;
    placeholder.height = 768;
    host.desktop.set_displays(vec![placeholder]);
    next(&mut client, |b| matches!(b, MessageBody::DisplayState(d) if d.displays.len() == 1)).await;
    tokio::time::sleep(host.runtime.display_poll_interval * 7).await;
    assert_eq!(host.desktop.wakes(), 0);
    host.mock.state().off.clear();

    let alone = status(&mut client, |s| s.alone).await;
    assert_eq!(alone.state, VirtualDisplayState::Off);
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
}

#[tokio::test]
async fn unchanged_placeholder_outlasts_delayed_disconnect_and_rearms_on_return() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    let original = host.desktop.list_displays().unwrap();
    assert!(!original.is_empty());
    let monitor = host.mock.state().physical.pop().unwrap();
    host.mock.state().off.push(monitor.clone());
    // The GDI list never changes. Keep the target connected for many poll
    // periods before it vanishes from QueryDisplayConfig as well.
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
    assert_eq!(host.desktop.wakes(), 0);
    for episode in 1..=2 {
        host.mock.state().off.clear();
        let reports = said(&mut client).await;
        assert_eq!(reports.iter().filter(|s| s.alone).count(), 1, "{reports:?}");
        assert_eq!(host.desktop.wakes(), episode);
        host.mock.state().off.push(monitor.clone());
        status(&mut client, |s| !s.alone && s.state == VirtualDisplayState::Off).await;
    }
    assert_eq!(host.desktop.list_displays().unwrap(), original);
    assert!(host.mock.state().toggles.is_empty());
}

#[tokio::test]
async fn topology_jitter_within_settle_does_not_report_alone_or_create_display() {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: "mac".into(),
        client_name: "Mac".into(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        terminal_enabled: false,
        file_transfer_enabled: false,
        gamepad_enabled: false,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let mock = MockBackend::with(|s| s.owned_config = true);
    let mut manager = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    manager.grace = Duration::ZERO;
    manager.appear_timeout = Duration::ZERO;
    manager.settle = Duration::from_millis(350);
    let vd = VirtualDisplays::new(manager);
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut rt = HostRuntime::new(store, state, desktop.clone(), None);
    rt.virtual_display = Some(vd.clone());
    rt.display_poll_interval = Duration::from_millis(50);
    let host = Host { runtime: Arc::new(rt), vd, mock, desktop, _dir: dir };

    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    assert!(said(&mut client).await.iter().all(|s| !s.alone));

    // Brief disconnect shorter than `settle`: must NOT report alone.
    let saved_physical = host.mock.state().physical.clone();
    let saved_displays = host.desktop.list_displays().unwrap();
    unplug(&host);
    tokio::time::sleep(Duration::from_millis(120)).await;
    host.mock.state().physical = saved_physical;
    host.desktop.set_displays(saved_displays);
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
    assert!(host.mock.state().toggles.is_empty());

    // Sustained disconnect >= settle: reports alone exactly once.
    unplug(&host);
    let alone = status(&mut client, |s| s.alone).await;
    assert_eq!(alone.state, VirtualDisplayState::Off);
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
}

#[tokio::test]
async fn manually_selected_display_survives_other_display_loss_without_creating_vd() {
    let host = host();
    let second = deskpane_host::virtual_display::Output {
        id: "DISPLAY2".into(),
        device_path: r"\\?\DISPLAY#DEF5678#5&1f2e3d4c&0&UID4353#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".into(),
        ours: false,
        x: 3840,
        y: 0,
        width: 2560,
        height: 1440,
        refresh_millihz: 60_000,
        scale: 100,
        primary: false,
        cloned: false,
    };
    host.mock.state().physical[0].id = "DISPLAY1".into();
    host.mock.state().physical.push(second);

    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    send(
        &mut client,
        MessageBody::SelectDisplay(deskpane_protocol::SelectDisplay { display_id: "DISPLAY2".into() }),
    )
    .await;
    next(&mut client, |b| {
        matches!(b, MessageBody::DisplayState(d) if d.selected_display_id.as_deref() == Some("DISPLAY2"))
    })
    .await;

    // Primary DISPLAY1 goes away while manually selected DISPLAY2 remains online.
    host.mock.state().physical.retain(|o| o.id == "DISPLAY2");
    host.desktop.set_displays(vec![deskpane_protocol::DisplayInfo {
        id: "DISPLAY2".into(),
        name: "Secondary 1440p".into(),
        x: 0,
        y: 0,
        width: 2560,
        height: 1440,
        dpi_scale: 1.0,
        is_primary: true,
    }]);
    let MessageBody::DisplayState(ds) = next(&mut client, |b| {
        matches!(b, MessageBody::DisplayState(d) if d.displays.len() == 1)
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(ds.selected_display_id.as_deref(), Some("DISPLAY2"));
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
    assert_eq!(host.desktop.wakes(), 0);
    assert!(host.mock.state().toggles.is_empty());
}

#[tokio::test]
async fn manual_close_suppresses_mid_session_recovery_until_reconnect() {
    let host = host_with_grace(Duration::from_secs(60));
    let (mut client, task) = connect(&host, true).await;
    take_control(&mut client).await;

    // User opens virtual display alongside physical monitor, then manually removes it.
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    request(&mut client, None).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Off).await;

    // Physical display disappears in the same session: manual close is respected.
    unplug(&host);
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
    assert_eq!(host.mock.state().toggles, [true, false]);

    // A fresh reconnect sees the headless Host normally and offers recovery.
    drop(client);
    task.await.unwrap();
    let (mut client, task) = connect(&host, true).await;
    await_picture(&mut client).await;
    let alone = status(&mut client, |s| s.alone).await;
    assert_eq!(alone.state, VirtualDisplayState::Off);
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn mid_session_recovered_vd_survives_reconnect_grace_without_duplicate() {
    let host = host_with_grace(Duration::from_secs(60));
    let (mut client, task) = connect(&host, true).await;
    take_control(&mut client).await;
    assert!(said(&mut client).await.iter().all(|s| !s.alone));

    // Mid-session unplug -> Host reports alone -> client creates VD.
    unplug(&host);
    let alone = status(&mut client, |s| s.alone).await;
    assert_eq!(alone.state, VirtualDisplayState::Off);
    let mode = DisplayMode::new(2560, 1440, 120);
    request(&mut client, Some(mode)).await;
    let active = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    assert_eq!(host.mock.state().toggles, [true]);

    // Disconnect and reconnect within grace period: reuses existing VD without re-creating.
    drop(client);
    task.await.unwrap();
    let (mut client, task) = connect(&host, true).await;
    let resumed = status(&mut client, |_| true).await;
    assert_eq!(resumed.state, VirtualDisplayState::Active);
    assert_eq!(resumed.display_id, active.display_id);
    take_control(&mut client).await;
    assert!(said(&mut client).await.is_empty());
    assert_eq!(host.mock.state().toggles, [true]);
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn omitting_control_capabilities_never_grants_display_control() {
    let host = host();
    unplug(&host);
    let (mut client, _task) = connect_with_control_state(&host, true, false).await;
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    let refused = status(&mut client, |s| s.state == VirtualDisplayState::Failed).await;
    assert_eq!(refused.reason.as_deref(), Some(reason::CONTROLLER_ONLY));
    assert!(host.desktop.wakes() == 0 && host.mock.state().toggles.is_empty());
}

#[tokio::test]
async fn a_watching_visitor_neither_learns_of_it_nor_wakes_or_starts_anything() {
    let host = host();
    unplug(&host);
    let (mut client, _task) = connect(&host, true).await;
    for reason in ["user_toggle", "signal_lost"] {
        send(&mut client, MessageBody::ControlState(ControlState { text_control_epoch: None, active: false, reason: reason.into() })).await;
    }
    assert!(said(&mut client).await.iter().all(|s| !s.alone));
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    let refused = status(&mut client, |s| s.state == VirtualDisplayState::Failed).await;
    assert_eq!(refused.reason.as_deref(), Some(reason::CONTROLLER_ONLY));
    assert!(host.desktop.wakes() == 0 && host.mock.state().toggles.is_empty());
    // Taking control later in the visit is soon enough.
    await_picture(&mut client).await;
    status(&mut client, |s| s.alone).await;
}

#[tokio::test]
async fn without_a_driver_or_after_a_failed_start_it_is_said_once() {
    let host = host();
    unplug(&host);
    host.mock.state().adapter = deskpane_host::virtual_display::Adapter::Missing;
    let (mut client, _task) = connect(&host, true).await;
    await_picture(&mut client).await;
    let none: Vec<_> = said(&mut client).await.into_iter().filter(|s| s.alone).collect();
    assert_eq!(none.len(), 1, "{none:?}");
    assert_eq!(none[0].state, VirtualDisplayState::Unavailable);
    assert_eq!(none[0].reason.as_deref(), Some(reason::DRIVER_MISSING));

    let host = self::host();
    unplug(&host);
    host.mock.state().fail_enable = true;
    let (mut client, _task) = connect(&host, true).await;
    await_picture(&mut client).await;
    status(&mut client, |s| s.alone).await;
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    let failed = status(&mut client, |s| s.state == VirtualDisplayState::Failed).await;
    assert!(!failed.alone);
    assert!(said(&mut client).await.is_empty());
    assert_eq!(host.mock.state().toggles.iter().filter(|on| **on).count(), 1);
}

#[tokio::test]
async fn refused_removal_then_transport_loss_preserves_the_only_display_until_explicit_exit() {
    let host = host_with_grace(Duration::from_secs(60));
    unplug(&host);
    let (mut client, task) = connect(&host, true).await;
    await_picture(&mut client).await;
    status(&mut client, |s| s.alone).await;
    request(&mut client, Some(DisplayMode::new(1920, 1080, 60))).await;
    let active = status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    request(&mut client, None).await;
    status(&mut client, |s| s.reason.as_deref() == Some(reason::ONLY_DISPLAY)).await;
    drop(client);
    task.await.unwrap();
    host.vd.tick().await;
    let (mut client, task) = connect(&host, true).await;
    let resumed = status(&mut client, |_| true).await;
    assert_eq!(resumed.state, VirtualDisplayState::Active);
    assert_eq!(resumed.display_id, active.display_id);
    assert_eq!(resumed.actual, active.actual);
    assert_eq!(resumed.layout, active.layout);
    assert_eq!(host.mock.state().toggles, [true]);

    let exit = MessageBody::VirtualDisplay(VirtualDisplayRequest {
        mode: None, layout: VirtualDisplayLayout::Extend, exit: true,
    });
    send(&mut client, exit.clone()).await;
    status(&mut client, |s| s.reason.as_deref() == Some(reason::CONTROLLER_ONLY)).await;
    assert!(host.mock.state().enabled);
    await_picture(&mut client).await;
    send(&mut client, exit).await;
    tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    eventually_removed(&host).await;
    assert_eq!(host.mock.state().toggles, [true, false]);
}

#[tokio::test]
async fn in_flight_control_loss_voids_queued_remove_and_blocks_mode_restore() {
    use deskpane_host::virtual_display::SessionRequests;
    let mock = MockBackend::with(|s| s.owned_config = true);
    let mut manager = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    manager.grace = Duration::from_secs(60);
    manager.appear_timeout = Duration::ZERO;
    let vd = VirtualDisplays::new(manager);
    let requests = SessionRequests::new(vd.clone(), "mac".into());
    requests.control(true);

    // Stop inside the driver's adapter query, after the queue accepted the request.
    let gate = Arc::new((tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
    mock.state().block_read = Some(gate.clone());
    assert!(requests.submit(Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Extend));
    tokio::time::timeout(Duration::from_secs(5), gate.0.notified()).await.unwrap();
    assert!(requests.submit(Some(DisplayMode::new(2560, 1440, 120)), VirtualDisplayLayout::Extend));
    assert!(requests.submit(None, VirtualDisplayLayout::Extend));
    requests.control(false);
    requests.control(true); // Reacquiring control never revalidates old requests.
    gate.1.wait();
    vd.tick().await; // Wait for the manager lock.
    assert!(mock.state().toggles.is_empty());
    assert!(mock.state().mode_sets.is_empty());

    // A later authorized request succeeds. Revoke during the recovery read.
    let mut updates = vd.subscribe();
    assert!(requests.submit(Some(DisplayMode::new(2560, 1440, 120)), VirtualDisplayLayout::Extend));
    tokio::time::timeout(Duration::from_secs(5), updates.wait_for(|u| u.status.state == VirtualDisplayState::Active))
        .await.unwrap().unwrap();
    let sets = mock.state().mode_sets.clone();
    mock.state().bounce();
    mock.state().block_read = Some(gate.clone());
    let recovery = tokio::spawn(async move { vd.tick().await });
    tokio::time::timeout(Duration::from_secs(5), gate.0.notified()).await.unwrap();
    requests.control(false);
    gate.1.wait();
    recovery.await.unwrap();
    assert_eq!(mock.state().mode_sets, sets);
    assert_eq!(mock.state().toggles, [true]);
}

#[tokio::test]
async fn handoff_during_in_flight_request_never_lets_old_session_remove_new_owner() {
    use deskpane_host::virtual_display::SessionRequests;
    let mock = MockBackend::with(|s| s.owned_config = true);
    let mut manager = Manager::new(Box::new(mock.clone()), Box::new(MemoryLedger::default()));
    manager.grace = Duration::from_secs(60);
    manager.appear_timeout = Duration::ZERO;
    let vd = VirtualDisplays::new(manager);

    let old_session = SessionRequests::new(vd.clone(), "mac".into());
    old_session.control(true);
    assert!(old_session.submit(Some(DisplayMode::new(1920, 1080, 60)), VirtualDisplayLayout::Extend));
    for _ in 0..50 {
        if vd.subscribe().borrow().status.state == VirtualDisplayState::Active {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Control hands off to another client ("pc") while old_session queues removal and drops.
    let new_session = SessionRequests::new(vd.clone(), "pc".into());
    new_session.control(true);
    let gate = Arc::new((tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
    mock.state().block_read = Some(gate.clone());
    assert!(old_session.submit(None, VirtualDisplayLayout::Extend));
    tokio::time::timeout(Duration::from_secs(5), gate.0.notified()).await.unwrap();
    old_session.control(false);
    assert!(new_session.submit(Some(DisplayMode::new(2560, 1440, 120)), VirtualDisplayLayout::Extend));
    drop(old_session);
    gate.1.wait();

    for _ in 0..100 {
        if mock.state().ours.as_ref().is_some_and(|o| o.width == 2560) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(mock.state().toggles, [true], "no removal or restart on handoff");
    assert_eq!(vd.subscribe().borrow().owner.as_deref(), Some("pc"));
    assert_eq!(mock.state().ours.as_ref().unwrap().width, 2560);
    drop(new_session);
}

#[tokio::test]
async fn application_handoff_cancels_a_start_even_if_control_returns_before_the_driver_runs() {
    let host = host();
    let (mut client, _task) = connect(&host, true).await;
    take_control(&mut client).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Off).await;
    let registry = &host.runtime.remote_apps;
    let (_app, grant, _cancel) = registry
        .register_app("app".into(), "other".into(), "win:1".into(), None)
        .unwrap();
    assert!(grant.borrow().read_only);

    // Keep the manager busy until after both changes of ownership.
    let gate = host.mock.hold_manager(host.vd.clone()).await;
    let mode = Some(DisplayMode::new(1920, 1080, 60));
    request(&mut client, mode).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Starting).await;
    registry.takeover("other").unwrap();
    next(&mut client, |m| matches!(m, MessageBody::ControlState(s) if !s.active && s.reason == "taken_over")).await;
    // A delayed picture confirmation cannot reclaim the grant. The following
    // display request on the same stream must still be refused.
    take_control(&mut client).await;
    request(&mut client, mode).await;
    let late = status(&mut client, |s| s.state == VirtualDisplayState::Failed).await;
    assert_eq!(late.reason.as_deref(), Some(reason::CONTROLLER_ONLY));
    assert!(!grant.borrow().read_only);

    // Explicitly re-enable control with a picture, as the desktop UI does.
    send(&mut client, MessageBody::ControlState(ControlState {
        text_control_epoch: None,
        active: true,
        reason: "user_toggle".into(),
    })).await;
    next(&mut client, |m| matches!(m, MessageBody::ControlState(s) if s.active)).await;
    assert!(grant.borrow().read_only);
    drop(gate);
    let queued = status(&mut client, |s| s.state == VirtualDisplayState::Failed).await;
    assert_eq!(queued.reason.as_deref(), Some(reason::CONTROLLER_ONLY));
    assert!(host.mock.state().toggles.is_empty());
    assert!(host.vd.subscribe().borrow().owner.is_none());

    request(&mut client, mode).await;
    status(&mut client, |s| s.state == VirtualDisplayState::Active).await;
    assert_eq!(host.mock.state().toggles, [true]);
}
