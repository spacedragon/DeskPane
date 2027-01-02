//! One blurred still of the desktop for the device page of a paired client.
//!
//! The client asks for it when it sees this Host come online, without opening
//! the desktop. It takes no control slot, starts no stream, injects nothing and
//! wakes no display. A paired device may open the desktop anyway, so the
//! pairing and the remote access switch are all it needs. The picture is
//! blurred during the capture. A sharp one never gets here.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use deskpane_i18n::session_diagnostic;
use deskpane_protocol::{
    DesktopSnapshot, ErrorCode, ErrorMessage, Hello, MessageBody, SessionRequest, WireMessage,
    write_message,
};
use tokio::io::AsyncWrite;

use crate::session::{HostRuntime, paired, resolve_selected_display_id};

/// Between two captures for one device. Clients wait longer than this.
const PAUSE: Duration = Duration::from_secs(10);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

type Refusal = (ErrorCode, &'static str);
const UNAVAILABLE: Refusal = (ErrorCode::SnapshotUnavailable, "no desktop preview right now");

pub(crate) struct Snapshots {
    /// One capture at a time. A capture that hangs keeps the permit.
    slot: Arc<tokio::sync::Semaphore>,
    tried: Mutex<HashMap<String, Instant>>,
}

impl Default for Snapshots {
    fn default() -> Self {
        Self { slot: Arc::new(tokio::sync::Semaphore::new(1)), tried: Mutex::default() }
    }
}

impl Snapshots {
    fn admit(&self, client_id: &str, now: Instant) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let mut tried = self.tried.lock().unwrap();
        tried.retain(|_, at| now.saturating_duration_since(*at) < PAUSE);
        if tried.contains_key(client_id) {
            return None;
        }
        let permit = self.slot.clone().try_acquire_owned().ok()?;
        tried.insert(client_id.to_owned(), now);
        Some(permit)
    }
}

pub(crate) async fn serve<S: AsyncWrite + Unpin>(
    stream: &mut S,
    runtime: &HostRuntime,
    hello: &Hello,
) {
    let result = if hello.session == Some(SessionRequest::CheckSnapshot) {
        permit(runtime, hello).await.map(|_| MessageBody::SnapshotAllowed)
    } else {
        take(runtime, hello).await.map(|mut snapshot| {
            if !hello.capabilities.desktop_preview_image {
                snapshot.image = None;
            }
            MessageBody::DesktopSnapshot(snapshot)
        })
    };
    let body = match result {
        Ok(body) => body,
        Err((code, message)) => MessageBody::Error(ErrorMessage {
            code,
            message: session_diagnostic(message, hello.capabilities.diagnostic_ids).into(),
            fatal: true,
        }),
    };
    let snapshot = matches!(body, MessageBody::DesktopSnapshot(_));
    let sent =
        tokio::time::timeout(WRITE_TIMEOUT, write_message(stream, &WireMessage::v1(body))).await;
    if snapshot && matches!(sent, Ok(Ok(_))) {
        tracing::info!("sent a blurred desktop preview");
    }
}

// The receiver can retry before this thread exits. Keep exclusive access
// throughout capture, even if the receiver times out, but not during delivery.
fn capture_then_notify<T>(
    slot: tokio::sync::OwnedSemaphorePermit,
    capture: impl FnOnce() -> T,
    notify: impl FnOnce(T),
) {
    let result = capture();
    drop(slot);
    notify(result);
}

async fn take(runtime: &HostRuntime, hello: &Hello) -> Result<DesktopSnapshot, Refusal> {
    let preferred = permit(runtime, hello).await?;
    if !runtime.desktop.preview_supported() {
        return Err((ErrorCode::Unsupported, "desktop previews are not supported"));
    }
    let slot = runtime.snapshots.admit(&hello.client_id, Instant::now()).ok_or(UNAVAILABLE)?;
    let desktop = runtime.desktop.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Not from the pool: the capture binds its thread to the input desktop.
    let display = preferred.clone();
    std::thread::Builder::new()
        .spawn(move || {
            capture_then_notify(
                slot,
                || {
                    desktop.list_displays().and_then(|displays| {
                        let id = resolve_selected_display_id(&displays, display.as_deref())
                            .ok_or("there is no display")?;
                        desktop.preview_snapshot(&id)
                    })
                },
                |result| {
                    let _ = tx.send(result);
                },
            );
        })
        .map_err(|_| UNAVAILABLE)?;
    let preview = match tokio::time::timeout(CAPTURE_TIMEOUT, rx).await {
        Ok(Ok(Ok(preview))) => preview,
        Ok(Ok(Err(reason))) => {
            let unavailable =
                if reason == "there is no display" { "no display" } else { "capture unavailable" };
            tracing::info!(unavailable, "no desktop preview");
            return Err(UNAVAILABLE);
        }
        _ => return Err(UNAVAILABLE),
    };
    // The pairing may have ended during the capture.
    if permit(runtime, hello).await? != preferred {
        return Err(UNAVAILABLE);
    }
    #[cfg(windows)]
    if !runtime.desktop.simulated() && !deskpane_media_win::preview::unlocked() {
        return Err(UNAVAILABLE);
    }
    Ok(preview)
}

