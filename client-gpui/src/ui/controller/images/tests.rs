//! A real client session against a real Host session, joined in memory. The
//! desktop of the Host and the local clipboard are stand-ins, all images are
//! synthetic, and nothing here creates the native bridge or a window.
use super::*;
use super::super::clipboard_access::{Access, AccessState};
use crate::bridge::{ClipboardAccess, ClipboardText, PreparedImage, Unreadable};
use crate::model::{
    clipboard_owner::ClipboardOwner, file_clipboard::FileClipboardController, paste::Paste,
    state::TransportKind, store::PairedHostRecord,
};
use crate::transport::{
    BoxFuture, ConnectedTransport, HostClientEvent, HostTransport, TransportError, TransportTarget,
};
use deskpane_host::{
    clipboard_image::{ClipboardImage, ImageError},
    config::{HostStore, PairedClient},
    desktop::{DesktopBackend, mock::MockDesktopBackend},
    session::{HostRuntime, handle_connection},
};
use deskpane_protocol::{ClipboardToggle, ControlState, MessageBody, WireMessage};
use std::{
    sync::{Arc, Mutex, MutexGuard, atomic::{AtomicUsize, Ordering::SeqCst}},
    time::{Duration, Instant},
};
use tokio::sync::watch;

/// Joins the client to whichever Host is current. Connections for pixels wait
/// while `open` is false.
struct Joined {
    host: Mutex<Arc<HostRuntime>>,
    open: watch::Sender<bool>,
    pixels: AtomicUsize,
    /// Ends the last desktop session, as if the network were gone.
    cut: Mutex<Option<tokio::task::AbortHandle>>,
}

impl HostTransport for Joined {
    fn name(&self) -> &'static str {
        "joined"
    }

    fn connect<'a>(&'a self, target: &'a TransportTarget) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            if target.address == "unavailable" {
                return Err(TransportError::Connect {
                    endpoint: target.address.clone(),
                    source: std::io::ErrorKind::ConnectionRefused.into(),
                });
            }
            let host = self.host.lock().unwrap().clone();
            if target.stream_priority.is_some() {
                self.pixels.fetch_add(1, SeqCst);
                self.open.subscribe().wait_for(|open| *open).await.unwrap();
            }
            let (client, server) = tokio::io::duplex(64 * 1024);
            let session = crate::transport::client::host_runtime().spawn(handle_connection(server, host));
            // A background preview can follow the desktop on another stream.
            if target.wanted && target.stream_priority.is_none() {
                *self.cut.lock().unwrap() = Some(session.abort_handle());
            }
            Ok(ConnectedTransport {
                stream: Box::new(client),
                transport_kind: TransportKind::Lan,
                peer_fingerprint: "test".into(),
                endpoint: None,
                iroh_connection: None,
            })
        })
    }
}

#[derive(Default)]
struct Board {
    count: i64,
    reads: usize,
    text: Option<String>,
    image: Option<Result<ClipboardImage, ImageError>>,
    /// Counts only what came from the Host.
    images_written: usize,
    /// Like Windows, which does not count without access.
    stops_counting: bool,
    unreadable: bool,
    /// The count of a copy that the platform cannot read yet.
    pending: Option<i64>,
    access: ClipboardAccess,
    files: Option<Vec<std::path::PathBuf>>,
    files_written: usize,
    /// What happens in the middle of writing files.
    during_files: &'static str,
    /// Runs once, in the middle of reading text.
    during_read: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(windows)]
    unknown_baseline: bool,
    #[cfg(windows)]
    copy_on_hold: bool,
}

/// The clipboard of this computer. Sessions can share it.
#[derive(Default, Clone)]
struct Fake(Arc<Mutex<Board>>);

impl Fake {
    fn board(&self) -> MutexGuard<'_, Board> {
        self.0.lock().unwrap()
    }

    fn copy(&self, text: Option<&str>, image: Option<Result<ClipboardImage, ImageError>>) -> i64 {
        let mut board = self.board();
        if !board.stops_counting || board.access != ClipboardAccess::Off {
            board.count += 1;
        }
        (board.text, board.image, board.files) = (text.map(Into::into), image, None);
        board.count
    }

    fn copy_files(&self, files: &[std::path::PathBuf]) -> i64 {
        let count = self.copy(None, None);
        self.board().files = Some(files.into());
        count
    }

    fn count(&self) -> i64 {
        self.board().count
    }

    #[cfg(windows)]
    fn bind(&self, mut client: HostSessionClient) -> HostSessionClient {
        let local = self.clone();
        client.image_selection = Arc::new(move || {
            let board = local.board();
            (!board.unknown_baseline).then_some((0, board.count))
        });
        client
    }

    fn images_written(&self) -> usize {
        self.board().images_written
    }

    fn text(&self) -> Option<String> {
        self.board().text.clone()
    }
}

