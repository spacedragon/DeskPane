//! Another session takes the clipboard while files that were copied are on
//! their way. The user interface of this one is busy and does not know yet. The
//! Host is real, joined in memory, and all files are synthetic.
use super::*;
use super::shutdown::{Pipe, connect};
use crate::model::{
    clipboard::ClipboardLease, clipboard_owner::{ClipboardOwner, Turn},
    file_clipboard::FileClipboardController,
};
use crate::transport::{
    BoxFuture, ConnectedTransport, FileTransferClientEvent, FileTransferCommand, FileTransferConnection,
    HostTransport, TransportError,
};
use deskpane_host::{
    config::{HostStore, PairedClient},
    desktop::mock::MockDesktopBackend,
    session::{HostRuntime, handle_connection},
};
use deskpane_protocol::{
    ClipboardToggle, ConflictPolicy, FILE_TRANSFER_MAX_CHUNK_BYTES, FileClipboardAck, FileClipboardUpdate,
};
use std::{fs, path::{Path, PathBuf}};
use std::{io, pin::Pin, task::{Context, Poll, ready}};
use tokio::{io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf, duplex}, sync::{oneshot, watch}};

/// Stop the actual client write, independently of what the Host has read or
/// acknowledged. Count everything the duplex accepts from this frame to EOF.
struct Pause {
    upload: bool,
    prefix: usize,
    stopped: Option<oneshot::Sender<usize>>,
    resume: Option<oneshot::Receiver<Arc<AtomicBool>>>,
    done: std::sync::mpsc::Sender<usize>,
}

struct Tapped {
    pipe: DuplexStream,
    pause: Pause,
    frame_size: Option<usize>,
    sent: usize,
}

impl AsyncRead for Tapped {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_read(cx, buf)
    }
}

impl AsyncWrite for Tapped {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, mut bytes: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.frame_size.is_none() {
            let target = deskpane_protocol::decode_frame(bytes).is_ok_and(|msg| match msg.body {
                MessageBody::FileTransferChunk(_) => this.pause.upload,
                MessageBody::FileClipboardFetch(_) | MessageBody::FileTransferStart(_) => !this.pause.upload,
                _ => false,
            });
            if !target {
                return Pin::new(&mut this.pipe).poll_write(cx, bytes);
            }
            this.frame_size = Some(bytes.len());
        }
        if this.sent < this.pause.prefix {
            bytes = &bytes[..this.pause.prefix - this.sent];
        } else if let Some(resume) = &mut this.pause.resume {
            let released = Pin::new(resume).poll(cx);
            if let Some(tx) = this.pause.stopped.take() {
                assert!(released.is_pending());
                tx.send(this.frame_size.unwrap()).unwrap();
            }
            ready!(released).unwrap().store(true, Ordering::SeqCst);
            this.pause.resume = None;
        }
        let n = ready!(Pin::new(&mut this.pipe).poll_write(cx, bytes))?;
        this.sent += n;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

impl Drop for Tapped {
    fn drop(&mut self) {
        let _ = self.pause.done.send(self.sent);
    }
}

/// Either side sends this many chunks before it waits for an answer.
const WINDOW: usize = 4;

/// Joins the client to the Host. On a connection for files, only so many
/// chunks, or answers to chunks, of the Host pass.
struct Line {
    host: Arc<HostRuntime>,
    pass: watch::Sender<usize>,
    /// How many of them the Host has sent, whether they passed or not.
    came: watch::Sender<usize>,
    pause: Mutex<Option<Pause>>,
    /// What passed: from the Host, and requests, chunks and answers to it.
    passed: Arc<Mutex<(usize, Vec<&'static str>)>>,
}

impl HostTransport for Line {
    fn name(&self) -> &'static str {
        "line"
    }

