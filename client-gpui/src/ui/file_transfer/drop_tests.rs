//! Files dropped from this computer, through the real window, wire protocol and Host code.
//! Synthetic files in temporary folders and a simulated desktop only.
use std::fs;
use std::path::Path;
use std::prelude::v1::test; // GPUI exports another `test`.
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::server::{RunningHostServer, start_tls_server};
use deskpane_host::session::HostRuntime;
use gpui_kit::{TestAppContext, VisualTestContext};
use tempfile::TempDir;

use super::*;
use crate::transport::TlsTcpTransport;

// Starts the whole controller, which other systems' test runners may not support.
#[cfg(target_os = "macos")]
mod desktop;

struct Host {
    tokio: Option<tokio::runtime::Runtime>,
    runtime: Arc<HostRuntime>,
    _server: RunningHostServer,
    files: TempDir,
    record: PairedHostRecord,
    _state: TempDir,
    _turn: Option<MutexGuard<'static, ()>>,
}

/// Every connection in this process shares two network threads. One test at a time
/// keeps a slow machine from missing heartbeats.
static TURN: Mutex<()> = Mutex::new(());

impl Host {
    fn start(allowed: bool) -> Self {
        Self::start_with(
            allowed,
            Some(TURN.lock().unwrap_or_else(PoisonError::into_inner)),
        )
    }

