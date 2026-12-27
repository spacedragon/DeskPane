use super::*;
use crate::update::{Outcome, Prepare, Prepared};
use deskpane_protocol::{HostUpdate, HostUpdateStatus as Status, UpdateFailure as Failure};

async fn open(prepare: Prepare) -> Visit {
    let caps = Capabilities {
        control_state: true,
        host_update: Some(String::new()),
        ..Default::default()
    };
    let (visit, welcome) = Visit::configured(caps, false, false, Arc::default(), |runtime| {
        runtime.updater = Some(prepare);
    })
    .await;
    assert_eq!(
        welcome.capabilities.host_update.as_deref(),
        Some(crate::VERSION)
    );
    visit
}

async fn status(visit: &mut Visit) -> Status {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let message = read_message(&mut visit.stream).await.unwrap().unwrap();
            if let MessageBody::HostUpdateStatus(status) = message.body {
                return status;
            }
        }
    })
    .await
    .unwrap()
}

async fn probe(visit: &mut Visit) -> deskpane_protocol::Ping {
    let message = read_message(&mut visit.stream).await.unwrap().unwrap();
    let MessageBody::Ping(ping) = message.body else {
        panic!("expected liveness probe")
    };
    ping
}

fn echo(ping: deskpane_protocol::Ping) -> MessageBody {
    MessageBody::Pong(Pong {
        seq: ping.seq,
        sent_at_ms: ping.sent_at_ms,
    })
}

const CHECK: MessageBody = MessageBody::HostUpdate(HostUpdate::Check);
const INSTALL: MessageBody = MessageBody::HostUpdate(HostUpdate::Install);
const DENIED: Status = Status::Failed {
    reason: Failure::Control,
};

#[tokio::test]
async fn matching_welcome_waits_for_the_installer_commit() {
    let caps = Capabilities {
        control_state: true,
        host_update: Some(String::new()),
        host_update_commit: true,
        ..Default::default()
    };
    let (commit, pending) = tokio::sync::watch::channel(false);
    let (mut visit, welcome) = Visit::configured(caps, false, false, Arc::default(), |runtime| {
        runtime.update_committed = pending;
    })
    .await;
    assert!(welcome.capabilities.host_update_commit);
    assert_eq!(
        welcome.capabilities.host_update.as_deref(),
        Some(crate::VERSION)
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), status(&mut visit))
            .await
            .is_err()
    );
    visit.mode(true).await;
    visit.send(INSTALL).await;
    assert_eq!(status(&mut visit).await, DENIED);
    commit.send_replace(true);
    assert_eq!(
        status(&mut visit).await,
        Status::Committed {
            version: crate::VERSION.into()
        }
    );
}

#[tokio::test]
async fn a_reconnect_after_commit_receives_confirmation_immediately() {
    let caps = Capabilities {
        control_state: true,
        host_update: Some(String::new()),
        host_update_commit: true,
        ..Default::default()
    };
    let (mut visit, _) = Visit::open(caps, false, false).await;
    assert_eq!(
        status(&mut visit).await,
        Status::Committed {
            version: crate::VERSION.into()
        }
    );
}

#[tokio::test]
async fn legacy_and_view_only_cannot_start_an_update() {
    let (mut old, welcome) = Visit::open(Capabilities::default(), false, false).await;
    assert_eq!(welcome.capabilities.host_update, None);
    old.send(INSTALL).await;
    old.control().await;

    let mut visit = open(|_, _| panic!("unauthorized")).await;
    visit.send(INSTALL).await;
    assert_eq!(status(&mut visit).await, DENIED);
    visit.mode(false).await;
    visit.send(CHECK).await;
    assert_eq!(status(&mut visit).await, DENIED);
    visit.mode(true).await;
    visit.control().await;
    visit.runtime.set_control_enabled(false).await.unwrap();
    visit.send(INSTALL).await;
    assert_eq!(status(&mut visit).await, DENIED);
}