    fn connect<'a>(&'a self, target: &'a TransportTarget) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let (client, tap) = duplex(1024 * 1024);
            if target.stream_priority.is_none() {
                host_runtime().spawn(handle_connection(tap, self.host.clone()));
            } else {
                let (server, host) = duplex(1024 * 1024);
                host_runtime().spawn(handle_connection(host, self.host.clone()));
                let (mut from_client, mut to_client) = tokio::io::split(tap);
                let (mut from_host, mut to_host) = tokio::io::split(server);
                let (passed, mut pass) = (self.passed.clone(), self.pass.subscribe());
                tokio::spawn(async move {
                    while let Ok(Some(msg)) = read_message(&mut from_client).await {
                        let kind = match msg.body {
                            MessageBody::FileTransferStart(_) | MessageBody::FileClipboardFetch(_) => "request",
                            MessageBody::FileTransferChunk(_) => "chunk",
                            MessageBody::FileTransferAccept(_) | MessageBody::FileTransferAck(_) => "answer",
                            _ => "",
                        };
                        if !kind.is_empty() {
                            passed.lock().1.push(kind);
                        }
                        if write_message(&mut to_host, &msg).await.is_err() {
                            return;
                        }
                    }
                });
                let (passed, came) = (self.passed.clone(), self.came.clone());
                let (queue, mut queued) = tokio::sync::mpsc::unbounded_channel();
                let limited = |msg: &WireMessage| {
                    matches!(msg.body, MessageBody::FileTransferChunk(_) | MessageBody::FileTransferAck(_))
                };
                tokio::spawn(async move {
                    while let Ok(Some(msg)) = read_message(&mut from_host).await {
                        let count = limited(&msg);
                        if queue.send(msg).is_err() {
                            return;
                        }
                        came.send_modify(|came| *came += usize::from(count));
                    }
                });
                tokio::spawn(async move {
                    while let Some(msg) = queued.recv().await {
                        if limited(&msg) {
                            let before = passed.lock().0;
                            if pass.wait_for(|pass| before < *pass).await.is_err() {
                                return;
                            }
                            passed.lock().0 += 1;
                        }
                        if write_message(&mut to_client, &msg).await.is_err() {
                            return;
                        }
                    }
                });
            }
            Ok(ConnectedTransport {
                stream: match self.pause.lock().take() {
                    None => Box::new(client),
                    Some(pause) => Box::new(Tapped { pipe: client, pause, frame_size: None, sent: 0 }),
                },
                transport_kind: TransportKind::Lan,
                peer_fingerprint: "test".into(),
                endpoint: None,
                iroh_connection: None,
            })
        })
    }
}