    /// Without `turn` only for a second Host in the same test.
    fn start_with(allowed: bool, turn: Option<MutexGuard<'static, ()>>) -> Self {
        let tokio = tokio::runtime::Runtime::new().unwrap();
        let (state_dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = HostStore::new(state_dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        let identity = store.load_or_generate_tls("Host").unwrap();
        state.paired_clients = vec![PairedClient {
            client_id: "mac".into(),
            client_name: "mac".into(),
            auth_token: "token".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            desktop_share: Default::default(),
            terminal_enabled: false,
            file_transfer_enabled: allowed,
            paired_at_unix: 1,
        }];
        store.save_state(&state).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let mut runtime = HostRuntime::new(store, state, desktop, false, None);
        runtime.file_transfer_root = Some(files.path().to_path_buf());
        let runtime = Arc::new(runtime);
        let server = tokio
            .block_on(start_tls_server("127.0.0.1:0", &identity, runtime.clone()))
            .unwrap();
        let record = PairedHostRecord {
            host_id: "host".into(),
            host_name: "Host".into(),
            address: server.local_addr.ip().to_string(),
            port: server.local_addr.port(),
            cert_fingerprint: identity.fingerprint_sha256,
            auth_token: "token".into(),
            clipboard_enabled: false,
            selected_display_id: None,
        };
        Self {
            tokio: Some(tokio),
            runtime,
            _server: server,
            files,
            record,
            _state: state_dir,
            _turn: turn,
        }
    }

    fn allow(&self, enabled: bool) {
        self.tokio
            .as_ref()
            .unwrap()
            .block_on(self.runtime.set_file_transfer_enabled("mac", enabled))
            .unwrap();
    }

    fn names(&self) -> Vec<String> {
        names(self.files.path())
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

type View = Entity<FileTransferWorkspaceView>;

fn wait(
    view: &View,
    cx: &mut VisualTestContext,
    what: &str,
    done: impl Fn(&FileTransferWorkspaceView) -> bool,
) {
    for _ in 0..4000 {
        cx.run_until_parked();
        if view.read_with(cx, |v, _| done(v)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let state = view.read_with(cx, |v, _| format!("{:?} {:?}", v.status, v.transfers));
    panic!("timed out: {what}: {state}");
}

fn open<'a>(host: &Host, app: &'a mut TestAppContext) -> (View, &'a mut VisualTestContext) {
    app.update(gpui_kit::init);
    let record = host.record.clone();
    let (view, cx) = app.add_window_view(|_, cx| {
        let (conn, rx) = FileTransferConnection::new(
            record.clone(),
            "mac".into(),
            "Mac".into(),
            Arc::new(TlsTcpTransport),
            VideoQueuePressure::new(),
        );
        conn.connect(None);
        FileTransferWorkspaceView::with_connection(record, conn, rx, cx)
    });
    cx.simulate_resize(size(px(1080.), px(680.)));
    (view, cx)
}

fn listed(v: &FileTransferWorkspaceView) -> bool {
    v.status == ConnectionStatus::Connected && !v.remote_entries.is_empty()
}

fn completed(v: &FileTransferWorkspaceView) -> usize {
    let done = TransferStatus::Completed { verified: true };
    v.transfers.iter().filter(|t| t.status == done).count()
}

fn drop_at(cx: &mut VisualTestContext, path: &Path, position: Point<Pixels>) {
    let paths = ExternalPaths([path.to_path_buf()].into_iter().collect());
    cx.simulate_event(FileDropEvent::Entered { position, paths });
    cx.simulate_event(FileDropEvent::Pending { position });
    cx.simulate_event(FileDropEvent::Submit { position });
    cx.simulate_event(FileDropEvent::Exited);
}

#[test]
fn files_dropped_on_the_desktop_wait_for_a_folder_and_never_overwrite() {
    let host = Host::start(true);
    fs::write(host.files.path().join("a.txt"), "theirs").unwrap();
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("a.txt");
    fs::write(&source, "mine").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&host, &mut app);

    // Dropped before the connection is ready, as from the session window.
    view.update(cx, |v, cx| v.offer_dropped(vec![source.clone()], cx));
    wait(&view, cx, "listing", listed);
    view.read_with(cx, |v, _| {
        assert_eq!(v.dropped, std::slice::from_ref(&source));
        assert!(v.transfers.is_empty());
    });
    assert_eq!(host.names(), ["a.txt"]);

    view.update(cx, |v, cx| v.send_dropped(v.current_remote_dir.clone(), cx));
    wait(&view, cx, "conflict", |v| !v.pending_conflicts.is_empty());
    assert_eq!(host.names(), ["a.txt"]);
    view.update(cx, |v, cx| {
        v.resolve_conflict(ConflictDecision::KeepBoth, cx)
    });
    wait(&view, cx, "upload", |v| completed(v) == 1);
    assert_eq!(host.names(), ["a (1).txt", "a.txt"]);
    assert_eq!(
        fs::read_to_string(host.files.path().join("a.txt")).unwrap(),
        "theirs"
    );
    assert_eq!(
        fs::read_to_string(host.files.path().join("a (1).txt")).unwrap(),
        "mine"
    );
    assert_eq!(fs::read_to_string(&source).unwrap(), "mine");
}

#[test]
fn a_drop_on_the_list_goes_to_the_folder_under_the_pointer() {
    let host = Host::start(true);
    fs::create_dir(host.files.path().join("docs")).unwrap();
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("a.txt");
    fs::write(&source, "mine").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&host, &mut app);
    wait(&view, cx, "listing", listed);

    let row = (180..400)
        .step_by(6)
        .map(|y| point(px(200.), px(y as f32)))
        .find(|p| {
            cx.simulate_click(*p, Modifiers::none());
            view.read_with(cx, |v, _| v.selected_entry_path.is_some())
        })
        .expect("no folder row");
    drop_at(cx, &source, row);
    wait(&view, cx, "folder", |v| completed(v) == 1);
    assert_eq!(names(&host.files.path().join("docs")), ["a.txt"]);
    assert_eq!(host.names(), ["docs"]);

    drop_at(cx, &source, point(px(200.), px(600.)));
    wait(&view, cx, "list", |v| completed(v) == 2);
    assert_eq!(host.names(), ["a.txt", "docs"]);

    // The transfer queue names no remote folder. Leaving the window cancels a drag.
    drop_at(cx, &source, point(px(900.), px(600.)));
    let position = point(px(200.), px(600.));
    let paths = ExternalPaths([source].into_iter().collect());
    cx.simulate_event(FileDropEvent::Entered { position, paths });
    cx.simulate_event(FileDropEvent::Exited);
    view.read_with(cx, |v, _| {
        assert_eq!(v.dropped.len(), 1);
        assert_eq!(v.transfers.len(), 2);
    });
}

#[test]
fn without_permission_a_drop_stays_local_until_access_is_granted() {
    let host = Host::start(false);
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("a.txt");
    fs::write(&source, "mine").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&host, &mut app);
    view.update(cx, |v, cx| v.offer_dropped(vec![source], cx));
    wait(&view, cx, "refusal", |v| {
        v.status == ConnectionStatus::PermissionDenied
    });
    view.update(cx, |v, cx| v.send_dropped("/".into(), cx));
    view.read_with(cx, |v, _| {
        assert_eq!(v.dropped.len(), 1);
        assert!(v.transfers.is_empty());
    });
    assert!(host.names().is_empty());

    host.allow(true);
    view.update(cx, |v, cx| v.reconnect(cx));
    wait(&view, cx, "connection", |v| {
        v.status == ConnectionStatus::Connected
    });
    assert!(host.names().is_empty());
    view.update(cx, |v, cx| v.send_dropped(v.current_remote_dir.clone(), cx));
    wait(&view, cx, "upload", |v| completed(v) == 1);
    assert_eq!(host.names(), ["a.txt"]);
}

/// Drops a folder with a large file, ends the upload with `stop`, and checks that
/// the sources are intact and no complete-looking file reached the Host.
fn interrupted(
    stop: impl FnOnce(&mut Host, &View, &mut VisualTestContext),
    after: impl FnOnce(&Host, &View, &mut VisualTestContext, &[u8]),
) {
    let mut host = Host::start(true);
    let big: Vec<u8> = (0..16 * 1024 * 1024u32).map(|n| (n % 251) as u8).collect();
    let local = tempfile::tempdir().unwrap();
    let folder = local.path().join("docs");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("big"), &big).unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&host, &mut app);
    wait(&view, cx, "connection", |v| {
        v.status == ConnectionStatus::Connected && !v.current_remote_dir.is_empty()
    });
    view.update(cx, |v, cx| v.offer_dropped(vec![folder.clone()], cx));
    view.update(cx, |v, cx| v.send_dropped(v.current_remote_dir.clone(), cx));
    // Wait for data on the Host, not only in the send queue.
    wait(&view, cx, "checkpoint", |_| {
        let size = |e: fs::DirEntry| e.metadata().map_or(0, |m| m.len());
        let entries: Vec<_> = fs::read_dir(host.files.path()).unwrap().flatten().collect();
        let has = |suffix: &str| {
            entries
                .iter()
                .any(|e| e.path().extension().is_some_and(|x| x == suffix))
        };
        has("meta")
            && entries
                .into_iter()
                .any(|e| e.path().extension().is_some_and(|x| x == "part") && size(e) > 0)
    });
    stop(&mut host, &view, cx);
    wait(&view, cx, "end", |v| {
        v.transfers[0].status != TransferStatus::Running
    });
    assert!(!host.files.path().join("docs/big").exists());
    assert_eq!(names(&folder), ["big"]);
    assert_eq!(fs::read(folder.join("big")).unwrap(), big);
    after(&host, &view, cx, &big);
    assert_eq!(fs::read(folder.join("big")).unwrap(), big);
}