impl LocalClipboard for Fake {
    fn pending(&mut self) -> Option<i64> {
        #[cfg(windows)]
        if self.board().unknown_baseline {
            return Some(self.count() + 1);
        }
        self.board().pending
    }
    fn change_count(&mut self) -> i64 {
        self.count()
    }
    #[cfg(windows)]
    fn download_count(&mut self) -> Option<i64> {
        let board = self.board();
        (!board.unknown_baseline).then_some(board.count)
    }
    #[cfg(windows)]
    fn check_windows_write(&mut self, _held: &Held) {
        let mut board = self.board();
        if std::mem::take(&mut board.copy_on_hold) {
            // The held poll observes the first sequence without advancing C.
            assert!(board.unknown_baseline);
            board.text = Some("new local baseline".into());
            board.unknown_baseline = false;
        }
    }
    fn read_text(&mut self) -> ClipboardText {
        self.board().reads += 1;
        let during = self.board().during_read.take();
        if let Some(during) = during {
            during();
        }
        ClipboardText::from_read(self.text())
    }
    fn set_access(&mut self, access: ClipboardAccess) {
        self.board().access = access;
    }
    fn write_text(&mut self, text: &str) -> Option<i64> {
        Some(self.copy(Some(text), None))
    }
    fn read_files(&mut self) -> Option<Vec<std::path::PathBuf>> {
        self.board().files.clone()
    }
    #[cfg(windows)]
    fn write_fetched_files(
        &mut self,
        files: &[std::path::PathBuf],
        expected: i64,
        grant: &crate::model::file_clipboard::FileGrant,
        current: &dyn Fn() -> bool,
    ) -> Option<i64> {
        (grant.is_live() && current()).then(|| self.write_files(files, expected)).flatten()
    }
    fn write_files(&mut self, files: &[std::path::PathBuf], expected: i64) -> Option<i64> {
        let during = self.board().during_files;
        if during == "a copy at the last moment" {
            self.copy(Some("newer"), None);
        }
        if self.count() != expected {
            return None;
        }
        if during == "a failure" {
            self.copy(None, None);
            return None;
        }
        let count = self.copy_files(files);
        self.board().files_written += 1;
        if during == "a copy right after" {
            self.copy(Some("newer"), None);
        }
        Some(count)
    }
    fn counts_while_off(&self) -> bool {
        !self.board().stops_counting
    }
    fn read_image(&mut self) -> Result<Option<PendingImage>, Unreadable> {
        let board = self.board();
        if board.unreadable {
            return Err(Unreadable);
        }
        Ok(board.image.clone().map(|image| Box::new(move || image) as PendingImage))
    }
    fn write_image(&mut self, image: PreparedImage, expected: i64) -> Option<i64> {
        if self.count() != expected {
            return None;
        }
        #[cfg(target_os = "macos")]
        let image = Some(image.decode());
        #[cfg(windows)]
        let image = {
            let _ = image;
            None
        };
        self.board().images_written += 1;
        Some(self.copy(None, image))
    }
}

struct Host {
    runtime: Arc<HostRuntime>,
    desktop: Arc<MockDesktopBackend>,
    _dir: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients.push(PairedClient {
            kind: Default::default(),
            client_id: "client".into(),
            client_name: "client".into(),
            auth_token: "token".into(),
            clipboard_enabled: true,
            file_transfer_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), None));
        Self { runtime, desktop, _dir: dir }
    }

    fn text(&self) -> Option<String> {
        self.desktop.get_clipboard_text().unwrap()
    }
}

struct Rig {
    joined: Arc<Joined>,
    client: HostSessionClient,
    events: async_channel::Receiver<HostClientEvent>,
    session: u64,
    images: SessionImages,
    clip: ClipboardSyncController,
    files: FileClipboardController,
    access: AccessState,
    local: Fake,
    wanted: bool,
    focused: bool,
    too_large: usize,
    owner: ClipboardOwner,
    context: String,
    host: String,
    _dir: Option<tempfile::TempDir>,
}

impl Rig {
    async fn new(host: &Host, images: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = Self::sharing(dir.path(), Fake::default(), host, images).await;
        rig._dir = Some(dir);
        rig
    }

    /// Like another process of the user, with the same profile and clipboard.
    async fn sharing(profile: &std::path::Path, local: Fake, host: &Host, images: bool) -> Self {
        Self::sharing_with_focus(profile, local, host, images, true).await
    }

    async fn sharing_with_focus(
        profile: &std::path::Path, local: Fake, host: &Host, images: bool, focused: bool,
    ) -> Self {
        let joined = Arc::new(Joined {
            host: Mutex::new(host.runtime.clone()),
            open: watch::channel(true).0,
            pixels: AtomicUsize::new(0),
            cut: Mutex::default(),
        });
        let (client, events) = HostSessionClient::new(joined.clone());
        #[cfg(windows)]
        let client = local.bind(client);
        client.set_local_images(images);
        let mut rig = Self {
            joined,
            client,
            events,
            session: 0,
            images: SessionImages::default(),
            clip: ClipboardSyncController::new("client".into(), 0),
            files: FileClipboardController::new("client".into(), 0),
            access: AccessState::default(),
            local,
            wanted: false,
            focused,
            too_large: 0,
            owner: ClipboardOwner::new(Some(profile.join("clipboard-owner"))),
            context: String::new(),
            host: String::new(),
            _dir: None,
        };
        rig.connect(host).await;
        rig
    }

