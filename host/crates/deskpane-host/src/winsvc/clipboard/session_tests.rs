//! A Host session as in the service, with the tray's part in a process of its
//! own. Both sides only share named pipes and the clipboard of a private window
//! station. The pipes have random names, so an installed service is never
//! reached. Their ACL and the caller checks need SYSTEM and are not exercised.
use super::*;
use crate::{
    clipboard_image::ClipboardImage,
    config::{HostStore, PairedClient},
    desktop::windows::{
        busy_clipboard_station_tests::Rival,
        clipboard_image_private_station_tests::{enter_private_station, run_in_child, CHILD},
        get_win32_clipboard_files, get_win32_clipboard_text, set_win32_clipboard_files,
        set_win32_clipboard_text, write_win32_clipboard_image, ReaderWindow, WindowsDesktopBackend,
    },
    image_transfer::{receive_image as download_png, send_image as upload_png},
    session::{handle_connection, HostRuntime},
};
use deskpane_protocol::{
    read_message, write_message, Capabilities,
    ClipboardImageDirection::{self, Download, Upload},
    ClipboardImageOffer,
    ClipboardImageStage::{self, Accepted, Applied, Rejected},
    ClipboardToggle, ClipboardUpdate, ControlState, ErrorCode, Hello, MessageBody, SessionRequest, WireMessage,
};
use std::{future::Future, io::Read, process::Stdio, sync::atomic::AtomicUsize};
use tokio::{
    io::{duplex, DuplexStream},
    net::windows::named_pipe::{ClientOptions, ServerOptions},
};
use windows_sys::Win32::System::StationsAndDesktops::SetThreadDesktop;

const PIPE: &str = "DESKPANE_TEST_PIPE";
/// Files in this directory are signals between the two processes.
const SIGNALS: &str = "DESKPANE_TEST_SIGNALS";
/// While it exists the screen counts as locked, for both processes.
const LOCKED: &str = "locked";
/// While it exists the tray does not finish converting an image.
const HOLD: &str = "hold";
/// The tray has begun to convert the image that it is held at.
const CONVERTING: &str = "converting";

/// Exchanges completed over the text and the image pipe.
static LOOKS: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

fn signal(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(SIGNALS).unwrap()).join(name)
}

fn raise(name: &str) {
    std::fs::write(signal(name), "").unwrap();
}

fn lower(name: &str) {
    std::fs::remove_file(signal(name)).unwrap();
}

fn unlocked() -> bool {
    !signal(LOCKED).exists()
}