fn record() -> PairedHostRecord {
    PairedHostRecord {
        host_id: "host".into(),
        host_name: "host".into(),
        address: "line".into(),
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

async fn turn_to(owner: &mut ClipboardOwner) {
    let _ = owner.check(|| true, None, false);
    // Tapped signals from inside poll_write, before the send releases its
    // claim lock. Poll the same focus as the UI does, within the case timeout.
    loop {
        match owner.check(|| true, None, true) {
            Turn::Taken { .. } => return,
            Turn::Ours => panic!("expected a new clipboard turn"),
            Turn::Theirs => {}
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Bytes of all files below, finished or not. One that gets its final name
/// meanwhile can be missed, so look until nothing changes.
fn stored(dir: &Path) -> u64 {
    fs::read_dir(dir).unwrap().map(|entry| {
        let entry = entry.unwrap();
        match entry.metadata() {
            Ok(file) if file.is_dir() => stored(&entry.path()),
            Ok(file) => file.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => panic!("cannot inspect synthetic transfer entry: {error}"),
        }
    }).sum()
}

struct Files {
    _root: tempfile::TempDir,
    line: Arc<Line>,
    client: HostSessionClient,
    clip: FileClipboardController,
    lease: ClipboardLease,
    a: ClipboardOwner,
    b: ClipboardOwner,
    /// What the user copied here, and on the Host.
    ours: PathBuf,
    theirs: PathBuf,
    /// Where they go: on the Host, and here.
    there: PathBuf,
    here: PathBuf,
}

const SIZE: usize = 1024 * 1024;

impl Files {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            dir
        };
        let (store, host, local, there, here) = (dir("store"), dir("host"), dir("local"), dir("host/in"), dir("here"));
        let file = |path: PathBuf, seed: usize| {
            let bytes: Vec<u8> = (0..SIZE).map(|i| ((i + seed) % 251) as u8).collect();
            fs::write(&path, bytes).unwrap();
            path
        };
        let (ours, theirs) = (file(local.join("ours.bin"), 1), file(host.join("theirs.bin"), 2));
        let store = HostStore::new(&store).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients.push(PairedClient {
            kind: Default::default(),
            client_id: "client".into(),
            client_name: "client".into(),
            auth_token: "token".into(),
            clipboard_enabled: true,
            file_transfer_enabled: true,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let mut runtime = HostRuntime::new(store, state, desktop.clone(), None);
        runtime.file_transfer_root = Some(host);
        let line = Arc::new(Line {
            host: Arc::new(runtime),
            pass: watch::channel(0).0,
            came: watch::channel(0).0,
            pause: Mutex::default(),
            passed: Default::default(),
        });
        let (client, events) = HostSessionClient::new(line.clone());
        client.connect(record(), "client".into(), "client".into());
        let mut clip = FileClipboardController::new("client".into(), 0);
        let mut offered = false;
        while clip.remote_offer.is_none() {
            match events.recv().await.unwrap() {
                HostClientEvent::Connected { .. } => {
                    client.send(WireMessage::v1(MessageBody::ClipboardToggle(ClipboardToggle { enabled: true })));
                    client.send(WireMessage::v1(MessageBody::ControlState(WireControlState {
                        text_control_epoch: None,
                        active: true,
                        reason: "user_toggle".into(),
                    })));
                }
                HostClientEvent::FileClipboardState(_, Some(grant)) if grant.has_changed().is_ok() => {
                    clip.confirm(grant, 0);
                    if !std::mem::replace(&mut offered, true) {
                        desktop.simulate_local_clipboard_files_copy(vec![theirs.clone()]);
                    }
                }
                HostClientEvent::FileClipboardUpdate(_, grant, offer) => {
                    assert!(grant.has_changed().is_ok());
                    clip.handle_remote_update(&offer).unwrap();
                }
                HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
        clip.poll_local_files(1, || Some(vec![ours.clone()])).unwrap();
        let mut lease = ClipboardLease::default();
        lease.update(true, true);
        let owner = || ClipboardOwner::new(Some(root.path().join("clipboard-owner")));
        let (mut a, b) = (owner(), owner());
        turn_to(&mut a).await;
        Self { line, client, clip, lease, a, b, ours, theirs, there, here, _root: root }
    }

    fn passed(&self) -> (usize, Vec<&'static str>) {
        self.line.passed.lock().clone()
    }

    /// Until nothing moves any more, and what passed by then.
    async fn quiet(&self) -> (usize, Vec<&'static str>, u64, u64) {
        let look = || {
            let (from, to) = self.passed();
            (from, to, stored(&self.here), stored(&self.there))
        };
        let mut last = look();
        loop {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let now = look();
            if now == last {
                return now;
            }
            last = now;
        }
    }
}

async fn start(files: &mut Files, upload: bool, picked: bool, _check_order: bool) -> (
    FileTransferConnection, async_channel::Receiver<crate::transport::FileTransferEvent>, FileTransferCommand,
) {
    let claim = files.a.claim().unwrap().clone();
    let fetch = files.clip.begin_fetch(&files.lease, &claim, 1).unwrap();
    let send = files.clip.begin_upload(&files.lease, &claim, 1).unwrap();
    #[cfg(deskpane_isolated_tests)]
    if _check_order {
        let basis = if upload { &send.basis } else { &fetch.basis };
        let focus = files._root.path().join("clipboard-owner.focus");
        crate::transport::file_transfer::check_busy_order(basis, &focus).await;
    }
    let (conn, events) = FileTransferConnection::new(
        record(), "client".into(), "client".into(), files.client.transport(), Default::default(),
    );
    match (picked, upload) {
        (true, _) => conn.connect(None),
        (false, true) => conn.connect_clipboard(send.basis.clone()),
        (false, false) => conn.connect_clipboard(fetch.basis.clone()),
    }
    while !matches!(events.recv().await.unwrap().event, FileTransferClientEvent::Ready(_)) {}
    let command = if upload {
        FileTransferCommand::Upload {
            transfer_id: "one".into(),
            local_sources: if picked { vec![files.ours.clone()] } else { send.sources.clone() },
            remote_dest_dir: files.there.to_string_lossy().into_owned(),
            conflict_policy: ConflictPolicy::KeepBoth,
            resume_token: None,
        }
    } else if picked {
        FileTransferCommand::Download {
            transfer_id: "one".into(),
            remote_source_path: files.theirs.to_string_lossy().into_owned(),
            local_dest_dir: files.here.clone(),
            conflict_policy: ConflictPolicy::KeepBoth,
            resume_token: None,
        }
    } else {
        FileTransferCommand::FetchClipboard {
            transfer_id: "one".into(),
            update_id: fetch.offer.update_id.clone(),
            local_dest_dir: files.here.clone(),
            conflict_policy: ConflictPolicy::KeepBoth,
        }
    };
    (conn, events, command)
}

/// Leave the UI idle after the event. Only the file connection can stop the
/// write when it wakes. A picked transfer must still finish on the same pipe.
async fn blocked_write(upload: bool, prefix: usize, event: &str) -> usize {
    let mut files = Files::new().await;
    let (stopped, paused) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let (done, count) = std::sync::mpsc::channel();
    *files.line.pause.lock() = Some(Pause {
        upload, prefix, stopped: Some(stopped), resume: Some(resume), done,
    });
    files.line.pass.send_replace(usize::MAX);
    let picked = event == "picked";
    let completes = picked || event == "busy";
    let (conn, events, command) = start(&mut files, upload, picked, false).await;
    let claim = files.a.claim().unwrap().clone();
    if event == "busy" {
        // The network runs on separate workers. Block the command check
        // across a monitor tick, then let the original operation continue.
        let _held = claim.hold().unwrap();
        assert!(conn.send(command));
        std::thread::sleep(Duration::from_millis(125));
    } else {
        assert!(conn.send(command));
    }
    let size = paused.await.unwrap();
    assert!(size > prefix);
    match event {
        "offer" => { files.clip.poll_local_files(2, || None); }
        "grant" => {
            files.client.send(WireMessage::v1(MessageBody::ClipboardToggle(ClipboardToggle { enabled: false })));
            assert!(!files.clip.is_authorized());
        }
        "owner" | "picked" => turn_to(&mut files.b).await,
        "busy" | "timeout" => {}
        _ => unreachable!(),
    }
    let resumed = Arc::new(AtomicBool::new(false));
    let closed = || count.recv_timeout(Duration::from_secs(3)).unwrap();
    let already_closed = if matches!(event, "busy" | "timeout") {
        let _held = claim.hold().unwrap();
        release.send(resumed.clone()).unwrap();
        let bytes = if event == "timeout" {
            Some(closed())
        } else {
            std::thread::sleep(Duration::from_millis(125));
            None
        };
        assert!(!resumed.load(Ordering::SeqCst), "submitted while busy");
        bytes
    } else {
        // A closed grant or offer can already have dropped the stream.
        let _ = release.send(resumed);
        None
    };
    loop {
        match events.recv().await.unwrap().event {
            FileTransferClientEvent::TransferCompleted { success, .. } => {
                assert!(completes && success);
                conn.close();
                break;
            }
            FileTransferClientEvent::Disconnected { reason, retryable, .. } => {
                assert!(!completes && !retryable);
                assert_eq!(reason, tr::ft_clipboard_ended());
                break;
            }
            _ => {}
        }
    }
    let sent = already_closed.unwrap_or_else(closed);
    eprintln!("upload={upload} event={event} prefix={prefix} frame={size} accepted={sent}");
    files.client.disconnect();
    if completes {
        assert!(sent >= size);
        let (from, to) = if upload {
            (&files.ours, files.there.join("ours.bin"))
        } else {
            (&files.theirs, files.here.join("theirs.bin"))
        };
        assert!(fs::read(from).unwrap() == fs::read(to).unwrap());
        return 0;
    }
    sent.checked_sub(prefix).unwrap()
}

/// Sends or fetches, and stops at `pause` until `event` has happened.
async fn transfer(upload: bool, ready: bool, picked: bool, event: &str) {
    let what = format!("upload={upload}, ready={ready}, picked={picked}, {event}");
    let mut files = Files::new().await;
    let claim = files.a.claim().unwrap().clone();
    let (conn, events, command) = start(&mut files, upload, picked, ready && !picked && event == "nothing").await;
    let mut command = Some(command);
    if !ready {
        files.line.pass.send_replace(1);
        assert!(conn.send(command.take().unwrap()));
        // One chunk is answered, which lets one more follow the window. The
        // Host answers a chunk after it has stored it, and so does the client
        // before the last chunk comes. Both now wait for the other side.
        files.line.came.subscribe().wait_for(|came| *came == WINDOW + 1).await.unwrap();
        // The client tells what it has sent, or received.
        let chunks = if upload { WINDOW + 1 } else { 1 };
        let told = (chunks * FILE_TRANSFER_MAX_CHUNK_BYTES) as u64;
        loop {
            if let FileTransferClientEvent::TransferProgress { bytes_transferred, .. } =
                events.recv().await.unwrap().event
                && bytes_transferred == told
            {
                break;
            }
        }
        let stored = stored(if upload { &files.there } else { &files.here });
        assert!(stored >= told && stored < SIZE as u64, "{what}: {stored}");
        assert_eq!(files.passed().1[0], "request", "{what}");
    }
    let before = files.quiet().await;
    assert!(events.try_recv().is_err(), "{what}: not at rest");
    if !ready {
        assert_eq!((before.0, *files.line.came.borrow()), (1, WINDOW + 1), "{what}");
    }

    let ends = match event {
        "nothing" => false,
        "a copy here" => {
            // The copy that was there when the user clicked changes nothing.
            assert!(files.clip.poll_local_files(1, || panic!("nothing new")).is_none());
            assert!(files.clip.poll_local_files(2, || None).is_none());
            // The Host still offers its files, and the user can ask again.
            let again = files.clip.begin_fetch(&files.lease, &claim, 2).unwrap();
            assert!(again.basis.holds());
            true
        }
        "a newer offer" => {
            files.clip.poll_local_files(2, || Some(vec![files.ours.clone()])).unwrap();
            let offer = FileClipboardUpdate { update_id: "newer".into(), host_seq: Some(99), ..files.clip.remote_offer.clone().unwrap() };
            files.clip.handle_remote_update(&offer).unwrap();
            true
        }
        _ => {
            turn_to(&mut files.b).await;
            if event == "taken and taken back" {
                turn_to(&mut files.a).await;
            }
            true
        }
    } && !picked;
    if let Some(command) = command {
        // It may have noticed by now.
        assert!(conn.send(command) || ends, "{what}");
    }
    files.line.pass.send_replace(usize::MAX);
    let mut told = Vec::new();
    let reason = loop {
        match events.recv().await.unwrap().event {
            FileTransferClientEvent::TransferCompleted { success, error_message, .. } => {
                assert!(success && !ends, "{what}: {error_message:?}");
                break None;
            }
            FileTransferClientEvent::Disconnected { reason, .. } => break Some(reason),
            FileTransferClientEvent::TransferStarted { .. } => told.push("started"),
            FileTransferClientEvent::TransferProgress { .. } => told.push("progress"),
            _ => {}
        }
    };
    let after = files.quiet().await;
    if ends {
        assert_eq!(reason, Some(tr::ft_clipboard_ended().to_string()), "{what}");
        // Nothing more was read, sent or stored.
        assert_eq!(told, [""; 0], "{what}");
        assert_eq!((&after.1, after.2, after.3), (&before.1, before.2, before.3), "{what}");
    } else {
        assert_eq!(reason, None, "{what}");
        let (from, to) = if upload {
            (&files.ours, files.there.join("ours.bin"))
        } else {
            (&files.theirs, files.here.join("theirs.bin"))
        };
        assert!(fs::read(from).unwrap() == fs::read(to).unwrap(), "{what}");
    }
    files.client.disconnect();
}

async fn each(upload: bool) {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let mut extra = 0;
    for prefix in [0, 10] {
        for event in ["offer", "grant", "owner", "picked", "busy", "timeout"] {
            extra += tokio::time::timeout(Duration::from_secs(10), blocked_write(upload, prefix, event))
                .await.unwrap_or_else(|_| panic!("upload={upload} prefix={prefix} event={event}: stuck"));
        }
    }
    assert_eq!(extra, 0, "bytes submitted after the clipboard task ended");
    for ready in [true, false] {
        for (picked, event) in [
            (false, "nothing"),
            (false, "taken"),
            (false, "taken and taken back"),
            (false, "a newer offer"),
            (false, "a copy here"),
            // The user chose these files and where they go.
            (true, "taken"),
            (true, "a newer offer"),
            (true, "a copy here"),
        ] {
            tokio::time::timeout(Duration::from_secs(20), transfer(upload, ready, picked, event))
                .await
                .unwrap_or_else(|_| panic!("upload={upload}, ready={ready}, picked={picked}, {event}: stuck"));
        }
    }
}

#[tokio::test]
async fn copied_files_that_are_sent_stop_with_the_turn() {
    each(true).await;
}

#[tokio::test]
async fn copied_files_that_are_fetched_stop_with_the_turn() {
    each(false).await;
}

#[tokio::test]
async fn an_old_refusal_does_not_end_a_new_offer_of_files() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let (tx, peers) = async_channel::unbounded();
    let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
    let mut peer = connect(&client, &peers, "host", true).await;
    client.send(WireMessage::v1(MessageBody::ControlState(WireControlState {
        text_control_epoch: None,
        active: true,
        reason: "test".into(),
    })));
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut clip = FileClipboardController::new("client".into(), 0);
    let mut count = 0;
    let next = async || match events.recv().await.unwrap() {
        HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
        event => event,
    };
    let revision = async |clip: &mut FileClipboardController, peer: &mut _| {
        write_message(peer, &WireMessage::v1(MessageBody::FileClipboardState { revision: 1, enabled: true }))
            .await
            .unwrap();
        loop {
            if let HostClientEvent::FileClipboardState(_, grant) = next().await {
                clip.confirm(grant.unwrap(), 0);
                return;
            }
        }
    };
    // A Host answers only what has reached it. An offer that is stuck in the
    // pipe when its grant ends is cut off, and that rightly ends the session.
    let mut offer = async |clip: &mut FileClipboardController, peer: &mut DuplexStream| {
        count += 1;
        let msg = clip.poll_local_files(count, || Some(vec![file.path().into()])).unwrap();
        let MessageBody::FileClipboardUpdate(update) = &msg.body else { unreachable!() };
        let id = update.update_id.clone();
        client.send_file_clipboard(clip.grant().unwrap(), msg);
        let arrived = async {
            loop {
                if let MessageBody::FileClipboardUpdate(update) = read_message(peer).await.unwrap().unwrap().body {
                    return update.update_id;
                }
            }
        };
        assert_eq!(tokio::time::timeout(Duration::from_secs(10), arrived).await.expect("no offer"), id);
        id
    };
    let answer = async |clip: &mut FileClipboardController, peer: &mut _, update_id: &str, applied| {
        let ack = FileClipboardAck { update_id: update_id.into(), host_seq: 1, applied, reason: None };
        write_message(peer, &WireMessage::v1(MessageBody::FileClipboardAck(ack))).await.unwrap();
        loop {
            if let HostClientEvent::FileClipboardAck(_, ack) = next().await {
                clip.handle_host_ack(&ack);
                return;
            }
        }
    };
    for how in ["copied again", "permission renewed", "another session's turn"] {
        revision(&mut clip, &mut peer).await;
        let old = offer(&mut clip, &mut peer).await;
        match how {
            "copied again" => {}
            "permission renewed" => revision(&mut clip, &mut peer).await,
            _ => clip.turn_ended(client.end_clipboard_turn(), 0),
        }
        // Refused before there is anything new, and after.
        if how != "copied again" {
            answer(&mut clip, &mut peer, &old, false).await;
            assert!(clip.is_authorized(), "{how}");
        }
        let new = offer(&mut clip, &mut peer).await;
        answer(&mut clip, &mut peer, &old, false).await;
        assert!(clip.is_authorized() && clip.local_offer_paths.len() == 1, "{how}");
        answer(&mut clip, &mut peer, &new, true).await;
        assert!(clip.is_authorized() && clip.local_offer_paths.len() == 1, "{how}");
        // This one is about what the user copied last.
        answer(&mut clip, &mut peer, &new, false).await;
        assert!(!clip.is_authorized() && clip.local_offer_paths.is_empty(), "{how}");
    }
    // Without a number it withdraws the permission, whatever was offered.
    for offered in [false, true] {
        revision(&mut clip, &mut peer).await;
        if offered {
            offer(&mut clip, &mut peer).await;
        }
        answer(&mut clip, &mut peer, "", false).await;
        assert!(!clip.is_authorized() && clip.local_offer_paths.is_empty(), "offered={offered}");
    }
}