    async fn connect(&mut self, host: &Host) {
        self.disconnect();
        *self.joined.host.lock().unwrap() = host.runtime.clone();
        self.host = Arc::as_ptr(&host.runtime).addr().to_string();
        let record = PairedHostRecord {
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
        };
        self.client.connect(record, "client".into(), "client".into());
        self.session = loop {
            match self.events.recv().await.unwrap() {
                HostClientEvent::Connected { session_id, welcome, .. } => {
                    self.access.observed_control = Some((session_id, welcome.capabilities.text_control_epoch.unwrap()));
                    break session_id;
                }
                HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        };
        self.clip.set_session_connected(true, true, self.local.count());
        self.control(true);
    }

    fn disconnect(&mut self) {
        self.client.disconnect();
        self.clip.set_session_connected(false, false, 0);
        self.wanted = false;
        self.sync();
    }

    fn control(&mut self, active: bool) {
        self.wanted = active;
        self.sync();
        let mut input = crate::model::input::InputSessionController::default();
        input.set_host_state(true, true);
        input.set_video_signal_active(true);
        let msgs = input.set_user_control_enabled(active);
        let pending = self.client.queue_control(msgs, &input, self.access.observed_control);
        self.sync();
        drop(pending);
    }

    fn toggle(&mut self, enabled: bool) {
        self.clip.set_enabled(enabled, self.local.count());
        self.sync();
        self.client.send(WireMessage::v1(MessageBody::ClipboardToggle(ClipboardToggle { enabled })));
        self.sync();
    }

    fn with<T>(&mut self, act: impl FnOnce(&mut SessionImages, &mut Session) -> T) -> T {
        act(&mut self.images, &mut Session {
            client: &self.client,
            clip: &mut self.clip,
            lease: &self.access.lease,
            local: &mut self.local,
            text_grant: self.access.grant.as_ref(),
            pressure: &VideoQueuePressure::default(),
        })
    }

    /// As `clipboard_access` does it.
    fn access(&mut self) -> Access<'_> {
        Access {
            allowed: self.wanted && self.clip.connected && self.clip.enabled,
            focused: self.focused,
            state: &mut self.access,
            owner: &mut self.owner,
            client: &self.client,
            clip: &mut self.clip,
            files: &mut self.files,
            local: &mut self.local,
            host: Some(&self.host),
        }
    }

    fn sync(&mut self) {
        self.access().sync();
        self.with(SessionImages::sync);
    }

    fn hold(&mut self) -> Option<Held> {
        let held = self.access().hold();
        self.with(SessionImages::sync);
        held
    }

    fn tick(&mut self) {
        if let Some(held) = self.hold() {
            self.with(|images, s| images.send_copy(s, &held));
        }
    }

    fn handle(&mut self, event: HostClientEvent) {
        match event {
            HostClientEvent::ClipboardUpdate(_, _, update) => {
                let Some(_held) = self.hold() else { return };
                let news = self.clip.is_news(&update);
                if !self.with(|images, s| images.give_way(s, news)) {
                    return;
                }
                let local = &self.local;
                let written =
                    self.clip.handle_remote_update(&update, |text| Some(local.copy(Some(text), None)));
                if written.is_some() {
                    self.images.host_text_written();
                }
            }
            HostClientEvent::ClipboardAck(id, ack) if id == self.session => self.clip.handle_host_ack(&ack),
            HostClientEvent::ClipboardImageOffer(_, arrival, offer) => {
                let Some(held) = self.hold() else { return };
                self.with(|images, s| images.offered(s, &held, arrival, offer));
            }
            HostClientEvent::ClipboardImageReady(id, update_id, image) => {
                let Some(held) = self.hold() else { return };
                self.with(|images, s| images.ready(s, &held, id, &update_id, &image));
            }
            HostClientEvent::ClipboardImageAck(_, ack) => self.with(|images, s| images.answered(s, &ack)),
            HostClientEvent::ClipboardImageFailed(_, id, problem) => {
                self.too_large += usize::from(self.with(|images, s| images.failed(s, &id, problem)));
            }
            HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
            _ => {}
        }
    }

    fn diagnostics(&self) -> String {
        format!(
            "{} focused={} lease={:?} owner={} barred={} text_grant={} remote_images={}",
            self.context, self.focused, self.access.lease, self.owner.diagnostics(),
            self.access.barred, self.access.grant.as_ref().is_some_and(TextGrant::is_live),
            self.client.image_diagnostics(),
        )
    }

    /// Runs the session until `done`.
    #[track_caller]
    fn until<'a>(&'a mut self, mut done: impl FnMut(&mut Self) -> bool + 'a) -> impl Future<Output = ()> + 'a {
        let from = std::panic::Location::caller().line();
        async move {
            let began = Instant::now();
            while !done(self) {
                assert!(began.elapsed() < Duration::from_secs(10), "line {from} {}", self.diagnostics());
                self.tick();
                if let Ok(event) = tokio::time::timeout(Duration::from_millis(5), self.events.recv()).await {
                    self.handle(event.unwrap());
                }
            }
        }
    }