fn partials(host: &Host) -> bool {
    host.names()
        .iter()
        .any(|name| name.starts_with(".deskpane-part-"))
}

#[test]
fn cancelling_a_dropped_upload_removes_the_partial_file() {
    interrupted(
        |_, view, cx| view.update(cx, |v, cx| v.cancel_transfer(v.transfers[0].id.clone(), cx)),
        |host, view, cx, _| {
            view.read_with(cx, |v, _| {
                assert_eq!(v.transfers[0].status, TransferStatus::Cancelled);
                assert!(!v.transfers[0].resumable);
            });
            wait(view, cx, "cleanup", |_| !partials(host));
        },
    );
}

#[test]
fn withdrawing_permission_stops_a_dropped_upload_and_refuses_the_next_connection() {
    interrupted(
        |host, view, cx| {
            host.allow(false);
            // Closing can overtake the Host's explanation while chunks are in flight.
            wait(view, cx, "loss", |v| {
                v.status != ConnectionStatus::Connected
            });
        },
        |host, view, cx, _| {
            view.update(cx, |v, cx| v.reconnect(cx));
            wait(view, cx, "refusal", |v| {
                v.status == ConnectionStatus::PermissionDenied
            });
            view.update(cx, |v, cx| v.resume_transfer(0, cx));
            view.read_with(cx, |v, _| {
                assert!(matches!(v.transfers[0].status, TransferStatus::Failed(_)));
            });
            assert!(!host.files.path().join("docs/big").exists());
        },
    );
}