#[tokio::test]
async fn a_temporary_session_cannot_update_the_host() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static REACHED: AtomicBool = AtomicBool::new(false);
    let caps = Capabilities {
        control_state: true,
        host_update: Some(String::new()),
        host_update_commit: true,
        ..Default::default()
    };
    let (mut visit, welcome) = Visit::configured(caps, false, false, Arc::default(), |runtime| {
        runtime.updater = Some(|_, _| {
            REACHED.store(true, Ordering::SeqCst);
            panic!("temporary")
        });
        let state = runtime.state.get_mut();
        state.temporary = std::mem::take(&mut state.paired_clients);
    })
    .await;
    visit.mode(true).await;
    assert!(visit.control().await.0, "it does control the desktop");
    visit.send(CHECK).await;
    visit.send(INSTALL).await;
    visit.control().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!REACHED.load(Ordering::SeqCst));
    assert_eq!(welcome.capabilities.host_update, None);
    assert!(!welcome.capabilities.host_update_commit);
}

#[tokio::test]
async fn update_is_exclusive_and_losing_control_aborts_preparation() {
    let mut visit = open(|progress, _| {
        Box::pin(async move {
            progress.send_replace(Status::Verifying {
                version: "2.0.0".into(),
            });
            std::future::pending().await
        })
    })
    .await;
    visit.mode(true).await;
    visit.send(INSTALL).await;
    assert_eq!(status(&mut visit).await, Status::Checking);
    assert!(matches!(status(&mut visit).await, Status::Verifying { .. }));
    visit.send(INSTALL).await;
    assert_eq!(
        status(&mut visit).await,
        Status::Failed {
            reason: Failure::Busy
        }
    );
    visit.mode(false).await;
    assert_eq!(status(&mut visit).await, DENIED);
}

#[tokio::test]
async fn saved_revocation_wins_before_commit() {
    static GO: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static COMMITTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let mut visit = open(|_, _| {
        Box::pin(async move {
            GO.notified().await;
            Ok(Outcome::Ready(Prepared {
                version: "2.0.0".into(),
                install: Box::new(|| {
                    COMMITTED.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }),
            }))
        })
    })
    .await;
    visit.mode(true).await;
    visit.send(INSTALL).await;
    assert_eq!(status(&mut visit).await, Status::Checking);
    let mut state = visit.runtime.store.load_state().unwrap();
    state.paired_clients.clear();
    visit.runtime.store.save_state(&state).unwrap();
    GO.notify_one();
    assert_eq!(status(&mut visit).await, DENIED);
    assert!(!COMMITTED.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn check_and_simulated_rollback_keep_credentials_and_settings() {
    let mut visit = open(|_, action| {
        Box::pin(async move {
            let version = "1.2.3-rc.2".to_string();
            Ok(match action {
                HostUpdate::Check => Outcome::Available(version),
                HostUpdate::Install => Outcome::Ready(Prepared {
                    version,
                    install: Box::new(|| Err(Failure::RolledBack)),
                }),
            })
        })
    })
    .await;
    let file = visit._dir.path().join("host_state.json");
    let before = std::fs::read(&file).unwrap();
    visit.mode(true).await;
    visit.send(CHECK).await;
    assert_eq!(status(&mut visit).await, Status::Checking);
    assert_eq!(
        status(&mut visit).await,
        Status::Available {
            version: "1.2.3-rc.2".into()
        }
    );
    visit.send(INSTALL).await;
    assert_eq!(status(&mut visit).await, Status::Checking);
    assert_eq!(
        status(&mut visit).await,
        Status::Restarting {
            version: "1.2.3-rc.2".into()
        }
    );
    let ping = probe(&mut visit).await;
    visit.send(echo(ping)).await;
    assert_eq!(
        status(&mut visit).await,
        Status::Failed {
            reason: Failure::RolledBack
        }
    );
    assert!(visit.control().await.0);
    assert_eq!(std::fs::read(file).unwrap(), before);
}

#[test]
fn request_has_no_place_for_a_source_or_command() {
    for key in ["url", "path", "command", "version", "package"] {
        let payload = serde_json::json!({"install": {key: "test"}});
        let frame = serde_json::json!({"version": 1, "type": "host_update", "payload": payload});
        assert!(serde_json::from_value::<WireMessage>(frame).is_err());
    }
}

#[tokio::test]
async fn unpaired_hello_never_reaches_the_update_backend() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = pairing_runtime(HostStore::new(dir.path()).unwrap());
    runtime.updater = Some(|_, _| panic!("unpaired"));
    let (mut stream, server) = tokio::io::duplex(4096);
    tokio::spawn(handle_connection(server, Arc::new(runtime)));
    let hello = Hello {
        client_id: "unknown".into(),
        client_name: "Visitor".into(),
        auth_token: "unknown".into(),
        capabilities: Capabilities {
            control_state: true,
            host_update: Some(String::new()),
            ..Default::default()
        },
        session: None,
    };
    write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello)))
        .await
        .unwrap();
    write_message(&mut stream, &WireMessage::v1(INSTALL))
        .await
        .unwrap();
    assert!(matches!(
        read_message(&mut stream).await.unwrap().unwrap().body,
        MessageBody::Error(ErrorMessage {
            code: ErrorCode::Unauthorized,
            ..
        })
    ));
}