    /// Keeps another session on the same clipboard running as well.
    #[track_caller]
    fn both<'a>(
        &'a mut self, other: &'a mut Self, mut done: impl FnMut(&mut Self, &mut Self) -> bool + 'a,
    ) -> impl Future<Output = ()> + 'a {
        let from = std::panic::Location::caller().line();
        async move {
            let began = Instant::now();
            while !done(self, other) {
                assert!(began.elapsed() < Duration::from_secs(10), "line {from} {} / {}",
                    self.diagnostics(), other.diagnostics());
                for rig in [&mut *self, &mut *other] {
                    rig.tick();
                    while let Ok(event) = rig.events.try_recv() {
                        rig.handle(event);
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    async fn both_for(&mut self, other: &mut Self, time: Duration) {
        let end = Instant::now() + time;
        self.both(other, move |_, _| Instant::now() >= end).await;
    }

    fn focus(&mut self, focused: bool) {
        self.focused = focused;
        self.sync();
    }

    async fn run_for(&mut self, time: Duration) {
        let end = Instant::now() + time;
        self.until(move |_| Instant::now() >= end).await;
    }

    async fn allowed(&mut self) {
        self.until(|rig| rig.clip.images == ImageSharing::Yes).await;
    }

    fn copy_image(&mut self, shade: u8) {
        self.local.copy(None, Some(Ok(picture(shade))));
    }

    fn copy_text(&mut self, text: &str) {
        self.local.copy(Some(text), None);
    }

    /// As the controller does it.
    fn paste(&mut self) -> Paste {
        let Some(held) = self.hold() else {
            assert!(self.access.barred || self.access.lease.permitted());
            return Paste::Refuse(Undelivered::Failed);
        };
        self.with(|images, s| images.send_copy(s, &held));
        self.clip.paste.paste(self.access.lease.generation())
    }

    /// Both directions work, starting with new copies.
    async fn works(&mut self, host: &Host, shade: u8) {
        self.copy_image(shade);
        self.until(|_| host.desktop.clipboard_image() == Some(picture(shade))).await;
        self.until(|rig| !rig.clip.unconfirmed()).await;
        let written = self.local.images_written();
        host.desktop.simulate_local_clipboard_image_copy(picture(shade + 1));
        self.until(|rig| rig.local.images_written() == written + 1).await;
        self.shows(shade + 1);
    }

    #[track_caller]
    fn shows(&self, shade: u8) {
        #[cfg(target_os = "macos")]
        assert!(self.local.board().image == Some(Ok(picture(shade))));
        #[cfg(windows)]
        let _ = shade;
    }
}

fn picture(shade: u8) -> ClipboardImage {
    // Every alpha value, and colours that premultiplication would destroy.
    let rgba = (0..=255u8).flat_map(|a| [shade, 255 - a, a / 2, a]).collect();
    ClipboardImage::new(32, 8, rgba).unwrap()
}

#[tokio::test]
async fn images_go_both_ways_once() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    let host = Host::new();
    let mut rig = Rig::new(&host, true).await;
    rig.allowed().await;
    rig.copy_image(1);
    rig.tick();
    assert_eq!(rig.paste(), Paste::Wait, "the Host still has something older");
    rig.until(|rig| rig.clip.paste.outcome() == Some(Paste::Now)).await;
    assert!(host.desktop.clipboard_image() == Some(picture(1)));
    let transfers = rig.joined.pixels.load(SeqCst);
    assert_eq!(transfers, 1);

    host.desktop.simulate_local_clipboard_image_copy(picture(2));
    rig.until(|rig| rig.local.images_written() == 1).await;
    rig.shows(2);
    assert_eq!(rig.paste(), Paste::Now);
    // Neither side takes what it wrote for a new copy.
    rig.run_for(Duration::from_millis(300)).await;
    assert_eq!(rig.joined.pixels.load(SeqCst), 2);
    assert!(host.desktop.clipboard_image() == Some(picture(2)));

    // Text still works, before and after images.
    rig.copy_text("text");
    rig.until(|_| host.text().as_deref() == Some("text")).await;
    rig.works(&host, 3).await;
}

#[tokio::test]
async fn sync_continues_while_the_window_is_in_the_background() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    let host = Host::new();
    let mut rig = Rig::new(&host, true).await;
    rig.allowed().await;
    let generation = rig.access.lease.generation();
    rig.focused = false;
    rig.works(&host, 1).await;
    assert_eq!(rig.access.lease.generation(), generation);

    // An ordinary check during a short lock conflict suspends local use.
    // With no new intent the current grant is still good afterwards.
    let file = rig._dir.as_ref().unwrap().path().join("clipboard-owner");
    let grant = rig.access.grant.as_ref().unwrap().clone();
    for record in ["focus", "intent"] {
        let busy = std::fs::File::options().read(true).write(true).open(file.with_extension(record)).unwrap();
        let busy = crate::model::clipboard_owner::hold_record(busy);
        rig.owner.expire();
        assert!(rig.hold().is_none());
        assert!(!rig.access.lease.permitted());
        drop(busy);
        assert!(rig.hold().is_some());
        assert!(grant.is_live(), "a busy {record} did not end permission");
    }

    // The other session registered while we were busy. Before it retries,
    // neither a local read/send nor a Host write belongs to this session.
    let mut next = ClipboardOwner::new(Some(file));
    let busy = rig.hold().unwrap();
    assert!(matches!(next.check(|| true, Some("next"), true), crate::model::clipboard_owner::Turn::Theirs));
    drop(busy);
    let reads = rig.local.board().reads;
    rig.copy_text("private");
    rig.tick();
    assert!(!grant.is_live(), "a real handoff retires the grant");
    rig.handle(HostClientEvent::ClipboardUpdate(
        rig.session, crate::transport::Arrived { policy: None, turn: None, text_generation: None },
        deskpane_protocol::ClipboardUpdate {
            update_id: "late".into(), source_device_id: "host".into(), host_seq: None, text: "late".into(),
        },
    ));
    let read = rig.local.board().reads - reads;
    assert_eq!((read, rig.clip.unconfirmed(), rig.local.text()), (0, false, Some("private".into())));
}

#[tokio::test]
async fn an_image_copied_before_the_host_said_yes_is_not_lost() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    let host = Host::new();
    let mut rig = Rig::new(&host, true).await;
    // Control is there, but nothing about images yet.
    rig.until(|rig| rig.access.lease.permitted()).await;
    rig.clip.images = ImageSharing::Unknown;
    rig.copy_image(1);
    let local = &mut rig.local;
    assert!(rig.clip.poll(local).is_none());
    assert_eq!(rig.paste(), Paste::Wait);
    rig.until(|rig| rig.clip.paste.outcome() == Some(Paste::Now)).await;
    assert!(host.desktop.clipboard_image() == Some(picture(1)));
}