#[test]
fn a_dropped_upload_resumes_after_a_reconnect_and_arrives_intact() {
    interrupted(
        |_, view, cx| view.update(cx, |v, cx| v.reconnect(cx)),
        |host, view, cx, big| {
            wait(view, cx, "connection", |v| {
                v.status == ConnectionStatus::Connected
            });
            view.update(cx, |v, cx| {
                assert!(v.transfers[0].resumable);
                v.transfers[0].bytes_transferred = 0;
                v.resume_transfer(0, cx);
            });
            // Progress from byte zero would report Running instead.
            wait(view, cx, "resumed offset", |v| {
                let t = &v.transfers[0];
                t.status == TransferStatus::Resuming && t.bytes_transferred > 0
            });
            wait(view, cx, "completion", |v| completed(v) == 1);
            assert_eq!(fs::read(host.files.path().join("docs/big")).unwrap(), big);
            assert!(!partials(host));
        },
    );
}

#[test]
fn losing_the_host_fails_a_dropped_upload() {
    interrupted(
        |host, view, cx| {
            // Drops every task and socket, as when the Host process dies.
            host.tokio.take().unwrap().shutdown_background();
            wait(view, cx, "loss", |v| {
                matches!(v.status, ConnectionStatus::Disconnected(_))
            });
        },
        |_, view, cx, _| view.read_with(cx, |v, _| assert!(v.transfers[0].resumable)),
    );
}

#[test]
fn a_send_that_the_connection_never_read_ends_and_can_be_resumed() {
    let host = Host::start(true);
    let local = tempfile::tempdir().unwrap();
    let files = ["a.txt", "b.txt"].map(|name| local.path().join(name));
    files.iter().for_each(|f| fs::write(f, "mine").unwrap());
    let mut app = TestAppContext::single();
    let (view, cx) = open(&host, &mut app);
    wait(&view, cx, "connection", |v| {
        v.status == ConnectionStatus::Connected
    });
    view.update(cx, |v, cx| {
        // A second drop joins the first. Dropping the same file twice sends it once.
        v.offer_dropped(vec![files[0].clone()], cx);
        v.offer_dropped(files.to_vec(), cx);
        assert_eq!(v.dropped, files);
        // The view still shows the connection that has just ended.
        v.connection.close();
        v.send_dropped(v.current_remote_dir.clone(), cx);
        assert!(matches!(v.transfers[0].status, TransferStatus::Failed(_)));
        assert!(v.transfers[0].resumable);
        v.reconnect(cx);
    });
    wait(&view, cx, "reconnection", |v| {
        v.status == ConnectionStatus::Connected
    });
    assert!(host.names().is_empty());
    view.update(cx, |v, cx| v.resume_transfer(0, cx));
    wait(&view, cx, "upload", |v| completed(v) == 1);
    assert_eq!(host.names(), ["a.txt", "b.txt"]);
}

#[test]
fn equal_names_from_two_folders_are_sent_one_after_the_other() {
    let host = Host::start(true);
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let files = [dirs[0].path().join("a.txt"), dirs[1].path().join("A.txt")];
    fs::write(&files[0], "first").unwrap();
    fs::write(&files[1], "second").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&host, &mut app);
    wait(&view, cx, "connection", |v| {
        v.status == ConnectionStatus::Connected
    });
    view.update(cx, |v, cx| {
        v.offer_dropped(files.to_vec(), cx);
        v.send_dropped(v.current_remote_dir.clone(), cx);
        assert_eq!(v.dropped, files[1..]);
    });
    wait(&view, cx, "upload", |v| completed(v) == 1);
    assert_eq!(host.names(), ["a.txt"]);
    assert_eq!(
        fs::read_to_string(host.files.path().join("a.txt")).unwrap(),
        "first"
    );
    view.read_with(cx, |v, _| assert_eq!(v.dropped, files[1..]));
}

#[test]
fn a_disconnect_ends_an_upload_that_was_accepted_but_not_reported() {
    let host = Host::start(true);
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("a.txt");
    fs::write(&source, "mine").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&host, &mut app);
    wait(&view, cx, "connection", |v| {
        v.status == ConnectionStatus::Connected
    });
    view.update(cx, |v, cx| {
        v.offer_dropped(vec![source], cx);
        v.send_dropped(v.current_remote_dir.clone(), cx);
        assert_eq!(v.transfers[0].status, TransferStatus::Running);
        v.on_event(FileTransferEvent {
            generation: 1,
            event: FileTransferClientEvent::Disconnected {
                reason: "lost".into(),
                code: None,
                retryable: true,
            },
        });
        assert!(matches!(v.transfers[0].status, TransferStatus::Failed(_)));
        assert!(v.transfers[0].resumable);
    });
}