#[tokio::test]
async fn disconnect_cancels_the_download() {
    static DROPPED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    struct Download;
    impl Drop for Download {
        fn drop(&mut self) {
            DROPPED.notify_one();
        }
    }
    let mut visit = open(|progress, _| {
        Box::pin(async move {
            let _download = Download;
            progress.send_replace(Status::Downloading {
                version: "2.0.0".into(),
                percent: Some(20),
            });
            std::future::pending().await
        })
    })
    .await;
    visit.mode(true).await;
    visit.send(INSTALL).await;
    assert_eq!(status(&mut visit).await, Status::Checking);
    assert!(matches!(
        status(&mut visit).await,
        Status::Downloading { .. }
    ));
    drop(visit.stream);
    tokio::time::timeout(Duration::from_secs(3), DROPPED.notified())
        .await
        .unwrap();
}

// Hold the Host inside its Restarting write. The test pipe holds 64 KiB,
// so even a successful write cannot prove that the peer is still sending.
#[tokio::test]
async fn cancellation_during_restart_notice_prevents_handoff() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    static INSTALLS: AtomicUsize = AtomicUsize::new(0);
    static DROPPED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    struct Staged;
    impl Drop for Staged {
        fn drop(&mut self) {
            DROPPED.notify_one();
        }
    }

    for fault in ["pause", "disconnect", "revoke"] {
        let mut visit = open(|_, _| {
            Box::pin(async {
                let staged = Staged;
                Ok(Outcome::Ready(Prepared {
                    version: "2".repeat(96 * 1024),
                    install: Box::new(move || {
                        INSTALLS.fetch_add(1, Ordering::SeqCst);
                        drop(staged);
                        Ok(())
                    }),
                }))
            })
        })
        .await;
        visit.mode(true).await;
        visit.control().await;
        visit.send(INSTALL).await;
        assert_eq!(status(&mut visit).await, Status::Checking);
        let len = visit.stream.read_u32().await.unwrap() as usize;
        assert!(len > 64 * 1024);
        match fault {
            "pause" => {
                visit
                    .send(MessageBody::Ping(deskpane_protocol::Ping {
                        seq: 7,
                        sent_at_ms: 0,
                    }))
                    .await;
                visit.mode(false).await;
                visit.mode(true).await;
            }
            "disconnect" => visit.stream.shutdown().await.unwrap(),
            _ => visit.runtime.set_control_enabled(false).await.unwrap(),
        }
        let mut notice = vec![0; len];
        visit.stream.read_exact(&mut notice).await.unwrap();
        assert!(matches!(
            serde_json::from_slice::<WireMessage>(&notice).unwrap().body,
            MessageBody::HostUpdateStatus(Status::Restarting { .. })
        ));
        tokio::time::timeout(Duration::from_secs(3), DROPPED.notified())
            .await
            .unwrap();
        assert_eq!(INSTALLS.load(Ordering::SeqCst), 0, "{fault}");
        if fault != "disconnect" {
            assert_eq!(status(&mut visit).await, DENIED);
        }
    }
}