#[tokio::test]
async fn the_newest_copy_wins() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    let host = Host::new();
    let mut rig = Rig::new(&host, true).await;
    rig.allowed().await;

    // Text replaces an image whose pixels are still waiting.
    rig.joined.open.send_replace(false);
    rig.copy_image(1);
    rig.until(|rig| rig.joined.pixels.load(SeqCst) == 1).await;
    rig.copy_text("newer");
    rig.until(|_| host.text().as_deref() == Some("newer")).await;
    rig.until(|rig| !rig.clip.unconfirmed()).await;

    // So does another image.
    rig.copy_image(2);
    rig.until(|rig| rig.joined.pixels.load(SeqCst) == 2).await;
    rig.copy_image(3);
    rig.until(|rig| rig.joined.pixels.load(SeqCst) == 3).await;
    rig.joined.open.send_replace(true);
    rig.until(|_| host.desktop.clipboard_image() == Some(picture(3))).await;

    // An image of the Host is late. The user copied here meanwhile.
    rig.joined.open.send_replace(false);
    host.desktop.simulate_local_clipboard_image_copy(picture(4));
    rig.until(|rig| rig.joined.pixels.load(SeqCst) == 4).await;
    rig.copy_text("mine");
    rig.joined.open.send_replace(true);
    rig.until(|_| host.text().as_deref() == Some("mine")).await;
    rig.run_for(Duration::from_millis(200)).await;
    assert_eq!((rig.local.text().as_deref(), rig.local.images_written()), (Some("mine"), 0));

    // The same, but the copy is noticed only when the image arrives.
    host.desktop.simulate_local_clipboard_image_copy(picture(5));
    let ready = loop {
        match rig.events.recv().await.unwrap() {
            ready @ HostClientEvent::ClipboardImageReady(..) => break ready,
            event => rig.handle(event),
        }
    };
    rig.copy_text("last moment");
    rig.handle(ready);
    assert_eq!((rig.local.text().as_deref(), rig.local.images_written()), (Some("last moment"), 0));
    rig.until(|_| host.text().as_deref() == Some("last moment")).await;

    // The Host copies text after its image.
    rig.until(|rig| !rig.clip.unconfirmed()).await;
    rig.joined.open.send_replace(false);
    host.desktop.simulate_local_clipboard_image_copy(picture(6));
    rig.until(|rig| rig.images.incoming.is_some()).await;
    host.desktop.simulate_local_clipboard_copy("host text");
    rig.until(|rig| rig.local.text().as_deref() == Some("host text")).await;
    rig.joined.open.send_replace(true);
    rig.run_for(Duration::from_millis(200)).await;
    assert_eq!((rig.local.text().as_deref(), rig.local.images_written()), (Some("host text"), 0));
}

/// Each way to end permission, slowly and in one go, with an image on its way
/// in either direction.
#[tokio::test]
async fn nothing_survives_the_end_of_permission() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    for quickly in [true, false] {
        for way in ["host", "sync", "control"] {
            for outgoing in [true, false] {
                let what = format!("{way}, quickly={quickly}, outgoing={outgoing}");
                let host = Host::new();
                let mut rig = Rig::new(&host, true).await;
                rig.allowed().await;
                rig.joined.open.send_replace(false);
                if outgoing {
                    rig.copy_image(1);
                } else {
                    host.desktop.simulate_local_clipboard_image_copy(picture(1));
                }
                rig.until(|rig| rig.joined.pixels.load(SeqCst) == 1).await;
                let generation = rig.access.lease.generation();
                for allowed in [false, true] {
                    match way {
                        "host" => host.runtime.set_clipboard_allowed(allowed).await.unwrap(),
                        "sync" => rig.toggle(allowed),
                        _ => rig.control(allowed),
                    }
                    if !allowed && !quickly {
                        rig.until(|rig| rig.clip.images == ImageSharing::No).await;
                        assert!(rig.images.outgoing.is_none() && rig.images.incoming.is_none(), "{what}");
                        // Nothing copied now is ever shared.
                        rig.copy_image(9);
                        host.desktop.simulate_local_clipboard_image_copy(picture(8));
                        rig.run_for(Duration::from_millis(50)).await;
                    }
                }
                rig.until(|rig| !rig.access.lease.holds(generation) && rig.access.lease.permitted()).await;
                rig.joined.open.send_replace(true);
                rig.allowed().await;
                rig.run_for(Duration::from_millis(100)).await;
                assert_eq!((rig.joined.pixels.load(SeqCst), rig.local.images_written()), (1, 0), "{what}");
                assert!(host.desktop.clipboard_image() != Some(picture(9)), "{what}");
                if outgoing && quickly {
                    assert!(host.desktop.clipboard_image().is_none(), "{what}");
                }
                rig.works(&host, 20).await;
            }
        }
    }
}

#[tokio::test]
async fn an_image_never_reaches_another_session() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    let (first, second) = (Host::new(), Host::new());
    let mut rig = Rig::new(&first, true).await;
    rig.allowed().await;
    rig.joined.open.send_replace(false);
    first.desktop.simulate_local_clipboard_image_copy(picture(1));
    rig.until(|rig| rig.images.incoming.is_some()).await;
    rig.copy_image(2);
    rig.until(|rig| rig.images.outgoing.is_some()).await;
    rig.connect(&second).await;
    rig.joined.open.send_replace(true);
    rig.allowed().await;
    rig.run_for(Duration::from_millis(200)).await;
    assert_eq!(rig.local.images_written(), 0);
    for host in [&first, &second] {
        assert!(host.desktop.clipboard_image() != Some(picture(2)));
    }
    rig.works(&second, 3).await;
    assert!(first.desktop.clipboard_image() == Some(picture(1)), "one session at a time");
}