/// The tray has looked at the clipboard, from start to end, after this call
/// and passed on what it found.
async fn looked() {
    let before = LOOKS.each_ref().map(|n| n.load(Ordering::SeqCst));
    within(async {
        // One exchange may have been under way.
        while LOOKS.iter().zip(before).any(|(n, before)| n.load(Ordering::SeqCst) < before + 2) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

fn station_runtime(desktop: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .on_thread_start(move || {
            if unsafe { SetThreadDesktop(desktop as _) } == 0 {
                std::process::abort();
            }
        })
        .build()
        .unwrap()
}

#[test]
fn service_session_with_a_tray_in_another_process() {
    run_in_child("winsvc::clipboard::session_tests::service_child");
}

/// The tray. Ends with its parent.
#[test]
#[ignore = "started by service_child"]
fn tray_child() {
    let Some(pipe) = std::env::var(PIPE).ok() else { return };
    let desktop = enter_private_station();
    std::thread::spawn(|| {
        let _ = std::io::stdin().read(&mut [0]);
        std::process::exit(0);
    });
    let window = ReaderWindow::new();
    let convert = |image: &EncodedImage| {
        if signal(HOLD).exists() {
            raise(CONVERTING);
            while signal(HOLD).exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        clipboard_image_win32::dibv5_for(image)
    };
    let helper = Helper::new(unlocked, Arc::new(convert));
    station_runtime(desktop).block_on(run(window.handle(), &helper, |channel| {
        ClientOptions::new().open(format!("{pipe}-{channel:?}"))
    }));
}

/// Like `ipc::serve`, without what needs SYSTEM.
async fn serve(name: String, channel: Channel, runtime: Arc<HostRuntime>) -> Result<()> {
    let name = format!("{name}-{channel:?}");
    let listen = |first| {
        ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true).create(&name)
    };
    let mut pipe = listen(true)?;
    loop {
        pipe.connect().await?;
        let next = listen(false)?;
        let relay = runtime.service_clipboard.as_ref().unwrap();
        let done = tokio::time::timeout(IMAGE_EXCHANGE_LIMIT, async {
            let mut request = vec![0; pipe.read_u16().await?.into()];
            pipe.read_exact(&mut request).await?;
            match serde_json::from_slice(&request)? {
                Request::Clipboard {} => exchange(&mut pipe, relay).await,
                Request::ClipboardImage {} => exchange_image(&mut pipe, relay).await,
                _ => Err(denied()),
            }
        })
        .await;
        if matches!(done, Ok(Ok(()))) {
            LOOKS[usize::from(channel == Channel::ClipboardImage)].fetch_add(1, Ordering::SeqCst);
        }
        pipe = next;
    }
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), work).await.expect("timed out")
}

fn modern() -> Capabilities {
    Capabilities {
        clipboard_text: true,
        clipboard_image: true,
        clipboard_policy: Some(0),
        control_state: true,
        desktop_input: true,
        keyboard: true,
        mouse_absolute: true,
        ..Default::default()
    }
}

async fn open(
    runtime: &Arc<HostRuntime>,
    capabilities: Capabilities,
    session: SessionRequest,
) -> (DuplexStream, MessageBody) {
    let (mut stream, server) = duplex(64 * 1024);
    tokio::spawn(handle_connection(server, runtime.clone()));
    let hello = Hello {
        client_id: "mac".into(),
        client_name: "mac".into(),
        auth_token: "token".into(),
        capabilities,
        session: Some(session),
    };
    write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello))).await.unwrap();
    let answer = within(read_message(&mut stream)).await.unwrap().unwrap().body;
    (stream, answer)
}

/// The client. Its user copies with `offer` and `text`.
struct Visitor {
    runtime: Arc<HostRuntime>,
    stream: DuplexStream,
    /// Whether the Host last said that images sync.
    images: Option<bool>,
}

