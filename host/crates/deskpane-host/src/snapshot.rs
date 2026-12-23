//! One still picture of the desktop for the device page of a paired client.
//!
//! It is taken when the client sees this Host come online, without opening the
//! desktop. It never takes the control slot, starts no stream, injects nothing
//! and wakes no display. It shows no more than opening the desktop would, so a
//! Host that is paused, or already visited by somebody, refuses.
//!
//! Each device gets one picture per online period of this Host, however often
//! it asks. The Host decides alone when a new period starts, because a device
//! that lost its own network looks the same as one that only claims it. Every
//! picture is written to `snapshots.log` and shown to the local user.
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deskpane_i18n::session_diagnostic;
use deskpane_protocol::{
    write_message, DesktopSnapshot, ErrorCode, ErrorMessage, Hello, MessageBody, WireMessage,
    MAX_SNAPSHOT_BYTES,
};
use image::{codecs::jpeg::JpegEncoder, RgbImage};
use tokio::io::AsyncWrite;

use crate::session::{paired, resolve_selected_display_id, HostRuntime};

/// Between two attempts of one device that brought no picture, for example
/// because the desktop is locked.
const RETRY: Duration = Duration::from_secs(10);
/// After a picture for anybody. By then the local notice about it is gone, so
/// that it can never be part of the next picture.
const QUIET: Duration = Duration::from_secs(10);
/// Between two pictures for one device, even if this Host's network flaps.
const SPACING: Duration = Duration::from_secs(60);
/// The route is reported every ten seconds. A longer silence means that this
/// computer slept: `Instant` goes on meanwhile on Windows.
const ASLEEP: Duration = Duration::from_secs(60);
/// The earlier half of the record is dropped at this size.
const MAX_LOG: u64 = 256 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest side, as clients keep it.
const MAX_SIDE: u32 = 960;