#[tokio::test]
async fn images_that_cannot_be_sent_never_paste_something_older() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    let host = Host::new();
    let mut rig = Rig::new(&host, true).await;
    rig.allowed().await;
    for (error, reason, notices) in [
        (ImageError::TooLarge, Undelivered::ImageTooLarge, 1),
        (ImageError::Invalid("synthetic".into()), Undelivered::Failed, 1),
    ] {
        rig.local.copy(None, Some(Err(error)));
        rig.tick();
        assert_eq!(rig.paste(), Paste::Wait);
        rig.until(|rig| rig.clip.paste.outcome() == Some(Paste::Refuse(reason))).await;
        assert_eq!(rig.too_large, notices);
    }
    // The Host cannot write it.
    host.desktop.clipboard_busy.store(true, SeqCst);
    rig.copy_image(1);
    rig.tick();
    assert_eq!(rig.paste(), Paste::Wait);
    rig.until(|rig| rig.clip.paste.outcome() == Some(Paste::Refuse(Undelivered::Failed))).await;
    host.desktop.clipboard_busy.store(false, SeqCst);
    rig.works(&host, 2).await;
}

#[tokio::test]
async fn without_images_text_works_as_before() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    let host = Host::new();
    let mut rig = Rig::new(&host, false).await;
    rig.until(|rig| rig.access.lease.permitted()).await;
    rig.copy_image(1);
    host.desktop.simulate_local_clipboard_image_copy(picture(2));
    rig.run_for(Duration::from_millis(200)).await;
    assert_eq!(rig.paste(), Paste::Now, "the copy here is none of the Host's business");
    assert_eq!((rig.joined.pixels.load(SeqCst), rig.local.images_written()), (0, 0));
    rig.copy_text("text");
    rig.until(|_| host.text().as_deref() == Some("text")).await;
}

/// Two sessions of the user, both permitted, with one clipboard between them.
#[tokio::test]
async fn a_copy_goes_only_to_the_session_that_was_used_last() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    let (first, second) = (Host::new(), Host::new());
    let profile = tempfile::tempdir().unwrap();
    let mut a = Rig::sharing(profile.path(), Fake::default(), &first, true).await;
    a.allowed().await;
    let mut b = Rig::sharing(profile.path(), a.local.clone(), &second, true).await;
    b.allowed().await;
    a.focus(false);
    let quiet = Duration::from_millis(150);

    // The user leaves B for a local application and copies there.
    b.focus(false);
    a.copy_image(1);
    a.both(&mut b, |_, _| second.desktop.clipboard_image() == Some(picture(1))).await;
    a.copy_text("one");
    a.both(&mut b, |_, _| second.text().as_deref() == Some("one")).await;
    a.both_for(&mut b, quiet).await;
    assert_eq!((first.text(), first.desktop.clipboard_image()), (None, None));
    assert_eq!(a.joined.pixels.load(SeqCst), 0);

    // What B's Host copies can be pasted here, but A's Host never gets it, and
    // what A's Host copies does not replace it.
    second.desktop.simulate_local_clipboard_image_copy(picture(2));
    a.both(&mut b, |a, _| a.local.images_written() == 1).await;
    first.desktop.simulate_local_clipboard_image_copy(picture(9));
    first.desktop.simulate_local_clipboard_copy("other");
    a.both_for(&mut b, quiet).await;
    a.shows(2);
    assert_eq!((a.local.images_written(), a.joined.pixels.load(SeqCst)), (1, 0));
    assert_eq!(first.text().as_deref(), Some("other"));

    // Turning to A sends nothing by itself. A paste there would insert
    // something else than the user copied last.
    a.focus(true);
    assert_eq!(a.paste(), Paste::Refuse(Undelivered::Failed));
    a.both_for(&mut b, quiet).await;
    assert!(!b.access.lease.permitted());
    assert_eq!(first.text().as_deref(), Some("other"));

    // New copies go there, and no longer to B.
    a.both(&mut b, |a, _| a.clip.images == ImageSharing::Yes).await;
    a.copy_image(3);
    a.both(&mut b, |_, _| first.desktop.clipboard_image() == Some(picture(3))).await;
    a.both(&mut b, |a, _| !a.clip.unconfirmed()).await;
    assert_eq!(a.paste(), Paste::Now);
    a.both_for(&mut b, quiet).await;
    assert!(second.desktop.clipboard_image() == Some(picture(2)));

    // Looking at B without control leaves the clipboard to A.
    b.control(false);
    a.focus(false);
    b.focus(true);
    a.both_for(&mut b, quiet).await;
    a.copy_text("still for A");
    a.both(&mut b, |_, _| first.text().as_deref() == Some("still for A")).await;
    a.both(&mut b, |a, _| !a.clip.unconfirmed()).await;
    b.focus(false);
    b.control(true);
    a.focus(true);

    // Back and forth without a copy: nothing is in doubt.
    b.focus(true);
    a.focus(false);
    a.both_for(&mut b, quiet).await;
    b.focus(false);
    a.focus(true);
    assert_eq!(a.paste(), Paste::Now);

    // An acknowledgement in flight before an unreadable claim must not
    // release a paste after the record becomes readable again.
    for early in [false, true] {
        a.copy_text("pending");
        let Some(News::Text(Ok(msg))) = a.clip.poll(&mut a.local) else { panic!("no copy") };
        let MessageBody::ClipboardUpdate(update) = msg.body else { panic!("no text") };
        assert_eq!(a.paste(), Paste::Wait);
        let file = profile.path().join("clipboard-owner");
        let saved = profile.path().join("saved");
        std::fs::rename(&file, &saved).unwrap();
        let old = a.owner.claim().unwrap().clone();
        assert!(!old.holds());
        std::fs::rename(&saved, &file).unwrap();
        let ack = deskpane_protocol::ClipboardAck {
            update_id: update.update_id, host_seq: 100, applied: true, reason: None,
        };
        if early {
            a.clip.handle_host_ack(&ack);
        }
        a.focus(false);
        a.focus(true);
        if !early {
            a.clip.handle_host_ack(&ack);
        }
        assert!(!a.clip.unconfirmed());
        assert_eq!(a.paste(), Paste::Refuse(Undelivered::Failed), "early={early}");
        assert!(!old.holds());
        assert!(matches!(old.try_hold(), crate::model::clipboard_owner::Attempt::Lost));
    }
    a.copy_text("fresh");
    a.until(|_| first.text().as_deref() == Some("fresh")).await;
    a.until(|a| !a.clip.unconfirmed()).await;
    assert_eq!(a.paste(), Paste::Now);
}