#[tokio::test]
async fn queued_cancellation_after_pong_beats_handoff() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    static INSTALLS: AtomicUsize = AtomicUsize::new(0);

    for fault in ["pause", "fragmented", "eof", "unpair"] {
        let mut visit = open(|_, _| {
            Box::pin(async {
                Ok(Outcome::Ready(Prepared {
                    version: "2.0.0".into(),
                    install: Box::new(|| {
                        INSTALLS.fetch_add(1, Ordering::SeqCst);
                        Err(Failure::RolledBack)
                    }),
                }))
            })
        })
        .await;
        visit.mode(true).await;
        visit.send(INSTALL).await;
        assert_eq!(status(&mut visit).await, Status::Checking);
        assert!(matches!(
            status(&mut visit).await,
            Status::Restarting { .. }
        ));
        let ping = probe(&mut visit).await;
        let mut stale = ping.clone();
        stale.seq ^= 1;
        visit.send(echo(stale)).await;
        assert!(visit.control().await.0);
        visit.send(INSTALL).await;
        assert_eq!(
            status(&mut visit).await,
            Status::Failed {
                reason: Failure::Busy
            }
        );

        // One write queues both frames on the current-thread runtime.
        let frame =
            |body| deskpane_protocol::framing::encode_frame(&WireMessage::v1(body)).unwrap();
        let mut queued = frame(echo(ping));
        if matches!(fault, "pause" | "fragmented") {
            queued.extend(frame(MessageBody::ControlState(ControlState {
                active: false,
                reason: "paused".into(),
                text_control_epoch: None,
            })));
        } else if fault == "unpair" {
            let mut state = visit.runtime.store.load_state().unwrap();
            state.paired_clients.clear();
            visit.runtime.store.save_state(&state).unwrap();
        }
        if fault == "fragmented" {
            let last = queued.pop().unwrap();
            visit.stream.write_all(&queued).await.unwrap();
            tokio::task::yield_now().await;
            visit.stream.write_all(&[last]).await.unwrap();
        } else {
            visit.stream.write_all(&queued).await.unwrap();
        }
        if fault == "eof" {
            visit.stream.shutdown().await.unwrap();
            assert!(read_message(&mut visit.stream).await.unwrap().is_none());
        } else {
            assert_eq!(status(&mut visit).await, DENIED);
        }
        assert_eq!(INSTALLS.load(Ordering::SeqCst), 0, "{fault}");
    }
}

#[tokio::test]
async fn disconnect_after_handoff_keeps_exactly_one_installer() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static INSTALLS: AtomicUsize = AtomicUsize::new(0);
    static STARTED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static FINISHED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static RELEASE: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>> =
        std::sync::Mutex::new(None);
    let (release, wait) = std::sync::mpsc::channel();
    *RELEASE.lock().unwrap() = Some(wait);

    let mut visit = open(|_, _| {
        Box::pin(async {
            Ok(Outcome::Ready(Prepared {
                version: "2.0.0".into(),
                install: Box::new(|| {
                    INSTALLS.fetch_add(1, Ordering::SeqCst);
                    STARTED.notify_one();
                    RELEASE
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap();
                    FINISHED.notify_one();
                    Ok(())
                }),
            }))
        })
    })
    .await;
    visit.mode(true).await;
    visit.send(INSTALL).await;
    assert_eq!(status(&mut visit).await, Status::Checking);
    assert!(matches!(
        status(&mut visit).await,
        Status::Restarting { .. }
    ));
    let ping = probe(&mut visit).await;
    visit.send(echo(ping.clone())).await;
    tokio::time::timeout(Duration::from_secs(3), STARTED.notified())
        .await
        .unwrap();
    visit.send(echo(ping)).await;
    visit.send(INSTALL).await;
    assert_eq!(
        status(&mut visit).await,
        Status::Failed {
            reason: Failure::Busy
        }
    );
    drop(visit.stream);
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), FINISHED.notified())
        .await
        .unwrap();
    assert_eq!(INSTALLS.load(Ordering::SeqCst), 1);
}

#[test]
fn pause_while_waiting_for_installer_thread_cancels_without_announcing_restart() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static STAGED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static INSTALLS: AtomicUsize = AtomicUsize::new(0);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let mut visit = open(|_, _| {
                Box::pin(async {
                    STAGED.notify_one();
                    Ok(Outcome::Ready(Prepared {
                        version: "2.0.0".into(),
                        install: Box::new(|| {
                            INSTALLS.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        }),
                    }))
                })
            })
            .await;
            visit.mode(true).await;
            visit.control().await;
            let (release, wait) = std::sync::mpsc::channel();
            let busy = tokio::task::spawn_blocking(move || {
                wait.recv_timeout(Duration::from_secs(5)).unwrap()
            });
            visit.send(INSTALL).await;
            assert_eq!(status(&mut visit).await, Status::Checking);
            tokio::time::timeout(Duration::from_secs(3), STAGED.notified())
                .await
                .unwrap();
            visit.mode(false).await;
            assert_eq!(status(&mut visit).await, DENIED);
            release.send(()).unwrap();
            busy.await.unwrap();
            // Wait for the queue behind the reservation.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert_eq!(INSTALLS.load(Ordering::SeqCst), 0);
        });
}