type Refusal = (ErrorCode, &'static str);

/// Who got a picture and when this Host came online.
pub(crate) struct Ledger {
    state: Mutex<State>,
    /// One capture at a time. A capture that hangs keeps the permit.
    slot: Arc<tokio::sync::Semaphore>,
}

#[derive(Default)]
struct State {
    period: u64,
    /// The last route to the network, and whether it is gone since.
    route: Option<String>,
    lost: bool,
    reported: Option<Instant>,
    devices: HashMap<String, Device>,
    pictures: u64,
    last: Option<Picture>,
}

struct Device {
    /// A new pairing, which the local user approved, starts from nothing.
    token: String,
    tried: Instant,
    /// The period and time of its last picture.
    served: Option<(u64, Instant)>,
}

/// The last picture that left this computer.
#[derive(Clone)]
pub(crate) struct Picture {
    pub client_id: String,
    pub number: u64,
    pub at: Instant,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

impl Ledger {
    /// Call regularly with the address other computers can use, if any. Coming
    /// back to a network or from sleep starts a new online period.
    pub(crate) fn route(&self, route: Option<&str>, now: Instant) {
        let mut st = self.state.lock().unwrap();
        let slept = st
            .reported
            .replace(now)
            .is_some_and(|at| now.saturating_duration_since(at) > ASLEEP);
        st.lost |= slept;
        let Some(route) = route else {
            st.lost = true;
            return;
        };
        // Finding the first route after the start is not a return.
        if st.route.as_deref().is_some_and(|old| st.lost || old != route) {
            st.period += 1;
        }
        st.route = Some(route.to_owned());
        st.lost = false;
    }

    /// Whether this device may try now. Keep the permit until it is served.
    fn admit(
        &self,
        client_id: &str,
        token: &str,
        now: Instant,
    ) -> Option<Arc<tokio::sync::OwnedSemaphorePermit>> {
        let mut st = self.state.lock().unwrap();
        let since = |at: Instant| now.saturating_duration_since(at);
        if st.last.as_ref().is_some_and(|p| since(p.at) < QUIET) {
            return None;
        }
        let period = st.period;
        let mut served = None;
        if let Some(device) = st.devices.get(client_id).filter(|d| d.token == token) {
            served = device.served;
            if since(device.tried) < RETRY
                || served.is_some_and(|(in_period, at)| in_period == period || since(at) < SPACING)
            {
                return None;
            }
        }
        let permit = self.slot.clone().try_acquire_owned().ok()?;
        st.devices.insert(
            client_id.to_owned(),
            Device {
                token: token.to_owned(),
                tried: now,
                served,
            },
        );
        Some(Arc::new(permit))
    }

    /// From here on the picture counts, even if the connection breaks: the
    /// Host cannot know how much of it arrived.
    fn serve(&self, client_id: &str, now: Instant) {
        let mut st = self.state.lock().unwrap();
        let period = st.period;
        if let Some(device) = st.devices.get_mut(client_id) {
            device.served = Some((period, now));
        }
        st.pictures += 1;
        st.last = Some(Picture {
            client_id: client_id.to_owned(),
            number: st.pictures,
            at: now,
        });
    }

    pub(crate) fn last(&self) -> Option<Picture> {
        self.state.lock().unwrap().last.clone()
    }

    /// Lets a test wait without waiting.
    #[cfg(test)]
    pub(crate) fn pass(&self, time: Duration) {
        let mut st = self.state.lock().unwrap();
        let st = &mut *st;
        let devices = st.devices.values_mut().flat_map(|d| {
            std::iter::once(&mut d.tried).chain(d.served.as_mut().map(|(_, at)| at))
        });
        let others = st.last.as_mut().map(|p| &mut p.at).into_iter().chain(st.reported.as_mut());
        devices.chain(others).for_each(|at| *at -= time);
    }
}

/// Says when and to which device, by the identity that the device list shows.
/// The service has no other log.
fn record(dir: &Path, client_id: &str, now: SystemTime) -> std::io::Result<()> {
    let path = dir.join("snapshots.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_LOG) {
        let old = std::fs::read(&path)?;
        let half = &old[old.len() / 2..];
        let start = half.iter().position(|b| *b == b'\n').map_or(half.len(), |i| i + 1);
        std::fs::write(&path, &half[start..])?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let line = format!("{} one desktop picture for {}\n", utc(secs), client_id.escape_debug());
    options.open(path)?.write_all(line.as_bytes())
}

/// Unix seconds as ISO 8601.
fn utc(secs: u64) -> String {
    let (mut days, time) = (secs / 86_400, secs % 86_400);
    let leap = |y: u64| (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400);
    let mut year = 1970;
    while days >= 365 + u64::from(leap(year)) {
        days -= 365 + u64::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for len in [31, 28 + u64::from(leap(year)), 31, 30, 31, 30, 31, 31, 30, 31, 30] {
        if days < len {
            break;
        }
        days -= len;
        month += 1;
    }
    let (h, m, s) = (time / 3600, time / 60 % 60, time % 60);
    format!("{year:04}-{month:02}-{:02}T{h:02}:{m:02}:{s:02}Z", days + 1)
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
    let Some(slot) = runtime.snapshots.admit(&hello.client_id, &hello.auth_token, Instant::now())
    else {
        return Err(unavailable);
    };
    let desktop = runtime.desktop.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let busy = slot.clone();
    // Not from the pool: the capture binds its thread to the input desktop.
    std::thread::spawn(move || {
        let _busy = busy;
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
    // Without a record nobody could tell afterwards, so nothing leaves.
    if let Err(e) = record(runtime.store.dir(), &hello.client_id, SystemTime::now()) {
        tracing::warn!("cannot record a desktop snapshot: {e}");
        return Err(unavailable);
    }
    runtime.snapshots.serve(&hello.client_id, Instant::now());
    drop(slot);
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

        fn log(&self) -> Option<String> {
            std::fs::read_to_string(self.runtime.store.dir().join("snapshots.log")).ok()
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
    async fn asking_again_and_again_brings_nothing_until_the_host_was_away() {
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = captures.clone();
        let host = Host::new(Some(Box::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(picture())
        })));
        let taken = || captures.load(std::sync::atomic::Ordering::SeqCst);
        let ledger = &host.runtime.snapshots;
        let route = || ledger.route(Some("192.0.2.7:1"), Instant::now());
        route();
        assert!(matches!(host.ask("token").await, MessageBody::DesktopSnapshot(_)));
        for _ in 0..500 {
            ledger.pass(Duration::from_secs(20));
            route();
            assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable);
        }
        assert_eq!(taken(), 1, "refused before the capture");
        // Pausing and resuming is no return either.
        host.runtime.set_control_enabled(false).await.unwrap();
        host.runtime.set_control_enabled(true).await.unwrap();
        assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable);

        ledger.route(None, Instant::now());
        assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable);
        route();
        assert!(matches!(host.ask("token").await, MessageBody::DesktopSnapshot(_)));
        assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable);
        assert_eq!(taken(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_at_the_same_time_share_one_capture() {
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = captures.clone();
        let host = Host::new(Some(Box::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            Ok(picture())
        })));
        let ask = || host.ask("token");
        let answers = tokio::join!(ask(), ask(), ask(), ask(), ask(), ask());
        let answers: [_; 6] = answers.into();
        let sent = answers.iter().filter(|a| matches!(a, MessageBody::DesktopSnapshot(_)));
        assert_eq!(sent.count(), 1);
        assert_eq!(captures.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_attempt_does_not_use_up_the_picture() {
        let locked = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let still = locked.clone();
        let host = Host::new(Some(Box::new(move || {
            if still.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("locked".into());
            }
            Ok(picture())
        })));
        assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable);
        assert!(host.log().is_none() && host.runtime.snapshots.last().is_none());
        locked.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable, "too early");
        host.runtime.snapshots.pass(RETRY);
        assert!(matches!(host.ask("token").await, MessageBody::DesktopSnapshot(_)));
    }

    #[tokio::test]
    async fn every_picture_is_recorded_without_private_content() {
        let host = Host::new(Some(Box::new(|| Ok(picture()))));
        assert_eq!(host.refused("other").await, ErrorCode::Unauthorized);
        assert!(host.log().is_none());
        assert!(matches!(host.ask("token").await, MessageBody::DesktopSnapshot(_)));
        assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable);
        let log = host.log().unwrap();
        let (time, rest) = log.split_once(' ').unwrap();
        assert!(time.len() == 20 && time.ends_with('Z'), "{time}");
        assert_eq!(rest, "one desktop picture for visitor\n");

        // Where nothing can be recorded, nothing is sent.
        let host = Host::new(Some(Box::new(|| Ok(picture()))));
        std::fs::create_dir(host.runtime.store.dir().join("snapshots.log")).unwrap();
        assert_eq!(host.refused("token").await, ErrorCode::SnapshotUnavailable);
        assert!(host.runtime.snapshots.last().is_none());
    }

    #[tokio::test]
    async fn the_local_user_is_told_which_device_got_the_picture() {
        use crate::local::{LocalHost, Request, PICTURE_SECONDS};
        let mut host = Host::new(Some(Box::new(|| Ok(picture()))));
        let runtime = Arc::get_mut(&mut host.runtime).unwrap();
        runtime.service_gate = Some(tokio::sync::watch::channel(true).0);
        runtime.service_clipboard = Some(crate::service_clipboard::ServiceClipboard::new(false, || true));
        let local = LocalHost::new(host.runtime.clone(), String::new(), None, || None);
        assert!(local.apply(Request::TrayStatus {}).await.unwrap().notice().is_none());
        assert!(matches!(host.ask("token").await, MessageBody::DesktopSnapshot(_)));
        let status = local.apply(Request::TrayStatus {}).await.unwrap();
        let shown = status.picture.as_ref().unwrap();
        assert_eq!((shown.name.as_str(), shown.device.as_str()), ("Visitor", "visitor"));
        assert!(status.notice().is_some() && status.controller.is_none());
        // Older readers of the plain status reject fields they do not know.
        let plain = local.apply(Request::Status {}).await.unwrap();
        assert!(!serde_json::to_string(&plain).unwrap().contains("picture"));
        host.runtime.snapshots.pass(Duration::from_secs(PICTURE_SECONDS));
        assert!(local.apply(Request::TrayStatus {}).await.unwrap().picture.is_none());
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
    fn a_new_online_period_needs_a_new_route_or_a_long_sleep() {
        let (ledger, start) = (Ledger::default(), Instant::now());
        let at = |secs| start + Duration::from_secs(secs);
        let served = |client: &str, token: &str, secs| {
            let permit = ledger.admit(client, token, at(secs));
            permit.as_ref().inspect(|_| ledger.serve(client, at(secs))).is_some()
        };
        // The agent starts before it knows a route.
        ledger.route(None, at(0));
        assert!(served("a", "1", 0));
        ledger.route(Some("x"), at(1));
        for secs in (10..600).step_by(10) {
            ledger.route(Some("x"), at(secs));
        }
        assert!(!served("a", "1", 600), "the first route is no return");
        // Everybody else has a picture of their own, but not while the notice
        // about another one may still be shown.
        assert!(served("b", "1", 600));
        assert!(!served("c", "1", 609));
        assert!(served("c", "1", 610));
        // A new address, a lost route and a sleeping computer.
        ledger.route(Some("y"), at(611));
        assert!(served("a", "1", 621) && !served("a", "1", 700));
        ledger.route(None, at(660));
        ledger.route(Some("y"), at(670));
        assert!(!served("a", "1", 680), "too soon after the last one");
        assert!(served("a", "1", 700) && !served("a", "1", 800));
        ledger.route(Some("y"), at(700));
        ledger.route(Some("y"), at(4000));
        assert!(served("a", "1", 4000) && !served("a", "1", 5000));
        // Pairing again, which the local user approved.
        assert!(served("a", "2", 5000) && !served("a", "2", 6000));
    }

    #[test]
    fn a_capture_that_hangs_blocks_the_next_one() {
        let (ledger, now) = (Ledger::default(), Instant::now());
        let hangs = ledger.admit("a", "1", now).unwrap();
        assert!(ledger.admit("b", "1", now).is_none());
        assert!(ledger.admit("a", "1", now + RETRY * 9).is_none());
        drop(hangs);
        assert!(ledger.admit("a", "1", now + RETRY * 9).is_some());
    }

    #[test]
    fn the_record_stays_small_and_readable() {
        for (secs, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_798_761_599, "2026-12-31T23:59:59Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(utc(secs), text);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshots.log");
        let line = "earlier entry\n";
        std::fs::write(&path, line.repeat(MAX_LOG as usize / line.len() + 1)).unwrap();
        record(dir.path(), "a\nb", UNIX_EPOCH).unwrap();
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.len() as u64 <= MAX_LOG / 2 + 100 && log.starts_with(line));
        assert!(log.ends_with("1970-01-01T00:00:00Z one desktop picture for a\\nb\n"));
    }

    #[test]
    fn no_notice_is_left_when_the_next_picture_is_taken() {
        // The tray rounds down, polls every second and waits a second for an answer.
        assert!(Duration::from_secs(crate::local::PICTURE_SECONDS + 3) < QUIET);
    }
}