#[tokio::test]
async fn resuming_an_exhausted_handoff_shares_only_new_copies() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    for new_grant in [false, true] {
        resume_handoff(new_grant).await;
    }
}

async fn resume_handoff(new_grant: bool) {
    let (first, second) = (Host::new(), Host::new());
    let profile = tempfile::tempdir().unwrap();
    let mut a = Rig::sharing(profile.path(), Fake::default(), &first, true).await;
    a.allowed().await;
    a.focus(false);
    let mut b = Rig::sharing_with_focus(profile.path(), a.local.clone(), &second, true, false).await;
    b.until(|b| b.access.grant.as_ref().is_some_and(TextGrant::is_live)).await;
    let busy = a.owner.claim().unwrap().hold().unwrap();
    b.focus(true);
    for _ in 0..3 {
        b.owner.expire_request();
        b.sync();
        b.sync();
    }
    drop(busy);
    b.copy_text("during the gap");
    a.both_for(&mut b, Duration::from_millis(100)).await;
    assert!(!a.access.lease.permitted() && !b.access.lease.permitted());
    b.copy_image(1);
    if new_grant {
        // Permission ended and returned between UI polls.
        let _replacement = b.client.grant_ui_clipboard_text().unwrap();
        assert!(!b.access.grant.as_ref().unwrap().is_live());
    } else {
        b.owner.resume_expired();
    }
    b.allowed().await;
    a.both_for(&mut b, Duration::from_millis(150)).await;
    assert_eq!((first.text(), second.text()), (None, None));
    assert_eq!((a.joined.pixels.load(SeqCst), b.joined.pixels.load(SeqCst)), (0, 0));
    b.copy_text("fresh");
    a.both(&mut b, |_, _| second.text().as_deref() == Some("fresh")).await;
    b.copy_image(2);
    a.both(&mut b, |_, _| second.desktop.clipboard_image() == Some(picture(2))).await;
    assert_eq!((first.text(), first.desktop.clipboard_image()), (None, None));
}

/// An image that is on its way when the user turns to another session.
#[tokio::test]
async fn a_late_image_never_crosses_over_to_another_session() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    for outgoing in [true, false] {
        let direction = if outgoing { "client -> host" } else { "host -> client" };
        let (first, second) = (Host::new(), Host::new());
        let profile = tempfile::tempdir().unwrap();
        let mut a = Rig::sharing(profile.path(), Fake::default(), &first, true).await;
        a.context = format!("{direction} session A");
        a.allowed().await;
        a.joined.open.send_replace(false);
        if outgoing {
            a.copy_image(1);
        } else {
            first.desktop.simulate_local_clipboard_image_copy(picture(1));
        }
        a.until(|a| a.joined.pixels.load(SeqCst) == 1).await;
        let mut b = Rig::sharing(profile.path(), a.local.clone(), &second, true).await;
        b.context = format!("{direction} session B");
        b.allowed().await;
        // A has not looked again since when its image arrives.
        a.focused = false;
        a.joined.open.send_replace(true);
        a.both_for(&mut b, Duration::from_millis(150)).await;
        assert_eq!(a.local.images_written(), 0);
        assert!(second.desktop.clipboard_image().is_none());
        assert_eq!(first.desktop.clipboard_image().is_some(), !outgoing);
        a.focus(false);
        a.copy_image(5);
        a.both(&mut b, |_, _| second.desktop.clipboard_image() == Some(picture(5))).await;
        assert!(first.desktop.clipboard_image() != Some(picture(5)));
    }
}