impl Visitor {
    async fn new(runtime: &Arc<HostRuntime>, capabilities: Capabilities) -> Self {
        let images = capabilities.clipboard_image;
        // The session before this one may still be ending.
        let (stream, welcome) = within(async {
            loop {
                match open(runtime, capabilities.clone(), SessionRequest::Desktop).await {
                    (stream, MessageBody::Welcome(welcome)) => return (stream, welcome),
                    (_, MessageBody::Error(error)) if error.code == ErrorCode::SessionBusy => (),
                    (_, other) => panic!("{other:?}"),
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert_eq!(welcome.capabilities.clipboard_image, images);
        let mut visitor = Self { runtime: runtime.clone(), stream, images: None };
        let control = ControlState { text_control_epoch: None, active: true, reason: "user_toggle".into() };
        visitor.send(MessageBody::ControlState(control)).await;
        if images {
            visitor.enabled(true).await;
        }
        looked().await;
        visitor
    }

    async fn send(&mut self, body: MessageBody) {
        write_message(&mut self.stream, &WireMessage::v1(body)).await.unwrap();
    }

    async fn next(&mut self) -> MessageBody {
        loop {
            let body = within(read_message(&mut self.stream)).await.unwrap().unwrap().body;
            match body {
                MessageBody::ClipboardPolicy { .. } => self.send(body).await,
                MessageBody::ClipboardImageState { enabled, .. } if self.images == Some(enabled) => (),
                MessageBody::ClipboardImageState { enabled, .. } => {
                    self.images = Some(enabled);
                    return body;
                }
                MessageBody::ClipboardUpdate(_)
                | MessageBody::ClipboardAck(_)
                | MessageBody::ClipboardImageOffer(_)
                | MessageBody::ClipboardImageAck(_) => return body,
                MessageBody::FileClipboardUpdate(_) => panic!("{body:?}"),
                _ => (),
            }
        }
    }

    async fn enabled(&mut self, wanted: bool) {
        while self.images != Some(wanted) {
            let body = self.next().await;
            assert!(matches!(body, MessageBody::ClipboardImageState { .. }), "{body:?}");
        }
    }

    async fn offer(&mut self, id: &str, image: &EncodedImage) {
        self.send(MessageBody::ClipboardImageOffer(image.offer(id.into(), "mac".into(), None))).await;
        assert_eq!(self.answer(id).await, (Accepted, None));
    }

    async fn answer(&mut self, id: &str) -> (ClipboardImageStage, Option<String>) {
        match self.next().await {
            MessageBody::ClipboardImageAck(ack) if ack.update_id == id => (ack.stage, ack.reason),
            other => panic!("{id}: {other:?}"),
        }
    }

    async fn pixels(&self, id: &str, direction: ClipboardImageDirection) -> Option<DuplexStream> {
        let session = SessionRequest::ClipboardImage { update_id: id.into(), direction };
        match open(&self.runtime, modern(), session).await {
            (stream, MessageBody::Welcome(_)) => Some(stream),
            (_, MessageBody::Error(_)) => None,
            (_, other) => panic!("{other:?}"),
        }
    }

    async fn upload(&self, id: &str, image: &EncodedImage) {
        let mut stream = self.pixels(id, Upload).await.expect("accepted");
        within(upload_png(&mut stream, image.png(), &Default::default())).await.unwrap();
    }

    /// Copies an image and waits until it is on the user's clipboard.
    async fn sends(&mut self, id: &str, image: &ClipboardImage) {
        let encoded = EncodedImage::encode(image).unwrap();
        self.offer(id, &encoded).await;
        self.upload(id, &encoded).await;
        assert_eq!(self.answer(id).await, (Applied, None), "{id}");
        assert!(host_image().as_ref() == Some(image), "{id}");
    }

    async fn offered(&mut self) -> ClipboardImageOffer {
        match self.next().await {
            MessageBody::ClipboardImageOffer(offer) => offer,
            other => panic!("{other:?}"),
        }
    }

    /// The image that the Host's user has just copied arrives whole.
    async fn gets(&mut self, image: &ClipboardImage) {
        let offer = self.offered().await;
        let mut stream = self.pixels(&offer.update_id, Download).await.expect("offered");
        let png = within(download_png(&mut stream, offer.size_bytes)).await.unwrap();
        assert!(EncodedImage::from_offer(&offer, png).unwrap().decode().unwrap() == *image);
    }

    async fn gets_text(&mut self, text: &str) {
        match self.next().await {
            MessageBody::ClipboardUpdate(update) => assert_eq!(update.text, text),
            other => panic!("{other:?}"),
        }
    }

    /// Nothing about the clipboard arrives. The client's text proves that
    /// everything before it was handled.
    async fn silent(&mut self) {
        looked().await;
        let marker = ClipboardUpdate {
            update_id: "marker".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "marker".into(),
        };
        self.send(MessageBody::ClipboardUpdate(marker)).await;
        match self.next().await {
            MessageBody::ClipboardAck(ack) => assert!(ack.applied, "{ack:?}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(get_win32_clipboard_text().unwrap().as_deref(), Some("marker"));
    }
}

fn picture(shade: u8, width: u32, height: u32) -> ClipboardImage {
    // Every alpha value, and colours that premultiplication would destroy.
    let rgba = (0..width * height)
        .flat_map(|i| [shade, 255 - i as u8, (i / 256) as u8, (i * 7) as u8])
        .collect();
    ClipboardImage::new(width, height, rgba).unwrap()
}

/// The user of the Host copies in another program.
fn host_copies(image: &ClipboardImage) {
    let encoded = EncodedImage::encode(image).unwrap();
    let dib = clipboard_image_win32::dibv5_for(&encoded).unwrap();
    write_win32_clipboard_image(encoded.png(), &dib, clipboard_sequence(), &|| true).unwrap();
}

fn host_image() -> Option<ClipboardImage> {
    let raw = read_win32_clipboard_image().unwrap()?;
    clipboard_image_win32::decode_raw_image(raw).ok()
}

fn rejected(reason: &str) -> (ClipboardImageStage, Option<String>) {
    (Rejected, Some(reason.into()))
}

#[test]
#[ignore = "started by service_session_with_a_tray_in_another_process"]
fn service_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pipe = format!(r"\\.\pipe\DeskPane-test-{}", uuid::Uuid::new_v4());
    // Before any other thread runs, and only in this process.
    unsafe { std::env::set_var(SIGNALS, dir.path()) };
    let desktop = enter_private_station();
    let mut tray = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["winsvc::clipboard::session_tests::tray_child", "--exact", "--ignored", "--nocapture"])
        .env(PIPE, &pipe)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let store = HostStore::new(dir.path().join("host")).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients = vec![PairedClient {
        kind: Default::default(),
        client_id: "mac".into(),
        client_name: "mac".into(),
        auth_token: "token".into(),
        clipboard_enabled: true,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        file_transfer_enabled: false,
        paired_at_unix: 1,
    }];
    // Upgrade a service whose old Host switch was off. The paired client
    // wants sync, so both text and images should work immediately.
    state.pairing_is_trust = false;
    state.clipboard_blocked = true;
    store.save_state(&state).unwrap();
    let state = store.load_state().unwrap();
    let backend = Arc::new(WindowsDesktopBackend::for_console(1));
    let mut host = HostRuntime::new(store, state, backend, false, None);
    // The client here sends no heartbeats.
    host.heartbeat_timeout = Duration::from_secs(600);
    host.service_clipboard = Some(ServiceClipboard::new(true, unlocked));
    let host = Arc::new(host);
    station_runtime(desktop).block_on(async {
        for channel in [Channel::Clipboard, Channel::ClipboardImage] {
            tokio::spawn(serve(pipe.clone(), channel, host.clone()));
        }
        both_ways(&host).await;
        copies_replace_uploads(&host).await;
        other_programs_and_limits(&host).await;
        ended_transfers(&host).await;
        sync_off(&host).await;
        locked_screen(&host).await;
        old_client(&host).await;
    });
    drop(tray.stdin.take());
    let _ = tray.wait();
}

async fn both_ways(host: &Arc<HostRuntime>) {
    host_copies(&picture(1, 32, 8));
    let mut visitor = Visitor::new(host, modern()).await;
    // Copied before the session, so it stays here.
    visitor.silent().await;
    for shade in [2, 3] {
        visitor.sends("up", &picture(shade, 32, 8)).await;
        // Our own write is not a copy of the user.
        visitor.silent().await;
        let image = picture(shade + 10, 700, 500);
        host_copies(&image);
        visitor.gets(&image).await;
        set_win32_clipboard_text("text").unwrap();
        visitor.gets_text("text").await;
    }
}

/// Whatever the user copied last stays, and the client hears that its image
/// was overtaken, not that it failed.
async fn copies_replace_uploads(host: &Arc<HostRuntime>) {
    let mut visitor = Visitor::new(host, modern()).await;
    let image = EncodedImage::encode(&picture(20, 64, 64)).unwrap();
    let files = vec![PathBuf::from(r"C:\DeskPane\theirs.txt")];
    let theirs = picture(21, 40, 30);
    // More than the client gets.
    let long = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
    // While the upload is on its way, and when the tray has the image already.
    for converting in [false, true] {
        for kind in ["files", "image", "text", "long text"] {
            visitor.offer(kind, &image).await;
            if converting {
                raise(HOLD);
                visitor.upload(kind, &image).await;
                within(async {
                    while !signal(CONVERTING).exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await;
            }
            match kind {
                "files" => set_win32_clipboard_files(&files).unwrap(),
                "image" => host_copies(&theirs),
                "text" => set_win32_clipboard_text("theirs").unwrap(),
                _ => set_win32_clipboard_text(&long).unwrap(),
            }
            if converting {
                lower(HOLD);
                lower(CONVERTING);
            }
            assert_eq!(visitor.answer(kind).await, rejected("superseded"), "{kind} {converting}");
            match kind {
                "image" => visitor.gets(&theirs).await,
                "text" => visitor.gets_text("theirs").await,
                _ => (),
            }
            looked().await;
            assert!(visitor.pixels(kind, Upload).await.is_none());
            match kind {
                "files" => assert_eq!(get_win32_clipboard_files().unwrap().as_ref(), Some(&files)),
                "image" => assert!(host_image().as_ref() == Some(&theirs)),
                "text" => assert_eq!(get_win32_clipboard_text().unwrap().as_deref(), Some("theirs")),
                _ => assert!(get_win32_clipboard_text().unwrap().as_ref() == Some(&long)),
            }
            visitor.sends("next", &picture(22, 32, 8)).await;
        }
    }
    // The client's own newer image and text replace the older one as well.
    visitor.offer("older", &image).await;
    let newer = EncodedImage::encode(&picture(23, 9, 9)).unwrap();
    visitor.send(MessageBody::ClipboardImageOffer(newer.offer("newer".into(), "mac".into(), None))).await;
    assert_eq!(visitor.answer("older").await, rejected("superseded"));
    assert_eq!(visitor.answer("newer").await, (Accepted, None));
    visitor.upload("newer", &newer).await;
    assert_eq!(visitor.answer("newer").await, (Applied, None));
    visitor.silent().await;
}

async fn other_programs_and_limits(host: &Arc<HostRuntime>) {
    let mut visitor = Visitor::new(host, modern()).await;
    let desktop = unsafe {
        windows_sys::Win32::System::StationsAndDesktops::GetThreadDesktop(
            windows_sys::Win32::System::Threading::GetCurrentThreadId(),
        ) as usize
    };
    // Another program reads the copy and takes its time. The tray has looked
    // in vain by then, and gets the copy once the other program is done. How
    // a write waits is tested without a session.
    let image = picture(60, 90, 60);
    host_copies(&image);
    let rival = Rival::open(desktop);
    looked().await;
    assert!(rival.close(), "closed under the other program");
    visitor.gets(&image).await;

    // One pixel too wide: it stays here, and the session goes on.
    let side = clipboard_image_win32::MAX_SIDE;
    let mut wide = clipboard_image_win32::rgba_to_dibv5(side, 1, &vec![200; side as usize * 4]).unwrap();
    wide[4..8].copy_from_slice(&(side + 1).to_le_bytes());
    wide.extend([200; 4]);
    write_win32_clipboard_image(b"no png", &wide, clipboard_sequence(), &|| true).unwrap();
    assert_ne!(unsafe { IsClipboardFormatAvailable(clipboard_image_win32::CF_DIBV5) }, 0);
    visitor.silent().await;
    let image = picture(30, 32, 8);
    host_copies(&image);
    visitor.gets(&image).await;
}

async fn ended_transfers(host: &Arc<HostRuntime>) {
    let mut visitor = Visitor::new(host, modern()).await;
    let image = EncodedImage::encode(&picture(40, 200, 200)).unwrap();
    set_win32_clipboard_text("kept").unwrap();
    visitor.gets_text("kept").await;
    // The connection of the pixels breaks off, then the whole session.
    visitor.offer("cut", &image).await;
    let mut pixels = visitor.pixels("cut", Upload).await.unwrap();
    pixels.write_all(&image.png()[..100]).await.unwrap();
    drop(pixels);
    assert_eq!(visitor.answer("cut").await, rejected("transfer_failed"));
    visitor.offer("lost", &image).await;
    let mut pixels = visitor.pixels("lost", Upload).await.unwrap();
    pixels.write_all(&image.png()[..100]).await.unwrap();
    drop(visitor);
    assert_eq!(within(pixels.read(&mut [0])).await.unwrap_or(0), 0);
    host_copies(&picture(41, 32, 8));

    let mut visitor = Visitor::new(host, modern()).await;
    assert!(visitor.pixels("lost", Upload).await.is_none());
    visitor.silent().await;
    visitor.sends("again", &picture(42, 32, 8)).await;
}

async fn sync_off(host: &Arc<HostRuntime>) {
    let mut visitor = Visitor::new(host, modern()).await;
    let image = EncodedImage::encode(&picture(50, 64, 64)).unwrap();
    for by_host in [true, false] {
        visitor.sends("before", &picture(49, 32, 8)).await;
        for (enabled, shade) in [(false, 51), (true, 52)] {
            if by_host {
                host.set_clipboard_allowed(enabled).await.unwrap();
            } else {
                visitor.send(MessageBody::ClipboardToggle(ClipboardToggle { enabled })).await;
            }
            visitor.enabled(enabled).await;
            if enabled {
                looked().await;
                host_copies(&picture(shade, 32, 8));
                visitor.gets(&picture(shade, 32, 8)).await;
            } else {
                host_copies(&picture(shade, 32, 8));
                visitor.send(MessageBody::ClipboardImageOffer(image.offer("off".into(), "mac".into(), None))).await;
                assert_eq!(visitor.answer("off").await, rejected("not_allowed"));
                looked().await;
                assert!(host_image() == Some(picture(shade, 32, 8)));
            }
        }
    }
}

async fn locked_screen(host: &Arc<HostRuntime>) {
    let mut visitor = Visitor::new(host, modern()).await;
    let image = EncodedImage::encode(&picture(60, 64, 64)).unwrap();
    // An image on its way in either direction ends with the lock.
    host_copies(&picture(61, 32, 8));
    let download = visitor.offered().await.update_id;
    raise(LOCKED);
    visitor.enabled(false).await;
    assert!(visitor.pixels(&download, Download).await.is_none());
    host_copies(&picture(62, 32, 8));
    visitor.send(MessageBody::ClipboardImageOffer(image.offer("locked".into(), "mac".into(), None))).await;
    assert_eq!(visitor.answer("locked").await, rejected("not_allowed"));
    looked().await;
    lower(LOCKED);
    visitor.enabled(true).await;
    // What was copied meanwhile stays here.
    visitor.silent().await;
    visitor.sends("unlocked", &picture(63, 32, 8)).await;
    host_copies(&picture(64, 32, 8));
    visitor.gets(&picture(64, 32, 8)).await;

    let id = "locked on the way";
    visitor.offer(id, &image).await;
    let mut pixels = visitor.pixels(id, Upload).await.unwrap();
    pixels.write_all(&image.png()[..100]).await.unwrap();
    raise(LOCKED);
    visitor.enabled(false).await;
    assert_eq!(within(pixels.read(&mut [0])).await.unwrap_or(0), 0);
    lower(LOCKED);
    visitor.enabled(true).await;
    assert!(host_image() == Some(picture(64, 32, 8)));
}

/// It gets no image and is not told of any, but text goes both ways.
async fn old_client(host: &Arc<HostRuntime>) {
    let mut visitor = Visitor::new(host, Capabilities { clipboard_image: false, ..modern() }).await;
    host_copies(&picture(70, 32, 8));
    visitor.silent().await;
    set_win32_clipboard_text("for the old client").unwrap();
    visitor.gets_text("for the old client").await;
}