/// Returns the display that a session would show first. Other processes change
/// the policy too, so this reads what is saved and refuses if it cannot.
async fn permit(runtime: &HostRuntime, hello: &Hello) -> Result<Option<String>, Refusal> {
    if let Err(e) = runtime.refresh_state().await {
        tracing::warn!("cannot read the saved pairings: {e}");
        return Err((ErrorCode::Unauthorized, "deskpane:pairing_verification_failed"));
    }
    let mut st = runtime.state.lock().await;
    if runtime.checking_pairing(&hello.client_id) {
        // Hide a cached image as well. Capture unavailability alone would
        // allow the client to keep it through this unverified interval.
        return Err((ErrorCode::Unauthorized, "deskpane:pairing_verification_failed"));
    }
    if st.temporary.iter().any(|device| device.client_id == hello.client_id)
        || !paired(&mut st, hello)
            .is_some_and(|device| device.kind == deskpane_protocol::code::Kind::App)
    {
        return Err((ErrorCode::Unauthorized, "deskpane:invalid_token"));
    }
    let closed = runtime.panel_closed.as_ref().is_some_and(|closed| *closed.borrow());
    if closed || !st.control_enabled {
        return Err((ErrorCode::ControlDisabled, "host_paused"));
    }
    Ok(st.selected_display_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{HostState, HostStore, PairedClient},
        desktop::mock::{MockDesktopBackend, PreviewSource},
        session::handle_connection,
    };
    use deskpane_protocol::{Capabilities, FrostedPreview, SessionRequest, read_message};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    struct Host {
        runtime: Arc<HostRuntime>,
        desktop: Arc<MockDesktopBackend>,
        dir: tempfile::TempDir,
    }

    fn field() -> FrostedPreview {
        FrostedPreview::from_bgra(128, 80, 512, &[90; 128 * 80 * 4]).unwrap()
    }

    impl Host {
        fn new(source: Option<PreviewSource>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = HostStore::new(dir.path()).unwrap();
            let mut state = store.load_state().unwrap();
            let paired: PairedClient = serde_json::from_value(serde_json::json!({
                "client_id": "visitor", "client_name": "Visitor", "auth_token": "token",
                "clipboard_enabled": false, "paired_at_unix": 1
            }))
            .unwrap();
            state.paired_clients.push(paired);
            store.save_state(&state).unwrap();
            let desktop = Arc::new(MockDesktopBackend::default());
            *desktop.preview.lock().unwrap() = source;
            let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), None));
            Self { runtime, desktop, dir }
        }

        async fn request(&self, client: &str, token: &str, request: SessionRequest) -> MessageBody {
            let (mut stream, server) = tokio::io::duplex(64 * 1024);
            let host = tokio::spawn(handle_connection(server, self.runtime.clone()));
            let hello = Hello {
                client_id: client.into(),
                client_name: "Visitor".into(),
                auth_token: token.into(),
                capabilities: Capabilities { diagnostic_ids: true, ..Default::default() },
                session: Some(request),
            };
            write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello))).await.unwrap();
            let answer = read_message(&mut stream).await.unwrap().unwrap().body;
            // The Host ends the connection by itself, and nobody was a visitor.
            host.await.unwrap();
            assert!(self.runtime.active_session_client_id.lock().await.is_none());
            assert!(self.desktop.recorded_inputs().is_empty() && self.desktop.wakes() == 0);
            answer
        }

        async fn ask(&self, client: &str, token: &str) -> Result<FrostedPreview, ErrorCode> {
            match self.request(client, token, SessionRequest::Snapshot).await {
                MessageBody::DesktopSnapshot(answer) => Ok(answer.preview),
                MessageBody::Error(e) => Err(e.code),
                other => panic!("neither a preview nor a refusal: {other:?}"),
            }
        }

        fn retry_now(&self) {
            self.runtime.snapshots.tried.lock().unwrap().clear();
        }
    }

    #[tokio::test]
    async fn verification_is_retryable_but_revocation_is_final() {
        let host = Host::new(Some(Box::new(|| Ok(field()))));
        let key = crate::short_id::key("visitor");
        host.runtime.codes().checking.insert(key);
        for request in [SessionRequest::Snapshot, SessionRequest::CheckSnapshot] {
            let reply = host.request("visitor", "token", request).await;
            assert!(matches!(reply, MessageBody::Error(e)
                if e.code == ErrorCode::Unauthorized && e.message == "deskpane:pairing_verification_failed"));
        }
        assert!(host.runtime.snapshots.tried.lock().unwrap().is_empty());
        host.runtime.codes().checking.remove(&key);
        // A successful disk check republishes the unchanged saved credential.
        host.runtime.refresh_state().await.unwrap();
        assert!(matches!(
            host.request("visitor", "token", SessionRequest::CheckSnapshot).await,
            MessageBody::SnapshotAllowed
        ));
        assert_eq!(host.ask("visitor", "token").await, Ok(field()));
        host.runtime.revoke_client("visitor").await.unwrap();
        let reply = host.request("visitor", "token", SessionRequest::CheckSnapshot).await;
        assert!(matches!(reply, MessageBody::Error(e)
            if e.code == ErrorCode::Unauthorized && e.message == "deskpane:invalid_token"));
    }

    #[test]
    fn both_success_and_failure_release_the_capture_slot_before_delivery() {
        let snapshots = super::Snapshots::default();
        let now = std::time::Instant::now();
        for (i, result) in [Ok(field()), Err("locked")].into_iter().enumerate() {
            let now = now + super::PAUSE * (2 * i as u32);
            let slot = snapshots.admit("client", now).unwrap();
            super::capture_then_notify(
                slot,
                || {
                    assert!(snapshots.admit("other", now).is_none());
                    result
                },
                |answer| {
                    assert_eq!(answer, result);
                    assert!(snapshots.admit("client", now).is_none());
                    assert!(snapshots.admit("client", now + super::PAUSE).is_some());
                },
            );
        }
    }

    #[tokio::test]
    async fn only_a_paired_device_gets_a_preview_and_not_in_a_loop() {
        let taken = Arc::new(AtomicUsize::new(0));
        let count = taken.clone();
        let host = Host::new(Some(Box::new(move || {
            count.fetch_add(1, SeqCst);
            Ok(field())
        })));
        for (client, token) in [("visitor", "wrong"), ("visitor", ""), ("stranger", "token")] {
            assert_eq!(host.ask(client, token).await, Err(ErrorCode::Unauthorized));
        }
        assert_eq!(taken.load(SeqCst), 0, "not even looked at");
        assert_eq!(host.ask("visitor", "token").await, Ok(field()));
        for _ in 0..3 {
            assert_eq!(host.ask("visitor", "token").await, Err(ErrorCode::SnapshotUnavailable));
        }
        assert_eq!(taken.load(SeqCst), 1);
        host.retry_now();
        assert_eq!(host.ask("visitor", "token").await, Ok(field()));

        host.retry_now();
        host.runtime.revoke_client("visitor").await.unwrap();
        assert_eq!(host.ask("visitor", "token").await, Err(ErrorCode::Unauthorized));
        assert_eq!(taken.load(SeqCst), 2);
    }

    #[tokio::test]
    async fn an_open_desktop_is_no_obstacle_but_the_remote_access_switch_is() {
        let host = Host::new(Some(Box::new(|| Ok(field()))));
        *host.runtime.active_session_client_id.lock().await = Some("somebody".into());
        let (mut stream, server) = tokio::io::duplex(64 * 1024);
        let hello = Hello {
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            capabilities: Capabilities::default(),
            session: Some(SessionRequest::Snapshot),
        };
        write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello))).await.unwrap();
        handle_connection(server, host.runtime.clone()).await;
        let answer = read_message(&mut stream).await.unwrap().unwrap().body;
        assert!(matches!(answer, MessageBody::DesktopSnapshot(_)), "{answer:?}");
        assert_eq!(host.runtime.active_session_client_id.lock().await.as_deref(), Some("somebody"));
        *host.runtime.active_session_client_id.lock().await = None;

        host.retry_now();
        host.runtime.set_control_enabled(false).await.unwrap();
        assert_eq!(host.ask("visitor", "token").await, Err(ErrorCode::ControlDisabled));
    }

    #[tokio::test]
    async fn a_locked_screen_is_tried_again_later_and_other_systems_are_not() {
        let host = Host::new(Some(Box::new(|| Err("locked".into()))));
        assert_eq!(host.ask("visitor", "token").await, Err(ErrorCode::SnapshotUnavailable));
        *host.desktop.preview.lock().unwrap() = Some(Box::new(|| Ok(field())));
        host.retry_now();
        assert_eq!(host.ask("visitor", "token").await, Ok(field()));
        let host = Host::new(None);
        assert_eq!(host.ask("visitor", "token").await, Err(ErrorCode::Unsupported));
        assert_eq!(host.ask("visitor", "wrong").await, Err(ErrorCode::Unauthorized));
    }

    /// How Hosts from before this feature answer, which clients rely on.
    #[tokio::test]
    async fn a_host_that_does_not_know_the_request_starts_nothing() {
        use tokio::io::AsyncWriteExt as _;
        let host = Host::new(Some(Box::new(|| Ok(field()))));
        let hello = Hello {
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            capabilities: Capabilities::default(),
            session: Some(SessionRequest::Snapshot),
        };
        let json = serde_json::to_string(&WireMessage::v1(MessageBody::Hello(hello))).unwrap();
        let json = json.replace(r#"{"kind":"snapshot"}"#, r#"{"kind":"unknown"}"#);
        assert!(json.contains("unknown"));
        let (mut stream, server) = tokio::io::duplex(64 * 1024);
        stream.write_u32(json.len() as u32).await.unwrap();
        stream.write_all(json.as_bytes()).await.unwrap();
        handle_connection(server, host.runtime.clone()).await;
        let answer = read_message(&mut stream).await.unwrap().unwrap().body;
        assert!(matches!(answer, MessageBody::Error(e) if e.code == ErrorCode::InvalidMessage));
        assert!(host.runtime.active_session_client_id.lock().await.is_none());
    }

    #[tokio::test]
    async fn a_pairing_that_ends_during_the_capture_holds_the_preview_back() {
        type Change = fn(&std::path::Path);
        fn edit(dir: &std::path::Path, change: impl Fn(&mut HostState)) {
            // As another process would do it.
            let store = HostStore::new(dir).unwrap();
            let mut state = store.load_state().unwrap();
            change(&mut state);
            store.save_state(&state).unwrap();
        }
        let changes: [(Change, ErrorCode); 3] = [
            (|dir| edit(dir, |s| s.paired_clients.clear()), ErrorCode::Unauthorized),
            (|dir| edit(dir, |s| s.control_enabled = false), ErrorCode::ControlDisabled),
            (
                |dir| std::fs::write(dir.join("host_state.json"), "{").unwrap(),
                ErrorCode::Unauthorized,
            ),
        ];
        for (change, code) in changes {
            let host = Host::new(None);
            let dir = host.dir.path().to_owned();
            *host.desktop.preview.lock().unwrap() = Some(Box::new(move || {
                change(&dir);
                Ok(field())
            }));
            assert_eq!(host.ask("visitor", "token").await, Err(code));
        }
    }

    #[test]
    fn a_capture_that_hangs_blocks_the_next_one() {
        let (snapshots, now) = (Snapshots::default(), Instant::now());
        let hangs = snapshots.admit("a", now).unwrap();
        assert!(snapshots.admit("b", now + PAUSE * 9).is_none());
        drop(hangs);
        assert!(snapshots.admit("b", now + PAUSE * 9).is_some());
        assert!(snapshots.admit("b", now + PAUSE * 9).is_none());
    }

    #[tokio::test]
    async fn desktop_preview_image_is_sent_only_when_client_requests_it() {
        let host = Host::new(None);
        *host.desktop.preview_snapshot.lock().unwrap() = Some(Box::new(|| {
            let bgra = vec![120u8; 256 * 160 * 4];
            Ok(crate::preview::desktop_snapshot_from_bgra(256, 160, 256 * 4, &bgra).unwrap())
        }));

        // Legacy client (desktop_preview_image = false) receives only the 16x10 field.
        let legacy_reply = host.request("visitor", "token", SessionRequest::Snapshot).await;
        match legacy_reply {
            MessageBody::DesktopSnapshot(snap) => {
                assert!(snap.image.is_none());
            }
            other => panic!("expected DesktopSnapshot, got {other:?}"),
        }

        // Current client (desktop_preview_image = true) receives both field and PNG image.
        host.retry_now();
        let (mut stream, server) = tokio::io::duplex(128 * 1024);
        let task = tokio::spawn(handle_connection(server, host.runtime.clone()));
        let hello = Hello {
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            capabilities: Capabilities {
                diagnostic_ids: true,
                desktop_preview_image: true,
                ..Default::default()
            },
            session: Some(SessionRequest::Snapshot),
        };
        write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello)))
            .await
            .unwrap();
        let answer = read_message(&mut stream).await.unwrap().unwrap().body;
        task.await.unwrap();
        match answer {
            MessageBody::DesktopSnapshot(snap) => {
                let img = snap.image.expect("expected lightly-frosted PNG preview");
                assert_eq!((img.width, img.height), (256, 160));
            }
            other => panic!("expected DesktopSnapshot, got {other:?}"),
        }
    }
}