/// While the window is in the background: view only, sync off, then allowed
/// again.
#[tokio::test]
async fn copies_made_while_access_is_paused_are_never_sent_later() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    for (way, stops_counting) in
        [("host", false), ("sync", false), ("control", false), ("host", true), ("sync", true), ("control", true)]
    {
        let host = Host::new();
        let mut rig = Rig::new(&host, true).await;
        rig.local.board().stops_counting = stops_counting;
        rig.allowed().await;
        rig.focus(false);
        for allowed in [false, true] {
            match way {
                "host" => host.runtime.set_clipboard_allowed(allowed).await.unwrap(),
                "sync" => rig.toggle(allowed),
                _ => rig.control(allowed),
            }
            if !allowed {
                rig.until(|rig| !rig.access.lease.permitted()).await;
                rig.copy_text("private");
                rig.run_for(Duration::from_millis(50)).await;
                rig.copy_image(9);
                host.desktop.simulate_local_clipboard_image_copy(picture(8));
                rig.run_for(Duration::from_millis(50)).await;
            }
        }
        rig.allowed().await;
        rig.run_for(Duration::from_millis(150)).await;
        assert_eq!((rig.joined.pixels.load(SeqCst), rig.local.images_written()), (0, 0), "{way}");
        assert!(host.desktop.clipboard_image() == Some(picture(8)), "{way}");
        // The Host does not have what the user copied last.
        assert_eq!(rig.paste(), Paste::Refuse(Undelivered::Failed), "{way}");
        rig.works(&host, 20).await;
    }
}

mod controller;

#[cfg(deskpane_isolated_tests)]
#[tokio::test]
async fn first_focus_keeps_new_copies_off_the_old_host() {
    crate::bridge::NativeBridge::isolate_test_process();
    let mut wrong = Vec::new();
    for mode in ["normal", "view-only", "busy", "busy-checked", "invalid", "invalid-checked"] {
        let (first, second) = (Host::new(), Host::new());
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("clipboard-owner.focus");
        let mut a = Rig::sharing(profile.path(), Fake::default(), &first, true).await;
        a.allowed().await;
        let old = a.owner.claim().unwrap().clone();
        a.focus(false);
        let mut b = Rig::sharing_with_focus(profile.path(), a.local.clone(), &second, true, false).await;
        if mode == "view-only" {
            b.control(false);
        } else {
            assert!(b.access.grant.as_ref().unwrap().is_live());
        }
        assert!(a.access.lease.permitted() && !b.access.lease.permitted());
        let prior = std::fs::read(&path).unwrap();
        let alias = profile.path().join("temporary-alias");
        let busy = mode.starts_with("busy").then(|| {
            let f = std::fs::File::options().read(true).write(true).open(&path).unwrap();
            crate::model::clipboard_owner::hold_record(f)
        });
        if mode.starts_with("invalid") {
            // The guard must refuse to open a multiply linked record.
            std::fs::hard_link(&path, &alias).unwrap();
        }
        b.focus(true);
        if mode.starts_with("busy") || mode.starts_with("invalid") {
            b.copy_text("while-unresolved");
            b.tick();
            assert!(!b.access.lease.permitted());
        }
        if mode.ends_with("-checked") {
            a.owner.expire();
            a.tick();
            assert!(!a.access.lease.permitted());
        }
        drop(busy);
        if mode.starts_with("invalid") {
            std::fs::remove_file(alias).unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap() == prior, mode != "normal");
        b.tick();
        a.owner.expire();
        a.tick();
        let (a_owns, b_owns) = (old.holds(), b.access.lease.permitted());
        if mode.starts_with("busy") || mode.starts_with("invalid") {
            assert_eq!((first.text(), second.text()), (None, None));
            assert!(!a.clip.unconfirmed() && !b.clip.unconfirmed());
        }
        let reads = a.local.board().reads;
        b.copy_text("after-focus");
        a.tick();
        let a_read = a.local.board().reads > reads;
        b.tick();
        let window = Duration::from_millis(350);
        a.both_for(&mut b, window).await;
        let got = |h: &Host| h.text().as_deref() == Some("after-focus");
        let (to_a, to_b) = (got(&first), got(&second));
        first.desktop.simulate_local_clipboard_copy("from-old");
        a.both_for(&mut b, window).await;
        let wrote = a.local.text().as_deref() == Some("from-old");
        let observed = (a_owns, b_owns, a_read, to_a, to_b, wrote);
        eprintln!("{mode}: old, new, A-read, A-received, B-received, A-wrote = {observed:?}");
        let expected = match mode {
            "view-only" => (true, false, true, true, false, true),
            "normal" => (false, true, false, false, true, false),
            _ => (false, false, false, false, false, false),
        };
        if observed != expected {
            wrong.push(mode);
        }
        if mode.starts_with("busy") || mode.starts_with("invalid") {
            // A deferred registration resumes on its own. A genuine open
            // error requires a fresh event. Neither path replays the gap.
            if mode.starts_with("invalid") {
                assert!(!b.access.lease.permitted());
                b.focus(false);
                b.focus(true);
            }
            assert!(b.access.lease.permitted(), "{mode}");
            assert_eq!(b.local.text().as_deref(), Some("after-focus"));
            assert_eq!((first.text().as_deref() == Some("after-focus"), second.text()), (false, None));
            b.copy_text("fresh");
            a.both(&mut b, |_, _| second.text().as_deref() == Some("fresh")).await;
            assert_eq!(first.text().as_deref(), Some("from-old"));
            assert!(!old.holds());
        }
    }
    assert!(wrong.is_empty(), "unexpected old owner activity or control failure: {wrong:?}");
}

#[cfg(all(deskpane_isolated_tests, target_os = "macos"))]
mod transition;

#[cfg(all(deskpane_isolated_tests, target_os = "macos"))]
mod media;

#[cfg(all(deskpane_isolated_tests, target_os = "macos"))]
mod mixed;

#[cfg(all(deskpane_isolated_tests, target_os = "macos"))]
mod limits;
