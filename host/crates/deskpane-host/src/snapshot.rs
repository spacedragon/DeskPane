//! One still picture of the desktop for the device page of a paired client.
//!
//! It is taken when the client sees this Host come online, without opening the
//! desktop. It never takes the control slot, starts no stream, injects nothing
//! and wakes no display. It shows no more than opening the desktop would, so a
//! Host that is paused, or already visited by somebody, refuses.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use deskpane_i18n::session_diagnostic;
use deskpane_protocol::{
    write_message, DesktopSnapshot, ErrorCode, ErrorMessage, Hello, MessageBody, WireMessage,
    MAX_SNAPSHOT_BYTES,
};
use image::{codecs::jpeg::JpegEncoder, RgbImage};
use tokio::io::AsyncWrite;

use crate::session::{paired, resolve_selected_display_id, HostRuntime};

/// A client asks once each time this Host comes online. Asking again and again
/// must not become a way to watch without a visible session.
const INTERVAL: Duration = Duration::from_secs(10);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest side, as clients keep it.
const MAX_SIDE: u32 = 960;

type Refusal = (ErrorCode, &'static str);

/// When each device was last served.
#[derive(Default)]
pub(crate) struct Limiter(Mutex<HashMap<String, Instant>>);

impl Limiter {
    fn admit(&self, client_id: &str, now: Instant) -> bool {
        let mut served = self.0.lock().unwrap();
        served.retain(|_, at| now.saturating_duration_since(*at) < INTERVAL);
        if served.contains_key(client_id) {
            return false;
        }
        served.insert(client_id.to_owned(), now);
        true
    }
}

pub(crate) async fn handle<S: AsyncWrite + Unpin>(
    stream: &mut S,
    runtime: &HostRuntime,
    hello: &Hello,
) {
    let body = match take(runtime, hello).await {
        Ok(jpeg) => {
            tracing::info!(client_id = %hello.client_id, "sent a desktop snapshot");
            MessageBody::DesktopSnapshot(DesktopSnapshot::new(&jpeg))
        }
        Err((code, message)) => MessageBody::Error(ErrorMessage {
            code,
            message: session_diagnostic(message, hello.capabilities.diagnostic_ids).into(),
            fatal: true,
        }),
    };
    let _ = tokio::time::timeout(WRITE_TIMEOUT, write_message(stream, &WireMessage::v1(body))).await;
}

async fn take(runtime: &HostRuntime, hello: &Hello) -> Result<Vec<u8>, Refusal> {
    if runtime.terminal_only || !runtime.desktop.still_supported() {
        return Err((ErrorCode::Unsupported, "desktop snapshots are not supported"));
    }
    let preferred = permit(runtime, hello).await?;
    let unavailable = (ErrorCode::SnapshotUnavailable, "no desktop picture right now");
    if !runtime.snapshots.admit(&hello.client_id, Instant::now()) {
        return Err(unavailable);
    }
    let desktop = runtime.desktop.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Not from the pool: the capture binds its thread to the input desktop.
    std::thread::spawn(move || {
        let _ = tx.send((|| {
            let displays = desktop.list_displays()?;
            let id = resolve_selected_display_id(&displays, preferred.as_deref())
                .ok_or("there is no display")?;
            encode(&desktop.still(&id, MAX_SIDE)?)
        })());
    });
    let jpeg = match tokio::time::timeout(CAPTURE_TIMEOUT, rx).await {
        Ok(Ok(Ok(jpeg))) => jpeg,
        Ok(Ok(Err(reason))) => {
            tracing::debug!("no desktop snapshot: {reason}");
            return Err(unavailable);
        }
        _ => return Err(unavailable),
    };
    // Permission may have been withdrawn during the capture.
    permit(runtime, hello).await?;
    Ok(jpeg)
}

/// Returns the display that a session would show first. Other processes change
/// the policy too, so this reads what is saved and refuses if it cannot.
async fn permit(runtime: &HostRuntime, hello: &Hello) -> Result<Option<String>, Refusal> {
    if runtime.active_session_client_id.lock().await.is_some() {
        return Err((ErrorCode::SessionBusy, "deskpane:control_busy"));
    }
    let mut st = runtime.state.lock().await;
    if let Err(e) = runtime.refresh_state(&mut st) {
        tracing::warn!("cannot read the saved pairings: {e}");
        return Err((ErrorCode::Unauthorized, "deskpane:pairing_verification_failed"));
    }
    if paired(&mut st, hello).is_none() {
        return Err((ErrorCode::Unauthorized, "deskpane:invalid_token"));
    }
    let closed = runtime.panel_closed.as_ref().is_some_and(|closed| *closed.borrow());
    if closed || !st.control_enabled {
        return Err((ErrorCode::ControlDisabled, "host_paused"));
    }
    Ok(st.selected_display_id.clone())
}

fn encode(picture: &RgbImage) -> Result<Vec<u8>, String> {
    for quality in [80, 65, 50, 35, 20] {
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, quality)
            .encode_image(picture)
            .map_err(|e| e.to_string())?;
        if bytes.len() <= MAX_SNAPSHOT_BYTES {
            return Ok(bytes);
        }
    }
    Err("the picture is too detailed".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{HostStore, PairedClient},
        desktop::mock::{MockDesktopBackend, StillSource},
        session::handle_connection,
    };
    use deskpane_protocol::{read_message, Capabilities, SessionRequest};
    use std::sync::Arc;

    struct Host {
        runtime: Arc<HostRuntime>,
        desktop: Arc<MockDesktopBackend>,
        _dir: tempfile::TempDir,
    }

    fn picture() -> RgbImage {
        RgbImage::from_fn(960, 540, |x, y| image::Rgb([x as u8, y as u8, 90]))
    }

    impl Host {
        fn new(still: Option<StillSource>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = HostStore::new(dir.path()).unwrap();
            let mut state = store.load_state().unwrap();
            state.paired_clients.push(PairedClient {
                client_id: "visitor".into(),
                client_name: "Visitor".into(),
                auth_token: "token".into(),
                clipboard_enabled: false,
                gamepad_enabled: false,
                gamepad_revision: 0,
                terminal_enabled: false,
                file_transfer_enabled: false,
                paired_at_unix: 1,
            });
            store.save_state(&state).unwrap();
            let desktop = Arc::new(MockDesktopBackend::default());
            *desktop.still.lock().unwrap() = still;
            let runtime = HostRuntime::new(store, state, desktop.clone(), false, None);
            Self {
                runtime: Arc::new(runtime),
                desktop,
                _dir: dir,
            }
        }

        async fn ask(&self, token: &str) -> MessageBody {
            let (mut stream, server) = tokio::io::duplex(256 * 1024);
            let host = tokio::spawn(handle_connection(server, self.runtime.clone()));
            let hello = Hello {
                client_id: "visitor".into(),
                client_name: "Visitor".into(),
                auth_token: token.into(),
                capabilities: Capabilities {
                    diagnostic_ids: true,
                    ..Default::default()
                },
                session: Some(SessionRequest::Snapshot),
            };
            write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello)))
                .await
                .unwrap();
            let answer = read_message(&mut stream).await.unwrap().unwrap().body;
            // The Host ends the connection by itself.
            host.await.unwrap();
            answer
        }

        async fn refused(&self, token: &str) -> ErrorCode {
            match self.ask(token).await {
                MessageBody::Error(e) => e.code,
                other => panic!("not refused: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn one_picture_without_a_session_and_not_again_at_once() {
        let host = Host::new(Some(Box::new(|| Ok(picture()))));
        let MessageBody::DesktopSnapshot(snapshot) = host.ask("token").await else {
            panic!("no picture");
        };
        let decoded = image::load_from_memory(&snapshot.decode().unwrap()).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (960, 540));
        assert!(host.runtime.active_session_client_id.lock().await.is_none());
        assert!(host.runtime.desktop_session.lock().unwrap().is_none());
        assert!(host.desktop.recorded_inputs().is_empty());
        assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable);
    }

    #[tokio::test]
    async fn refuses_whatever_opening_the_desktop_would_refuse() {
        let host = Host::new(Some(Box::new(|| Ok(picture()))));
        assert_eq!(host.refused("other").await, ErrorCode::Unauthorized);
        *host.runtime.active_session_client_id.lock().await = Some("somebody".into());
        assert_eq!(host.refused("token").await, ErrorCode::SessionBusy);
        *host.runtime.active_session_client_id.lock().await = None;
        host.runtime.set_control_enabled(false).await.unwrap();
        assert_eq!(host.refused("token").await, ErrorCode::ControlDisabled);
        host.runtime.set_control_enabled(true).await.unwrap();
        // None of these counted as a picture.
        assert!(matches!(host.ask("token").await, MessageBody::DesktopSnapshot(_)));
        host.runtime.revoke_client("visitor").await.unwrap();
        assert_eq!(host.refused("token").await, ErrorCode::Unauthorized);
    }

    #[tokio::test]
    async fn a_locked_or_unsupported_desktop_sends_no_picture() {
        let locked = Host::new(Some(Box::new(|| Err("locked".into()))));
        assert_eq!(locked.refused("token").await, ErrorCode::SnapshotUnavailable);
        let unsupported = Host::new(None);
        assert_eq!(unsupported.refused("token").await, ErrorCode::Unsupported);
    }

    #[tokio::test]
    async fn a_policy_changed_elsewhere_during_the_capture_holds_the_picture_back() {
        type Change = fn(&HostStore);
        let changes: [(Change, &str); 3] = [
            (
                |store| {
                    let revoke = |st: &mut crate::config::HostState| {
                        st.paired_clients.clear();
                        Some(())
                    };
                    store.update_state(revoke).unwrap();
                },
                "deskpane:invalid_token",
            ),
            (
                |store| {
                    let pause = |st: &mut crate::config::HostState| {
                        st.control_enabled = false;
                        Some(())
                    };
                    store.update_state(pause).unwrap();
                },
                "host_paused",
            ),
            (
                |store| std::fs::write(store.dir().join("host_state.json"), b"{").unwrap(),
                "deskpane:pairing_verification_failed",
            ),
        ];
        for (change, expected) in changes {
            let host = Host::new(None);
            // Another process: this Host is not told about the change.
            let store = HostStore::new(host.runtime.store.dir()).unwrap();
            let source: StillSource = Box::new(move || {
                change(&store);
                Ok(picture())
            });
            *host.desktop.still.lock().unwrap() = Some(source);
            match host.ask("token").await {
                MessageBody::Error(e) => assert_eq!(e.message, expected),
                other => panic!("released: {other:?}"),
            }
        }
    }

    #[test]
    fn a_noisy_picture_still_fits_into_one_message() {
        let mut seed = 1u32;
        let noise = RgbImage::from_fn(960, 540, |_, _| {
            image::Rgb([(); 3].map(|()| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Contrast of dense text rather than pure noise.
                (seed >> 24) as u8 / 4 + 90
            }))
        });
        assert!(encode(&noise).unwrap().len() <= MAX_SNAPSHOT_BYTES);
    }

    #[test]
    fn the_limit_is_per_device_and_expires() {
        let limiter = Limiter::default();
        let now = Instant::now();
        assert!(limiter.admit("a", now));
        assert!(limiter.admit("b", now));
        assert!(!limiter.admit("a", now + INTERVAL / 2));
        assert!(limiter.admit("a", now + INTERVAL));
    }
}
