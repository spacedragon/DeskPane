#[cfg(test)]
use deskpane_protocol::read_message;
use std::sync::Arc;
use std::time::{Duration, Instant};

use deskpane_i18n::session_diagnostic;
use deskpane_protocol::{
    write_message, AudioCaptureMode, AudioStreamState, AudioStreamStatus,
    Capabilities, CaptureTarget, ControlState, DisplayInfo, DisplayState, ErrorCode, ErrorMessage,
    MessageBody, Pong, PrioritizedOutboundQueue, VideoStreamState, VideoStreamStatus, Welcome,
    WireMessage, DEFAULT_HEARTBEAT_INTERVAL_MS, DEFAULT_HEARTBEAT_TIMEOUT_MS,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, Mutex};
use uuid::Uuid;

use crate::arrivals::Arrival;
use crate::audio_stream::{default_audio_stream_provider, ActiveAudioStream, AudioStreamProvider};
use crate::clipboard::{ClipboardCoordinator, WriteFailure};
use crate::service_clipboard::LocalCopy;
use crate::config::{now_unix_secs, HostState, HostStore, PairedClient};
use crate::desktop::{text_samples::{TextQueue, TextSamples}, DesktopBackend};
use crate::input_state::InputStateTracker;
use crate::pairing::Decision;
use deskpane_protocol::session_key::Secret;
use crate::pairing::{constant_time_eq, generate_auth_token, PairingCodes, PendingPairingApproval};
use crate::policy::{Credential, Withdrawal};
use crate::video_stream::{default_video_stream_provider, ActiveVideoStream, VideoStreamProvider};

#[derive(Debug, Clone)]
pub enum HostControlCommand {
    SetControlEnabled(bool),
    SelectDisplay(String),
    RevokeClient(String),
    SetClipboardEnabled {
        client_id: String,
        enabled: bool,
    },
    RefreshDisplays,
    /// Saved terminal permissions changed. Open terminals check them again.
    TerminalAccessChanged,
    /// Saved file transfer permissions changed. Active file transfers and file clipboard recheck.
    FileTransferAccessChanged { client_id: String, enabled: bool },
    ClipboardPolicyChanged,
}

#[cfg(target_os = "linux")]
pub(crate) struct DesktopControls {
    rx: broadcast::Receiver<HostControlCommand>,
    client_id: String,
    pending: Option<Result<HostControlCommand, broadcast::error::RecvError>>,
}

#[cfg(target_os = "linux")]
impl DesktopControls {
    pub(crate) fn new(rx: broadcast::Receiver<HostControlCommand>, client_id: &str) -> Self {
        Self { rx, client_id: client_id.into(), pending: None }
    }

    fn is_empty(&self) -> bool {
        self.pending.is_none() && self.rx.is_empty()
    }

    // A pending control change suspends the portal before the select loop
    // handles it. Skip only other clients' clipboard notices. Keep the first
    // remaining command (or lost-message error) for normal ordered delivery.
    fn clipboard_clear(&mut self) -> bool {
        use broadcast::error::{RecvError, TryRecvError};
        while self.pending.is_none() {
            self.pending = Some(match self.rx.try_recv() {
                Ok(HostControlCommand::SetClipboardEnabled { client_id, .. })
                    if client_id != self.client_id => continue,
                Ok(cmd) => Ok(cmd),
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Closed) => Err(RecvError::Closed),
                Err(TryRecvError::Lagged(n)) => Err(RecvError::Lagged(n)),
            });
        }
        false
    }

    pub(crate) fn keep_route(&mut self, current: u64, policy: u64) -> bool {
        self.clipboard_clear() && current == policy && policy != 0
    }

    // Called under the state lock used by policy withdrawal.
    pub(crate) fn register_reader(
        &mut self,
        transfers: &crate::image_transfer::ImageTransfers,
        images: bool,
        current: u64,
        policy: u64,
        reader: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        // Text and images share one native worker, even when the peer
        // negotiated only text. A withdrawal can also race opening it,
        // before clear_client has a registered flag to invalidate.
        let route = reader.filter(|live| {
            if self.keep_route(current, policy) {
                return true;
            }
            live.store(false, std::sync::atomic::Ordering::Release);
            false
        });
        let mut registered = transfers.route.lock().unwrap();
        match &route {
            Some(live) => {
                if !registered.as_ref().is_some_and(|(_, old)| Arc::ptr_eq(old, live)) {
                    *registered = Some((self.client_id.clone(), live.clone()));
                }
            }
            None => {
                registered.take_if(|(id, _)| id == &self.client_id);
            }
        }
        route.filter(|_| images)
    }

    pub(crate) async fn recv(&mut self) -> Result<HostControlCommand, broadcast::error::RecvError> {
        match self.pending.take() {
            Some(cmd) => cmd,
            None => self.rx.recv().await,
        }
    }
}

/// Public connection hints only. Never publish authentication tokens here.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostAddresses {
    pub lan: Option<String>,
    pub ticket: Option<String>,
}

/// The stop channel belongs to one accepted desktop, never to a later visitor.
pub(crate) struct DesktopSession {
    pub id: String,
    pub started: Instant,
    pub controlled_since: Option<Instant>,
    pub acquisition: u64,
    // Separate from saved policy. Only the desktop session can register
    // its source. A policy withdrawal may unregister it synchronously.
    clipboard_client: Option<String>,
    pub stop: tokio::sync::watch::Sender<()>,
}

impl DesktopSession {
    fn control(&mut self, active: bool, now: Instant) {
        if !active {
            self.controlled_since = None;
        } else if self.controlled_since.is_none() {
            self.controlled_since = Some(now);
            self.acquisition += 1;
        }
    }
}

/// Whether a video status update must release held input. Independent
/// sessions release on a lost or changed input token. Non-independent
/// sessions have no token in health, so a media restart releases only
/// when the current desktop differs from the one held input was
/// accepted on; a normal Running never releases.
fn release_input_on_status(
    independent: bool,
    media_restart: bool,
    state: VideoStreamState,
    health_input_epoch: Option<u32>,
    held_epoch: Option<u32>,
    held_desktop: Option<u64>,
    current_desktop: Option<u64>,
) -> bool {
    if independent {
        health_input_epoch.is_none() || (held_epoch.is_some() && health_input_epoch != held_epoch)
    } else if !media_restart {
        state != VideoStreamState::Running
    } else {
        held_desktop.is_some() && held_desktop != current_desktop
    }
}

/// For non-independent sessions, whether held input's desktop
/// continuity is broken: a recorded desktop that no longer matches
/// the gate's current binding. Unknown bindings keep held input only
/// when nothing was ever recorded (nothing held).
fn continuity_broken(held_desktop: Option<u64>, current_desktop: Option<u64>) -> bool {
    held_desktop.is_some() && held_desktop != current_desktop
}

/// Periodic held-input expiry for non-independent sessions.
/// Returns whether held input should be released, maintaining the
/// restart-grace anchor: a same-desktop restart gap keeps held
/// input until the first presented frame or the fixed grace
/// deadline, whichever comes first; an ordinary stall on a
/// presented stream expires on the lease.
/// What the rejected-input path does with a release event for a
/// non-independent session. The release is forwarded only for
/// input this session holds on the confirmed desktop; a held
/// release after a desktop switch takes the controlled release.
/// A failed forward retries through the held tracker's cleanup.
fn rejected_release(
    held: &std::sync::Mutex<InputStateTracker>,
    desktop: &dyn crate::desktop::DesktopBackend,
    event: &deskpane_protocol::InputEvent,
    held_desktop: Option<u64>,
    current_desktop: Option<u64>,
) -> bool {
    let is_held = {
        let held = held.lock().unwrap();
        match event {
            deskpane_protocol::InputEvent::Key { key, .. } => held.pressed_keys().contains(key),
            deskpane_protocol::InputEvent::MouseButton { button, .. } => held.pressed_buttons().contains(button),
            _ => false,
        }
    };
    if !is_held {
        return false;
    }
    if continuity_broken(held_desktop, current_desktop) {
        return true;
    }
    let displays = desktop.list_displays().unwrap_or_default();
    let mut held = held.lock().unwrap();
    let failed = held.apply_event(event, displays.first(), &displays, desktop).is_err();
    if failed || held.release_pending() {
        held.release_all(desktop);
    }
    false
}

pub(crate) fn non_independent_tick_expired(
    held_desktop: Option<u64>,
    current_desktop: Option<u64>,
    has_presented: bool,
    permits: bool,
    restart_started: Option<Instant>,
    grace_lapsed: bool,
    now: Instant,
) -> bool {
    if continuity_broken(held_desktop, current_desktop) || grace_lapsed {
        return true;
    }
    if has_presented {
        return !permits;
    }
    // Unconfirmed restart: the deadline is anchored at the restart
    // transition in the video gate, not at the first tick, and is
    // not extended by further unacknowledged restarts.
    match (held_desktop, restart_started) {
        (Some(_), Some(since)) => now.saturating_duration_since(since) > Duration::from_secs(2),
        // No restart anchor: the presented lease has simply expired,
        // so held input expires at once rather than waiting for a
        // restart that may never be announced.
        (Some(_), None) => true,
        _ => false,
    }
}

/// Clear the gate's latched grace expiry only once every held input
/// has actually been released. A failed release leaves the latch (and
/// its deadline) in place so the next tick or input retries it.
fn clear_grace_when_held_released(
    video: &crate::video_stream::ActiveVideoStream,
    held: &std::sync::Mutex<crate::input_state::InputStateTracker>,
) {
    if !held.lock().unwrap().has_held_inputs() {
        video.clear_grace();
    }
}

fn hold_releases(
    independent: bool,
    epoch: Option<u32>,
    desktop: Option<u64>,
    held_epoch: Option<u32>,
    held_desktop: Option<u64>,
) -> bool {
    if independent {
        held_epoch != epoch || held_desktop != desktop
    } else {
        held_desktop.is_some() && held_desktop != desktop
    }
}

#[test]
fn hold_and_status_decision_cover_restart_replays() {
    // Non-independent: first acceptance records desktop 7 (nothing held
    // yet, so no release; hold records unconditionally).
    assert!(!hold_releases(false, Some(5), Some(7), None, None));
    // Same-desktop media restart, first input on the new epoch: no release.
    assert!(!hold_releases(false, Some(6), Some(7), Some(5), Some(7)));
    // Status path keeps held input on the same desktop.
    assert!(!release_input_on_status(false, true, VideoStreamState::Starting, None, Some(5), Some(7), Some(7)));
    // Desktop switch releases at the status, before any tick.
    assert!(release_input_on_status(false, true, VideoStreamState::Starting, None, Some(5), Some(7), Some(8)));
    // First input on the new desktop rebinds.
    assert!(hold_releases(false, Some(6), Some(8), Some(5), Some(7)));
    // Independent: a token change releases on acceptance.
    assert!(hold_releases(true, Some(96), Some(7), Some(93), Some(7)));
    assert!(!hold_releases(true, Some(93), Some(7), Some(93), Some(7)));
    // Continuity (tick / rejected-event path): same desktop is
    // continuous across ticks with no new frame; a switch breaks it;
    // nothing recorded is not broken.
    assert!(!continuity_broken(Some(7), Some(7)));
    assert!(continuity_broken(Some(7), Some(8)));
    assert!(!continuity_broken(None, Some(8)));
}

#[test]
fn delayed_control_restarts_only_the_notice_clock() {
    let start = Instant::now();
    let mut session = DesktopSession {
        id: "test".into(),
        started: start,
        controlled_since: None,
        acquisition: 0,
        clipboard_client: None,
        stop: tokio::sync::watch::channel(()).0,
    };
    let later = start + Duration::from_secs(60);
    session.control(false, start);
    session.control(true, later);
    session.control(true, later + Duration::from_secs(2));
    assert_eq!(session.controlled_since, Some(later));
    assert_eq!(session.started, start);
    assert_eq!(session.acquisition, 1);
    session.control(false, later + Duration::from_secs(4));
    assert_eq!(session.controlled_since, None);
    let again = later + Duration::from_secs(10);
    session.control(true, again);
    assert_eq!(session.controlled_since, Some(again));
    assert_eq!(session.acquisition, 2);
}

#[test]
fn release_input_on_status_keeps_only_confirmed_same_desktop_input() {
    use VideoStreamState::{Running, SecureDesktopProtected, Starting};
    // (independent, restart, state, health token, held epoch, held desktop, current desktop, release?)
    type Case = (bool, bool, VideoStreamState, Option<u32>, Option<u32>, Option<u64>, Option<u64>, bool);
    let cases: &[Case] = &[
        // Independent, same token on a media restart: keep.
        (true, true, Starting, Some(93), Some(93), Some(7), Some(7), false),
        // Independent, token changed: release immediately.
        (true, true, Starting, Some(96), Some(93), Some(7), Some(7), true),
        // Independent, token lost: release immediately.
        (true, true, Starting, None, Some(93), Some(7), Some(7), true),
        // Independent, normal Running with the same token: keep.
        (true, false, Running, Some(93), Some(93), Some(7), Some(7), false),
        // Independent, protection: release.
        (true, false, SecureDesktopProtected, None, Some(93), Some(7), Some(7), true),
        // Non-independent, normal Running: keep despite empty token.
        (false, false, Running, None, Some(5), Some(7), Some(7), false),
        // Non-independent, media restart on the same desktop: keep.
        (false, true, Starting, None, Some(5), Some(7), Some(7), false),
        // Non-independent, media restart after a desktop switch: release.
        (false, true, Starting, None, Some(5), Some(7), Some(8), true),
        // Non-independent, non-restart state change: release.
        (false, false, Starting, None, Some(5), Some(7), Some(7), true),
    ];
    for (independent, restart, state, token, held, held_desktop, current, expected) in cases {
        assert_eq!(
            release_input_on_status(*independent, *restart, *state, *token, *held, *held_desktop, *current),
            *expected,
            "{independent} {restart} {state:?} {token:?} {held:?} {held_desktop:?} {current:?}"
        );
    }
}

/// Session-decision replay over a real held tracker: a restart
/// gap keeps both a held key and a held button through ticks
/// until the first presented frame or the fixed grace deadline;
/// a failed physical release stays held and succeeds on retry.
#[test]
fn restart_grace_keeps_then_expires_and_failed_release_retries() {
    use crate::desktop::mock::MockDesktopBackend;
    use deskpane_protocol::{KeyCode, MouseButton};
    use std::time::{Duration, Instant};

    let desktop = MockDesktopBackend::default();
    let displays = desktop.list_displays().unwrap();
    let mut held = InputStateTracker::default();
    let press = |held: &mut InputStateTracker, event: deskpane_protocol::InputEvent| {
        held.apply_event(&event, displays.first(), &displays, &desktop).unwrap();
    };
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false });
    press(&mut held, deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: true });
    let t0 = Instant::now();
    // Started, no frame presented yet: ticks keep both held.
    for dt in [0u64, 500, 1000] {
        assert!(!non_independent_tick_expired(Some(7), Some(7), false, false, Some(t0), false, t0 + Duration::from_millis(dt)));
    }
    assert_eq!(held.pressed_keys(), &[KeyCode::KeyW]);
    assert_eq!(held.pressed_buttons(), &[MouseButton::Left]);
    // No acknowledgement: the fixed deadline expires both.
    assert!(non_independent_tick_expired(Some(7), Some(7), false, false, Some(t0), false, t0 + Duration::from_millis(2100)));
    assert_eq!(held.release_all(&desktop), 2);
    assert!(held.pressed_keys().is_empty() && held.pressed_buttons().is_empty());
    // Presented frame ends the grace; ordinary stall expires.
    assert!(!non_independent_tick_expired(Some(7), Some(7), true, true, Some(t0), false, t0));
    assert!(non_independent_tick_expired(Some(7), Some(7), true, false, None, false, t0 + Duration::from_millis(1500)));
    // Second restart after a valid acknowledgement (which clears
    // the gate anchor) gets its own fixed deadline, even with no
    // tick between the acknowledgement and the second restart.
    let second_start = t0 + Duration::from_millis(1600);
    assert!(!non_independent_tick_expired(Some(7), Some(7), false, false, Some(second_start), false, second_start));
    assert!(!non_independent_tick_expired(Some(7), Some(7), false, false, Some(second_start), false, second_start + Duration::from_millis(1000)));
    assert!(non_independent_tick_expired(Some(7), Some(7), false, false, Some(second_start), false, second_start + Duration::from_millis(2100)));
    // An unacknowledged second restart keeps the first deadline.
    assert!(non_independent_tick_expired(Some(7), Some(7), false, false, Some(t0), false, t0 + Duration::from_millis(2100)));
    // Deadline boundaries: just before and exactly at the fixed
    // deadline keep; just after expires.
    assert!(!non_independent_tick_expired(Some(7), Some(7), false, false, Some(t0), false, t0 + Duration::from_millis(1999)));
    assert!(!non_independent_tick_expired(Some(7), Some(7), false, false, Some(t0), false, t0 + Duration::from_millis(2000)));
    assert!(non_independent_tick_expired(Some(7), Some(7), false, false, Some(t0), false, t0 + Duration::from_millis(2001)));
    // Failed physical release stays held, then retries successfully.
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false });
    desktop.reject_key_up(true);
    assert!(held.apply_event(&deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: false, repeat: false }, displays.first(), &displays, &desktop).is_err());
    assert_eq!(held.pressed_keys(), &[KeyCode::KeyW]);
    desktop.reject_key_up(false);
    assert_eq!(held.release_all(&desktop), 1);
    assert!(held.pressed_keys().is_empty());
}

/// A presentation acknowledged after the grace deadline (the gate
/// latches `grace_lapsed` and blocks input) expires both a held key
/// and a held button on the production tick decision, even though
/// the late frame is presented and the raw lease permits input. A
/// concurrent restart does not renew the deadline, and a failed
/// release is retried until both inputs are actually up.
#[test]
fn late_ack_after_grace_expires_key_and_button_and_failed_release_retries() {
    use crate::desktop::mock::MockDesktopBackend;
    use deskpane_protocol::{KeyCode, MouseButton};
    use std::time::{Duration, Instant};

    let desktop = MockDesktopBackend::default();
    let displays = desktop.list_displays().unwrap();
    let mut held = InputStateTracker::default();
    let press = |held: &mut InputStateTracker, event: deskpane_protocol::InputEvent| {
        held.apply_event(&event, displays.first(), &displays, &desktop).unwrap();
    };
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false });
    press(&mut held, deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: true });
    let t0 = Instant::now();
    // Before the deadline, a presented frame with input permitted
    // keeps both holds.
    assert!(!non_independent_tick_expired(Some(7), Some(7), true, true, Some(t0), false, t0 + Duration::from_millis(1000)));
    // A concurrent restart keeps the first deadline.
    assert!(!non_independent_tick_expired(Some(7), Some(7), false, false, Some(t0), false, t0 + Duration::from_millis(1000)));
    // Past the deadline the late acknowledgement latches expiry:
    // presented and permitted no longer save the holds.
    assert!(non_independent_tick_expired(Some(7), Some(7), true, true, Some(t0), true, t0 + Duration::from_millis(2100)));
    assert_eq!(held.pressed_keys(), &[KeyCode::KeyW]);
    assert_eq!(held.pressed_buttons(), &[MouseButton::Left]);
    // The first release attempt fails for both devices; the holds
    // stay tracked so the next tick retries them.
    desktop.reject_key_up(true);
    desktop.reject_button_up(true);
    assert_eq!(held.release_all(&desktop), 0);
    assert!(held.release_pending());
    assert_eq!(held.pressed_keys(), &[KeyCode::KeyW]);
    assert_eq!(held.pressed_buttons(), &[MouseButton::Left]);
    desktop.reject_key_up(false);
    desktop.reject_button_up(false);
    assert_eq!(held.release_all(&desktop), 2);
    assert!(!held.release_pending());
    assert!(held.pressed_keys().is_empty() && held.pressed_buttons().is_empty());
}

/// After a media interruption that independent input survives, the
/// held key and button still release normally through the held
/// tracker, and a rejected first release of one device retries
/// without dropping the other hold.
#[test]
fn recovered_independent_holds_release_normally_and_retry_failed_release() {
    use crate::desktop::mock::MockDesktopBackend;
    use deskpane_protocol::{KeyCode, MouseButton};

    let desktop = MockDesktopBackend::default();
    let displays = desktop.list_displays().unwrap();
    let mut held = InputStateTracker::default();
    held.apply_event(&deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false }, displays.first(), &displays, &desktop).unwrap();
    held.apply_event(&deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: true }, displays.first(), &displays, &desktop).unwrap();
    // Normal releases of both devices succeed immediately.
    held.apply_event(&deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: false, repeat: false }, displays.first(), &displays, &desktop).unwrap();
    held.apply_event(&deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: false }, displays.first(), &displays, &desktop).unwrap();
    assert!(held.pressed_keys().is_empty() && held.pressed_buttons().is_empty());
    // A rejected first button release leaves only the button held;
    // the retry releases it.
    held.apply_event(&deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false }, displays.first(), &displays, &desktop).unwrap();
    held.apply_event(&deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: true }, displays.first(), &displays, &desktop).unwrap();
    desktop.reject_next_button_up();
    assert_eq!(held.release_all(&desktop), 1);
    assert_eq!(held.pressed_keys(), &[] as &[KeyCode]);
    assert_eq!(held.pressed_buttons(), &[MouseButton::Left]);
    assert_eq!(held.release_all(&desktop), 1);
    assert!(!held.release_pending());
    assert!(held.pressed_keys().is_empty() && held.pressed_buttons().is_empty());
}

/// The production rejected-release branch, key case: the first
/// W up is rejected and the branch retries through cleanup,
/// succeeding without any new input and releasing only W.
#[test]
fn rejected_key_release_failure_retries_without_new_input() {
    use crate::desktop::mock::{MockDesktopBackend, RecordedInput};
    use deskpane_protocol::KeyCode;
    use std::sync::{Arc, Mutex};

    let desktop = MockDesktopBackend::default();
    let displays = desktop.list_displays().unwrap();
    let held = Arc::new(Mutex::new(InputStateTracker::default()));
    held.lock().unwrap().apply_event(&deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false }, displays.first(), &displays, &desktop).unwrap();
    desktop.reject_next_key_up();
    assert!(!rejected_release(&held, &desktop, &deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: false, repeat: false }, Some(7), Some(7)));
    assert!(held.lock().unwrap().pressed_keys().is_empty());
    let ups = desktop.recorded_inputs().iter().filter(|i| matches!(i, RecordedInput::Key { key: KeyCode::KeyW, pressed: false, .. })).count();
    assert_eq!(ups, 1, "exactly one successful W up after the retry");
}

/// The production rejected-release branch, mouse case: the
/// first left-button up is rejected and the branch retries
/// through cleanup, succeeding without any new input.
#[test]
fn rejected_button_release_failure_retries_without_new_input() {
    use crate::desktop::mock::{MockDesktopBackend, RecordedInput};
    use deskpane_protocol::MouseButton;
    use std::sync::{Arc, Mutex};

    let desktop = MockDesktopBackend::default();
    let displays = desktop.list_displays().unwrap();
    let held = Arc::new(Mutex::new(InputStateTracker::default()));
    held.lock().unwrap().apply_event(&deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: true }, displays.first(), &displays, &desktop).unwrap();
    desktop.reject_next_button_up();
    assert!(!rejected_release(&held, &desktop, &deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: false }, Some(7), Some(7)));
    assert!(held.lock().unwrap().pressed_buttons().is_empty());
    let ups = desktop.recorded_inputs().iter().filter(|i| matches!(i, RecordedInput::MouseButton { button: MouseButton::Left, pressed: false })).count();
    assert_eq!(ups, 1, "exactly one successful left up after the retry");
}

/// Continuous release failure keeps the input pending for the
/// timed retry path; once the desktop accepts, one retry clears
/// it and further retries inject nothing. Key and button alike.
#[test]
fn continuous_release_failure_stays_pending_until_a_retry_succeeds() {
    use crate::desktop::mock::{MockDesktopBackend, RecordedInput};
    use deskpane_protocol::{KeyCode, MouseButton};
    use std::sync::{Arc, Mutex};

    for kind in ["key", "button"] {
        let desktop = MockDesktopBackend::default();
        let displays = desktop.list_displays().unwrap();
        let held = Arc::new(Mutex::new(InputStateTracker::default()));
        match kind {
            "key" => {
                held.lock().unwrap().apply_event(&deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false }, displays.first(), &displays, &desktop).unwrap();
                desktop.reject_key_up(true);
            }
            _ => {
                held.lock().unwrap().apply_event(&deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: true }, displays.first(), &displays, &desktop).unwrap();
                desktop.reject_button_up(true);
            }
        }
        let up = match kind {
            "key" => deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: false, repeat: false },
            _ => deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: false },
        };
        // Two consecutive failed forwards: still held, still pending.
        for _ in 0..2 {
            assert!(!rejected_release(&held, &desktop, &up, Some(7), Some(7)));
            assert!(!held.lock().unwrap().pressed_keys().is_empty() || !held.lock().unwrap().pressed_buttons().is_empty());
        }
        // Desktop accepts again: the timed retry clears it once.
        if kind == "key" { desktop.reject_key_up(false); } else { desktop.reject_button_up(false); }
        let mut held = held.lock().unwrap();
        if held.release_pending() { assert_eq!(held.release_all(&desktop), 1); }
        assert!(held.pressed_keys().is_empty() && held.pressed_buttons().is_empty());
        let before = desktop.recorded_inputs().len();
        assert_eq!(held.release_all(&desktop), 0);
        assert_eq!(desktop.recorded_inputs().len(), before);
        let ups = desktop.recorded_inputs().iter().filter(|i| matches!(i, RecordedInput::Key { key: KeyCode::KeyW, pressed: false, .. } | RecordedInput::MouseButton { button: MouseButton::Left, pressed: false })).count();
        assert_eq!(ups, 1);
    }
}

/// Production-path replay over a real held tracker: releases of
/// already-held input are forwarded while the lease is expired
/// (restart gap or ordinary Running expiry), presses stay gated,
/// and a desktop switch still releases immediately.
#[test]
fn rejected_releases_are_forwarded_while_presses_stay_gated() {
    use crate::desktop::mock::MockDesktopBackend;
    use deskpane_protocol::{KeyCode, MouseButton};

    let desktop = MockDesktopBackend::default();
    let displays = desktop.list_displays().unwrap();
    let mut held = InputStateTracker::default();
    let press = |held: &mut InputStateTracker, event: deskpane_protocol::InputEvent| {
        held.apply_event(&event, displays.first(), &displays, &desktop).unwrap();
    };
    // ACK on desktop 7: W and left button accepted.
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false });
    press(&mut held, deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: true });
    assert_eq!(held.pressed_keys(), &[KeyCode::KeyW]);
    // MediaRestart, still Capture(7): both releases arrive while
    // permits is false (old and new epoch alike). They must land.
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: false, repeat: false });
    press(&mut held, deskpane_protocol::InputEvent::MouseButton { button: MouseButton::Left, pressed: false });
    assert!(held.pressed_keys().is_empty() && held.pressed_buttons().is_empty());
    // Ordinary Running lease expiry: same forwarding.
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false });
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: false, repeat: false });
    assert!(held.pressed_keys().is_empty());
    // Desktop switch: continuity broken, release immediately.
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false });
    assert!(continuity_broken(Some(7), Some(8)));
    assert_eq!(held.release_all(&desktop), 1);
    assert!(held.pressed_keys().is_empty());
    // Releasing an empty tracker injects nothing: a duplicate up
    // after cleanup reaches the desktop zero times.
    let before = desktop.recorded_inputs().len();
    assert_eq!(held.release_all(&desktop), 0);
    assert_eq!(desktop.recorded_inputs().len(), before);
    // A failed release stays pending and succeeds on retry once
    // the desktop accepts it again.
    press(&mut held, deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: true, repeat: false });
    desktop.reject_key_up(true);
    assert!(held.apply_event(&deskpane_protocol::InputEvent::Key { key: KeyCode::KeyW, pressed: false, repeat: false }, displays.first(), &displays, &desktop).is_err());
    assert_eq!(held.pressed_keys(), &[KeyCode::KeyW]);
    desktop.reject_key_up(false);
    assert_eq!(held.release_all(&desktop), 1);
    assert!(!held.release_pending());
}

#[cfg(test)]
mod control_notice_tests {
    use super::*;
    use crate::{config::PairedClient, desktop::mock::MockDesktopBackend};
    use deskpane_protocol::{Hello, InputEvent, InputEventMessage, KeyCode, SelectDisplay};

    mod host_update;
    mod samples;
    mod saves;

    #[derive(Clone, Copy, PartialEq, Debug)]
    pub(super) enum First {
        Control,
        Relay,
    }

    struct Visit {
        runtime: Arc<HostRuntime>,
        stream: tokio::io::DuplexStream,
        _dir: tempfile::TempDir,
    }

    impl Visit {
        async fn start(capabilities: Capabilities) -> Self {
            Self::open(capabilities, false, false).await.0
        }

        async fn open(capabilities: Capabilities, blocked: bool, sync: bool) -> (Self, Welcome) {
            Self::open_ordered(capabilities, blocked, sync, None).await
        }

        async fn open_ordered(
            capabilities: Capabilities,
            blocked: bool,
            sync: bool,
            first: Option<First>,
        ) -> (Self, Welcome) {
            Self::on_board(capabilities, blocked, sync, first, Arc::new(MockDesktopBackend::default())).await
        }

        async fn on_board(
            capabilities: Capabilities,
            blocked: bool,
            sync: bool,
            first: Option<First>,
            desktop: Arc<MockDesktopBackend>,
        ) -> (Self, Welcome) {
            Self::configured(capabilities, blocked, sync, desktop, |runtime| {
                if first.is_some() {
                    runtime.service_clipboard = Some(crate::service_clipboard::ServiceClipboard::new(!blocked, || true));
                    runtime.first_clipboard_event = first;
                }
            }).await
        }

        async fn configured(
            capabilities: Capabilities,
            blocked: bool,
            sync: bool,
            desktop: Arc<MockDesktopBackend>,
            configure: impl FnOnce(&mut HostRuntime),
        ) -> (Self, Welcome) {
            let dir = tempfile::tempdir().unwrap();
            let store = HostStore::new(dir.path()).unwrap();
            let mut state = store.load_state().unwrap();
            state.clipboard_blocked = blocked;
            state.paired_clients.push(PairedClient {
                kind: Default::default(),
                client_id: "visitor".into(),
                client_name: "Visitor".into(),
                auth_token: "token".into(),
                clipboard_enabled: sync,
                gamepad_enabled: false,
                gamepad_revision: 0,
                terminal_enabled: false,
                file_transfer_enabled: false,
                paired_at_unix: 1,
            });
            store.save_state(&state).unwrap();
            let mut runtime = HostRuntime::new(store, state, desktop, None);
            configure(&mut runtime);
            let runtime = Arc::new(runtime);
            let (stream, server) = tokio::io::duplex(64 * 1024);
            tokio::spawn(handle_connection(server, runtime.clone()));
            let mut visit = Self {
                runtime,
                stream,
                _dir: dir,
            };
            visit
                .send(MessageBody::Hello(Hello {
                    client_id: "visitor".into(),
                    client_name: "Visitor".into(),
                    auth_token: "token".into(),
                    capabilities,
                    session: None,
                }))
                .await;
            let welcome = read_message(&mut visit.stream).await.unwrap().unwrap();
            let MessageBody::Welcome(welcome) = welcome.body else { panic!() };
            (visit, welcome)
        }

        async fn send(&mut self, body: MessageBody) {
            write_message(&mut self.stream, &WireMessage::v1(body))
                .await
                .unwrap();
        }

        async fn mode(&mut self, active: bool) {
            let reason = "test".into();
            self.send(MessageBody::ControlState(ControlState { text_control_epoch: None, active, reason }))
                .await;
        }

        /// Whether the visit has control and how often it was announced, once
        /// the Host has handled everything sent so far.
        async fn control(&mut self) -> (bool, u64) {
            let ping = deskpane_protocol::Ping {
                seq: 1,
                sent_at_ms: 0,
            };
            self.send(MessageBody::Ping(ping)).await;
            while !matches!(
                read_message(&mut self.stream).await.unwrap().unwrap().body,
                MessageBody::Pong(_)
            ) {}
            let slot = self.runtime.desktop_session.lock().unwrap();
            let visit = slot.as_ref().unwrap();
            (visit.controlled_since.is_some(), visit.acquisition)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_save_keeps_the_desktop_responsive() {
        let desktop = Arc::new(MockDesktopBackend::default());
        let (mut visit, _) = Visit::on_board(
            Capabilities::default(), false, true, None, desktop.clone(),
        ).await;
        let started = visit.runtime.store.stall_next_save();
        visit.send(MessageBody::ClipboardToggle(deskpane_protocol::ClipboardToggle {
            enabled: false,
        })).await;
        let resume = started.await.unwrap();
        let start = Instant::now();
        visit.send(MessageBody::SelectDisplay(SelectDisplay {
            display_id: "DISPLAY2".into(),
        })).await;
        let mut seq = 0;
        while start.elapsed() < Duration::from_secs(8) {
            for pressed in [true, false] {
                seq += 1;
                visit.send(MessageBody::InputEvent(InputEventMessage::display(seq, InputEvent::Key {
                    key: KeyCode::KeyA,
                    pressed,
                    repeat: false,
                }))).await;
            }
            tokio::time::timeout(Duration::from_secs(2), visit.control()).await.unwrap();
            assert_eq!(desktop.recorded_inputs().len(), seq as usize);
            assert!(!visit.runtime.state.lock().await.paired_clients[0].clipboard_enabled);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        drop(resume);
        visit.runtime.refresh_state().await.unwrap();
        visit.control().await;
        let saved = visit.runtime.store.load_state().unwrap();
        assert!(!saved.paired_clients[0].clipboard_enabled);
        assert_eq!(saved.selected_display_id.as_deref(), Some("DISPLAY2"));
    }

    #[tokio::test]
    async fn a_copy_sent_while_disabled_cannot_wait_for_a_future_grant() {
        let (mut visit, _) = Visit::open(Capabilities::default(), false, true).await;
        let started = visit.runtime.store.stall_next_save();
        visit.send(MessageBody::ClipboardToggle(deskpane_protocol::ClipboardToggle {
            enabled: false,
        })).await;
        let resume = started.await.unwrap();
        visit.send(MessageBody::ClipboardUpdate(deskpane_protocol::ClipboardUpdate {
            source_device_id: "visitor".into(),
            update_id: "disabled".into(),
            host_seq: None,
            text: "private".into(),
        })).await;
        let ack = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let MessageBody::ClipboardAck(ack) = read_message(&mut visit.stream).await.unwrap().unwrap().body {
                    break ack;
                }
            }
        }).await.unwrap();
        assert!(!ack.applied);
        drop(resume);
        visit.runtime.finish_saves().await;
    }

    #[tokio::test]
    async fn revoke_by_id_covers_a_replacement_saved_by_another_process() {
        let visit = Visit::start(Capabilities::default()).await;
        let host = &visit.runtime;
        let mut other = host.store.read_state().unwrap();
        other.paired_clients[0].auth_token = "replacement".into();
        host.store.save_state(&other).unwrap();
        assert!(host.revoke_client("visitor").await.unwrap());
        assert!(host.state.lock().await.paired_clients.is_empty());
        assert!(host.store.read_state().unwrap().paired_clients.is_empty());
    }

    #[tokio::test]
    async fn a_stalled_grant_never_overrides_a_later_withdrawal_or_holds_up_shutdown() {
        let visit = Visit::start(Capabilities::default()).await;
        let host = visit.runtime.clone();
        host.select_display("DISPLAY2").await.unwrap();
        let started = host.store.stall_next_save();
        let writer = host.clone();
        let grant = tokio::spawn(async move { writer.set_clipboard_allowed(true).await });
        let resume = started.await.unwrap();
        let writer = host.clone();
        let mut events = host.control_tx.subscribe();
        let withdraw = tokio::spawn(async move { writer.set_clipboard_allowed(false).await });
        assert!(matches!(events.recv().await.unwrap(), HostControlCommand::ClipboardPolicyChanged));
        assert_eq!(host.current_clipboard_policy("visitor").await, 0);
        tokio::time::timeout(Duration::from_secs(3), host.finish_saves()).await.unwrap();
        assert_eq!(host.store.read_state().unwrap().selected_display_id.as_deref(), Some("DISPLAY2"));
        drop(resume);
        grant.await.unwrap().unwrap();
        withdraw.await.unwrap().unwrap();
        assert!(events.is_empty(), "a stale grant briefly reopened the clipboard");
        assert!(host.store.load_state().unwrap().clipboard_blocked);
    }

    #[tokio::test]
    async fn revocation_during_pairing_is_immediate_and_survives_the_save() {
        let visit = Visit::start(Capabilities::default()).await;
        let host = visit.runtime.clone();
        let started = host.store.stall_next_save();
        let writer = host.clone();
        let mut response = tokio::spawn(async move { writer.save_test_pairing("second").await });
        let resume = tokio::time::timeout(Duration::from_secs(5), started).await.unwrap().unwrap();
        let mut events = host.control_tx.subscribe();
        let revoke = tokio::spawn(async move { host.revoke_client("visitor").await });
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap();
        assert!(matches!(event, HostControlCommand::RevokeClient(id) if id == "visitor"));
        assert!(visit.runtime.state.lock().await.paired_clients.is_empty());
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut response).await.is_err());
        drop(resume);
        let token = response.await.unwrap().unwrap();
        assert!(revoke.await.unwrap().unwrap());
        let saved = visit.runtime.store.load_state().unwrap();
        assert_eq!(saved.paired_clients.len(), 1);
        assert_eq!(saved.paired_clients[0].auth_token, token);
        assert_eq!(visit.runtime.state.lock().await.paired_clients.len(), 1);
    }

    #[tokio::test]
    async fn clipboard_relay_after_control_keeps_first_copy() {
        reopened_relay(First::Control).await;
    }

    #[tokio::test]
    async fn clipboard_relay_before_control_keeps_first_copy() {
        reopened_relay(First::Relay).await;
    }

    async fn reopened_relay(first: First) {
        let mut received = Vec::new();
        for blocked in [true, false] {
            let (mut visit, welcome) = Visit::open_ordered(Capabilities {
                clipboard_policy: Some(0),
                ..Default::default()
            }, blocked, true, Some(first)).await;
            // Exercise two commits without yielding to the session. Real
            // disk writes now yield even on a current-thread runtime.
            visit.control().await;
            let host = &visit.runtime;
            let relay = host.service_clipboard.as_ref().unwrap();
            let old = relay.generation();
            if !blocked {
                relay.publish(old, "previous grant".into());
                host.adopt_for_test(|st| { Withdrawal::Clipboard.apply(st); }).await;
            }
            relay.publish(old, "blocked".into());
            host.adopt_for_test(|st| st.clipboard_blocked = false).await;
            let policy = host.current_clipboard_policy("visitor").await;
            assert_ne!(Some(policy), welcome.capabilities.clipboard_policy);
            let current = relay.generation();
            assert_ne!(current, 0);
            assert_ne!(current, old);
            relay.publish(old, "late".into());
            relay.publish(current, "first".into());

            // FIFO marker bounds the observation without a timing sleep.
            let mut seen = Vec::new();
            loop {
                let msg = tokio::time::timeout(Duration::from_secs(3), read_message(&mut visit.stream))
                    .await.unwrap_or_else(|_| panic!("missing marker, {first:?}, blocked={blocked}, {seen:?}"))
                    .unwrap().unwrap();
                match msg.body {
                    MessageBody::ClipboardPolicy { generation } => {
                        assert_eq!(generation, policy);
                        seen.push("policy".to_owned());
                        relay.publish(current, "marker".into());
                    }
                    MessageBody::ClipboardUpdate(update) if update.text == "marker" => break,
                    MessageBody::ClipboardUpdate(update) => seen.push(update.text),
                    other => panic!("{other:?}"),
                }
            }
            received.push(seen);
        }
        assert_eq!(received, [["policy", "first"], ["policy", "first"]], "{first:?}");
    }

    #[tokio::test]
    async fn clipboard_reopen_after_failed_save_requires_a_new_echo() {
        for fail_reopen in [false, true] {
            reopen_after_failed_save(fail_reopen).await;
        }
    }

    async fn reopen_after_failed_save(fail_reopen: bool) {
        let (mut visit, welcome) = Visit::open(Capabilities {
            clipboard_policy: Some(0),
            ..Default::default()
        }, false, true).await;
        let old = welcome.capabilities.clipboard_policy.unwrap();
        assert_ne!(old, 0);
        // No background retry. The session may see both changes.
        let host = &visit.runtime;
        host.store.fail_next_write();
        assert!(host.set_clipboard_allowed(false).await.unwrap_err().contains("injected"));
        assert_eq!(host.current_clipboard_policy("visitor").await, 0);
        assert!(!host.store.load_state().unwrap().clipboard_blocked);
        if fail_reopen {
            host.store.fail_next_write();
            assert!(host.set_clipboard_allowed(true).await.is_err());
            assert_eq!(host.current_clipboard_policy("visitor").await, 0);
        }
        host.set_clipboard_allowed(true).await.unwrap();
        let new = host.current_clipboard_policy("visitor").await;
        let mut notice = None;
        for (echo, text, expected) in [
            (None, "in flight", false),
            (Some(old), "late echo", false),
            (Some(new), "fresh", true),
        ] {
            if let Some(generation) = echo {
                visit.send(MessageBody::ClipboardPolicy { generation }).await;
            }
            visit.send(MessageBody::ClipboardUpdate(deskpane_protocol::ClipboardUpdate {
                source_device_id: "visitor".into(),
                update_id: text.into(),
                host_seq: None,
                text: text.into(),
            })).await;
            // The negative ACK may arrive before the new policy. Only
            // echo after both have arrived, just as a client would.
            let mut answered = false;
            while !answered || notice.is_none() {
                let msg = tokio::time::timeout(Duration::from_secs(3), read_message(&mut visit.stream))
                    .await.unwrap().unwrap().unwrap();
                match msg.body {
                    MessageBody::ClipboardPolicy { generation } if generation != 0 => notice = Some(generation),
                    MessageBody::ClipboardPolicy { generation: 0 } => (),
                    MessageBody::ClipboardAck(ack) => {
                        assert_eq!(ack.update_id, text);
                        assert_eq!(ack.applied, expected, "{text}, old={old} new={new}");
                        answered = true;
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(visit.runtime.desktop.get_clipboard_text().unwrap().as_deref(), expected.then_some(text));
        }
        assert_ne!(old, new);
        assert_eq!(notice, Some(new));
        assert_eq!(visit.runtime.clipboard_policy(&visit.runtime.store.load_state().unwrap(), "visitor"), new);
    }

    #[tokio::test]
    async fn clipboard_policy_without_a_relay_fences_old_writes_and_echoes() {
        use deskpane_protocol::{ClipboardToggle, ClipboardUpdate};
        async fn read(visit: &mut Visit) -> MessageBody {
            tokio::time::timeout(Duration::from_secs(3), read_message(&mut visit.stream))
                .await.unwrap().unwrap().unwrap().body
        }
        async fn copy(visit: &mut Visit, text: &str) -> bool {
            visit.send(MessageBody::ClipboardUpdate(ClipboardUpdate {
                source_device_id: "visitor".into(),
                update_id: text.into(),
                host_seq: None,
                text: text.into(),
            })).await;
            let MessageBody::ClipboardAck(ack) = read(visit).await else { panic!() };
            ack.applied
        }

        // Already connected legacy clients can keep sending, but the Host
        // must reject both the blocked copy and any that arrive after reopening.
        let (mut legacy, welcome) = Visit::open(Capabilities::default(), false, true).await;
        assert!(welcome.clipboard_enabled);
        assert!(copy(&mut legacy, "initial").await);
        legacy.runtime.set_clipboard_allowed(false).await.unwrap();
        assert!(!copy(&mut legacy, "while off").await);
        legacy.runtime.set_clipboard_allowed(true).await.unwrap();
        assert!(!copy(&mut legacy, "after reopening").await);

        for modern in [false, true] {
            let (mut visit, welcome) = Visit::open(Capabilities {
                clipboard_policy: modern.then_some(0),
                ..Default::default()
            }, true, true).await;
            assert!(!welcome.clipboard_enabled);
            assert_eq!(welcome.capabilities.clipboard_text, modern);
            assert_eq!(welcome.capabilities.clipboard_policy, modern.then_some(0));
            visit.send(MessageBody::ClipboardToggle(ClipboardToggle { enabled: true })).await;
            assert!(!copy(&mut visit, "blocked").await);
            visit.runtime.set_clipboard_allowed(true).await.unwrap();
            if !modern {
                // A legacy peer gets no new message type and cannot fence
                // old copies. Sync needs a reconnect after withdrawal.
                assert!(!copy(&mut visit, "legacy").await);
                continue;
            }
            let MessageBody::ClipboardPolicy { generation } = read(&mut visit).await else { panic!() };
            assert_ne!(generation, 0);
            assert!(!copy(&mut visit, "in flight").await);
            visit.send(MessageBody::ClipboardPolicy { generation }).await;
            assert!(copy(&mut visit, "first").await);

            // A different process changes the saved policy twice between
            // reads. This session sees only the final enabled state.
            let store = HostStore::new(visit.runtime.store.dir()).unwrap();
            let state = store.load_state().unwrap();
            let other = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None);
            other.set_clipboard_allowed(false).await.unwrap();
            other.set_clipboard_allowed(true).await.unwrap();
            visit.runtime.refresh_state().await.unwrap();
            let MessageBody::ClipboardPolicy { generation: next } = read(&mut visit).await else { panic!() };
            assert_ne!(next, generation);
            visit.send(MessageBody::ClipboardPolicy { generation }).await;
            assert!(!copy(&mut visit, "stale echo").await);
            assert_eq!(visit.runtime.desktop.get_clipboard_text().unwrap().as_deref(), Some("first"));
            visit.send(MessageBody::ClipboardPolicy { generation: next }).await;
            assert!(copy(&mut visit, "second").await);
        }
    }

    #[tokio::test]
    async fn preview_requires_both_saved_and_in_memory_permission() {
        let visit = Visit::start(Capabilities::default()).await;
        let host = &visit.runtime;
        let hello = Hello {
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            capabilities: Capabilities::default(),
            session: None,
        };
        assert!(host.preview_pairing(&hello));
        host.set_control_enabled(false).await.unwrap();
        assert!(!host.preview_pairing(&hello));
        host.set_control_enabled(true).await.unwrap();
        assert!(host.preview_pairing(&hello));
        let saved = host.store.read_state().unwrap();
        let mut other = saved.clone();
        other.paired_clients[0].auth_token = "repaired".into();
        host.store.save_state(&other).unwrap();
        assert!(!host.preview_pairing(&hello));
        host.store.save_state(&saved).unwrap();
        assert!(host.revoke_client("visitor").await.unwrap());
        assert!(!host.preview_pairing(&hello));
        // A failed withdrawal write may leave old credentials on disk.
        host.store.save_state(&saved).unwrap();
        assert!(!host.preview_pairing(&hello));
    }

    fn reporting() -> [Capabilities; 2] {
        [
            Capabilities {
                control_state: true,
                ..Default::default()
            },
            // Released clients report their mode without saying so.
            Capabilities {
                desktop_input: true,
                ..Default::default()
            },
        ]
    }

    #[tokio::test]
    async fn a_late_view_only_report_announces_nothing_until_control_is_taken() {
        for capabilities in reporting() {
            let mut visit = Visit::start(capabilities).await;
            assert_eq!(visit.control().await, (false, 0), "not reported yet");
            // The client restores its display before it reports its mode.
            let display_id = visit.runtime.desktop.list_displays().unwrap()[0].id.clone();
            visit
                .send(MessageBody::SelectDisplay(SelectDisplay { display_id }))
                .await;
            assert_eq!(visit.control().await, (false, 0));
            let resumed = HostControlCommand::SetControlEnabled(true);
            visit.runtime.control_tx.send(resumed).unwrap();
            // The answer proves that the command was handled.
            while !matches!(
                read_message(&mut visit.stream).await.unwrap().unwrap().body,
                MessageBody::ControlState(_)
            ) {}
            assert_eq!(visit.control().await, (false, 0));

            visit.mode(false).await;
            assert_eq!(visit.control().await, (false, 0), "only watching");
            visit.mode(true).await;
            assert_eq!(visit.control().await, (true, 1), "announced");
            visit.mode(true).await;
            assert_eq!(visit.control().await, (true, 1), "announced once");
        }
    }

    #[tokio::test]
    async fn accepted_input_is_never_shown_as_watching() {
        for capabilities in reporting() {
            let mut visit = Visit::start(capabilities).await;
            assert_eq!(visit.control().await, (false, 0));
            let key = InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            };
            visit
                .send(MessageBody::InputEvent(InputEventMessage::display(1, key)))
                .await;
            assert_eq!(visit.control().await, (true, 1));
        }
    }

    #[tokio::test]
    async fn a_client_that_never_reports_is_announced_at_once() {
        let mut visit = Visit::start(Capabilities::default()).await;
        assert_eq!(visit.control().await, (true, 1));
        visit.mode(false).await;
        assert_eq!(visit.control().await, (false, 1));
        visit.mode(true).await;
        assert_eq!(visit.control().await, (true, 2));
    }
}

pub struct HostRuntime {
    lan_prompts: std::sync::Mutex<LanPrompts>,
    lan_slot: tokio::sync::Semaphore,
    pub store: HostStore,
    pub state: Mutex<HostState>,
    pub(crate) unsaved: std::sync::Mutex<Vec<Arc<Withdrawal>>>,
    pub(crate) saves: crate::policy::Saves,
    pub desktop: Arc<dyn DesktopBackend>,
    pub(crate) pairing_codes: std::sync::Mutex<PairingCodes>,
    pub(crate) temporary: std::sync::Mutex<crate::temporary::Temporary>,
    /// Permanent revocation independent of the pause/resume service switch.
    pub panel_closed: Option<tokio::sync::watch::Receiver<bool>>,
    pub approval_tx: Option<mpsc::Sender<PendingPairingApproval>>,
    pub active_session_client_id: Mutex<Option<String>>,
    pub(crate) desktop_session: std::sync::Mutex<Option<DesktopSession>>,
    pub control_tx: broadcast::Sender<HostControlCommand>,
    // The policy lock can see a complete off/on while the desktop loop
    // is busy. A device toggle must not reopen text ahead of that pause.
    pub(crate) text_epoch: tokio::sync::watch::Sender<u64>,
    #[cfg(test)]
    first_clipboard_event: Option<control_notice_tests::First>,
    pub updater: Option<crate::update::Prepare>,
    pub update_committed: tokio::sync::watch::Receiver<bool>,
    pub heartbeat_timeout: Duration,
    /// Service only. Changing the generation cancels even a blocked read/write.
    pub service_gate: Option<tokio::sync::watch::Sender<bool>>,
    pub service_clipboard: Option<crate::service_clipboard::ServiceClipboard>,
    pub addresses: tokio::sync::watch::Sender<HostAddresses>,
    pub video_stream_provider: Option<Arc<dyn VideoStreamProvider>>,
    /// Test override for probed Host HEVC 4:4:4 support (`None` runs the real local probe).
    pub office_chroma_444_override: Option<bool>,
    pub scene_source: Option<fn() -> Result<crate::scene::Source, String>>,
    pub audio_stream_provider: Option<Arc<dyn AudioStreamProvider>>,
    /// Service only: the dedicated display of the visitor with control.
    pub virtual_display: Option<Arc<crate::virtual_display::VirtualDisplays>>,
    /// Interval between desktop display topology polls in an active session.
    pub display_poll_interval: Duration,
    pub gamepad_source: Option<crate::gamepad::Open>,
    /// Lock it after `state`, never the other way round.
    pub(crate) gamepad: std::sync::Mutex<crate::gamepad::Pad>,
    #[cfg(target_os = "linux")]
    pub(crate) linux_share: Option<Arc<crate::linux::Portal>>,
    #[cfg(target_os = "linux")]
    pub(crate) on_demand: Option<crate::linux::OnDemand>,
    /// Only in the application.
    #[cfg(target_os = "linux")]
    pub(crate) system_sharing: Option<Arc<crate::linux::Sharing>>,
    #[cfg(target_os = "linux")]
    pub(crate) pairing_lock: Option<crate::config::FileLock>,
    pub terminals: crate::terminal::TerminalRegistry,
    pub remote_apps: crate::remote_app::RemoteAppRegistry,
    pub remote_app_backend: Arc<dyn crate::remote_app::RemoteAppBackend>,
    /// The SYSTEM agent uses bounded pipe replies and impersonates the file user.
    pub(crate) system_service: bool,
    pub file_transfers: crate::file_transfer::FileTransferRegistry,
    pub file_clipboard_offers: crate::file_transfer::FileClipboardOfferStore,
    pub image_transfers: crate::image_transfer::ImageTransfers,
    pub video_pressure: crate::file_transfer::VideoQueuePressure,
    pub(crate) snapshots: crate::snapshot::Snapshots,
    /// Optional sandbox root override for file transfer sessions (primarily for tests or restricted setups).
    pub file_transfer_root: Option<std::path::PathBuf>,
    /// Trusted Host-local STUN server configuration from `iroh.json`.
    pub(crate) stun_server: std::sync::Mutex<crate::webrtc::ice::StunConfig>,
    /// System power calls behind `SessionRequest::Power`. Tests replace
    /// this with a fake; production uses `crate::power::SystemPower`.
    pub power_executor: std::sync::Arc<dyn crate::power::PowerExecutor>,
}

impl HostRuntime {
    pub(crate) fn retry_nearby(&self, id: &str) {
        self.lan_prompts.lock().unwrap().retry = Some(id.to_owned());
    }

    pub fn new(
        store: HostStore,
        state: HostState,
        desktop: Arc<dyn DesktopBackend>,
        approval_tx: Option<mpsc::Sender<PendingPairingApproval>>,
    ) -> Self {
        let (control_tx, _) = broadcast::channel(32);
        let mut codes = PairingCodes::default();
        codes.host.set_access(state.control_enabled);
        for c in &state.paired_clients {
            let _ = codes.host.pairing_changed(crate::short_id::key(&c.client_id), true);
        }
        let simulated_desktop = desktop.simulated();
        #[cfg(target_os = "macos")]
        let (video_stream_provider, audio_stream_provider) = if simulated_desktop {
            (None, None)
        } else {
            (default_video_stream_provider(), default_audio_stream_provider())
        };
        #[cfg(not(target_os = "macos"))]
        let (video_stream_provider, audio_stream_provider) = (
            default_video_stream_provider(),
            default_audio_stream_provider(),
        );
        Self {
            store,
            state: Mutex::new(state),
            unsaved: Default::default(),
            saves: Default::default(),
            desktop,
            pairing_codes: std::sync::Mutex::new(codes),
            temporary: Default::default(),
            lan_prompts: Default::default(),
            lan_slot: tokio::sync::Semaphore::new(1),
            panel_closed: None,
            approval_tx,
            active_session_client_id: Mutex::new(None),
            desktop_session: Default::default(),
            control_tx,
            text_epoch: tokio::sync::watch::channel(1).0,
            #[cfg(test)]
            first_clipboard_event: None,
            updater: crate::update::registered(),
            update_committed: crate::update::installation().subscribe(),
            heartbeat_timeout: Duration::from_millis(DEFAULT_HEARTBEAT_TIMEOUT_MS as u64),
            service_gate: None,
            service_clipboard: None,
            addresses: tokio::sync::watch::channel(HostAddresses::default()).0,
            video_stream_provider,
            office_chroma_444_override: None,
            #[cfg(windows)]
            scene_source: Some(crate::scene::source),
            #[cfg(not(windows))]
            scene_source: None,
            audio_stream_provider,
            virtual_display: None,
            display_poll_interval: Duration::from_secs(2),
            gamepad_source: crate::gamepad::source(),
            gamepad: Default::default(),
            #[cfg(target_os = "linux")]
            linux_share: None,
            #[cfg(target_os = "linux")]
            on_demand: None,
            #[cfg(target_os = "linux")]
            system_sharing: None,
            #[cfg(target_os = "linux")]
            pairing_lock: None,
            terminals: crate::terminal::TerminalRegistry::new(Duration::from_millis(
                deskpane_protocol::TERMINAL_RETENTION_MS,
            )),
            remote_apps: crate::remote_app::RemoteAppRegistry::new(),
            remote_app_backend: crate::remote_app::create_default_remote_app_backend(
                simulated_desktop,
                false,
            ),
            system_service: false,
            file_transfers: crate::file_transfer::FileTransferRegistry::new(),
            file_clipboard_offers: crate::file_transfer::FileClipboardOfferStore::new(),
            image_transfers: Default::default(),
            video_pressure: crate::file_transfer::VideoQueuePressure::new(),
            snapshots: Default::default(),
            file_transfer_root: None,
            stun_server: std::sync::Mutex::new(crate::webrtc::ice::StunConfig::Default),
            power_executor: std::sync::Arc::new(crate::power::SystemPower),
        }
    }

    pub(crate) fn stun_server(&self) -> crate::webrtc::ice::StunConfig {
        self.stun_server.lock().unwrap().clone()
    }

    pub(crate) fn set_stun_server(&self, stun: crate::webrtc::ice::StunConfig) {
        *self.stun_server.lock().unwrap() = stun;
    }

    pub fn supports_office_chroma_444(&self) -> bool {
        if let Some(override_val) = self.office_chroma_444_override {
            return override_val;
        }
        static PROBED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *PROBED.get_or_init(deskpane_media_win::probe_hevc_444_support)
    }

    /// Returns whether the device was paired. After an error the device stays
    /// locked out of this Host, and calling this again retries the save.
    pub async fn revoke_client(&self, client_id: &str) -> Result<bool, String> {
        let mut revocations = self.unsaved_revocations(client_id);
        {
            let mut st = self.state.lock().await;
            {
                let key = crate::short_id::key(client_id);
                let mut codes = self.codes();
                if codes.checking.contains(&key) {
                    codes.change(key, false);
                }
            }
            let mut devices = self.pending_pairings();
            devices.retain(|c| c.client_id == client_id);
            if let Some(device) = Credential::of(&st, client_id) {
                if !devices.contains(&device) {
                    devices.push(device);
                }
            }
            for device in devices {
                revocations.push(self.withdraw(&mut st, Withdrawal::Pairing(device)));
            }
        }
        // Another process might already have replaced the credential. Take
        // it away before publishing the disk snapshot. Retries still name
        // only those credentials observed at the time of this request.
        self.include_saved_pairing(client_id, &mut revocations).await?;
        if revocations.is_empty() {
            #[cfg(target_os = "linux")]
            self.clean_unpaired(client_id.to_owned()).await?;
            return Ok(false);
        }
        let mut result = Ok(true);
        for revocation in revocations {
            result = result.and(self.persist(revocation).await.map(|()| true));
        }
        result
    }

    async fn device_permission(
        &self,
        id: &str,
        token: Option<&str>,
        enabled: bool,
        permission: fn(Credential) -> Withdrawal,
        grant: fn(&Credential, &mut HostState, u64) -> Option<()>,
    ) -> Result<bool, String> {
        let mut st = self.state.lock().await;
        if Credential::of(&st, id).is_none() {
            drop(st);
            self.refresh_state().await?;
            st = self.state.lock().await;
        }
        let Some(device) = Credential::of(&st, id).filter(|c| {
            (!enabled || st.paired_clients.iter().any(|client| c.matches(client)
                && client.kind == deskpane_protocol::code::Kind::App))
                && token.is_none_or(|t| constant_time_eq(c.auth_token.as_bytes(), t.as_bytes()))
        }) else {
            return Ok(false);
        };
        let withdrawal = permission(device.clone());
        if enabled {
            let revision = st.device_clipboard_revision(id);
            let generation = self.saves.register(withdrawal, None);
            drop(st);
            return self.change_state(Some(generation), move |latest| {
                grant(&device, latest, revision)
            }).await;
        }
        let pending = self.withdraw(&mut st, withdrawal);
        drop(st);
        self.persist(pending).await.map(|()| true)
    }

    /// Withholds terminals from a paired device, as earlier Hosts could. No
    /// switch does. Returns whether the device is paired.
    pub async fn set_terminal_enabled(
        &self,
        client_id: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        self.device_permission(client_id, None, enabled, Withdrawal::Terminal, |device, latest, _| {
            device.find(latest).map(|c| c.terminal_enabled = true)
        }).await
    }

    /// The same for file transfer.
    pub async fn set_file_transfer_enabled(
        &self,
        client_id: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        self.device_permission(client_id, None, enabled, Withdrawal::FileTransfer, |device, latest, _| {
            device.find(latest).map(|c| c.file_transfer_enabled = true)
        }).await
    }

    /// The same for the gamepad.
    pub async fn set_gamepad_enabled(
        &self,
        client_id: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        self.device_permission(client_id, None, enabled, Withdrawal::Gamepad, |device, latest, _| {
            device.find(latest).map(|c| c.gamepad_enabled = true)
        }).await
    }

    /// Clipboard sharing of one device, as chosen by the holder of this
    /// credential. Returns whether it is still paired.
    pub async fn set_clipboard_enabled(
        &self,
        client_id: &str,
        auth_token: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        self.device_permission(client_id, Some(auth_token), enabled,
            Withdrawal::DeviceClipboard, Credential::grant_clipboard).await
    }

    /// Check both the saved pairing and any unsaved withdrawal. Never
    /// create a missing state file or wait for the policy lock on the capture thread.
    fn preview_allowed(&self, hello: &deskpane_protocol::Hello) -> bool {
        #[cfg(windows)]
        if !deskpane_media_win::preview::unlocked() {
            return false;
        }
        if self.panel_closed.as_ref().is_some_and(|closed| *closed.borrow()) {
            return false;
        }
        self.preview_pairing(hello)
    }

    fn preview_pairing(&self, hello: &deskpane_protocol::Hello) -> bool {
        let Ok(mut saved) = self.store.read_state() else { return false };
        let Ok(mut state) = self.state.try_lock() else {return false};
        state.control_enabled && saved.control_enabled
            && paired(&mut state, hello).is_some()
            // Temporary sessions are never in the file.
            && (paired(&mut saved, hello).is_some()
                || state.temporary.iter().any(|c| c.client_id == hello.client_id))
    }

    pub(crate) fn checking_pairing(&self, id: &str) -> bool {
        self.codes().checking.contains(&crate::short_id::key(id))
    }

    fn invalid_pairing(&self, id: &str) -> &'static str {
        if self.checking_pairing(id) {
            "deskpane:pairing_verification_failed"
        } else {
            "deskpane:invalid_token"
        }
    }

    /// Checked when a terminal opens or resumes and again whenever pairing,
    /// permission or the remote control switch changes.
    pub(crate) async fn authorize_terminal(
        &self,
        hello: &deskpane_protocol::Hello,
    ) -> Result<(), crate::terminal::Rejection> {
        let st = self.state.lock().await;
        if self.panel_closed.as_ref().is_some_and(|closed| *closed.borrow()) {
            return Err((ErrorCode::ControlDisabled, "Host panel closed".into()));
        }
        let client = st
            .paired_clients
            .iter()
            .find(|c| c.client_id == hello.client_id)
            .filter(|c| constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes()))
            .ok_or_else(|| {
                (
                    ErrorCode::Unauthorized,
                    session_diagnostic(self.invalid_pairing(&hello.client_id), hello.capabilities.diagnostic_ids).into(),
                )
            })?;
        if !st.control_enabled {
            return Err((
                ErrorCode::ControlDisabled,
                "remote control is paused on this Host".into(),
            ));
        }
        if client.kind != deskpane_protocol::code::Kind::App || !client.terminal_enabled {
            return Err((
                ErrorCode::TerminalPermissionDenied,
                "terminal permission has not been granted to this device on the Host".into(),
            ));
        }
        Ok(())
    }

    /// Checked when a file transfer session opens and whenever pairing,
    /// file transfer permission, or the remote control switch changes.
    pub(crate) async fn authorize_file_transfer(
        &self,
        hello: &deskpane_protocol::Hello,
    ) -> Result<(), crate::file_transfer::Rejection> {
        let st = self.state.lock().await;
        if self.panel_closed.as_ref().is_some_and(|closed| *closed.borrow()) {
            return Err((ErrorCode::ControlDisabled, "Host panel closed".into()));
        }
        let client = st
            .paired_clients
            .iter()
            .find(|c| c.client_id == hello.client_id)
            .filter(|c| constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes()))
            .ok_or_else(|| {
                (
                    ErrorCode::Unauthorized,
                    session_diagnostic(self.invalid_pairing(&hello.client_id), hello.capabilities.diagnostic_ids).into(),
                )
            })?;
        if !st.control_enabled {
            return Err((
                ErrorCode::ControlDisabled,
                "remote control is paused on this Host".into(),
            ));
        }
        if client.kind != deskpane_protocol::code::Kind::App || !client.file_transfer_enabled {
            return Err((
                ErrorCode::FileTransferPermissionDenied,
                "file transfer permission has not been granted to this device on the Host".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn authorize_remote_app(
        &self,
        hello: &deskpane_protocol::Hello,
    ) -> Result<(), (ErrorCode, String)> {
        let diagnostic_ids = hello.capabilities.diagnostic_ids;
        let st = self.state.lock().await;
        if self
            .panel_closed
            .as_ref()
            .is_some_and(|closed| *closed.borrow())
        {
            return Err((ErrorCode::ControlDisabled, "Host panel closed".into()));
        }
        let client = st
            .paired_clients
            .iter()
            .find(|c| c.client_id == hello.client_id)
            .filter(|c| constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes()))
            .ok_or_else(|| {
                (
                    ErrorCode::Unauthorized,
                    session_diagnostic("deskpane:invalid_token", diagnostic_ids).into(),
                )
            })?;
        if !st.control_enabled {
            return Err((
                ErrorCode::ControlDisabled,
                session_diagnostic("host_paused", diagnostic_ids).into(),
            ));
        }
        if client.kind != deskpane_protocol::code::Kind::App {
            return Err((
                ErrorCode::Unauthorized,
                session_diagnostic("deskpane:invalid_token", diagnostic_ids).into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn file_clipboard_allowed(&self, hello: &deskpane_protocol::Hello) -> bool {
        self.file_clipboard_generation(hello).await != 0
    }

    pub(crate) async fn file_clipboard_generation(&self, hello: &deskpane_protocol::Hello) -> u64 {
        self.clipboard_generation(&mut *self.state.lock().await, hello, |c| c.clipboard_enabled && c.file_transfer_enabled)
    }

    /// Images need no permission beyond the clipboard itself.
    pub(crate) async fn image_clipboard_generation(&self, hello: &deskpane_protocol::Hello) -> u64 {
        self.image_generation_locked(&mut *self.state.lock().await, hello)
    }

    pub(crate) fn image_generation_locked(&self, state: &mut HostState, hello: &deskpane_protocol::Hello) -> u64 {
        self.clipboard_generation(state, hello, |c| c.clipboard_enabled)
    }

    fn clipboard_generation(
        &self,
        state: &mut HostState,
        hello: &deskpane_protocol::Hello,
        allowed: impl FnOnce(&PairedClient) -> bool,
    ) -> u64 {
        if !state.control_enabled || state.clipboard_blocked
            || !paired(state, hello).is_some_and(|c| allowed(c))
        {
            return 0;
        }
        // Anything from before a change of policy must not match later.
        match (self.clipboard_policy(state, &hello.client_id), &self.service_clipboard) {
            (0, _) => 0,
            (_, Some(relay)) => relay.generation(),
            (policy, None) => policy,
        }
    }

    pub(crate) fn stop_clipboard_source(&self, client: &str) {
        let mut slot = self.desktop_session.lock().unwrap();
        if let Some(visit) = slot.as_mut().filter(|v| v.clipboard_client.as_deref() == Some(client)) {
            visit.clipboard_client = None;
            if let Some(relay) = &self.service_clipboard {
                relay.requested(false);
            }
        }
    }

    fn clipboard_source_live(&self, client: &str) -> bool {
        self.desktop_session.lock().unwrap().as_ref()
            .is_some_and(|v| v.clipboard_client.as_deref() == Some(client))
    }

    // The relay captures its native boundary at requested(true). Subscribe
    // downstream first. Direct notifications have no tag, so replace their
    // cursor at every acquisition, including a rapid off/on between polls.
    // The caller then renews its `TextSamples`, if the desktop has them.
    async fn start_clipboard_source(
        &self,
        hello: &deskpane_protocol::Hello,
        changes: &mut broadcast::Receiver<String>,
    ) -> bool {
        let mut state = self.state.lock().await;
        if !state.control_enabled || !paired(&mut state, hello).is_some_and(|c| c.clipboard_enabled) {
            return false;
        }
        let mut slot = self.desktop_session.lock().unwrap();
        let Some(visit) = slot.as_mut() else { return false };
        if visit.clipboard_client.is_some() {
            return false;
        }
        *changes = changes.resubscribe();
        visit.clipboard_client = Some(hello.client_id.clone());
        if let Some(relay) = &self.service_clipboard {
            relay.requested(true);
        }
        true
    }

    // One step per falling edge under the state lock. Zero is terminal:
    // a live connection must never mistake a wrapped value for an old grant.
    pub(crate) fn revoke_text_control(&self) {
        self.text_epoch.send_modify(|epoch| *epoch = next_text_epoch(*epoch));
    }

    pub async fn set_control_enabled(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            return self
                .change_state(Some(self.saves.register(Withdrawal::Control, None)), move |latest| {
                    latest.control_enabled = true;
                    Some(())
                }).await
                .map(|_| ());
        }
        let pending = self.withdraw(&mut *self.state.lock().await, Withdrawal::Control);
        self.persist(pending).await
    }

    pub(crate) fn clipboard_policy(&self, state: &HostState, _client_id: &str) -> u64 {
        #[cfg(target_os = "linux")]
        if self.shares_through_portal() {
            return state.portal_clipboard_policy(_client_id);
        }
        if state.clipboard_blocked || self.service_clipboard.as_ref().is_some_and(|b| !b.allowed()) {
            0
        } else {
            state.shared_clipboard_policy(_client_id)
        }
    }

    pub(crate) async fn current_clipboard_policy(&self, client_id: &str) -> u64 {
        self.clipboard_policy(&*self.state.lock().await, client_id)
    }

    /// The same for the clipboard, for every device.
    pub async fn set_clipboard_allowed(&self, allowed: bool) -> Result<(), String> {
        if allowed {
            // A withdrawal takes effect in memory even if its save failed.
            // Reopening before the retry must persist that boundary too.
            let state = self.state.lock().await;
            let revision = state.clipboard_revision;
            let generation = self.saves.register(Withdrawal::Clipboard, None);
            drop(state);
            return self
                .change_state(Some(generation), move |latest| {
                    latest.clipboard_revision = latest.clipboard_revision.max(revision);
                    latest.clipboard_blocked = false;
                    Some(())
                }).await
                .map(|_| ());
        }
        let pending = self.withdraw(&mut *self.state.lock().await, Withdrawal::Clipboard);
        self.persist(pending).await
    }

    pub async fn select_display(&self, display_id: &str) -> Result<DisplayInfo, String> {
        #[cfg(target_os = "linux")]
        let displays = self.current_desktop().list_displays()?;
        #[cfg(not(target_os = "linux"))]
        let displays = self.desktop.list_displays()?;
        let found = displays
            .into_iter()
            .find(|d| d.id == display_id)
            .ok_or_else(|| format!("display '{display_id}' not found"))?;
        let selected = found.id.clone();
        self.change_state(None, move |latest| {
            latest.selected_display_id = Some(selected);
            Some(())
        }).await?;
        let _ = self
            .control_tx
            .send(HostControlCommand::SelectDisplay(found.id.clone()));
        Ok(found)
    }
}

/// Whether the credential of this connection is still the paired one, or that
/// of the temporary session.
pub(crate) fn paired<'a>(
    state: &'a mut HostState,
    hello: &deskpane_protocol::Hello,
) -> Option<&'a mut PairedClient> {
    state.temporary.iter_mut().chain(&mut state.paired_clients).find(|c| {
        c.client_id == hello.client_id
            && constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes())
    })
}

pub async fn handle_connection<S>(stream: S, runtime: Arc<HostRuntime>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handle_peer(stream, runtime, None, None).await;
}

// Reserve a separate client namespace for QUIC. Neither a TLS client nor a
// holder of another endpoint key can pair over or use an existing binding.
fn matches_peer(peer: Option<deskpane_iroh::EndpointId>, claimed: &str) -> bool {
    match peer {
        Some(id) => claimed == deskpane_iroh::device_id(id),
        None => !claimed.starts_with(deskpane_iroh::PREFIX),
    }
}

pub(crate) async fn handle_peer<S>(
    stream: S,
    runtime: Arc<HostRuntime>,
    iroh_conn: Option<deskpane_iroh::Connection>,
    route_ticket: Option<String>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handle_from(stream,runtime,iroh_conn,route_ticket,None).await
}

pub(crate) async fn handle_from<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S, runtime: Arc<HostRuntime>,
    iroh_conn: Option<deskpane_iroh::Connection>, route_ticket: Option<String>,
    arrival: Option<&Arrival>,
) {
    let mut closed = runtime.panel_closed.clone();
    if let Some(closed) = &mut closed {
        if *closed.borrow_and_update() {
            return;
        }
    }
    let cancelled = async {
        match closed {
            Some(mut closed) => { let _ = closed.changed().await; }
            None => std::future::pending::<()>().await,
        }
    };
    if let Some(gate) = &runtime.service_gate {
        let mut permit = gate.subscribe();
        if *permit.borrow() {
            tokio::select! {
                biased;
                _ = cancelled => (),
                _ = permit.changed() => (),
                _ = dispatch(&mut stream, runtime, iroh_conn, route_ticket, arrival) => (),
            }
        }
    } else {
        dispatch(&mut stream, runtime, iroh_conn, route_ticket, arrival).await;
    }
}

async fn dispatch<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    runtime: Arc<HostRuntime>,
    iroh_conn: Option<deskpane_iroh::Connection>,
    route_ticket: Option<String>,
    arrival: Option<&Arrival>,
) {
    if let Some(conn) = iroh_conn
        .as_ref()
        .filter(|c| c.alpn() == deskpane_iroh::approval::ALPN)
    {
        handle_lan(&mut stream, &runtime, conn).await;
        return;
    }
    if let Some(conn) = iroh_conn.as_ref().filter(|c| c.alpn() == crate::short_id::ALPN) {
        crate::short_id::serve(&mut stream, runtime, conn).await;
        return;
    }
    let ip = arrival.map(|arrival| arrival.ip);
    // Anybody can cause this over TCP as often as they like.
    let failed = |why: &str| match arrival {
        Some(arrival) => arrival.failed(why),
        None => tracing::warn!("{why}"),
    };
    // First message must be either PairRequest or Hello.
    let (first_msg,intent) =
        match tokio::time::timeout(Duration::from_secs(10), crate::short_id::initial(&mut stream,&runtime,ip,iroh_conn.as_ref().map(|c| c.remote_id()))).await {
            Ok(Ok(Some(msg))) => msg,
            Ok(Ok(None)) => return,
            Ok(Err(_)) => {
                failed("invalid initial message");
                let _ = write_message(
                    &mut stream,
                    &WireMessage::v1(MessageBody::Error(ErrorMessage {
                        code: ErrorCode::InvalidMessage,
                        message: "Invalid initial message".into(),
                        fatal: true,
                    })),
                )
                .await;
                return;
            }
            Err(_) => {
                failed("initial handshake timed out");
                return;
            }
        };

    let peer = iroh_conn.as_ref().map(|conn| conn.remote_id());
    let diagnostic_ids = matches!(&first_msg.body,
        MessageBody::Hello(hello) if hello.capabilities.diagnostic_ids);
    let identity_ok = match &first_msg.body {
        MessageBody::PairRequest(req) => peer.is_some() && matches_peer(peer, &req.client_id),
        MessageBody::Hello(hello) => matches_peer(peer, &hello.client_id),
        _ => true,
    };
    if !identity_ok {
        let _ = write_message(
            &mut stream,
            &WireMessage::v1(MessageBody::Error(ErrorMessage {
                code: ErrorCode::Unauthorized,
                message: session_diagnostic("deskpane:identity_invalid", diagnostic_ids).into(),
                fatal: true,
            })),
        )
        .await;
        return;
    }

    match first_msg.body {
        MessageBody::PairRequest(req) => {
            if arrival.is_some_and(|arrival| !arrival.keep()) {
                return;
            }
            // PairRequest is reserved for browser session keys on an authenticated connection.
            let Some(secret) = Secret::from_redeem_code(&req.pairing_code) else {
                let _ = write_message(&mut stream, &WireMessage::v1(MessageBody::Error(ErrorMessage {
                    code: ErrorCode::InvalidMessage,
                    message: session_diagnostic("deskpane:invalid_request", false).into(),
                    fatal: true,
                }))).await;
                return;
            };
            let answer = runtime.redeem_session(&req.client_id, &req.client_name, &secret).await
                .unwrap_or_else(|reason| deskpane_protocol::PairResponse {
                    approved: false,
                    host_id: String::new(),
                    host_name: String::new(),
                    auth_token: None,
                    reason: Some(reason.into()),
                    physical_interfaces: None,
                });
            let _ = write_message(&mut stream, &WireMessage::v1(MessageBody::PairResponse(answer))).await;
        }
        MessageBody::Hello(hello) => {
            #[cfg(feature = "browser-tests")]
            if let Some(conn) = &iroh_conn {
                for reason in ["revoked", "taken_over"] {
                    if runtime.drop_browser_frame(reason) {
                        conn.close(0u32.into(), reason.as_bytes());
                        return;
                    }
                }
            }
            let independent_session = matches!(
                hello.session,
                Some(
                    deskpane_protocol::SessionRequest::Terminal { .. }
                        | deskpane_protocol::SessionRequest::FileTransfer { .. }
                        | deskpane_protocol::SessionRequest::ClipboardImage { .. }
                        | deskpane_protocol::SessionRequest::AppCatalog
                        | deskpane_protocol::SessionRequest::RemoteApp { .. }
                        | deskpane_protocol::SessionRequest::Snapshot
                        | deskpane_protocol::SessionRequest::CheckSnapshot
                        | deskpane_protocol::SessionRequest::Power { .. }
                )
            );
            let (disconnect, mut stop) = tokio::sync::watch::channel(());
            let transport = iroh_conn.clone();
            let lost = async {
                match &transport {
                    Some(conn) => { conn.closed().await; }
                    None => std::future::pending::<()>().await,
                }
            };
            // Drop the whole session future, even during a blocked write. The
            // slot guard releases held input and stops both media streams.
            tokio::select! {
                biased;
                _ = lost, if !independent_session => (),
                _ = stop.changed(), if !independent_session => {
                    if let Some(c) = &transport {
                        let codes = runtime.codes();
                        let revoked = codes.live.as_ref().is_some_and(|(id, _, _)|
                            codes.revoked_desktop == Some(*id));
                        if revoked {
                            c.close(0u32.into(), b"revoked");
                        } else if codes.host.guest(*c.remote_id().as_bytes()).is_some_and(|g| g.taken_over()) {
                            c.close(0u32.into(), b"taken_over");
                        }
                    }
                },
                _ = handle_control_session(&mut stream, runtime.clone(), hello, iroh_conn, route_ticket, disconnect, intent, arrival) => (),
            }
        }
        _ => {
            let _ = write_message(
                &mut stream,
                &WireMessage::v1(MessageBody::Error(ErrorMessage {
                    code: ErrorCode::InvalidMessage,
                    message: session_diagnostic("deskpane:invalid_request", false).into(),
                    fatal: true,
                })),
            )
            .await;
        }
    }
}

struct NearbyApproval(Option<&'static str>, crate::policy::RouteCheck);

async fn ask(
    runtime: &HostRuntime,
    id: &str,
    name: &str,
    comparison: String,
    conn: deskpane_iroh::Connection,
) -> Decision {
    let Some(tx) = runtime.approval_tx.as_ref() else {
        return Decision::Unavailable;
    };
    let (responder, answer) = tokio::sync::oneshot::channel();
    let previous = deskpane_iroh::approval::verified_path(&conn);
    let request = PendingPairingApproval {
        verify: Box::new(move || deskpane_iroh::approval::approval_path(&conn, previous)),
        client_id: id.into(),
        client_name: name.into(),
        comparison,
        responder,
    };
    if let Err(err) = tx.try_send(request) {
        return match err {
            mpsc::error::TrySendError::Full(_) => Decision::Busy,
            mpsc::error::TrySendError::Closed(_) => Decision::Unavailable,
        };
    }
    match tokio::time::timeout(Duration::from_secs(60), answer).await {
        Ok(Ok(d)) => d,
        Ok(Err(_)) => Decision::Unavailable,
        Err(_) => Decision::Expired,
    }
}

#[derive(Default)]
struct LanPrompts {
    history: std::collections::VecDeque<Instant>,
    retry: Option<String>,
    reviewing: Option<(String, tokio::sync::oneshot::Sender<()>)>,
}

impl LanPrompts {
    // A broken link may never carry the old stream's FIN. A fresh proof
    // from the same authenticated peer can cancel only its own open prompt.
    fn interrupt(&mut self, id: &str) -> bool {
        self.reviewing
            .take_if(|(peer, _)| peer == id)
            .is_some_and(|(_, stop)| stop.send(()).is_ok())
    }
}

fn allow_prompt(prompts: &mut LanPrompts, now: Instant, id: &str) -> bool {
    let history = &mut prompts.history;
    while history
        .front()
        .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
    {
        history.pop_front();
    }
    if history.len() >= 3
        || prompts.retry.as_deref() != Some(id) && history
            .back()
            .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(8))
    {
        return false;
    }
    // Only the same authenticated peer can skip the spacing after a disconnect.
    prompts.retry = None;
    history.push_back(now);
    true
}

// Fail closed without disclosing host identity or credentials on an unverified path.
async fn reject_lan<S: AsyncWrite + Unpin>(stream: &mut S, reason: &'static str) {
    tracing::warn!(reason, "LAN pairing stopped");
    let _ = write_message(
        stream,
        &WireMessage::v1(MessageBody::PairResponse(deskpane_protocol::PairResponse {
            approved: false,
            host_id: String::new(),
            host_name: String::new(),
            auth_token: None,
            reason: Some(reason.into()),
            physical_interfaces: None,
        })),
    )
    .await;
}

async fn handle_lan<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    rt: &Arc<HostRuntime>,
    conn: &deskpane_iroh::Connection,
) {
    use deskpane_iroh::approval;
    use tokio::io::AsyncReadExt;
    if rt.approval_tx.is_none()
        || !rt.service_gate.as_ref().is_some_and(|s| *s.borrow())
    {
        return;
    }
    if let Err(reason) = approval::wait_lan(conn).await {
        return reject_lan(stream, reason).await;
    }
    let lost = approval::path_lost(conn);
    tokio::pin!(lost);
    let (name, tag) = tokio::select! {
        biased;
        _ = &mut lost => return reject_lan(stream, approval::ROUTE_CHANGED).await,
        result = tokio::time::timeout(Duration::from_secs(5), approval::receive(stream, conn)) => {
            match result {
                Ok(Some(request)) => request,
                _ => return reject_lan(stream, approval::REQUEST_INVALID).await,
            }
        }
    };
    let id = deskpane_iroh::device_id(conn.remote_id());
    let interrupted = rt.lan_prompts.lock().unwrap().interrupt(&id);
    let slot = if interrupted {
        tokio::time::timeout(Duration::from_secs(1), rt.lan_slot.acquire())
            .await.ok().and_then(Result::ok)
    } else {
        rt.lan_slot.try_acquire().ok()
    };
    let decision = if slot.is_none()
        || rt.active_session_client_id.lock().await.is_some()
        || rt
            .state
            .lock()
            .await
            .paired_clients
            .iter()
            .any(|p| p.client_id == id)
        || !allow_prompt(&mut rt.lan_prompts.lock().unwrap(), Instant::now(), &id)
    {
        Decision::Busy
    } else {
        let (stop, interrupted) = tokio::sync::oneshot::channel();
        rt.lan_prompts.lock().unwrap().reviewing = Some((id.clone(), stop));
        let pending = ask(rt, &id, &name, tag, conn.clone());
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = conn.closed() => Decision::RouteChanged,
            _ = stream.read_u8() => Decision::RouteChanged,
            _ = &mut lost => Decision::RouteChanged,
            result = &mut pending => result,
            _ = interrupted => Decision::RouteChanged,
        }
    };
    if decision == Decision::RouteChanged {
        rt.lan_prompts.lock().unwrap().retry = Some(id);
        drop(slot);
        return reject_lan(stream, approval::ROUTE_CHANGED).await;
    }
    let conn = conn.clone();
    let valid = move || match decision {
        Decision::Allow(path) => approval::approval_path(&conn, Some(path)) == Some(path),
        _ => approval::verified(&conn).is_some(),
    };
    complete_pairing(stream, rt, id, name, NearbyApproval(decision.reason(), Arc::new(valid))).await
}

/// Renames within the current step of this task. A slow disk then holds up only
/// this task: `block_in_place` hands the other work of the thread to another one.
/// It needs the multi-threaded runtime that every Host has, unlike most tests.
fn commit_here(staged: crate::config::Staged<()>) -> Result<(), crate::config::ConfigError> {
    use tokio::runtime::{Handle, RuntimeFlavor};
    if Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread {
        tokio::task::block_in_place(|| staged.commit())
    } else {
        staged.commit()
    }
}

async fn complete_pairing<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    runtime: &Arc<HostRuntime>,
    client_id: String,
    client_name: String,
    NearbyApproval(reason, check): NearbyApproval,
) {
    let current = runtime.state.lock().await;
    let host_id = current.host_id.clone();
    let host_name = current.host_name.clone();
    use crate::policy::{Handoff, Nearby, PairOutcome};
    use tokio::io::AsyncReadExt;
    let full = runtime.slots_reserved(&current, &client_id);
    let nearby_idle = || {
        if !check() || runtime.service_gate.as_ref().is_some_and(|gate| !*gate.borrow()) {
            return None;
        }
        let codes = runtime.codes();
        (codes.live.is_none() && !codes.session_key_guest && codes.reservation.is_none()).then_some(codes)
    };
    let retry = || runtime.retry_nearby(&client_id);
    if nearby_idle().is_none() {
        if reason.is_none() {
            retry();
        }
        drop(current);
        return reject_lan(stream, deskpane_iroh::approval::ROUTE_CHANGED).await;
    }
    if let Some(reason) = reason.or_else(|| full.then_some("pairing_device_limit")) {
        drop(current);
        return reject_lan(stream, reason).await;
    }

    if !current.control_enabled || runtime.service_gate.as_ref().is_some_and(|s| !*s.borrow()) {
        return;
    }
    // Reserve the slot and make the candidate revocable before unlocking.
    let token = generate_auth_token();
    let request = Arc::new(());
    let generation = runtime.saves.register(Withdrawal::Pairing(Credential {
        client_id: client_id.clone(), auth_token: token.clone(),
    }), Some(Arc::downgrade(&request)));
    drop(current);
    let client = PairedClient {
        kind: Default::default(),
        client_id: client_id.clone(),
        client_name: client_name.clone(),
        auth_token: token.clone(),
        // The client reports its own choice when it connects.
        clipboard_enabled: false,
        gamepad_enabled: true,
        gamepad_revision: 0,
        terminal_enabled: true,
        file_transfer_enabled: true,
        paired_at_unix: now_unix_secs(),
    };
    let response = WireMessage::v1(MessageBody::PairResponse(deskpane_protocol::PairResponse {
        approved: true,
        host_id,
        host_name,
        auth_token: Some(token),
        reason: None,
        // Always send the list (possibly empty) on approval: an empty
        // list is authoritative and clears stale wake records.
        physical_interfaces: tokio::task::spawn_blocking(crate::power::physical_interfaces)
            .await
            .ok(),
    }));
    // The transaction outlives the request to roll back an undelivered grant.
    let (ready, handoff) = tokio::sync::oneshot::channel();
    let nearby = Nearby { check: check.clone(), ready };
    let host = runtime.clone();
    let grant = generation.clone();
    let mut saved = tokio::spawn(async move { host.pair(client, nearby, grant).await });
    let result = tokio::select! {
        biased;
        _ = stream.read_u8() => {
            // Before commit there is no rollback to restore the retry.
            retry();
            return;
        }
        Some((Handoff { staged, receipt }, current)) = async {
            let offer = handoff.await.ok()?;
            Some((offer, runtime.state.lock().await))
        } => {
            // Never hold the state lock across a disk or network wait. The
            // device is only listed once this is decided. Should it be back
            // before that, `saves.pairing` makes it wait.
            let open = !generation.revoked() && current.control_enabled && nearby_idle().is_some();
            drop(current);
            // From here to the receipt nothing may await. Otherwise a request
            // cancelled in between leaves a saved pairing that nobody received,
            // and it survives if the Host exits before the rollback. That is
            // also why this one rename runs here and not on the disk worker.
            let outcome = if !open {
                drop(staged);
                PairOutcome::RouteChanged
            } else if let Err(e) = commit_here(staged) {
                tracing::error!("failed to save paired client: {e}");
                PairOutcome::Failed
            } else if let Some(_idle) = nearby_idle() {
                // Keep the desktop idle through the nonblocking write. The
                // grant lock also excludes cancellation during that write.
                match runtime.saves.send_if_valid(&generation, || {
                    deskpane_protocol::encode_frame(&response).is_ok_and(|bytes| {
                        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                        matches!(std::pin::Pin::new(&mut *stream).poll_write(&mut cx, &bytes),
                            std::task::Poll::Ready(Ok(n)) if n == bytes.len())
                    })
                }) {
                    None => PairOutcome::RouteChanged,
                    Some(true) => PairOutcome::Saved,
                    Some(false) => PairOutcome::Undelivered,
                }
            } else {
                PairOutcome::RouteChanged
            };
            let _ = receipt.send(outcome);
            // Publication or rollback continues even if the peer has left.
            tokio::select! {
                _ = stream.read_u8() => return,
                result = saved => result,
            }
        }
        result = &mut saved => result,
    };
    drop(request);
    drop(generation);
    match result.unwrap_or_else(|e| Err(e.to_string())) {
        Ok(PairOutcome::Saved) => {}
        Ok(PairOutcome::Undelivered) => return,
        Ok(PairOutcome::RouteChanged) => {
            retry();
            return reject_lan(stream, deskpane_iroh::approval::ROUTE_CHANGED).await;
        }
        failure => {
            if let Err(e) = failure {
                tracing::error!("failed to save paired client: {e}");
            }
            retry();
            return reject_lan(stream, "pairing_save_failed").await;
        }
    }
    tracing::info!(%client_id, %client_name, "approved pairing request");
}

fn next_text_epoch(epoch: u64) -> u64 {
    if epoch == 0 { 0 } else { epoch.checked_add(1).unwrap_or(0) }
}

// Do not hold a policy lock while waiting for the transport. A complete
// frame already submitted cannot be recalled. Abandon the stream if only
// its prefix left before revocation, rather than completing it under a new grant.
async fn write_text_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &WireMessage,
    epoch: u64,
    current: &tokio::sync::watch::Sender<u64>,
) -> Result<(), deskpane_protocol::FrameError> {
    use std::task::Poll;
    use tokio::io::AsyncWriteExt;
    let frame = deskpane_protocol::encode_frame(msg)?;
    let mut sent = 0;
    let mut change = current.subscribe();
    while sent < frame.len() {
        let n = tokio::select! {
            biased;
            _ = change.changed() => None,
            n = std::future::poll_fn(|cx| {
                let guard = current.borrow();
                if *guard != epoch {
                    return Poll::Ready(None);
                }
                std::pin::Pin::new(&mut *writer).poll_write(cx, &frame[sent..]).map(Some)
            }) => n,
        };
        match n {
            None if sent == 0 => return Ok(()),
            None => return Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted).into()),
            Some(Ok(0)) => return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into()),
            Some(n) => sent += n?,
        }
    }
    writer.flush().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn refresh_clipboard_queue(
    latest: u64,
    policy: &mut u64,
    confirmed_policy: &mut u64,
    outbound: &mut PrioritizedOutboundQueue,
    images: &mut crate::session_images::SessionImages,
    check_clipboard: &mut bool,
    clipboard: &mut ClipboardCoordinator,
    clipboard_rx: &mut broadcast::Receiver<String>,
    live_policy: bool,
) -> bool {
    if latest != *policy {
        *policy = latest;
        *confirmed_policy = 0;
        outbound.discard_clipboard_text();
        outbound.discard_clipboard_images();
        images.doubt();
        *check_clipboard = true;
        clipboard.reset_for_new_session();
        *clipboard_rx = clipboard_rx.resubscribe();
        if live_policy && !outbound.push(WireMessage::v1(MessageBody::ClipboardPolicy {
            generation: *policy,
        })) {
            return false;
        }
    }
    true
}

fn confirm_clipboard_policy(generation: u64, policy: u64, confirmed_policy: &mut u64) {
    if generation == policy {
        *confirmed_policy = generation;
    }
}

fn remote_text_allowed(
    runtime: &HostRuntime,
    state: &mut HostState,
    hello: &deskpane_protocol::Hello,
    clipboard_enabled: bool,
    confirmed_policy: u64,
) -> bool {
    clipboard_enabled && confirmed_policy != 0
        && confirmed_policy == runtime.clipboard_policy(state, &hello.client_id)
        && paired(state, hello).is_some_and(|c| c.clipboard_enabled)
}

async fn local_copy_allowed(
    runtime: &HostRuntime,
    client_id: &str,
    clipboard_enabled: bool,
    policy: u64,
    live_policy: bool,
    confirmed_policy: u64,
) -> bool {
    clipboard_enabled && policy != 0 && (live_policy || confirmed_policy == policy)
        && runtime.current_clipboard_policy(client_id).await == policy
}

/// Whether the user copied something that this session has yet to look at.
/// Nobody takes copies from the relay while `sharing` is off.
fn copies_queued(
    sharing: bool,
    relay: &Option<broadcast::Receiver<(u64, LocalCopy)>>,
    files: &Option<broadcast::Receiver<Vec<std::path::PathBuf>>>,
) -> bool {
    sharing && relay.as_ref().is_some_and(|rx| !rx.is_empty())
        || files.as_ref().is_some_and(|rx| !rx.is_empty())
}

pub(crate) async fn queue_local_text(
    clipboard: &mut ClipboardCoordinator,
    images: &mut crate::session_images::SessionImages,
    outbound: &mut PrioritizedOutboundQueue,
    host_id: &str,
    text: String,
    allowed: bool,
) {
    if clipboard.is_news(&text) {
        for body in images.local_text(clipboard).await {
            outbound.push(WireMessage::v1(body));
        }
    }
    if let Some(update) = clipboard.handle_local_change(host_id, text, allowed) {
        outbound.push(WireMessage::v1(MessageBody::ClipboardUpdate(update)));
    }
}

fn queued_text<'a>(
    samples: &'a Option<TextSamples>,
    changes: &'a broadcast::Receiver<String>,
) -> &'a dyn TextQueue {
    match samples {
        Some(samples) => samples,
        None => changes,
    }
}

/// Keep only the latest waiter per setting. Cancelling the waiter does
/// not interrupt an already submitted disk transaction. Dropping the last
/// handle on disconnect lets that setting finish.
async fn start_save(
    pending: &mut Option<tokio::task::JoinHandle<()>>,
    save: impl std::future::Future<Output = Result<bool, String>> + Send + 'static,
) -> tokio::sync::oneshot::Receiver<bool> {
    if let Some(previous) = pending.take() {
        previous.abort();
        let _ = previous.await;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut work = Box::pin(async move {
        let result = save.await;
        if let Err(e) = &result {
            tracing::warn!("could not save session setting: {e}");
        }
        let _ = tx.send(matches!(result, Ok(true)));
    });
    tokio::select! {
        biased;
        () = &mut work => (),
        () = std::future::ready(()) => { *pending = Some(tokio::spawn(work)); }
    }
    rx
}

/// Chosen only after authenticating the credential against Host state.
/// A paired browser owns a normal paired desktop slot, with browser media
/// and input limits. It never gains app services through Hello flags.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Guest,
    Browser,
    App,
}

impl Access {
    fn authenticated(temporary: bool, client: &PairedClient) -> Self {
        if temporary {
            Self::Guest
        } else if client.kind == deskpane_protocol::code::Kind::Browser {
            Self::Browser
        } else {
            Self::App
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_control_session<S>(
    stream: &mut S,
    runtime: Arc<HostRuntime>,
    hello: deskpane_protocol::Hello,
    iroh_conn: Option<deskpane_iroh::Connection>,
    route_ticket: Option<String>,
    disconnect: tokio::sync::watch::Sender<()>,
    intent: crate::short_id::Intent,
    arrival: Option<&Arrival>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let diagnostic_ids = hello.capabilities.diagnostic_ids;
    let diagnostic = |id| session_diagnostic(id, diagnostic_ids).to_owned();
    // 1. Verify paired client identity & token against the saved state, which
    // another process may have changed. Subscribe under the same lock: every
    // later revocation is seen, and none that led to this pairing.
    let verified = {
        // A guest is never on disk. A pending device write must not
        // postpone a guest reconnect until that write completes.
        // Only a credential known in memory, paired or about to be, may queue
        // a disk refresh. External additions arrive via the policy watcher.
        let mut st = runtime.state.lock().await;
        let matches = |c: &crate::config::PairedClient| c.client_id == hello.client_id
            && constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes());
        let visitor = st.temporary.iter().any(matches);
        let known = st.paired_clients.iter().any(matches)
            || runtime.saves.pairing(&hello.client_id, &hello.auth_token);
        // The token is right, so what follows may take its time.
        if (visitor || known) && arrival.is_some_and(|arrival| !arrival.admitted()) {
            return;
        }
        let refreshed = if !visitor && known {
            drop(st);
            let result = runtime.refresh_state().await;
            st = runtime.state.lock().await;
            result
        } else { Ok(()) };
        // A disk check temporarily hides the credential even from the
        // in-memory list. Only a completed decision can invalidate the token.
        let checking = runtime.checking_pairing(&hello.client_id);
        let client_flags =
            paired(&mut st, &hello).filter(|_| !checking).and_then(|c| {
                let access = Access::authenticated(visitor, c);
                (access == Access::App || matches!(hello.session, None | Some(deskpane_protocol::SessionRequest::Desktop)))
                    .then_some((access == Access::App && c.clipboard_enabled,
                        access == Access::App && c.file_transfer_enabled, access))
            });
        match (refreshed, client_flags) {
            (Err(e), _) => {
                tracing::warn!("cannot read the saved pairings: {e}");
                Err("deskpane:pairing_verification_failed")
            }
            (Ok(()), None) if checking => Err("deskpane:pairing_verification_failed"),
            (Ok(()), None) => Err("deskpane:invalid_token"),
            (Ok(()), Some((clipboard_enabled, file_transfer_enabled, access))) => Ok((
                runtime.control_tx.subscribe(),
                *runtime.text_epoch.borrow(),
                st.host_id.clone(),
                st.host_name.clone(),
                st.control_enabled,
                clipboard_enabled,
                file_transfer_enabled,
                st.selected_display_id.clone(),
                access,
            )),
        }
    };
    let (
        control_rx,
        mut text_epoch,
        host_id,
        host_name,
        mut host_control_enabled,
        mut clipboard_enabled,
        mut file_transfer_enabled,
        preferred_display_id,
        access,
    ) = match verified {
        Ok(verified) => verified,
        Err(message) => {
            let _ = write_message(
                stream,
                &WireMessage::v1(MessageBody::Error(ErrorMessage {
                    code: ErrorCode::Unauthorized,
                    message: diagnostic(message),
                    fatal: true,
                })),
            )
            .await;
            return;
        }
    };

    // Terminal connections never take the desktop control slot or initialize
    // displays, capture, audio, input injection, or clipboard bridging.
    if let Some(deskpane_protocol::SessionRequest::Terminal { cols, rows, resume }) =
        hello.session.clone()
    {
        crate::terminal::handle_terminal_session(
            stream,
            runtime,
            hello,
            crate::terminal::TerminalOpen { cols, rows, resume },
            control_rx,
        )
        .await;
        return;
    }

    // Independent file transfer sessions never take the desktop control slot or
    // initialize displays, capture, audio, input injection, or desktop clipboard.
    if let Some(deskpane_protocol::SessionRequest::FileTransfer { root_hint }) =
        hello.session.clone()
    {
        crate::file_transfer::handle_file_transfer_session(
            stream,
            runtime,
            hello,
            root_hint,
            control_rx,
        )
        .await;
        return;
    }

    // One image of the desktop session that this client already has.
    if let Some(deskpane_protocol::SessionRequest::ClipboardImage { update_id, direction }) =
        hello.session.clone()
    {
        crate::image_transfer::serve(stream, &runtime, hello, update_id, direction).await;
        return;
    }

    // Lightweight catalog query for authorized applications and attachable running windows.
    if matches!(
        hello.session,
        Some(deskpane_protocol::SessionRequest::AppCatalog)
    ) {
        crate::remote_app::handle_app_catalog_session(stream, runtime, hello, control_rx).await;
        return;
    }

    // Isolated single-application session bound to one independent main window.
    if let Some(deskpane_protocol::SessionRequest::RemoteApp { target, stream_id }) =
        hello.session.clone()
    {
        crate::remote_app::handle_remote_app_session(
            stream,
            runtime,
            hello,
            target,
            stream_id,
            iroh_conn,
            route_ticket,
            control_rx,
        )
        .await;
        return;
    }

    // One blurred preview for the device page. Needs no desktop session.
    if matches!(hello.session, Some(deskpane_protocol::SessionRequest::Snapshot | deskpane_protocol::SessionRequest::CheckSnapshot)) {
        crate::snapshot::serve(stream, &runtime, &hello).await;
        return;
    }
    // One shutdown or sleep request for a paired app client. The verified
    // gate above already refuses guests and browsers for this session.
    if matches!(hello.session, Some(deskpane_protocol::SessionRequest::Power { .. })) {
        crate::power::serve(stream, &runtime, &hello).await;
        return;
    }

    // The client has to learn what to do about it, also an earlier version.
    #[cfg(target_os = "linux")]
    let sharing_refused = |id| {
        WireMessage::v1(MessageBody::Error(ErrorMessage {
            code: ErrorCode::Unauthorized,
            // Older apps can recognize other diagnostics but still expect
            // this refusal as plain English. Browsers translate the IDs.
            message: session_diagnostic(id, diagnostic_ids && access != Access::App).into(),
            fatal: true,
        }))
    };
    #[cfg(target_os = "linux")]
    if let Some(sharing) = &runtime.system_sharing {
        if let Some(reason) = sharing.refusal(&hello, iroh_conn.is_some()) {
            let _ = write_message(stream, &sharing_refused(reason)).await;
            return;
        }
    }

    // Local portal policy is scoped to one paired iroh identity.
    // Independent PTYs have already branched off under their own policy.
    #[cfg(target_os = "linux")]
    if (runtime.linux_share.is_some() || runtime.on_demand.is_some())
        && (!host_control_enabled
            || iroh_conn.is_none()
            || runtime
                .linux_share
                .as_ref()
                .is_some_and(|p| !p.allows(&hello.client_id))
            || runtime
                .on_demand
                .as_ref()
                .is_some_and(|p| !p.allows(&hello)))
    {
        let _ = write_message(
            stream,
            &WireMessage::v1(MessageBody::Error(ErrorMessage {
                code: ErrorCode::Unauthorized,
                message: diagnostic("deskpane:sharing_required"),
                fatal: true,
            })),
        )
        .await;
        return;
    }

    let disconnected = disconnect.subscribe();
    let lease = match crate::short_id::acquire(&runtime, &hello, &intent, disconnect.clone(), stream).await {
        Ok(id) => id,
        Err(reason) => {
            use crate::short_id::Refusal;
            let (code, message) = match reason {
                Refusal::Guest(name) => {
                    let _ = crate::short_id::write_json(stream, serde_json::json!({
                        "version":1,"type":"error","payload":{"code":"session_busy","fatal":true,
                        "message":diagnostic("deskpane:control_busy"),"holder":"guest","name":name}
                    })).await;
                    return;
                }
                Refusal::Paused => (ErrorCode::ControlDisabled,diagnostic("host_paused")),
                Refusal::Busy => (ErrorCode::SessionBusy,diagnostic("deskpane:control_busy")),
                Refusal::Taken => (ErrorCode::SessionBusy,"taken_over".into()),
                Refusal::Denied => (ErrorCode::Unauthorized,diagnostic(runtime.invalid_pairing(&hello.client_id))),
            };
            let _ = write_message(stream,&WireMessage::v1(MessageBody::Error(ErrorMessage {
                code, message, fatal:true,
            }))).await;
            return;
        }
    };
    let desktop_id = Uuid::new_v4().to_string();
    {
        *runtime.desktop_session.lock().unwrap() = Some(DesktopSession {
            id: desktop_id.clone(),
            started: Instant::now(),
            controlled_since: None,
            acquisition: 0,
            clipboard_client: None,
            stop: disconnect,
        });
    }
    let shared_held = Arc::new(std::sync::Mutex::new(InputStateTracker::default()));
    let shared_gamepad_claim: Arc<std::sync::Mutex<Option<crate::gamepad::Claim>>> =
        Arc::new(std::sync::Mutex::new(None));
    let partial_command = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let read_started_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let display_grant = crate::virtual_display::DisplayGrant::default();
    let desktop_revoke_hook: crate::remote_app::ControlRevokeHook = {
        let held = shared_held.clone();
        let desktop = runtime.desktop.clone();
        let rt_hook = Arc::downgrade(&runtime);
        let gamepad_claim = shared_gamepad_claim.clone();
        let grant = display_grant.clone();
        Arc::new(move || {
            grant.set(false);
            let claim = *gamepad_claim.lock().unwrap();
            if let (Some(claim), Some(rt)) = (claim, rt_hook.upgrade()) {
                let Ok(mut pad) = rt.gamepad.try_lock() else {
                    return false;
                };
                pad.update(claim, None);
            }
            InputStateTracker::release_for_handoff(&held, desktop.as_ref())
        })
    };
    let mut desktop_control_rx = runtime.remote_apps.register_desktop_with_hook(
        &desktop_id,
        &hello.client_id,
        desktop_revoke_hook,
    );
    let (init_ctrl, init_gen) = desktop_control_rx.borrow().clone();
    let mut desktop_has_control = init_ctrl.as_deref() == Some(hello.client_id.as_str());
    let mut desktop_control_gen = init_gen;

    // Guard to always clear active session slot and stop video/audio streaming on exit.
    struct SessionSlotGuard {
        lease: Option<deskpane_host_core::Id>,
        desktop_id: String,
        client_id: String,
        senders: Vec<tokio::task::AbortHandle>,
        runtime: Arc<HostRuntime>,
        desktop: Arc<dyn DesktopBackend>,
        held: Arc<std::sync::Mutex<InputStateTracker>>,
        /// The video input token that everything held was accepted with.
        input_epoch: Option<u32>,
        /// The desktop everything held was accepted on, for non-independent
        /// sessions whose health carries no token.
        held_desktop: Option<u64>,
        /// This session's own claim, if it may use the gamepad.
        gamepad: Option<crate::gamepad::Claim>,
        active_video: Option<ActiveVideoStream>,
        active_audio: Option<ActiveAudioStream>,
        /// Most recent audio start instance whose terminal status was
        /// handled, so a replayed or delayed terminal status from it
        /// is not forwarded or acted on twice.
        last_audio_instance: u64,
        /// Whether that instance was ended by an explicit stop, in
        /// which case its queued terminal error must not be forwarded
        /// as a second notification.
        last_audio_stopped: bool,
    }
    impl SessionSlotGuard {
        fn begin_cleanup(&self) {
            let mut codes = self.runtime.codes();
            codes.cleanup_started.get_or_insert_with(Instant::now);
            if let Some(id) = self.lease {
                codes.host.disconnected(crate::directory::now(), id);
            }
        }
    }
    impl Drop for SessionSlotGuard {
        fn drop(&mut self) {
            let lease = self.lease;
            self.begin_cleanup();
            if let Some(video) = self.active_video.take() {
                video.stop();
            }
            if let Some(audio) = self.active_audio.take() {
                audio.stop();
            }
            if let Some(bridge) = &self.runtime.service_clipboard {
                bridge.requested(false);
                bridge.want_images(false);
            }
            self.runtime.file_clipboard_offers.clear_all();
            self.runtime.image_transfers.withdraw();
            if let Some(claim) = self.gamepad {
                self.runtime.gamepad.lock().unwrap().release(claim);
            }
            self.held.lock().unwrap().release_all(self.desktop.as_ref());
            self.runtime
                .remote_apps
                .unregister_desktop(&self.desktop_id, &self.client_id);
            #[cfg(target_os = "linux")]
            self.runtime.end_linux_share(None);
            let rt = self.runtime.clone();
            let mut senders = std::mem::take(&mut self.senders);
            tokio::spawn(async move {
                // abort() requests cancellation. The old pump must have
                // actually exited before the desktop changes hands.
                while senders.iter().any(|task| !task.is_finished()) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    senders.retain(|task| !task.is_finished());
                }
                #[cfg(test)]
                {
                    let cleanup = rt.codes().cleanup.take();
                    if let Some(wait) = cleanup { let _ = wait.await; }
                }
                let mut active = rt.active_session_client_id.lock().await;
                let mut codes = rt.codes();
                if codes.live.as_ref().map(|(id,..)| *id) != lease {return}
                *rt.desktop_session.lock().unwrap() = None;
                *active = None;
                codes.session_key_guest = false;
                codes.cleanup_started = None;
                if let Some(id) = lease {
                    codes.live = None;
                    if let Some(next) = codes.host.closed(crate::directory::now(), id) {
                        if codes.reservation != Some(next) {
                            codes.host.closed(crate::directory::now(), next);
                        }
                    }
                }
            });
        }
    }
    impl SessionSlotGuard {
        fn track(&mut self, task: tokio::task::AbortHandle) {
            self.senders.retain(|sender| !sender.is_finished());
            self.senders.push(task);
            #[cfg(test)]
            { self.runtime.codes().tracked = self.senders.len(); }
        }

        /// Accepts input. Independent sessions rebind on a token or
        /// desktop change; non-independent sessions rebind on a desktop
        /// change only, so a same-desktop media restart (new epoch)
        /// does not release keys held across it.
        fn hold(&mut self, epoch: Option<u32>, desktop: Option<u64>, independent: bool) {
            if hold_releases(independent, epoch, desktop, self.input_epoch, self.held_desktop) {
                self.release_input();
            }
            self.input_epoch = epoch;
            self.held_desktop = desktop;
        }

        /// Releases everything this session holds down, on every device.
        /// Takes `&self`: it only touches the shared held tracker and
        /// the gamepad claim, so it can run while the video stream
        /// borrowed from the slot is still being consulted.
        fn release_input(&self) -> usize {
            if let Some(claim) = self.gamepad {
                self.runtime.gamepad.lock().unwrap().update(claim, None);
            }
            self.held.lock().unwrap().release_all(self.desktop.as_ref())
        }

        fn stop_direct(&mut self) {
            self.release_input();
            self.input_epoch = None;
            if let Some(video) = self.active_video.take() { video.stop(); }
            if let Some(audio) = self.active_audio.take() {
                self.last_audio_instance = audio.generation;
                self.last_audio_stopped = true;
                audio.stop();
            }
        }

        /// The same for a changed display. Input sent for the old one is void.
        fn retire_input(&mut self) {
            self.release_input();
            if let Some(video) = &self.active_video {
                video.retire_input();
            }
        }
    }
    let mut slot_guard = SessionSlotGuard {
        lease,
        desktop_id: desktop_id.clone(),
        client_id: hello.client_id.clone(),
        senders: Vec::new(),
        runtime: runtime.clone(),
        desktop: runtime.desktop.clone(),
        held: shared_held,
        input_epoch: None,
        held_desktop: None,
        gamepad: None,
        active_video: None,
        active_audio: None,
        last_audio_instance: 0,
        last_audio_stopped: false,
    };

    let providers = (
        runtime.video_stream_provider.clone(),
        runtime.audio_stream_provider.clone(),
    );
    #[cfg(target_os = "linux")]
    let (providers, linux_share) = if runtime.on_demand.is_some() || runtime.system_sharing.is_some() {
        // No pipelining before Welcome. EOF cancels even an open consent
        // dialog. A sparse Ping keeps QUIC alive during human interaction.
        use tokio::io::AsyncReadExt;
        let pending = async {
            match (&runtime.system_sharing, &runtime.on_demand) {
                (Some(sharing), _) => sharing.request(&runtime, &hello).await.map_err(sharing_refused),
                (_, Some(policy)) => policy.request(&runtime, &hello).await.map_err(|_| {
                    WireMessage::v1(MessageBody::Error(ErrorMessage {
                        code: ErrorCode::Unauthorized,
                        message: diagnostic("deskpane:kde_denied"),
                        fatal: true,
                    }))
                }),
                _ => unreachable!(),
            }
        };
        tokio::pin!(pending);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
        heartbeat.tick().await;
        let result = loop {
            tokio::select! {
                biased;
                _ = stream.read_u8() => return,
                result = &mut pending => break result,
                _ = heartbeat.tick() => {
                    let ping = WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {seq: 0, sent_at_ms: 0}));
                    if write_message(stream, &ping).await.is_err() { return; }
                }
            }
        };
        let portal = match result {
            Ok(portal) => portal,
            Err(refusal) => {
                let _ = write_message(stream, &refusal).await;
                return;
            }
        };
        slot_guard.desktop = portal.clone();
        let video = Some(portal.clone() as Arc<dyn VideoStreamProvider>);
        let audio = portal
            .audio
            .then(|| portal.clone() as Arc<dyn AudioStreamProvider>);
        ((video, audio), Some(portal))
    } else {
        (providers, runtime.linux_share.clone())
    };
    let (video_provider, audio_provider) = providers;
    let audio_provider = audio_provider.filter(|_| {
        runtime.codes().host.guest(crate::short_id::key(&hello.client_id)).is_none_or(|g| g.audio)
    });
    let desktop = slot_guard.desktop.clone();
    #[cfg(target_os = "macos")]
    let (video_provider, audio_provider) =
        crate::macos::session_media(desktop.as_ref(), video_provider, audio_provider);
    let mut displays = desktop.list_displays().unwrap_or_default();
    let mut selected_display_id =
        resolve_selected_display_id(&displays, preferred_display_id.as_deref());
    let mut layout_revision: u64 = 1;

    let session_id = Uuid::new_v4().to_string();
    let bridge = runtime.service_clipboard.as_ref();
    let supports_desktop_input = desktop.desktop_control_supported();
    let mac_desktop = desktop.macos_capability().is_some();
    let supports_clipboard = access == Access::App && desktop.clipboard_supported()
        && (runtime.service_gate.is_none()
            || (hello.capabilities.clipboard_text && bridge.is_some()));
    #[cfg(target_os = "linux")]
    let supports_clipboard = supports_clipboard && (linux_share.is_none()
        || (hello.capabilities.clipboard_text && hello.capabilities.keyboard
            && hello.capabilities.mouse_absolute && hello.capabilities.desktop_input
            && hello.capabilities.video_visibility));
    let supports_video_stream = iroh_conn.is_some() && video_provider.is_some();
    let supports_audio_stream = iroh_conn.is_some() && audio_provider.is_some();
    // HEVC reference recovery is advertised only when the video backend
    // actually services it. An H.264-only backend (macOS VideoToolbox)
    // keeps ordinary keyframe requests, never a recovery controller.
    let backend_hevc_recovery = video_provider
        .as_ref()
        .is_some_and(|provider| provider.supports_hevc_recovery());
    let backend_max_fps = video_provider
        .as_ref()
        .map_or(deskpane_media_win::pipeline::MAX_FPS, |provider| provider.max_fps());
    let supports_hevc_recovery = hello.capabilities.hevc_recovery && backend_hevc_recovery;
    #[cfg(target_os = "linux")]
    let supports_hevc_recovery = supports_hevc_recovery && linux_share.is_none();
    let visibility = hello.capabilities.video_visibility && supports_video_stream;
    let independent = visibility && hello.capabilities.desktop_input && supports_desktop_input;
    let video_policy = hello.capabilities.video_policy && independent && (supports_hevc_recovery || mac_desktop);
    // Portal H.264 has its own sampling control, including view-only sessions.
    // It never advertises HEVC reference recovery.
    #[cfg(target_os = "linux")]
    let video_policy = video_policy || (linux_share.is_some() && visibility && hello.capabilities.video_policy);
    let adaptive_encoding = cfg!(windows) && video_policy && hello.capabilities.adaptive_encoding;
    #[cfg(target_os = "linux")]
    let adaptive_encoding = adaptive_encoding || (linux_share.is_some() && video_policy
        && (independent || !supports_desktop_input) && hello.capabilities.adaptive_encoding);
    let adaptive_encoding_steps = cfg!(target_os = "linux") && adaptive_encoding
        && hello.capabilities.adaptive_encoding_steps;
    let office_chroma_444 = hello.capabilities.office_chroma_444
        && video_policy
        && runtime.supports_office_chroma_444();
    let pcm =
        hello.capabilities.pcm_s16le && hello.capabilities.audio_stream && supports_audio_stream;
    let host_scene =
        access == Access::App && hello.capabilities.host_scene && video_policy && runtime.scene_source.is_some();
    let virtual_display = runtime
        .virtual_display
        .clone()
        .filter(|_| access == Access::App && hello.capabilities.virtual_display && supports_desktop_input);
    let mut preferences = if host_scene && hello.capabilities.app_scene {
        let store = runtime.store.clone();
        let id = hello.client_id.clone();
        runtime.saves.disk.run(move || crate::scene::Preferences::load(&store, &id))
            .await.and_then(|loaded| loaded.map_err(|e| e.to_string()))
            .inspect_err(|e| tracing::warn!("scene preferences are unavailable: {e}"))
            .ok()
    } else {
        None
    };
    let mut scene_save: Option<tokio::sync::oneshot::Receiver<std::io::Result<crate::scene::Preferences>>> = None;
    let scene_error = || WireMessage::v1(MessageBody::Error(ErrorMessage {
        code: ErrorCode::InvalidMessage,
        fatal: false,
        message: diagnostic("deskpane:scene_failed"),
    }));
    let mut last_app = None;
    slot_guard.gamepad = {
        let mut st = runtime.state.lock().await;
        let allowed = independent
            && access == Access::App && hello.capabilities.gamepad
            && paired(&mut st, &hello).is_some_and(|c| c.gamepad_enabled);
        match &runtime.gamepad_source {
            Some(open) if allowed => {
                let mut pad = runtime.gamepad.lock().unwrap();
                Some(pad.claim(&hello.client_id, open.clone()))
            }
            _ => None,
        }
    };
    *shared_gamepad_claim.lock().unwrap() = slot_guard.gamepad;
    let mut client_control_active = desktop_has_control;
    // Until such a client reports its mode, the visit counts as watching.
    // Clients with `desktop_input` did this before the capability existed.
    // Older ones may never report, so they count as controlling at once.
    // A peer negotiating virtual displays must always confirm control.
    let mut control_confirmed =
        !(hello.capabilities.control_state || hello.capabilities.desktop_input || virtual_display.is_some());
    // A peer that never reports its mode keeps the legacy default. Once
    // it reports, only an active picture under current permission starts text.
    let mut implicit_text = control_confirmed && host_control_enabled;
    let mut legacy_text = host_control_enabled;
    let mut text_control = false;
    clipboard_enabled &= supports_clipboard;
    let mut clipboard_rx = desktop.subscribe_clipboard_changes();
    // A relay already tags its copies. Without one, every new permission for
    // text also needs a boundary that a paused listener cannot step over.
    let mut samples = if bridge.is_none() { desktop.subscribe_text_samples() } else { None };
    let mut managed_rx = bridge.map(|b| b.subscribe());
    if clipboard_enabled && host_control_enabled && control_confirmed
        && runtime.start_clipboard_source(&hello, &mut clipboard_rx).await
    {
        if let Some(samples) = &mut samples {
            samples.renew();
        }
    }
    let live_policy = supports_clipboard && hello.capabilities.clipboard_text
        && hello.capabilities.clipboard_policy.is_some();
    #[cfg(target_os = "linux")]
    let mut control_rx = DesktopControls::new(control_rx, &hello.client_id);
    #[cfg(not(target_os = "linux"))]
    let mut control_rx = control_rx;
    let mut policy = runtime.current_clipboard_policy(&hello.client_id).await;
    // Welcome precedes all input on this connection. Later grants need an
    // echo so a copy already in flight cannot cross a revocation.
    let mut confirmed_policy = policy;
    let epoch_negotiated = live_policy && hello.capabilities.control_state
        && hello.capabilities.keyboard && hello.capabilities.mouse_absolute && supports_desktop_input
        && hello.capabilities.text_control_epoch == Some(0);
    let announced_epoch = |enabled: bool, epoch: u64| {
        epoch_negotiated.then_some(if enabled { epoch } else { 0 })
    };
    let file_state = hello.capabilities.file_clipboard_state && hello.capabilities.clipboard_text
        && hello.capabilities.keyboard && hello.capabilities.mouse_absolute
        && supports_clipboard && supports_desktop_input && file_transfer_enabled;
    #[cfg(target_os = "linux")]
    let file_state = file_state && linux_share.is_none();
    // Legacy clients interpret capability alone as permission. Only advertise
    // to them if access is already effective, and withdraw on first loss.
    let legacy_files = hello.capabilities.file_clipboard && supports_clipboard
        && !hello.capabilities.control_state && !hello.capabilities.desktop_input
        && clipboard_enabled && file_transfer_enabled && host_control_enabled
        && runtime.file_clipboard_allowed(&hello).await;
    let image_state = hello.capabilities.clipboard_image && live_policy && hello.capabilities.control_state
        && hello.capabilities.keyboard && hello.capabilities.mouse_absolute
        && supports_clipboard && supports_desktop_input && desktop.clipboard_image_supported();
    let local_synced_cursor = hello.capabilities.video_stream && supports_video_stream
        && hello.capabilities.local_synced_cursor
        && video_provider.as_ref().is_some_and(|provider| provider.supports_local_synced_cursor());
    let frosted_preview = hello.capabilities.frosted_preview && independent && supports_hevc_recovery;
    // `paired` also accepts a temporary session, which must not replace the Host.
    let updates = hello.capabilities.host_update.as_deref() == Some("")
        && hello.capabilities.control_state
        && access == Access::App;
    let mut update = crate::update::Visit::default();
    let mut confirm_update = updates && hello.capabilities.host_update_commit;
    let mut committed = runtime.update_committed.clone();
    let webrtc_lan = access != Access::App && hello.capabilities.webrtc_lan && independent && host_control_enabled
        && hello.capabilities.video_stream && hello.capabilities.control_state;
    let full_ice = webrtc_lan && hello.capabilities.webrtc_ice == Some(true);
    let negotiated_caps = Capabilities {
        webrtc_lan,
        webrtc_ice: full_ice.then(|| !deskpane_iroh::loopback_only()),
        host_update: updates.then(|| crate::VERSION.to_owned()),
        host_update_commit: confirm_update,
        gamepad: slot_guard.gamepad.is_some(),
        app_scene: preferences.is_some(),
        host_scene,
        pcm_s16le: pcm,
        video_policy,
        video_max_mbps: video_policy.then_some(deskpane_protocol::VideoPolicy::MAX),
        video_max_fps: video_policy.then_some(backend_max_fps as u16),
        video_start_mbps: video_policy && supports_hevc_recovery,
        adaptive_encoding,
        adaptive_encoding_steps,
        keyboard: hello.capabilities.keyboard && supports_desktop_input,
        macos_keyboard: mac_desktop && hello.capabilities.keyboard && supports_desktop_input,
        mouse_absolute: hello.capabilities.mouse_absolute && supports_desktop_input,
        mouse_relative: false,
        clipboard_text: hello.capabilities.clipboard_text && supports_clipboard
            && (live_policy || policy != 0),
        clipboard_policy: live_policy.then_some(policy),
        text_control_epoch: announced_epoch(host_control_enabled, text_epoch),
        video_stream: hello.capabilities.video_stream && supports_video_stream,
        audio_stream: hello.capabilities.audio_stream && supports_audio_stream,
        video_visibility: visibility,
        frosted_preview,
        desktop_preview_image: false,
        hevc_recovery: supports_hevc_recovery && independent,
        desktop_input: independent,
        gpui_bt601_surface: hello.capabilities.gpui_bt601_surface && supports_video_stream,
        terminal: false,
        diagnostic_ids,
        control_state: false,
        office_chroma_444,
        virtual_display: virtual_display.is_some(),
        file_transfer: false,
        file_clipboard: file_state || legacy_files,
        file_clipboard_state: file_state,
        clipboard_image: image_state,
        remote_apps: access == Access::App
            && hello.capabilities.remote_apps
            && runtime.remote_app_backend.supported(),
        remote_app_audio: access == Access::App
            && hello.capabilities.remote_app_audio
            && runtime.remote_app_backend.process_audio_supported(),
        remote_app_snapshots: access == Access::App
            && hello.capabilities.remote_app_snapshots
            && runtime.remote_app_backend.supported(),
        power: access == Access::App && hello.capabilities.power && crate::power::SystemPower::supported(),
        local_synced_cursor,
    };
    // Always send the list (possibly empty) when the client asked for
    // power: an empty list is authoritative, unlike an omitted field
    // from an older Host, and clears stale wake records.
    let physical_interfaces = if access == Access::App && hello.capabilities.power {
        tokio::task::spawn_blocking(crate::power::physical_interfaces).await.ok()
    } else {
        None
    };
    let welcome = WireMessage::v1(MessageBody::Welcome(Welcome {
        session_id: session_id.clone(),
        host_id: host_id.clone(),
        host_name,
        capabilities: negotiated_caps,
        route_ticket,
        heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
        heartbeat_timeout_ms: runtime.heartbeat_timeout.as_millis() as u32,
        control_enabled: host_control_enabled && desktop_has_control,
        // Report the preference without opening the relay for a watcher.
        clipboard_enabled: clipboard_enabled && policy != 0 && bridge.is_none_or(|b| b.available()),
        selected_display: selected_display_id
            .as_deref()
            .and_then(|id| displays.iter().find(|d| d.id == id).cloned()),
        displays: displays.clone(),
        terminal: None,
        file_transfer: None,
        app_catalog: None,
        remote_app: None,
        physical_interfaces,
    }));

    if intent.capabilities.guest_takeover {
        let Ok(mut value) = serde_json::to_value(&welcome) else {return};
        value["payload"]["capabilities"]["guest_takeover"] = true.into();
        if crate::short_id::write_json(stream, value).await.is_err() {return}
    } else if write_message(stream, &welcome).await.is_err() {
        return;
    }

    // Welcome alone cannot distinguish a reserved desktop during a Host
    // pause from a different controller. Send the initial policy before
    // any transitions queued since the handshake snapshot.
    if !host_control_enabled && desktop_has_control && hello.capabilities.control_state {
        let paused = WireMessage::v1(MessageBody::ControlState(ControlState {
            text_control_epoch: None,
            active: false,
            reason: "host_paused".into(),
        }));
        if write_message(stream, &paused).await.is_err() {
            return;
        }
    }

    tracing::info!(
        session_id = %session_id,
        client_id = %hello.client_id,
        client_name = %hello.client_name,
        "control session established"
    );

    let mut clipboard = ClipboardCoordinator::default();
    clipboard.reset_for_new_session();
    let mut file_clipboard = crate::file_transfer::FileClipboardCoordinator::default();
    let client_supports_file_clipboard = hello.capabilities.file_clipboard || file_state;
    let mut images = crate::session_images::SessionImages::new(
        runtime.clone(), desktop.clone(), hello.clone(), host_id.clone(),
    );
    #[cfg(target_os = "linux")]
    { images.portal = linux_share.clone(); }
    let mut file_revision = 0u64;
    let mut file_generation = 0;
    let mut confirmed_revision = Some(0);
    let mut check_files = true;
    let mut legacy_active = legacy_files && !file_state;
    let mut outbound = PrioritizedOutboundQueue::default();
    let (video_status_tx, mut video_status_rx) = mpsc::unbounded_channel();
    let mut pcm_address = None;
    let mut route_rx = iroh_conn
        .clone()
        .filter(|_| pcm)
        .map(deskpane_iroh::pcm::monitor)
        .unwrap_or_else(|| tokio::sync::watch::channel(None).1);
    let mut detector = crate::scene::Detector::default();
    let mut scene_read: Option<crate::scene::Source> = None;
    let mut scene_retry = Instant::now();
    let mut scene_tick = tokio::time::interval(Duration::from_millis(100));
    scene_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cadence = crate::scene::Cadence::default();
    let mut reported = None;
    let mut network_selected = false;
    let mut last_input = None;
    let (audio_status_tx, mut audio_status_rx) = mpsc::unbounded_channel::<AudioStreamStatus>();

    // Ordered, bounded, and void once control ends. Dropping it on any exit,
    // including errors and cancellation, starts the display's grace period.
    // Created before the resume below, so a session cancelled while resuming
    // still gives the display back.
    let virtual_requests = virtual_display
        .as_ref()
        .map(|vd| crate::virtual_display::SessionRequests::with_grant(vd.clone(), hello.client_id.clone(), display_grant.clone()));
    let publish_control = |active| {
        if let Some(session) = runtime.desktop_session.lock().unwrap().as_mut() {
            session.control(active, Instant::now());
        }
    };
    // Input pauses while the displays change, so that a moved or resized
    // display never receives input meant for the old layout. The visitor
    // keeps control of the virtual display meanwhile: the change may be the
    // virtual display itself, or a monitor coming back next to it.
    let pause_input_for_display_change = || {
        if let Some(session) = runtime.desktop_session.lock().unwrap().as_mut() {
            session.control(false, Instant::now());
        }
    };
    let mut display_control = control_confirmed;
    publish_control(host_control_enabled && control_confirmed);
    let mut control_paused_for_display_change = false;
    let mut last_activity = Instant::now();

    // Copied files replace an older image even where this client may not use
    // files. It hears of them only with `file_generation`.
    let mut clipboard_files_rx: Option<broadcast::Receiver<Vec<std::path::PathBuf>>> =
        if image_state { desktop.subscribe_clipboard_file_changes() } else { None };
    let mut pending_copy = None;
    #[cfg(test)]
    let mut first = runtime.first_clipboard_event;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut display_poll = tokio::time::interval(runtime.display_poll_interval);

    // The dedicated display survives a reconnect within its grace period.
    let mut virtual_updates = virtual_display.as_ref().map(|vd| vd.subscribe());
    let mut virtual_id: Option<String> = None;
    // Poll monitor paths independently of GDI geometry. While an absence
    // is outstanding, look only for the monitor's return (no repeated wake).
    let mut explicit_exit = false;
    let mut look_for_display = virtual_display.is_some();
    let mut alone_reported = false;
    let mut vd_manually_removed = false;
    let mut looking: Option<std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send + '_>>> = None;
    if let Some(vd) = virtual_display.as_ref() {
        let resumed = match virtual_requests.as_ref() {
            Some(q) => q.resume().await,
            None => None,
        };
        look_for_display = resumed.is_none();
        let status = match resumed {
            Some(kept) => kept,
            None => vd.current().await,
        };
        if let Some(updates) = virtual_updates.as_mut() {
            updates.borrow_and_update();
        }
        if status.state == deskpane_protocol::VirtualDisplayState::Active {
            if let Some(id) = status.display_id.clone() {
                let mut changed = false;
                if let Ok(latest) = desktop.list_displays() {
                    changed = latest != displays;
                    displays = latest;
                }
                if displays.iter().any(|d| d.id == id) {
                    selected_display_id = Some(id.clone());
                    changed = true;
                }
                if changed {
                    selected_display_id = resolve_selected_display_id(&displays, selected_display_id.as_deref());
                    layout_revision += 1;
                    outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                        displays: displays.clone(),
                        selected_display_id: selected_display_id.clone(),
                        layout_revision,
                    })));
                }
                virtual_id = Some(id);
            }
        }
        outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(status)));
    }
    let (reader, mut writer) = tokio::io::split(stream);
    let reader = crate::remote_app::GenerationBoundReader::new(
        crate::update::CommandReader(reader, &partial_command),
        runtime.remote_apps.clone(),
        read_started_gen.clone(),
    );
    let next = deskpane_protocol::framing::read_next(reader);
    tokio::pin!(next);
    let mut display_save = None;
    let mut clipboard_save = None;
    let mut discard_copies = false;
    let mut toggling: Option<tokio::sync::oneshot::Receiver<bool>> = None;
    let mut deferred = std::collections::VecDeque::new();
    let mut rtc: Option<crate::webrtc::Peer> = None;
    let mut offered = false;

    loop {
        // A desktop user's intent survives a temporary input pause. A
        // different client taking the graphical grant revokes the display
        // queue synchronously, even before the session reads taken_over.
        let wants_display = host_control_enabled && desktop_has_control && display_control;
        if !wants_display && display_grant.active() {
            display_grant.set(false);
        } else if wants_display && virtual_display.is_some() && !display_grant.active() {
            looking = None;
            runtime.remote_apps.with_desktop_control(
                &desktop_id, &hello.client_id, desktop_control_gen, || display_grant.set(true),
            );
            look_for_display |= virtual_id.is_none();
        }
        let mut check_clipboard = std::mem::take(&mut check_files);
        if control_paused_for_display_change && !client_control_active {
            text_control = false;
        }
        // Images and files can still need the shared source before a
        // visible controller has reconfirmed text after a Host pause.
        let current_control = || text_epoch != 0 && text_epoch == *runtime.text_epoch.borrow();
        let update_allowed = |controlling: bool| {
            updates && *runtime.update_committed.borrow() && controlling && supports_desktop_input
                && hello.capabilities.keyboard && hello.capabilities.mouse_absolute
                && host_control_enabled && !control_paused_for_display_change && current_control()
                && runtime.service_gate.as_ref().is_none_or(|gate| *gate.borrow())
                && runtime.panel_closed.as_ref().is_none_or(|closed| !*closed.borrow())
                && runtime.preview_pairing(&hello)
        };
        let denied_update = || MessageBody::HostUpdateStatus(deskpane_protocol::HostUpdateStatus::Failed {
            reason: deskpane_protocol::UpdateFailure::Control,
        });
        if (!update.controlling || !host_control_enabled || control_paused_for_display_change
            || !current_control()) && update.cancel()
        {
            outbound.push(WireMessage::v1(denied_update()));
        }
        let text_allowed = (implicit_text || text_control) && current_control();
        discard_copies |= !text_allowed || !host_control_enabled || control_paused_for_display_change;
        if !text_allowed {
            outbound.discard_clipboard_text();
        }
        let sharing = clipboard_enabled && host_control_enabled && control_confirmed
            && (text_allowed || client_control_active && (image_state || file_state || legacy_active))
            && !control_paused_for_display_change;
        if check_clipboard {
            if !sharing {
                runtime.stop_clipboard_source(&hello.client_id);
                outbound.discard_clipboard_text();
            } else if !runtime.clipboard_source_live(&hello.client_id)
                && runtime.start_clipboard_source(&hello, &mut clipboard_rx).await
            {
                if let Some(samples) = &mut samples {
                    samples.renew();
                }
                // Keep host_seq across grants, but an identical new copy counts.
                clipboard.reset_for_new_session();
                outbound.discard_clipboard_text();
            }
        }
        // Recheck at use. A withdrawal can race opening the shared source.
        let text_active = || sharing && text_allowed && hello.capabilities.clipboard_text
            && runtime.clipboard_source_live(&hello.client_id)
            && current_control();
        // A relay notification can win the race with the control notice.
        // Only the relay tags copies with a grant, so never advance policy
        // on the strength of an untagged desktop notification.
        let relay_ready = bridge.is_some() && pending_copy.is_some();
        if (check_clipboard || relay_ready) && supports_clipboard {
            let latest = runtime.current_clipboard_policy(&hello.client_id).await;
            let reopened = latest != policy;
            discard_copies |= reopened;
            if !refresh_clipboard_queue(
                latest, &mut policy, &mut confirmed_policy, &mut outbound, &mut images,
                &mut check_clipboard, &mut clipboard, &mut clipboard_rx, live_policy,
            ) {
                break;
            }
            if let Some(samples) = samples.as_mut().filter(|_| reopened) {
                samples.renew();
            }
        }
        if let Some(samples) = &mut samples {
            samples.settle();
        }
        // Refresh policy before opening the new reader so resubscribe
        // cannot discard its first copy. Each grant needs unlocked video.
        #[cfg(target_os = "linux")]
        let mut initial_images = None;
        #[cfg(target_os = "linux")]
        let linux_clipboard_continues = if let Some(share) = linux_share.as_ref().filter(|_| supports_clipboard) {
            let controlling = clipboard_enabled && host_control_enabled && network_selected
                && client_control_active && control_confirmed && !control_paused_for_display_change
                && control_rx.clipboard_clear();
            let allowed = if controlling {
                let mut st = runtime.state.lock().await;
                let granted = st.control_enabled && !st.clipboard_blocked
                    && paired(&mut st, &hello).is_some_and(|c| c.clipboard_enabled);
                if granted && bridge.is_none() {
                    initial_images = crate::linux::clipboard::InitialImages::new(
                        image_state, runtime.clipboard_policy(&st, &hello.client_id), policy,
                    );
                }
                granted
            } else {
                false
            };
            // Linux reports ownership changes and excludes our own source.
            // Preserve the sequence, but never equate a new owner's identical
            // text with a duplicate notification or our previous write.
            clipboard.reset_for_new_session();
            let continued = share.update_clipboard(allowed, &mut clipboard_rx, initial_images.as_mut());
            let st = runtime.state.lock().await;
            let route = control_rx.register_reader(
                &runtime.image_transfers, image_state,
                runtime.clipboard_policy(&st, &hello.client_id), policy, share.image_route(),
            );
            if image_state && images.route_changed(route) {
                check_clipboard = true;
                outbound.discard_clipboard_images();
            } else {
                initial_images = None;
            }
            continued
        } else {
            true
        };
        // The state precedes the first image that needs it.
        if image_state && check_clipboard {
            let allowed = host_control_enabled && clipboard_enabled && control_confirmed
                && client_control_active && !control_paused_for_display_change;
            #[cfg(target_os = "linux")]
            let allowed = allowed && images.route_live();
            if let Some(state) = images.refresh_after_controls(
                allowed, policy, file_revision, || control_rx.is_empty(),
                #[cfg(target_os = "linux")]
                initial_images,
            ).await {
                outbound.push(WireMessage::v1(state));
            }
        }
        if let Some((generation, copy)) = pending_copy.take() {
            let allowed = local_copy_allowed(
                &runtime, &hello.client_id, clipboard_enabled, policy, live_policy, confirmed_policy,
            ).await;
            // Recheck the original grant after any await during refresh.
            let source = match bridge {
                Some(relay) => Some(relay.copy_generation(&copy)),
                None => samples.as_ref().map(|samples| samples.grant()),
            };
            if generation == source {
                match copy {
                    LocalCopy::Image(image) => {
                        let read = images.relayed(generation, image);
                        for body in images.handle(read, &mut clipboard, None).await {
                            outbound.push(WireMessage::v1(body));
                        }
                    }
                    LocalCopy::Text(text) if text_active() => {
                        queue_local_text(
                            &mut clipboard, &mut images, &mut outbound, &host_id, text, allowed,
                        ).await;
                    }
                    // Not for this client, or not yet, but still newer than
                    // its image.
                    LocalCopy::Text(_) | LocalCopy::Unshared => {
                        for body in images.give_way(&mut clipboard).await {
                            outbound.push(WireMessage::v1(body));
                        }
                    }
                }
            }
        }
        let queued_generation = file_generation;
        if check_clipboard && (file_state || legacy_active) {
            let generation = if host_control_enabled && clipboard_enabled && file_transfer_enabled
                && control_confirmed && client_control_active && !control_paused_for_display_change
            {
                runtime.file_clipboard_generation(&hello).await
            } else {
                0
            };
            if generation != file_generation || Some(file_revision) != confirmed_revision {
                file_clipboard.clear();
                runtime.file_clipboard_offers.clear_client(&hello.client_id);
                // Subscribed anew, so that files from before a grant stay here.
                clipboard_files_rx = if generation != 0 || image_state {
                    desktop.subscribe_clipboard_file_changes()
                } else {
                    None
                };
                if file_state {
                    outbound.push(WireMessage::v1(MessageBody::FileClipboardState {
                        revision: file_revision,
                        enabled: generation != 0,
                    }));
                } else if file_generation != 0 {
                    legacy_active = false;
                    clipboard_files_rx = None;
                    outbound.push(WireMessage::v1(MessageBody::FileClipboardAck(
                        deskpane_protocol::FileClipboardAck {
                            update_id: String::new(),
                            host_seq: file_clipboard.current_seq(),
                            applied: false,
                            reason: Some("file_transfer_revoked".into()),
                        },
                    )));
                }
                confirmed_revision = Some(file_revision);
                file_generation = generation;
            }
        }
        // Drain prioritized outbound messages first.
        while let Some(mut msg) = outbound.pop() {
            // Text or an image has replaced files that were copied before.
            if match &msg.body {
                MessageBody::ClipboardUpdate(_) | MessageBody::ClipboardImageOffer(_) => true,
                MessageBody::ClipboardAck(ack) => ack.applied,
                MessageBody::ClipboardImageAck(ack) => {
                    ack.stage == deskpane_protocol::ClipboardImageStage::Applied
                }
                _ => false,
            } {
                file_clipboard.forget_last();
            }
            #[cfg(target_os = "linux")]
            if matches!(msg.body, MessageBody::ClipboardUpdate(_))
                && linux_share.as_ref().is_some_and(|share| !linux_clipboard_continues
                    || !control_rx.clipboard_clear() || !share.clipboard_current(&clipboard_rx))
            {
                continue;
            }
            if matches!(msg.body, MessageBody::ClipboardUpdate(_))
                && (policy == 0 || runtime.current_clipboard_policy(&hello.client_id).await != policy
                    || !text_active())
            {
                continue;
            }
            if let MessageBody::ClipboardImageOffer(offer) = &msg.body {
                if !images.can_send(&offer.update_id).await {
                    runtime.image_transfers.finish(&offer.update_id);
                    continue;
                }
            }
            // Metadata collection may have spanned a relay or policy change.
            if matches!(msg.body, MessageBody::FileClipboardUpdate(_))
                && (file_generation == 0 || file_generation != queued_generation
                    || runtime.file_clipboard_generation(&hello).await != file_generation)
            {
                runtime.file_clipboard_offers.clear_client(&hello.client_id);
                continue;
            }
            if let (MessageBody::VideoHealth(health), Some(video)) = (&mut msg.body, &slot_guard.active_video) {
                if frosted_preview {
                    // View only still authorizes watching the session. Input
                    // ownership cannot grant or renew a picture by itself.
                    video.attach_preview(health, host_control_enabled && network_selected
                        && !control_paused_for_display_change && control_rx.is_empty());
                }
            }
            let written = if let Some(peer) = &rtc {
                // A partial write ends this connection and drops all held input.
                let Some(result) = peer.guard_write(write_message(&mut writer, &msg)).await else { return };
                result
            } else if matches!(msg.body, MessageBody::ClipboardUpdate(_)) {
                write_text_frame(&mut writer, &msg, text_epoch, &runtime.text_epoch).await
            } else {
                write_message(&mut writer, &msg).await
            };
            if let Err(e) = written {
                // write_message checks the full JSON frame before writing any
                // bytes. Escaping can exceed the limit even for 64 KiB of text.
                #[cfg(target_os = "linux")]
                if linux_share.is_some() && matches!(msg.body, MessageBody::ClipboardUpdate(_))
                    && matches!(e, deskpane_protocol::FrameError::PayloadTooLarge { .. })
                {
                    continue;
                }
                slot_guard.begin_cleanup();
                tracing::info!("session write failed: {e}");
                slot_guard.release_input();
                return;
            }
        }
        if !look_for_display || vd_manually_removed || !display_grant.active() {
            looking = None;
        } else if let Some(vd) = virtual_display.as_ref().filter(|_| looking.is_none()) {
            // Both path queries run off the session loop. A slow driver must
            // not block heartbeats, loss of control or manual removal.
            if alone_reported {
                looking = Some(Box::pin(vd.display_returned()));
            } else {
                let desktop = desktop.clone();
                let grant = &display_grant;
                looking = Some(Box::pin(vd.without_display(hello.client_id.clone(), move || {
                    if grant.active() {
                        desktop.wake_displays();
                    }
                })));
            }
        }

        // Drain old copies as refusals before reading another command. They
        // belong to one switch, control interval and clipboard policy only.
        discard_copies &= !deferred.is_empty();
        let can_replay = toggling.is_none() || discard_copies;
        // Read the saved pairing before the last stream poll. A pause or EOF
        // can arrive during that read, even after a matching heartbeat.
        let confirming = update.confirmed();
        let still_allowed = confirming && update_allowed(update.controlling);
        let mut direct = false;
        let poll_direct = crate::webrtc::can_poll(rtc.is_some(), !control_rx.is_empty());
        tokio::select! {
            ready = async { committed.wait_for(|ready| *ready).await.is_ok() }, if confirm_update => {
                confirm_update = false;
                if ready {
                    let status = deskpane_protocol::HostUpdateStatus::Committed {
                        version: crate::VERSION.to_owned(),
                    };
                    outbound.push(WireMessage::v1(MessageBody::HostUpdateStatus(status)));
                }
            }
            event = update.next() => {
                use crate::update::Event;
                let status = match event {
                    Event::Report(status) => MessageBody::HostUpdateStatus(status),
                    Event::Commit(handoff) => {
                        if control_rx.is_empty() && last_activity.elapsed() < runtime.heartbeat_timeout
                            && update_allowed(update.controlling)
                        {
                            let restarting = deskpane_protocol::HostUpdateStatus::Restarting {
                                version: handoff.prepared.version.clone(),
                            };
                            // A successful write can coexist with a paused or
                            // half-closed peer. Require a fresh round trip on
                            // this stream and process intervening commands.
                            let ping = update.probe(handoff, runtime.heartbeat_timeout);
                            let announce = async {
                                let msg = WireMessage::v1(MessageBody::HostUpdateStatus(restarting));
                                write_message(&mut writer, &msg).await?;
                                write_message(&mut writer, &WireMessage::v1(MessageBody::Ping(ping))).await
                            };
                            if !matches!(tokio::time::timeout(runtime.heartbeat_timeout, announce).await, Ok(Ok(()))) {
                                return;
                            }
                            continue;
                        }
                        denied_update()
                    }
                };
                outbound.push(WireMessage::v1(status));
            }
            result = async { scene_save.as_mut().unwrap().await }, if scene_save.is_some() => {
                scene_save = None;
                match result {
                    Ok(Ok(saved)) => preferences.as_mut().unwrap().adopt(saved),
                    _ => { outbound.push(scene_error()); }
                }
                last_app = None;
            }
            saved = async { toggling.as_mut().unwrap().await }, if toggling.is_some() => {
                toggling = None;
                clipboard_enabled = saved.unwrap_or(false)
                    && paired(&mut *runtime.state.lock().await, &hello).is_some_and(|c| c.clipboard_enabled);
                check_files = true;
            }
            incoming = async {
                if can_replay {
                    if let Some(msg) = deferred.pop_front() {
                        return Some((Ok(Some(msg)), None));
                    }
                }
                let (reader, incoming) = if confirming {
                    // Drain already-readable frames (including EOF) before
                    // handoff. A cooperative yield is not an empty stream.
                    tokio::select! {
                        biased;
                        frame = tokio::task::unconstrained(&mut next) => frame,
                        _ = std::future::ready(()) => {
                            if !partial_command.load(std::sync::atomic::Ordering::Relaxed) {
                                return None;
                            }
                            (&mut next).await
                        }
                    }
                } else if poll_direct {
                    tokio::select! {
                        biased;
                        incoming = &mut next => incoming,
                        msg = crate::webrtc::receive(&mut rtc) => {
                            direct = true;
                            return Some((Ok(Some(msg)), None));
                        }
                    }
                } else {
                    (&mut next).await
                };
                let frame_gen = read_started_gen.swap(0, std::sync::atomic::Ordering::AcqRel);
                partial_command.store(false, std::sync::atomic::Ordering::Release);
                next.set(deskpane_protocol::framing::read_next(reader));
                Some((incoming, Some(frame_gen)))
            } => {
                let Some((incoming, maybe_frame_gen)) = incoming else {
                    // No await between the final checks and transferring
                    // ownership to the already waiting installer.
                    let mut state = runtime.state.try_lock().ok();
                    if let Some(handoff) = update.take_confirmed().filter(|_| {
                        still_allowed && current_control() && control_rx.is_empty()
                            && state.as_mut().is_some_and(|s| s.control_enabled && paired(s, &hello).is_some())
                            && !disconnected.has_changed().unwrap_or(true)
                            && iroh_conn.as_ref().is_none_or(|conn| conn.close_reason().is_none())
                            && runtime.service_gate.as_ref().is_none_or(|gate| *gate.borrow())
                            && runtime.panel_closed.as_ref().is_none_or(|closed| !*closed.borrow())
                            && last_activity.elapsed() < runtime.heartbeat_timeout
                    }) {
                        update.commit(handoff);
                    } else {
                        outbound.push(WireMessage::v1(denied_update()));
                    }
                    continue;
                };
                match incoming {
                    Ok(Some(msg)) => {
                        // SCTP traffic must never renew a lost signalling session.
                        if !direct {
                            last_activity = Instant::now();
                        } else if !control_rx.is_empty() {
                            // A notice raced the precheck. Keep this one command
                            // with its peer until control changes are applied.
                            if let Some(peer) = &mut rtc { peer.defer(msg); }
                            continue;
                        } else if !host_control_enabled || !current_control() {
                            slot_guard.release_input();
                            if !matches!(msg.body, MessageBody::RtcStop { .. }) { continue; }
                        }
                        // A client may send its first copy immediately after the
                        // switch. Only those messages depend on its commit.
                        let refuse_copy = discard_copies || toggling.is_some();
                        if toggling.is_some() && !discard_copies
                            && text_allowed && host_control_enabled && !control_paused_for_display_change
                            && confirmed_policy != 0 && confirmed_policy == policy
                            && matches!(msg.body, MessageBody::ClipboardUpdate(_)
                                | MessageBody::FileClipboardUpdate(_) | MessageBody::ClipboardImageOffer(_))
                        {
                            if deferred.len() < 16 {
                                deferred.push_back(msg);
                                continue;
                            }
                            // Sync is still on. A failed delivery must block a
                            // later paste of the previous remote clipboard.
                            if let MessageBody::ClipboardUpdate(update) = &msg.body {
                                outbound.push(WireMessage::v1(MessageBody::ClipboardAck(
                                    deskpane_protocol::ClipboardAck {
                                        update_id: update.update_id.clone(),
                                        host_seq: clipboard.current_seq(),
                                        applied: false,
                                        reason: Some("write_failed".into()),
                                    },
                                )));
                                continue;
                            }
                        }
                        #[cfg(target_os = "linux")]
                        if matches!(msg.body, MessageBody::ClipboardUpdate(_) | MessageBody::ClipboardImageOffer(_)) && !control_rx.clipboard_clear() {
                            if let Some(share) = &linux_share {
                                share.update_clipboard(false, &mut clipboard_rx, None);
                            }
                        }
                        let takeover = matches!(msg.body, MessageBody::RemoteAppTakeover);
                        let resume = matches!(&msg.body, MessageBody::ControlState(state) if state.active)
                            && !runtime.remote_apps.desktop_accepts_input(&desktop_id, &hello.client_id);
                        // A delayed picture confirmation must neither reclaim the
                        // desktop nor reopen any of the former owner's input gates.
                        if resume && matches!(&msg.body, MessageBody::ControlState(state) if state.reason == "ready") {
                            continue;
                        }
                        if host_control_enabled && (takeover || resume) {
                            if runtime.remote_apps.desktop_takeover(&desktop_id, &hello.client_id).is_none() {
                                continue;
                            }
                            // Takeover may already have been superseded. Consume the holder
                            // and generation together, leaving later changes pending.
                            let (holder, generation) = desktop_control_rx.borrow_and_update().clone();
                            desktop_control_gen = generation;
                            desktop_has_control = holder.as_deref() == Some(hello.client_id.as_str());
                            client_control_active = desktop_has_control;
                            publish_control(desktop_has_control);
                            outbound.push(WireMessage::v1(MessageBody::ControlState(ControlState {
                                text_control_epoch: announced_epoch(desktop_has_control, text_epoch),
                                active: desktop_has_control,
                                reason: if desktop_has_control { "ready" } else { "taken_over" }.into(),
                            })));
                            if !desktop_has_control {
                                slot_guard.release_input();
                                update.controlling = false;
                                text_control = false;
                                continue;
                            }
                        }
                        if takeover {
                            continue;
                        }
                        match msg.body {
                            MessageBody::RtcOffer { sdp } if webrtc_lan && !offered
                                && slot_guard.active_video.is_none() && slot_guard.active_audio.is_none()
                                && host_control_enabled && current_control() => {
                                offered = true;
                                let Some(conn) = iroh_conn.as_ref() else { continue };
                                let answer = match crate::webrtc::accept(
                                    &sdp, &hello.client_id, &session_id, &runtime, conn.clone(), full_ice,
                                ).await {
                                    Some((peer, sdp)) => {
                                        slot_guard.track(peer.completion());
                                        rtc = Some(peer);
                                        MessageBody::RtcAnswer { sdp }
                                    }
                                    None => {
                                        tracing::info!(target:"deskpane_host::webrtc", session=%session_id, reason="unavailable", "WebRTC session");
                                        MessageBody::RtcStop { reason: "unavailable".into() }
                                    },
                                };
                                outbound.push(WireMessage::v1(answer));
                            }
                            // Only the peer's local gatherer can originate this message.
                            // The SCTP command allow-list excludes signalling.
                            MessageBody::RtcCandidate { candidate } if full_ice && direct => {
                                outbound.push(WireMessage::v1(MessageBody::RtcCandidate { candidate }));
                            }
                            MessageBody::RtcCandidate { candidate } if full_ice && !direct
                                && host_control_enabled && current_control() => {
                                if let Some(peer) = &mut rtc { peer.candidate(candidate); }
                            }
                            MessageBody::RtcStop { reason } if rtc.is_some() => {
                                if let Some(mut peer) = rtc.take() { peer.stopped(&reason); }
                                slot_guard.stop_direct();
                                if direct {
                                    outbound.push(WireMessage::v1(MessageBody::RtcStop { reason: "closed".into() }));
                                }
                            }
                            MessageBody::Ping(ping) => {
                                outbound.push(WireMessage::v1(MessageBody::Pong(Pong {
                                    seq: ping.seq,
                                    sent_at_ms: ping.sent_at_ms,
                                })));
                            }
                            MessageBody::HostUpdate(request) if updates => {
                                let allowed = control_rx.is_empty() && update_allowed(update.controlling);
                                let status = update.request(runtime.updater, request, allowed);
                                outbound.push(WireMessage::v1(MessageBody::HostUpdateStatus(status)));
                            }
                            MessageBody::HostUpdate(_) if access != Access::App => {
                                outbound.push(WireMessage::v1(denied_update()));
                            }
                            MessageBody::Pong(pong) => update.pong(pong),
                            MessageBody::SelectDisplay(sel) => {
                                if let Some(found) = displays.iter().find(|d| d.id == sel.display_id) {
                                    selected_display_id = Some(found.id.clone());
                                    layout_revision += 1;
                                    slot_guard.retire_input();
                                    check_files |= control_paused_for_display_change;
                                    control_paused_for_display_change = false;
                                    publish_control(host_control_enabled && client_control_active && control_confirmed);
                                    let host = runtime.clone();
                                    let device = Credential {
                                        client_id: hello.client_id.clone(),
                                        auth_token: hello.auth_token.clone(),
                                    };
                                    let selected = selected_display_id.clone();
                                    start_save(&mut display_save, async move {
                                        host.change_state(None, move |latest| {
                                            device.find(latest)?;
                                            latest.selected_display_id = selected;
                                            Some(())
                                        }).await
                                    }).await;
                                    outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                                        displays: displays.clone(),
                                        selected_display_id: selected_display_id.clone(),
                                        layout_revision,
                                    })));
                                }
                            }
                            MessageBody::VirtualDisplay(request) => {
                                let Some(vd) = virtual_display.as_ref() else {
                                    outbound.push(WireMessage::v1(MessageBody::Error(ErrorMessage {
                                        code: ErrorCode::Unsupported,
                                        message: diagnostic(crate::virtual_display::reason::SERVICE_REQUIRED),
                                        fatal: false,
                                    })));
                                    continue;
                                };
                                // Serialize only admission, never driver work, with a
                                // handoff. A fragmented request also needs its original grant.
                                use crate::remote_app::ControlDispatch;
                                let exit = request.exit && request.mode.is_none();
                                let result = if display_grant.active() {
                                    runtime.remote_apps.with_desktop_control(
                                        &desktop_id, &hello.client_id, maybe_frame_gen.unwrap_or(desktop_control_gen),
                                        || exit || virtual_requests.as_ref().is_some_and(|q| q.submit(request.mode, request.layout)),
                                    )
                                } else {
                                    ControlDispatch::NotController
                                };
                                let reason = match result {
                                    ControlDispatch::Executed(true) if exit => {
                                        explicit_exit = true;
                                        break;
                                    }
                                    ControlDispatch::Executed(true) => {
                                        look_for_display = false;
                                        vd_manually_removed = request.mode.is_none();
                                        continue;
                                    }
                                    ControlDispatch::Executed(false) => crate::virtual_display::reason::BUSY,
                                    _ => crate::virtual_display::reason::CONTROLLER_ONLY,
                                };
                                let mut refused = vd.subscribe().borrow().status.clone();
                                refused.state = deskpane_protocol::VirtualDisplayState::Failed;
                                refused.requested = request.mode;
                                refused.reason = Some(diagnostic(reason));
                                outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(refused)));
                            }
                            MessageBody::ControlState(state) => {
                                if !state.active && rtc.take().is_some() {
                                    slot_guard.stop_direct();
                                    outbound.push(WireMessage::v1(MessageBody::RtcStop { reason: "paused".into() }));
                                }
                                discard_copies |= !state.active;
                                if image_state && !state.active {
                                    images.pause();
                                }
                                check_files = true;
                                if file_state || image_state { file_revision += 1; }
                                if !state.active && matches!(state.reason.as_str(), "signal_lost" | "awaiting_picture") {
                                    if let Some(video) = &slot_guard.active_video {
                                        video.pause_preview();
                                    }
                                }
                                // A picture that stops takes no control away,
                                // and gives a watching visitor none.
                                // One who took control before there is a
                                // picture has the display, but no input yet.
                                if state.active || state.reason != "signal_lost" {
                                    display_control = state.active || state.reason == "awaiting_picture";
                                }
                                implicit_text = false;
                                let waiting = !state.active && state.reason == "awaiting_picture"
                                    && !control_paused_for_display_change;
                                // A valid input declaration can still predate this permission.
                                // Never treat it (or its subsequent hide) as text confirmation.
                                let matches_epoch = if epoch_negotiated {
                                    state.text_control_epoch == Some(text_epoch)
                                } else {
                                    legacy_text
                                };
                                text_control = host_control_enabled && current_control()
                                    && (state.active && matches_epoch || waiting && text_control);
                                if text_control && !text_allowed && sharing {
                                    // A source already open for other formats may
                                    // have buffered copies from before confirmation.
                                    clipboard_rx = clipboard_rx.resubscribe();
                                    if let Some(samples) = &mut samples {
                                        samples.renew();
                                    }
                                    // Nor may the relay label with the present
                                    // grant what its user's process read earlier.
                                    // Subscribe first: a copy can follow the new
                                    // generation at once and is not sent again.
                                    // Its number refuses any that precede it.
                                    managed_rx = bridge.map(|b| b.subscribe());
                                    if let Some(relay) = bridge {
                                        relay.renew_text();
                                    }
                                    clipboard.reset_for_new_session();
                                }
                                // A covered window retains an existing grant, but
                                // awaiting a first picture cannot acquire one.
                                update.controlling = host_control_enabled && current_control()
                                    && (state.active || waiting && update.controlling);
                                client_control_active = state.active;
                                control_confirmed = true;
                                publish_control(host_control_enabled && state.active);
                                if state.active {
                                    control_paused_for_display_change = false;
                                } else {
                                    let released = slot_guard.release_input();
                                    if released > 0 {
                                        tracing::debug!(released, reason = %state.reason, "released held inputs on control pause");
                                    }
                                }
                            }
                            MessageBody::ReleaseAllInput(rel) => {
                                // Only release held keyboard and mouse state. Local UI overlays
                                // (such as Control Center) send ReleaseAllInput so held keys do
                                // not stick, and must not unplug the virtual gamepad; explicit
                                // GamepadMessage { state: None }, ControlState, StopStream,
                                // display retirement, and the snapshot lifetime own unplugging.
                                let released = slot_guard.held.lock().unwrap().release_all(desktop.as_ref());
                                tracing::debug!(released, reason = %rel.reason, "processed release_all_input");
                            }
                            MessageBody::VideoPresented(ack) if visibility => {
                                if let Some(video) = &slot_guard.active_video { video.ack(ack); }
                            }
                            MessageBody::Gamepad(report) => {
                                let Some(claim) = slot_guard.gamepad else { continue };
                                let frame_gen = maybe_frame_gen.unwrap_or(desktop_control_gen);
                                // Held until the update is handed over, so that a
                                // withdrawal comes either before or after it.
                                let mut st = runtime.state.lock().await;
                                let permit = slot_guard.active_video.as_ref()
                                    .map(|video| video.permit(report.video_epoch, independent))
                                    .filter(|permit| network_selected && permit.valid());
                                let allowed = st.control_enabled && host_control_enabled
                                    && client_control_active && control_confirmed
                                    && !control_paused_for_display_change
                                    && paired(&mut st, &hello).is_some_and(|c| c.gamepad_enabled);
                                let permit = permit.filter(|_| allowed);
                                if permit.is_some() {
                                    let desktop = slot_guard.active_video.as_ref().and_then(|video| video.current_desktop());
                                    slot_guard.hold(report.video_epoch, desktop, true);
                                }
                                let next = report.state.zip(permit).map(|(state, permit)| {
                                    crate::gamepad::Snapshot { state, received: last_activity, permit }
                                });
                                if desktop_control_rx.has_changed().unwrap_or(false) {
                                    let (holder, next_gen) =
                                        desktop_control_rx.borrow_and_update().clone();
                                    let now_has =
                                        holder.as_deref() == Some(hello.client_id.as_str());
                                    if next_gen != desktop_control_gen {
                                        slot_guard.release_input();
                                        desktop_control_gen = next_gen;
                                    }
                                    if now_has != desktop_has_control {
                                        desktop_has_control = now_has;
                                        if !desktop_has_control {
                                            client_control_active = false;
                                            update.controlling = false;
                                            text_control = false;
                                            publish_control(false);
                                            outbound.push(WireMessage::v1(
                                                MessageBody::ControlState(ControlState {
                                                    text_control_epoch: None,
                                                    active: false,
                                                    reason: "taken_over".into(),
                                                }),
                                            ));
                                        } else if host_control_enabled {
                                            client_control_active = true;
                                            publish_control(true);
                                            outbound.push(WireMessage::v1(
                                                MessageBody::ControlState(ControlState {
                                                    text_control_epoch: announced_epoch(
                                                        host_control_enabled,
                                                        text_epoch,
                                                    ),
                                                    active: true,
                                                    reason: "ready".into(),
                                                }),
                                            ));
                                        }
                                    }
                                }
                                match runtime.remote_apps.with_desktop_control(
                                    &desktop_id,
                                    &hello.client_id,
                                    frame_gen,
                                    || {
                                        if lease.is_some_and(|id| !runtime.codes().host.accepts_input(id)) {
                                            return false;
                                        }
                                        runtime.gamepad.lock().unwrap().update(claim, next);
                                        true
                                    },
                                ) {
                                    crate::remote_app::ControlDispatch::Executed(true) => {}
                                    crate::remote_app::ControlDispatch::Executed(false)
                                    | crate::remote_app::ControlDispatch::NotController => {
                                        slot_guard.release_input();
                                    }
                                    crate::remote_app::ControlDispatch::StaleGeneration => {}
                                }
                            }
                            MessageBody::InputEvent(ev) => {
                                if direct != rtc.is_some() || ((access != Access::App || mac_desktop) && !network_selected) { continue; }
                                let frame_gen = maybe_frame_gen.unwrap_or(desktop_control_gen);
                                if desktop_control_rx.has_changed().unwrap_or(false) {
                                    let (holder, next_gen) =
                                        desktop_control_rx.borrow_and_update().clone();
                                    let now_has =
                                        holder.as_deref() == Some(hello.client_id.as_str());
                                    if next_gen != desktop_control_gen {
                                        slot_guard.release_input();
                                        desktop_control_gen = next_gen;
                                    }
                                    if now_has != desktop_has_control {
                                        desktop_has_control = now_has;
                                        if !desktop_has_control {
                                            client_control_active = false;
                                            update.controlling = false;
                                            text_control = false;
                                            publish_control(false);
                                            outbound.push(WireMessage::v1(
                                                MessageBody::ControlState(ControlState {
                                                    text_control_epoch: None,
                                                    active: false,
                                                    reason: "taken_over".into(),
                                                }),
                                            ));
                                        } else if host_control_enabled {
                                            client_control_active = true;
                                            publish_control(true);
                                            outbound.push(WireMessage::v1(
                                                MessageBody::ControlState(ControlState {
                                                    text_control_epoch: announced_epoch(
                                                        host_control_enabled,
                                                        text_epoch,
                                                    ),
                                                    active: true,
                                                    reason: "ready".into(),
                                                }),
                                            ));
                                        }
                                    }
                                }
                                if !runtime.remote_apps.desktop_is_controller(
                                    &desktop_id,
                                    &hello.client_id,
                                    frame_gen,
                                ) {
                                    if !runtime
                                        .remote_apps
                                        .desktop_accepts_input(&desktop_id, &hello.client_id)
                                    {
                                        slot_guard.release_input();
                                    }
                                    continue;
                                }
                                // Serialize browser and guest input with replacement and revocation,
                                // including commands that were buffered in SCTP.
                                let _grant = if access != Access::App {
                                    let mut state = runtime.state.lock().await;
                                    if !state.control_enabled || paired(&mut state, &hello).is_none() {
                                        slot_guard.release_input();
                                        continue;
                                    }
                                    Some(state)
                                } else { None };
                                if last_input.is_some_and(|last| ev.seq <= last) { continue; }
                                last_input = Some(ev.seq);
                                let accepted = if network_selected {
                                    visibility && slot_guard.active_video.as_ref().is_some_and(|video| video.permits(ev.video_epoch, independent))
                                } else {
                                    ev.video_epoch.is_none()
                                };
                                if !accepted {
                                    if !independent {
                                        if let Some(video) = slot_guard.active_video.as_ref() {
                                            if video.grace_lapsed() {
                                                // A presentation arrived after the
                                                // grace deadline: release the expired
                                                // holds before any new input is
                                                // admitted, and keep the latch if
                                                // a release still fails.
                                                slot_guard.release_input();
                                                clear_grace_when_held_released(video, &slot_guard.held);
                                            }
                                        }
                                    }
                                    if !independent {
                                        // A release of an already-held
                                        // key or button must not be
                                        // swallowed by a restart gap or
                                        // an expired lease: forward it
                                        // through the held tracker.
                                        // Presses and moves stay gated.
                                        if matches!(ev.event, deskpane_protocol::InputEvent::Key { pressed: false, .. } | deskpane_protocol::InputEvent::MouseButton { pressed: false, .. }) {
                                            let current_desktop = slot_guard.active_video.as_ref().and_then(|video| video.current_desktop());
                                            if rejected_release(&slot_guard.held, desktop.as_ref(), &ev.event, slot_guard.held_desktop, current_desktop) {
                                                slot_guard.release_input();
                                            }
                                        } else if slot_guard.active_video.as_ref().is_some_and(|video|
                                            continuity_broken(slot_guard.held_desktop, video.current_desktop()))
                                        {
                                            slot_guard.release_input();
                                        }
                                    }
                                    continue;
                                }
                                if host_control_enabled && client_control_active && !control_paused_for_display_change {
                                    // Record the desktop for both session
                                    // kinds: non-independent sessions rely
                                    // on it to tell a same-desktop restart
                                    // from a switch. Acceptance above is
                                    // unchanged.
                                    let held_desktop = slot_guard.active_video.as_ref().and_then(|video| video.current_desktop());
                                    slot_guard.hold(ev.video_epoch, held_desktop, independent);
                                    // Input must never pass as watching.
                                    if !control_confirmed {
                                        control_confirmed = true;
                                        display_control = true;
                                        publish_control(true);
                                    }
                                    let began = Instant::now();
                                    let target = selected_display_id
                                        .as_deref()
                                        .and_then(|id| displays.iter().find(|d| d.id == id));
                                    let dispatch = {
                                        #[cfg(windows)]
                                        let Ok(_scope) = slot_guard.active_video.as_ref()
                                            .map(|video| video.input_scope(ev.video_epoch, independent)).transpose() else {
                                                slot_guard.release_input();
                                                continue;
                                            };
                                        #[cfg(test)]
                                        {
                                            let before = runtime.codes().before_input.take();
                                            if let Some(before) = before { before(); }
                                        }
                                        runtime.remote_apps.with_desktop_control(
                                            &desktop_id,
                                            &hello.client_id,
                                            frame_gen,
                                            || {
                                                if lease.is_some_and(|id| !runtime.codes().host.accepts_input(id)) {
                                                    return None;
                                                }
                                                if host_scene { detector.input(&ev.event); }
                                                // A pointer move changes no tracked keys or buttons.
                                                // Do not hold the tracker through an OS callback
                                                // which can synchronously transfer control.
                                                if matches!(ev.event, deskpane_protocol::InputEvent::MouseMoveAbs { .. }) {
                                                    if slot_guard.held.lock().unwrap().release_pending() {
                                                        return Some(Err("previous input release still pending".into()));
                                                    }
                                                    return Some(InputStateTracker::default().apply_event(
                                                        &ev.event, target, &displays, desktop.as_ref(),
                                                    ));
                                                }
                                                Some(slot_guard.held.lock().unwrap().apply_event(
                                                    &ev.event, target, &displays, desktop.as_ref(),
                                                ))
                                            },
                                        )
                                    };
                                    match dispatch {
                                        crate::remote_app::ControlDispatch::Executed(Some(Ok(()))) => {
                                            if let Some(peer) = &rtc {
                                                peer.applied();
                                            }
                                            if let Some(video) = &slot_guard.active_video { video.record_input(began.elapsed()); }
                                        }
                                        crate::remote_app::ControlDispatch::Executed(Some(Err(e))) => {
                                            slot_guard.held.lock().unwrap().release_all(desktop.as_ref());
                                            tracing::warn!("input injection error: {e}");
                                        }
                                        crate::remote_app::ControlDispatch::Executed(None)
                                        | crate::remote_app::ControlDispatch::StaleGeneration => {}
                                        crate::remote_app::ControlDispatch::NotController => {
                                            slot_guard.release_input();
                                        }
                                    }
                                }
                            }
                            MessageBody::ClipboardToggle(toggle) if supports_clipboard => {
                                check_files = true;
                                if file_state || image_state { file_revision += 1; }
                                let host = runtime.clone();
                                let id = hello.client_id.clone();
                                let token = hello.auth_token.clone();
                                discard_copies = true;
                                if toggle.enabled {
                                    toggling = Some(start_save(&mut clipboard_save, async move {
                                        host.set_clipboard_enabled(&id, &token, true).await
                                    }).await);
                                } else {
                                    toggling = None;
                                    clipboard_enabled = false;
                                    // Apply the withdrawal before coalescing its save.
                                    let mut state = runtime.state.lock().await;
                                    let Some(device) = Credential::of(&state, &id)
                                        .filter(|c| constant_time_eq(c.auth_token.as_bytes(), token.as_bytes()))
                                        else { break };
                                    let pending = runtime.withdraw(&mut state, Withdrawal::DeviceClipboard(device));
                                    drop(state);
                                    start_save(&mut clipboard_save, async move {
                                        host.persist(pending).await.map(|()| true)
                                    }).await;
                                }
                            }
                            MessageBody::ClipboardPolicy { generation } if live_policy => {
                                confirm_clipboard_policy(generation, policy, &mut confirmed_policy);
                            }
                            MessageBody::ClipboardUpdate(update) => {
                                let mut state = runtime.state.lock().await;
                                let allowed = !refuse_copy && text_active() && remote_text_allowed(
                                    &runtime, &mut state, &hello, clipboard_enabled, confirmed_policy,
                                );
                                let (mut ack, should_write) = clipboard.prepare_remote_update(&update, allowed);
                                if should_write {
                                    for body in images.give_way(&mut clipboard).await {
                                        outbound.push(WireMessage::v1(body));
                                    }
                                    #[cfg(windows)]
                                    let owner_filtered = bridge.is_some()
                                        && crate::desktop::windows::selection::Order::filters_owner(&clipboard_rx);
                                    let result = match bridge {
                                        Some(bridge) => {
                                            let generation = bridge.generation();
                                            drop(state);
                                            bridge.write_at(generation, &update.text).await
                                        }
                                        None => desktop.set_clipboard_text(&update.text).map_err(WriteFailure::direct),
                                    };
                                    clipboard.finish_write(&mut ack, update.text, result);
                                    #[cfg(windows)]
                                    if owner_filtered && ack.applied {
                                        clipboard.owner_filtered(&ack);
                                    }
                                }
                                outbound.push(WireMessage::v1(MessageBody::ClipboardAck(ack)));
                            }
                            MessageBody::ClipboardAck(_) => {}
                            MessageBody::FileClipboardUpdate(update) if client_supports_file_clipboard => {
                                check_files = true;
                                let authorized = !refuse_copy && (file_state || legacy_active)
                                    && file_generation != 0
                                    && runtime.file_clipboard_generation(&hello).await == file_generation;
                                let ack = file_clipboard.handle_remote_update(&update, authorized);
                                outbound.push(WireMessage::v1(MessageBody::FileClipboardAck(ack)));
                            }
                            MessageBody::FileClipboardAck(_) => {}
                            MessageBody::ClipboardImageOffer(offer) if image_state => {
                                let confirmed = !refuse_copy && confirmed_policy != 0
                                    && confirmed_policy == runtime.current_clipboard_policy(&hello.client_id).await;
                                for body in images.offer(offer, confirmed, &mut clipboard).await {
                                    outbound.push(WireMessage::v1(body));
                                }
                            }
                            MessageBody::ClipboardImageAck(ack) if image_state => images.acknowledged(&ack),
                            MessageBody::SetAppScene(request) if preferences.is_some() => {
                                let display = slot_guard.active_video.as_ref().and_then(|video| displays.iter().find(|d| d.id == video.display_id));
                                let sample = scene_read.as_ref().map(|read| read()).unwrap_or_default();
                                let sample = crate::scene::visible(sample,display);
                                if host_control_enabled && client_control_active && !control_paused_for_display_change
                                    && slot_guard.active_video.is_some() && scene_save.is_none()
                                {
                                    let mut prefs = preferences.clone().unwrap();
                                    scene_save = runtime.saves.disk.submit(move || {
                                        prefs.update(request, sample)?;
                                        Ok(prefs)
                                    }).ok();
                                    if scene_save.is_some() { continue; }
                                }
                                outbound.push(scene_error());
                                last_app = None;
                            }
                            MessageBody::SceneLock(mode) if host_scene => {
                                detector.set_manual(mode);
                                if let Some(video) = slot_guard.active_video.as_ref() {
                                    video.set_scene(detector.current);
                                }
                                reported = None;
                            }
                            MessageBody::SetVideoPolicy(mut policy) => {
                                if host_scene {
                                    policy.game = detector.current == deskpane_protocol::Scene::Game;
                                }
                                if !office_chroma_444 {
                                    policy.office_chroma_444 = false;
                                }
                                if video_policy && policy.valid() {
                                    if let Some(video) = slot_guard.active_video.as_ref() {
                                        video.set_policy(policy);
                                    }
                                }
                            }
                            MessageBody::SetCursorMode { stream_id, cursor_mode } if local_synced_cursor => {
                                if let Some(video) = slot_guard.active_video.as_ref().filter(|v| v.stream_id == stream_id) {
                                    video.set_cursor_mode(if runtime.remote_apps.desktop_accepts_input(&desktop_id, &hello.client_id) {
                                        cursor_mode
                                    } else {
                                        deskpane_protocol::StreamCursorMode::RemoteOnly
                                    });
                                }
                            }
                            MessageBody::StartStream(mut req) => {
                                if !local_synced_cursor || !runtime.remote_apps.desktop_accepts_input(&desktop_id, &hello.client_id) {
                                    req.cursor_mode = deskpane_protocol::StreamCursorMode::RemoteOnly;
                                }
                                if rtc.is_some() {
                                    req.codec_prefs = vec![deskpane_protocol::VideoCodec::H264];
                                }
                                if !video_policy {
                                    req.policy = None;
                                    #[cfg(target_os = "linux")]
                                    if linux_share.is_some() {
                                        req.max_fps = if req.max_fps == 0 { 30 } else { req.max_fps.min(30) };
                                    }
                                }
                                if !office_chroma_444 {
                                    if let Some(policy) = req.policy.as_mut() {
                                        policy.office_chroma_444 = false;
                                    }
                                }
                                if matches!(req.target, CaptureTarget::Window { .. }) {
                                    outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                        VideoStreamStatus {
                                            media_restart: false,
                                            window_epoch: None,
                                            stream_id: req.stream_id,
                                            state: VideoStreamState::Unsupported,
                                            codec: None,
                                            encoder_name: None,
                                            width: None,
                                            height: None,
                                            fps: None,
                                            reason: Some(
                                                diagnostic("deskpane:single_window_unsupported"),
                                            ),
                                            chroma: None,
                                            chroma_reason: None,
                                            encoder_diagnostics: None,
                                            cursor_mode: None,
                                        },
                                    )));
                                    outbound.push(WireMessage::v1(MessageBody::Error(ErrorMessage {
                                        code: ErrorCode::Unsupported,
                                        message: diagnostic("deskpane:single_window_unsupported"),
                                        fatal: false,
                                    })));
                                } else if let (Some(conn), Some(provider)) =
                                    (iroh_conn.as_ref(), video_provider.as_deref())
                                {
                                    if host_scene {
                                        let policy = req.policy.get_or_insert_with(Default::default);
                                        policy.game = detector.current == deskpane_protocol::Scene::Game;
                                    }
                                    network_selected = true;
                                    slot_guard.release_input();
                                    let replacing = slot_guard.active_video.is_some();
                                    if let Some(prev) = slot_guard.active_video.take() {
                                        prev.stop();
                                    }
                                    outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                        VideoStreamStatus {
                                            media_restart: false,
                                            window_epoch: None,
                                            stream_id: req.stream_id,
                                            state: VideoStreamState::Starting,
                                            codec: None,
                                            encoder_name: None,
                                            width: None,
                                            height: None,
                                            fps: None,
                                            reason: None,
                                            chroma: None,
                                            chroma_reason: None,
                                            encoder_diagnostics: None,
                                            cursor_mode: None,
                                        },
                                    )));
                                    match ActiveVideoStream::start(
                                        provider,
                                        &req,
                                        selected_display_id.as_deref(),
                                        hello.capabilities.gpui_bt601_surface,
                                        crate::video_stream::MediaPath {
                                            conn: conn.clone(), direct: rtc.as_ref().map(|p| p.media.clone()),
                                        },
                                        video_status_tx.clone(),
                                        (visibility, independent && supports_hevc_recovery, adaptive_encoding, adaptive_encoding_steps),
                                    ) {
                                        Ok(active) => {
                                            if host_scene {
                                                if scene_read.is_none() { scene_read = open_scene_source(&runtime); }
                                                scene_retry = Instant::now() + Duration::from_secs(1);
                                                // A replacement (e.g. cursor-mode
                                                // restart) keeps detector, cadence
                                                // and the last reported scene, so
                                                // sustained fullscreen does not
                                                // re-report Office and loop.
                                                if crate::scene::reset_scene_on_start(replacing) {
                                                    cadence = crate::scene::Cadence::default();
                                                    if let Some(prefs) = preferences.as_mut() {
                                                        prefs.focus(Default::default());
                                                    }
                                                    last_app = None;
                                                    reported = None;
                                                }
                                            }
                                            active.set_pcm(slot_guard.active_audio.as_ref().is_some_and(|a| a.pcm));
                                            active.set_video_pressure(runtime.video_pressure.clone());
                                            if frosted_preview {
                                                if let Some(control) = active.preview_control() {
                                                    let runtime = Arc::downgrade(&runtime);
                                                    let hello = hello.clone();
                                                    control.preview.enable(Arc::new(move || {
                                                        let Some(runtime) = runtime.upgrade() else {return false};
                                                        runtime.preview_allowed(&hello)
                                                    }));
                                                }
                                            }
                                            slot_guard.track(active.completion());
                                            slot_guard.active_video = Some(active);
                                        }
                                        Err(reason) => {
                                            tracing::warn!(
                                                stream_id = req.stream_id,
                                                "failed to start video stream: {reason}"
                                            );
                                            outbound.push(WireMessage::v1(
                                                MessageBody::VideoStreamStatus(VideoStreamStatus {
                                                    media_restart: false,
                                                    window_epoch: None,
                                                    stream_id: req.stream_id,
                                                    state: VideoStreamState::Error,
                                                    codec: None,
                                                    encoder_name: None,
                                                    width: None,
                                                    height: None,
                                                    fps: None,
                                                    reason: None,
                                                    chroma: None,
                                                    chroma_reason: None,
                                                    encoder_diagnostics: None,
                                                    cursor_mode: None,
                                                }),
                                            ));
                                        }
                                    }
                                } else {
                                    let reason = if iroh_conn.is_none() {
                                        "deskpane:network_video_required"
                                    } else if cfg!(target_os = "linux") {
                                        "deskpane:portal_video"
                                    } else {
                                        "deskpane:video_unavailable_host"
                                    };
                                    outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                        VideoStreamStatus {
                                            media_restart: false,
                                            window_epoch: None,
                                            stream_id: req.stream_id,
                                            state: VideoStreamState::Unsupported,
                                            codec: None,
                                            encoder_name: None,
                                            width: None,
                                            height: None,
                                            fps: None,
                                            reason: Some(diagnostic(reason)),
                                            chroma: None,
                                            chroma_reason: None,
                                            encoder_diagnostics: None,
                                            cursor_mode: None,
                                        },
                                    )));
                                }
                            }
                            MessageBody::StopStream(stop) => {
                                if stop.stream_id == 0 && rtc.take().is_some() {
                                    slot_guard.stop_direct();
                                    outbound.push(WireMessage::v1(MessageBody::RtcStop { reason: "stopped".into() }));
                                }
                                if stop.stream_id == 0 {
                                    network_selected = false;
                                    scene_read = None;
                                    detector.reset();
                                    if let Some(prefs)=preferences.as_mut() {prefs.focus(Default::default());}
                                    last_app=None;
                                    slot_guard.release_input();
                                }
                                if let Some(active) = slot_guard.active_video.take() {
                                    if active.stream_id == stop.stream_id {
                                        active.stop();
                                        slot_guard.release_input();
                                    } else {
                                        slot_guard.active_video = Some(active);
                                    }
                                }
                                outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                    VideoStreamStatus {
                                        media_restart: false,
                                        window_epoch: None,
                                        stream_id: stop.stream_id,
                                        state: VideoStreamState::Stopped,
                                        codec: None,
                                        encoder_name: None,
                                        width: None,
                                        height: None,
                                        fps: None,
                                        reason: Some("stopped_by_client".into()),
                                        chroma: None,
                                        chroma_reason: None,
                                        encoder_diagnostics: None,
                                        cursor_mode: None,
                                    },
                                )));
                            }
                            MessageBody::RequestIdr(idr) => {
                                if let Some(active) = slot_guard.active_video.as_ref() {
                                    if active.stream_id == idr.stream_id {
                                        tracing::debug!(
                                            stream_id = idr.stream_id,
                                            reason = %idr.reason,
                                            "forcing immediate IDR frame"
                                        );
                                        if visibility {
                                            if active.resync(&idr) && !independent { slot_guard.release_input(); }
                                        } else { active.request_idr(); }
                                    }
                                }
                            }
                            MessageBody::AudioCaptureMode(mode) => {
                                if !matches!(mode, AudioCaptureMode::SystemAll) {
                                    tracing::debug!(?mode, "received M4 AudioCaptureMode reservation");
                                    outbound.push(WireMessage::v1(MessageBody::Error(ErrorMessage {
                                        code: ErrorCode::Unsupported,
                                        message: diagnostic("deskpane:app_audio_unsupported"),
                                        fatal: false,
                                    })));
                                }
                            }
                            MessageBody::StartAudioStream(mut req) => {
                                if req.codec == deskpane_protocol::AudioCodec::PcmS16le {
                                    if pcm_address.is_none() || *route_rx.borrow() != pcm_address || iroh_conn.as_ref().and_then(deskpane_iroh::pcm::candidate) != pcm_address {
                                        req.codec = deskpane_protocol::AudioCodec::Opus;
                                        if pcm { outbound.push(WireMessage::v1(MessageBody::PcmAvailable(false))); }
                                        pcm_address = None;
                                    }
                                    req.sample_rate = 48_000;
                                    req.channels = 2;
                                    req.frame_duration_ms = 5;
                                    req.bitrate_bps = if req.codec == deskpane_protocol::AudioCodec::Opus { 128_000 } else { 1_536_000 };
                                }
                                if !matches!(req.capture_mode, AudioCaptureMode::SystemAll) {
                                    outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                        AudioStreamStatus {
                                            generation: 0,
                                            first_seq: None,
                                            stream_id: req.stream_id,
                                            state: AudioStreamState::Unsupported,
                                            codec: None,
                                            sample_rate: None,
                                            channels: None,
                                            frame_duration_ms: None,
                                            bitrate_bps: None,
                                            device_name: None,
                                            reason: Some(
                                                diagnostic("deskpane:app_audio_unsupported"),
                                            ),
                                        },
                                    )));
                                } else if let (Some(conn), Some(provider)) =
                                    (iroh_conn.as_ref(), audio_provider.as_deref())
                                {
                                    if let Some(prev) = slot_guard.active_audio.take() {
                                        slot_guard.last_audio_instance = prev.generation;
                                        slot_guard.last_audio_stopped = true;
                                        prev.stop();
                                    }
                                    outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                        AudioStreamStatus {
                                            generation: 0,
                                            first_seq: None,
                                            stream_id: req.stream_id,
                                            state: AudioStreamState::Starting,
                                            codec: Some(req.codec),
                                            sample_rate: Some(req.sample_rate),
                                            channels: Some(req.channels),
                                            frame_duration_ms: Some(req.frame_duration_ms),
                                            bitrate_bps: Some(req.bitrate_bps),
                                            device_name: None,
                                            reason: None,
                                        },
                                    )));
                                    match ActiveAudioStream::start(
                                        provider,
                                        &req,
                                        crate::video_stream::MediaPath {
                                            conn: conn.clone(), direct: rtc.as_ref().map(|p| p.media.clone()),
                                        },
                                        audio_status_tx.clone(),
                                        pcm_address,
                                        route_rx.clone(),
                                    ) {
                                        Ok(active) => {
                                            if let Some(video) = &slot_guard.active_video {
                                                video.set_pcm(active.pcm);
                                            }
                                            slot_guard.track(active.completion());
                                            slot_guard.last_audio_instance = active.generation;
                                            slot_guard.last_audio_stopped = false;
                                            slot_guard.active_audio = Some(active);
                                        }
                                        Err(reason) => {
                                            if let Some(video) = &slot_guard.active_video {
                                                video.set_pcm(false);
                                            }
                                            tracing::warn!(
                                                stream_id = req.stream_id,
                                                "failed to start audio stream: {reason}"
                                            );
                                            outbound.push(WireMessage::v1(
                                                MessageBody::AudioStreamStatus(AudioStreamStatus {
                                                    generation: 0,
                                                    first_seq: None,
                                                    stream_id: req.stream_id,
                                                    state: AudioStreamState::Error,
                                                    codec: None,
                                                    sample_rate: None,
                                                    channels: None,
                                                    frame_duration_ms: None,
                                                    bitrate_bps: None,
                                                    device_name: None,
                                                    reason: None,
                                                }),
                                            ));
                                        }
                                    }
                                } else {
                                    let reason = if iroh_conn.is_none() {
                                        "deskpane:network_audio_required"
                                    } else if cfg!(target_os = "linux") {
                                        "deskpane:portal_audio"
                                    } else {
                                        "deskpane:network_audio_unsupported"
                                    };
                                    outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                        AudioStreamStatus {
                                            generation: 0,
                                            first_seq: None,
                                            stream_id: req.stream_id,
                                            state: AudioStreamState::Unsupported,
                                            codec: None,
                                            sample_rate: None,
                                            channels: None,
                                            frame_duration_ms: None,
                                            bitrate_bps: None,
                                            device_name: None,
                                            reason: Some(diagnostic(reason)),
                                        },
                                    )));
                                }
                            }
                            MessageBody::StopAudioStream(stop) => {
                                if let Some(active) = slot_guard.active_audio.take() {
                                    if active.stream_id == stop.stream_id {
                                        slot_guard.last_audio_instance = active.generation;
                                        slot_guard.last_audio_stopped = true;
                                        active.stop();
                                        if let Some(video) = &slot_guard.active_video {
                                            video.set_pcm(false);
                                        }
                                    } else {
                                        slot_guard.active_audio = Some(active);
                                    }
                                }
                                outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                    AudioStreamStatus {
                                        generation: 0,
                                        first_seq: None,
                                        stream_id: stop.stream_id,
                                        state: AudioStreamState::Stopped,
                                        codec: None,
                                        sample_rate: None,
                                        channels: None,
                                        frame_duration_ms: None,
                                        bitrate_bps: None,
                                        device_name: None,
                                        reason: Some("stopped_by_client".into()),
                                    },
                                )));
                            }
                            _ => tracing::debug!("ignoring unexpected session message"),
                        }
                    }
                    Ok(None) => {
                        tracing::info!(session_id = %session_id, "client disconnected cleanly");
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(session_id = %session_id, "read error: {e}");
                        break;
                    }
                }
            }
            Some((token, mut status)) = video_status_rx.recv() => {
                let Some(video) = &slot_guard.active_video else {continue};
                if video.token != token {continue;}
                if let Some(reason) = status.chroma_reason.take() {
                    status.chroma_reason = Some(
                        deskpane_i18n::session_diagnostic(&reason, diagnostic_ids).to_owned(),
                    );
                }
                let health = video.health(independent);
                if release_input_on_status(
                    independent,
                    status.media_restart,
                    status.state,
                    health.input_epoch,
                    slot_guard.input_epoch,
                    slot_guard.held_desktop,
                    video.current_desktop(),
                ) {
                    slot_guard.release_input();
                }
                if visibility {
                    outbound.push(WireMessage::v1(MessageBody::VideoHealth(Box::new(health))));
                }
                outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(status)));
            }
            Some(status) = audio_status_rx.recv() => {
                // Generations are bound at start, so only this start's
                // own statuses may act on the active stream. Delayed
                // statuses from a previous start on the same stream ID
                // are neither forwarded nor able to tear it down; a
                // replay of the last handled instance is filtered too.
                let current = slot_guard.active_audio.as_ref()
                    .is_some_and(|a| a.stream_id == status.stream_id && a.generation == status.generation);
                if current && matches!(status.state, AudioStreamState::Error | AudioStreamState::Stopped) {
                    if let Some(active) = slot_guard.active_audio.take() {
                        active.stop();
                    }
                    if let Some(video) = &slot_guard.active_video {
                        video.set_pcm(false);
                    }
                    slot_guard.last_audio_instance = status.generation;
                    slot_guard.last_audio_stopped = true;
                }
                // With no active stream, only the most recent start's
                // own terminal error may still be reported (for example
                // a registration failure racing the assignment); errors
                // from any earlier start stay filtered.
                let forward = current
                    || (slot_guard.active_audio.is_none() && status.state == AudioStreamState::Error
                        && !slot_guard.last_audio_stopped
                        && status.generation == slot_guard.last_audio_instance);
                if forward && !current && status.state == AudioStreamState::Error {
                    slot_guard.last_audio_stopped = true;
                }
                if forward {
                    outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(status)));
                }
            }
            local_clip = async {
                #[cfg(test)]
                if first == Some(control_notice_tests::First::Control) {
                    std::future::pending::<()>().await;
                }
                if let (Some(rx), Some(bridge)) = (&mut managed_rx, bridge) {
                    let (generation, copy) = rx.recv().await.ok()?;
                    (generation == bridge.copy_generation(&copy)).then_some((Some(generation), copy))
                } else if let Some(samples) = &mut samples {
                    samples.next().await.map(|(grant, text)| (Some(grant), LocalCopy::Text(text)))
                } else {
                    clipboard_rx.recv().await.ok().map(|text| (None, LocalCopy::Text(text)))
                }
            }, if sharing => {
                #[cfg(test)]
                if local_clip.is_some() { first = None; }
                pending_copy = local_clip;
            }
            // The branches of the queued copies are ready, so they come first.
            event = images.next(), if image_state && !images.waiting_for_text(queued_text(&samples, &clipboard_rx))
                && !(images.receiving() && copies_queued(sharing, &managed_rx, &clipboard_files_rx)) =>
            {
                let newer = || copies_queued(sharing, &managed_rx, &clipboard_files_rx);
                let text = queued_text(&samples, &clipboard_rx);
                for body in images.handle_unless(event, &mut clipboard, Some(text), &newer).await {
                    outbound.push(WireMessage::v1(body));
                }
            }
            local_file_clip = async {
                match clipboard_files_rx.as_mut() {
                    Some(rx) => loop {
                        match rx.recv().await {
                            Ok(paths) => break Some(paths),
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break None,
                        }
                    },
                    None => std::future::pending().await,
                }
            } => {
                if let Some(paths) = local_file_clip {
                    check_files = true;
                    if file_clipboard.is_news(&paths) {
                        for body in images.give_way(&mut clipboard).await {
                            outbound.push(WireMessage::v1(body));
                        }
                    }
                    let authorized = file_generation != 0
                        && runtime.file_clipboard_generation(&hello).await == file_generation;
                    if let Some(update) = file_clipboard.handle_local_change(&host_id, paths, authorized) {
                        if let Some(resolved) = file_clipboard.resolve_local_offer(&update.update_id, authorized) {
                            runtime.file_clipboard_offers.set_offer(
                                &hello.client_id,
                                update.update_id.clone(),
                                file_generation,
                                resolved,
                            );
                        }
                        outbound.push(WireMessage::v1(MessageBody::FileClipboardUpdate(update)));
                    }
                } else {
                    clipboard_files_rx = None;
                }
            }
            changed = desktop_control_rx.changed() => {
                if changed.is_ok() {
                    let (holder, next_gen) = desktop_control_rx.borrow_and_update().clone();
                    let now_has_control = holder.as_deref() == Some(hello.client_id.as_str());
                    if next_gen != desktop_control_gen {
                        slot_guard.release_input();
                        desktop_control_gen = next_gen;
                    }
                    if now_has_control != desktop_has_control {
                        desktop_has_control = now_has_control;
                        if !desktop_has_control {
                            if rtc.take().is_some() {
                                slot_guard.stop_direct();
                                outbound.push(WireMessage::v1(MessageBody::RtcStop {
                                    reason: "taken_over".into(),
                                }));
                            }
                            client_control_active = false;
                            update.controlling = false;
                            text_control = false;
                            publish_control(false);
                            outbound.push(WireMessage::v1(MessageBody::ControlState(
                                ControlState {
                                    text_control_epoch: None,
                                    active: false,
                                    reason: "taken_over".into(),
                                },
                            )));
                        } else if host_control_enabled {
                            client_control_active = true;
                            publish_control(true);
                            outbound.push(WireMessage::v1(MessageBody::ControlState(
                                ControlState {
                                    text_control_epoch: announced_epoch(
                                        host_control_enabled,
                                        text_epoch,
                                    ),
                                    active: true,
                                    reason: "ready".into(),
                                },
                            )));
                        }
                    }
                }
            }
            cmd = async {
                #[cfg(test)]
                if first == Some(control_notice_tests::First::Relay) {
                    std::future::pending::<()>().await;
                }
                control_rx.recv().await
            } => {
                #[cfg(test)]
                { first = None; }
                // If commands were lost we cannot rule out revocation.
                if let Ok(cmd) = cmd {
                    check_files = true;
                    match cmd {
                        HostControlCommand::SetControlEnabled(enabled) => {
                            if !enabled {
                                if rtc.take().is_some() {
                                    slot_guard.stop_direct();
                                    outbound.push(WireMessage::v1(MessageBody::RtcStop { reason: "paused".into() }));
                                }
                                // The snapshot and command subscription share the policy lock.
                                // Count ordered edges, never jump to the newest watch value:
                                // off/on/off/on can all be waiting here at once. Lag ends the visit.
                                if host_control_enabled {
                                    text_epoch = next_text_epoch(text_epoch);
                                }
                                implicit_text = false;
                                update.controlling = false;
                                legacy_text = false;
                                text_control = false;
                                outbound.discard_clipboard_text();
                            }
                            host_control_enabled = enabled;
                            if let Some(video) = &slot_guard.active_video {
                                video.pause_preview();
                            }
                            // Host resume never promotes a read-only viewer. The watch
                            // notification may still be queued behind this policy edge.
                            let ready = enabled && runtime.remote_apps.desktop_accepts_input(&desktop_id, &hello.client_id);
                            publish_control(ready && client_control_active && control_confirmed && !control_paused_for_display_change);
                            if !enabled {
                                slot_guard.release_input();
                            }
                            if !outbound.push(WireMessage::v1(MessageBody::ControlState(ControlState {
                                text_control_epoch: announced_epoch(ready, text_epoch),
                                active: ready,
                                reason: if !enabled { "host_paused" } else if ready { "ready" } else { "taken_over" }.into(),
                            }))) {
                                break;
                            }
                        }
                        HostControlCommand::SelectDisplay(disp_id) => {
                            selected_display_id = Some(disp_id);
                            layout_revision += 1;
                            slot_guard.retire_input();
                            outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                                displays: displays.clone(),
                                selected_display_id: selected_display_id.clone(),
                                layout_revision,
                            })));
                        }
                        HostControlCommand::RevokeClient(revoked_id) if revoked_id == hello.client_id => {
                            if let Some(mut peer) = rtc.take() {
                                peer.stopped("revoked");
                                slot_guard.stop_direct();
                            }
                            if let Some(video) = &slot_guard.active_video {
                                video.pause_preview();
                            }
                            let _ = write_message(
                                &mut writer,
                                &WireMessage::v1(MessageBody::Error(ErrorMessage {
                                    code: ErrorCode::Unauthorized,
                                    message: diagnostic(if runtime.checking_pairing(&hello.client_id) {
                                        "deskpane:pairing_verification_failed"
                                    } else {
                                        "deskpane:revoked"
                                    }),
                                    fatal: true,
                                })),
                            ).await;
                            break;
                        }
                        // The new number is what makes images start over, and
                        // only once however many notices there are.
                        HostControlCommand::ClipboardPolicyChanged => confirmed_revision = None,
                        HostControlCommand::SetClipboardEnabled { client_id, enabled: requested } if client_id == hello.client_id => {
                            if !requested {
                                discard_copies = true;
                                confirmed_revision = None;
                                images.doubt();
                            }
                            // The message may be older than a toggle of this session.
                            let enabled = paired(&mut *runtime.state.lock().await, &hello)
                                .is_some_and(|c| c.clipboard_enabled);
                            clipboard_enabled = enabled && supports_clipboard;
                            if !clipboard_enabled {
                                file_clipboard.clear();
                                runtime.file_clipboard_offers.clear_client(&hello.client_id);
                            }
                        }
                        // Honor a withdrawal even if a new grant raced ahead of this command.
                        HostControlCommand::FileTransferAccessChanged { client_id, enabled: false }
                            if client_id == hello.client_id => {
                            file_transfer_enabled = false;
                        }
                        HostControlCommand::RefreshDisplays => {
                            look_for_display |= virtual_id.is_none();
                            if let Ok(latest) = desktop.list_displays() {
                                if latest != displays {
                                    displays = latest;
                                    selected_display_id = resolve_selected_display_id(&displays, selected_display_id.as_deref());
                                    layout_revision += 1;
                                    control_paused_for_display_change = true;
                                    pause_input_for_display_change();
                                    slot_guard.retire_input();
                                    outbound.push(WireMessage::v1(MessageBody::ControlState(ControlState {
                                        text_control_epoch: None,
                                        active: false,
                                        reason: "display_changed".to_string(),
                                    })));
                                    outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                                        displays: displays.clone(),
                                        selected_display_id: selected_display_id.clone(),
                                        layout_revision,
                                    })));
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    break;
                }
            }
            Some(update) = async {
                match virtual_updates.as_mut() {
                    Some(rx) => rx.changed().await.ok().map(|()| rx.borrow_and_update().clone()),
                    None => std::future::pending().await,
                }
            } => {
                if !update.concerns(&hello.client_id) { continue; }
                let mut status = update.status;
                let mine = update.owner.as_deref() == Some(hello.client_id.as_str());
                if mine && status.state == deskpane_protocol::VirtualDisplayState::Active {
                    if let Some(id) = status.display_id.clone() {
                        // A new mode changes the list although the display keeps
                        // its name. Whoever takes in a list also reports it: the
                        // poll below only sees what changed since.
                        let mut changed = false;
                        if let Ok(latest) = desktop.list_displays() {
                            changed = latest != displays;
                            displays = latest;
                        }
                        if displays.iter().any(|d| d.id == id) && selected_display_id.as_deref() != Some(&id) {
                            // Follow the display, also after Windows renamed it.
                            selected_display_id = Some(id.clone());
                            changed = true;
                        }
                        if changed {
                            selected_display_id = resolve_selected_display_id(&displays, selected_display_id.as_deref());
                            layout_revision += 1;
                            slot_guard.retire_input();
                            outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                                displays: displays.clone(),
                                selected_display_id: selected_display_id.clone(),
                                layout_revision,
                            })));
                        }
                        virtual_id = Some(id);
                    }
                    look_for_display = false;
                    if !status.alone {
                        alone_reported = false;
                    }
                } else if mine || update.owner.is_none() {
                    virtual_id = None;
                    look_for_display = status.state == deskpane_protocol::VirtualDisplayState::Off;
                }
                if let Some(reason) = status.reason.take() {
                    status.reason = Some(session_diagnostic(reason.as_str(), diagnostic_ids).to_owned());
                }
                outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(status)));
            }
            topology = async {
                match looking.as_mut() {
                    Some(look) => look.await,
                    None => std::future::pending().await,
                }
            } => {
                look_for_display = false;
                if let Some(mut status) = topology.filter(|_| display_grant.active()) {
                    alone_reported = status.alone;
                    if let Some(reason) = status.reason.take() {
                        status.reason = Some(session_diagnostic(reason.as_str(), diagnostic_ids).to_owned());
                    }
                    outbound.push(WireMessage::v1(MessageBody::VirtualDisplayStatus(status)));
                }
            }
            _ = display_poll.tick() => {
                // A placeholder may have the same name and dimensions before
                // and after the last physical target becomes unavailable.
                look_for_display |= virtual_id.is_none();
                if let Ok(latest) = desktop.list_displays() {
                    if latest != displays {
                        displays = latest;
                        let preferred = selected_display_id
                            .clone()
                            .filter(|id| displays.iter().any(|d| &d.id == id))
                            .or_else(|| virtual_id.clone());
                        selected_display_id = resolve_selected_display_id(&displays, preferred.as_deref());
                        layout_revision += 1;
                        control_paused_for_display_change = true;
                        check_files = true;
                        pause_input_for_display_change();
                        slot_guard.retire_input();
                        outbound.push(WireMessage::v1(MessageBody::ControlState(ControlState {
                            text_control_epoch: None,
                            active: false,
                            reason: "display_changed".to_string(),
                        })));
                        outbound.push(WireMessage::v1(MessageBody::DisplayState(DisplayState {
                            displays: displays.clone(),
                            selected_display_id: selected_display_id.clone(),
                            layout_revision,
                        })));
                    }
                }
            }
            _ = scene_tick.tick(), if host_scene && slot_guard.active_video.is_some() => {
                if let Some(video) = slot_guard.active_video.as_ref() {
                    let now = Instant::now();
                    if scene_read.is_none() && now >= scene_retry {
                        scene_retry = now + Duration::from_secs(1);
                        scene_read = open_scene_source(&runtime);
                    }
                    let sample = scene_read.as_ref().map(|read|read()).unwrap_or_default();
                    let display = displays.iter().find(|d| d.id == video.display_id);
                    let sample = crate::scene::visible(sample, display);
                    let motion = cadence.observe_for(sample, now, video.scene_frames());
                    video.set_foreground(sample.window(), sample.dpi());
                    if let Some(prefs)=preferences.as_mut() {
                        let app=prefs.focus(sample);
                        if last_app!=Some(app) {
                            detector.remembered=app.mode;
                            outbound.push(WireMessage::v1(MessageBody::AppScene(app)));
                            last_app=Some(app);
                        }
                    }
                    detector.held_keys(slot_guard.held.lock().unwrap().pressed_keys());
                    let next = detector.tick(now, sample, motion);
                    if reported != Some(next) {
                        video.set_scene(next);
                        outbound.push(WireMessage::v1(MessageBody::SceneChanged(next)));
                        reported = Some(next);
                    }
                }
            }
            Ok(()) = route_rx.changed(), if pcm => {
                let next = *route_rx.borrow_and_update();
                if pcm_address == next { continue; }
                if pcm_address.is_some() {
                    outbound.push(WireMessage::v1(MessageBody::PcmAvailable(false)));
                }
                pcm_address = next;
                if next.is_some() {
                    outbound.push(WireMessage::v1(MessageBody::PcmAvailable(true)));
                }
            }
            _ = tick.tick() => {
                if let Some(peer) = &rtc { peer.report(); }
                // Keep the periodic refresh from winning the controlled race.
                #[cfg(test)]
                if first.is_some() { continue; }
                // A delayed tick can expire both the heartbeat and video lease.
                // Start the disconnect clocks before any synchronous release.
                if last_activity.elapsed() > runtime.heartbeat_timeout {
                    slot_guard.begin_cleanup();
                    tracing::warn!(session_id = %session_id, "heartbeat timeout; releasing inputs and closing session");
                    break;
                }
                check_files = true;
                #[cfg(target_os = "linux")]
                if linux_share.as_ref().is_some_and(|share| !share.live()) {
                    break;
                }
                {
                    let mut held = slot_guard.held.lock().unwrap();
                    if held.release_pending() {
                        held.release_all(desktop.as_ref());
                    }
                }
                if let Some(video) = &slot_guard.active_video {
                    let health = video.health(independent);
                    let (current_desktop, has_presented, permits, restart_started, grace_lapsed) =
                        video.tick_state(independent, slot_guard.input_epoch);
                    let expired = if independent {
                        !permits
                    } else {
                        // A same-desktop media restart changes the gate
                        // epoch and can stale the lease; continuity is
                        // the desktop binding, not the lease, while the
                        // restart is still unconfirmed. Once a format
                        // is established again, an expired lease is an
                        // ordinary expiry and held input is cleaned up.
                        // An unconfirmed restart keeps held input only
                        // for a bounded grace period, never indefinitely.
                        non_independent_tick_expired(
                            slot_guard.held_desktop,
                            current_desktop,
                            has_presented,
                            permits,
                            restart_started,
                            grace_lapsed,
                            Instant::now(),
                        )
                    };
                    if visibility { outbound.push(WireMessage::v1(MessageBody::VideoHealth(Box::new(health)))); }
                    if independent && supports_hevc_recovery {
                        if let Some(trace)=video.take_trace() {outbound.push(WireMessage::v1(MessageBody::VideoTrace(trace)));}
                    }
                    if expired {
                        slot_guard.release_input();
                        clear_grace_when_held_released(video, &slot_guard.held);
                    }
                }
            }
        }
    }

    // EOF and heartbeat expiry take this path. Stopping the producer can
    // block synchronously, so start both clocks before touching the driver.
    slot_guard.begin_cleanup();
    if let Some(video) = slot_guard.active_video.take() {
        video.stop();
    }
    let released = slot_guard.release_input();
    if released > 0 {
        tracing::info!(session_id = %session_id, released, "released all held inputs on session end");
    }
    // Only the authenticated final message bypasses reconnect grace.
    if let Some(requests) = virtual_requests.filter(|_| explicit_exit) {
        requests.exit();
    }
}

/// The user session may not be ready yet, so the caller tries again later.
fn open_scene_source(runtime: &HostRuntime) -> Option<crate::scene::Source> {
    runtime.scene_source?()
        .inspect_err(|e| tracing::warn!("scene detection is not ready: {e}"))
        .ok()
}

pub(crate) fn resolve_selected_display_id(
    displays: &[DisplayInfo],
    preferred: Option<&str>,
) -> Option<String> {
    if let Some(pref) = preferred {
        if displays.iter().any(|d| d.id == pref) {
            return Some(pref.to_string());
        }
    }
    displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
        .map(|d| d.id.clone())
}

#[test]
fn interrupted_approval_can_retry_without_bypassing_the_global_limit() {
    let mut prompts = LanPrompts::default();
    let now = Instant::now();
    for _ in 0..3 {
        assert!(allow_prompt(&mut prompts, now, "peer"));
        assert!(!allow_prompt(&mut prompts, now, "peer"));
        let (stop, mut interrupted) = tokio::sync::oneshot::channel();
        prompts.reviewing = Some(("peer".into(), stop));
        assert!(!prompts.interrupt("other"));
        assert!(prompts.interrupt("peer"));
        assert!(interrupted.try_recv().is_ok());
        prompts.retry = Some("peer".into());
        assert!(!allow_prompt(&mut prompts, now, "other"));
    }
    assert!(!allow_prompt(&mut prompts, now, "peer"));
}

#[tokio::test]
async fn approval_must_survive_store_commit_and_credential_handoff() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for pause in [2, 3, 4, 5] {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let rt = Arc::new(pairing_runtime(store));
        let checks = AtomicUsize::new(0);
        // Pause before mutation, after the flush, at handoff or between the
        // rename and the answer. Inspect the saved state there and disconnect.
        let runtime = rt.clone();
        let path = dir.path().to_owned();
        let valid = move || {
            if checks.fetch_add(1, Ordering::Relaxed) + 1 == pause {
                let file = std::fs::File::options().read(true).write(true)
                    .open(path.join("host_state.lock")).unwrap();
                let locked = matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock));
                assert_eq!(locked, pause < 5);
                assert_eq!(runtime.store.read_state().unwrap().paired_clients.len(), usize::from(pause == 5));
                // Nobody sees a device that can still be refused.
                if pause == 5 {
                    assert!(runtime.state.try_lock().unwrap().paired_clients.is_empty());
                }
                return false;
            }
            true
        };
        let (mut out, mut peer) = tokio::io::duplex(4096);
        complete_pairing(&mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(valid))).await;
        let msg = read_message(&mut peer).await.unwrap().unwrap();
        let MessageBody::PairResponse(response) = msg.body else { panic!() };
        assert!(!response.approved && response.auth_token.is_none() && response.host_id.is_empty());
        assert_eq!(response.reason.as_deref(), Some(deskpane_iroh::approval::ROUTE_CHANGED));
        assert!(rt.store.read_state().unwrap().paired_clients.is_empty());
        assert!(rt.state.lock().await.paired_clients.is_empty());
        assert_eq!(rt.lan_prompts.lock().unwrap().retry.as_deref(), Some("peer"));
    }
}

#[tokio::test]
async fn nearby_approval_keeps_unused_short_code() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
    rt.codes().endpoint = crate::pairing::CodeEndpoint::from_sockets(
        deskpane_iroh::SecretKey::generate().public(),
        &[(std::net::Ipv4Addr::LOCALHOST, 1).into()],
    );
    let _code = rt.create_code(deskpane_code::Purpose::Temporary, false).await.unwrap();
    let (mut out, mut peer) = tokio::io::duplex(4096);
    complete_pairing(&mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true))).await;
    assert!(matches!(read_message(&mut peer).await.unwrap().unwrap().body, MessageBody::PairResponse(r) if r.approved));
    assert_eq!(rt.codes().host.attempts(), Some((0, 0)));
}

#[cfg(test)]
fn pairing_runtime(store: HostStore) -> HostRuntime {
    let state = store.load_state().unwrap();
    let desktop = Arc::new(crate::desktop::mock::MockDesktopBackend::default());
    HostRuntime::new(store, state, desktop, None)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn first_nearby_pairing_cannot_save_while_another_host_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut other = pairing_runtime(store.clone());
    other.lock_offline().unwrap();
    let rt = Arc::new(pairing_runtime(store.clone()));
    let (mut out, mut peer) = tokio::io::duplex(4096);
    complete_pairing(&mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true))).await;
    let msg = read_message(&mut peer).await.unwrap().unwrap();
    let MessageBody::PairResponse(response) = msg.body else { panic!() };
    assert_eq!(response.reason.as_deref(), Some("pairing_save_failed"));
    assert!(!response.approved && response.auth_token.is_none());
    assert!(store.read_state().unwrap().paired_clients.is_empty());
    assert!(rt.state.lock().await.paired_clients.is_empty());
}

#[tokio::test]
async fn failed_nearby_handoff_allows_the_same_device_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let rt = Arc::new(pairing_runtime(store.clone()));
    let (mut stalled, _peer) = tokio::io::duplex(1);
    #[cfg(target_os = "linux")]
    let runtime = rt.clone();
    let check = move || {
        #[cfg(target_os = "linux")]
        if !runtime.store.read_state().unwrap().paired_clients.is_empty() {
            assert!(runtime.lock_pairings().is_err(), "lock must cover the handoff");
        }
        true
    };
    complete_pairing(&mut stalled, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(check))).await;
    assert!(rt.state.lock().await.paired_clients.is_empty());
    drop(rt);
    let restarted = Arc::new(pairing_runtime(store.clone()));
    assert!(restarted.state.lock().await.paired_clients.is_empty());
    let (mut out, mut peer) = tokio::io::duplex(4096);
    complete_pairing(&mut out, &restarted, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true))).await;
    let msg = read_message(&mut peer).await.unwrap().unwrap();
    let MessageBody::PairResponse(response) = msg.body else { panic!() };
    assert!(response.approved && response.auth_token.is_some());
    assert_eq!(store.read_state().unwrap().paired_clients.len(), 1);
}

#[tokio::test]
async fn nearby_disconnect_before_commit_allows_only_the_same_peer_to_retry() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
    let start = Instant::now();
    for attempt in 0..3 {
        let now = start + Duration::from_secs(2 * attempt);
        assert!(allow_prompt(&mut rt.lan_prompts.lock().unwrap(), now, "peer"));
        let (mut stream, peer) = tokio::io::duplex(4096);
        let open = Arc::new(AtomicBool::new(true));
        let check = open.clone();
        let pause = rt.store.stall_next_save();
        let mut pair = Box::pin(complete_pairing(
            &mut stream, &rt, "peer".into(), "Peer".into(),
            NearbyApproval(None, Arc::new(move || check.load(Ordering::Acquire))),
        ));
        let resume = tokio::select! {
            _ = &mut pair => panic!("ended before commit"),
            resume = pause => resume.unwrap(),
        };
        open.store(false, Ordering::Release);
        drop(peer);
        tokio::time::timeout(Duration::from_secs(2), pair).await.unwrap();
        drop(resume);
        rt.saves_idle().await;
        assert!(rt.store.read_state().unwrap().paired_clients.is_empty());
        assert!(rt.pending_pairings().is_empty());
        assert!(!allow_prompt(&mut rt.lan_prompts.lock().unwrap(), now, "other"));
    }
    let mut prompts = rt.lan_prompts.lock().unwrap();
    assert!(!allow_prompt(&mut prompts, start + Duration::from_secs(6), "peer"));
    assert!(allow_prompt(&mut prompts, start + Duration::from_secs(60), "peer"));
}

#[tokio::test]
async fn cancelling_nearby_before_handoff_releases_the_lock_and_reservation() {
    for flushed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut host = pairing_runtime(HostStore::new(dir.path()).unwrap());
        host.system_service = true;
        let rt = Arc::new(host);
        let (mut out, _peer) = tokio::io::duplex(4096);
        let stall = rt.store.stall_next_save();
        let mut pair = Box::pin(complete_pairing(
            &mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true)),
        ));
        let resume = tokio::select! {
            _ = &mut pair => panic!("ended before commit"),
            resume = stall => resume.unwrap(),
        };
        assert_eq!(rt.pending_pairings().len(), 1);
        #[cfg(target_os = "linux")]
        assert!(rt.lock_pairings().is_err());
        if flushed {
            // Stop polling the session until only its own step is left.
            drop(resume);
            rt.saves.disk.run(|| ()).await.unwrap();
            assert!(rt.state.lock().await.paired_clients.is_empty());
            #[cfg(target_os = "linux")]
            assert!(rt.lock_pairings().is_err());
            // Keep any rollback from finishing before the Host dies. There is
            // nothing to roll back, so nobody takes this.
            let _rollback = rt.store.stall_next_save();
            drop(pair);
            let (_dir, restarted) = after_crash(dir.path());
            assert!(restarted.state.lock().await.paired_clients.is_empty());
            rt.saves_idle().await;
        } else {
            drop(pair);
            drop(resume);
            rt.saves_idle().await;
        }
        assert!(rt.store.read_state().unwrap().paired_clients.is_empty());
        assert!(rt.state.lock().await.paired_clients.is_empty());
        assert!(rt.pending_pairings().is_empty());
        assert!(rt.unsaved.lock().unwrap().is_empty());
        #[cfg(target_os = "linux")]
        assert!(rt.lock_pairings().unwrap().is_some());
    }
}

/// What the next Host finds if this one dies now, without any shutdown.
#[cfg(test)]
fn after_crash(dir: &std::path::Path) -> (tempfile::TempDir, HostRuntime) {
    let copy = tempfile::tempdir().unwrap();
    std::fs::copy(dir.join("host_state.json"), copy.path().join("host_state.json")).unwrap();
    let store = HostStore::new(copy.path()).unwrap();
    (copy, pairing_runtime(store))
}

#[tokio::test]
async fn a_failed_nearby_response_keeps_the_slot_until_its_removal_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = pairing_runtime(HostStore::new(dir.path()).unwrap());
    host.system_service = true;
    let rt = Arc::new(host);
    let (mut full, _peer) = tokio::io::duplex(1);
    let stall = rt.store.stall_next_save();
    let mut pair = Box::pin(complete_pairing(
        &mut full, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true)),
    ));
    let resume = tokio::select! {
        _ = &mut pair => panic!("ended before commit"),
        resume = stall => resume.unwrap(),
    };
    let rollback = rt.store.stall_next_save();
    drop(resume);
    let resume = tokio::select! {
        _ = &mut pair => panic!("ended before the rollback was saved"),
        resume = rollback => resume.unwrap(),
    };
    // The connection broke at the very last step.
    let mut disk = rt.store.read_state().unwrap();
    let candidate = disk.paired_clients.pop().unwrap();
    for n in 1..crate::local::MAX_DEVICES {
        disk.paired_clients.push(PairedClient {
            client_id: format!("visitor-{n}"), ..candidate.clone()
        });
    }
    assert!(rt.state.lock().await.paired_clients.is_empty());
    assert!(rt.slots_reserved(&disk, "next"));
    #[cfg(target_os = "linux")]
    assert!(rt.lock_pairings().is_err());
    // Shutdown does not wait for a slow disk, and does not free the slot.
    tokio::time::timeout(Duration::from_secs(10), rt.finish_saves()).await.unwrap();
    assert!(rt.slots_reserved(&disk, "next"));
    drop(resume);
    pair.await;
    rt.saves_idle().await;
    assert!(rt.unsaved.lock().unwrap().is_empty());
    assert!(!rt.slots_reserved(&disk, "next"));
    assert!(rt.store.read_state().unwrap().paired_clients.is_empty());
}

#[tokio::test]
async fn nearby_rechecks_desktop_after_the_last_route_check() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
    let runtime = rt.clone();
    let checks = AtomicUsize::new(0);
    let check = move || {
        // A desktop starts during the route check just after the rename.
        if checks.fetch_add(1, Ordering::Relaxed) + 1 == 5 {
            runtime.codes().session_key_guest = true;
        }
        true
    };
    let (mut out, mut peer) = tokio::io::duplex(4096);
    complete_pairing(&mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(check))).await;
    let msg = read_message(&mut peer).await.unwrap().unwrap();
    let MessageBody::PairResponse(response) = msg.body else { panic!() };
    assert!(!response.approved && response.auth_token.is_none());
    assert_eq!(response.reason.as_deref(), Some(deskpane_iroh::approval::ROUTE_CHANGED));
    assert!(rt.store.read_state().unwrap().paired_clients.is_empty());
}

#[tokio::test]
async fn nearby_client_can_leave_before_publication() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
    let (tx, answered) = tokio::sync::oneshot::channel();
    *rt.saves.answered.lock().unwrap() = Some(tx);
    let (mut out, mut peer) = tokio::io::duplex(4096);
    let runtime = rt.clone();
    let pair = tokio::spawn(async move {
        complete_pairing(&mut out, &runtime, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true))).await;
    });
    let publish = answered.await.unwrap();
    let msg = read_message(&mut peer).await.unwrap().unwrap();
    let MessageBody::PairResponse(response) = msg.body else { panic!() };
    assert!(response.approved);
    drop(peer);
    tokio::time::timeout(Duration::from_secs(2), pair).await.expect("still waiting for publication").unwrap();
    publish.send(()).unwrap();
    rt.saves_idle().await;
    let current = rt.state.lock().await;
    assert_eq!(current.paired_clients[0].auth_token, response.auth_token.unwrap());
}

#[tokio::test]
async fn no_token_follows_a_disconnect_that_has_finished() {
    use crate::local::{LocalHost, Request};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let mut host = pairing_runtime(HostStore::new(dir.path()).unwrap());
    host.service_gate = Some(tokio::sync::watch::channel(true).0);
    host.service_clipboard = Some(crate::service_clipboard::ServiceClipboard::new(true, || true));
    let rt = Arc::new(host);
    let checks = AtomicUsize::new(0);
    let runtime = rt.clone();
    // The fifth check runs after the save. The route itself stays valid.
    let valid = move || {
        if checks.fetch_add(1, Ordering::Relaxed) + 1 == 5 {
            assert_eq!(runtime.store.read_state().unwrap().paired_clients.len(), 1);
            let runtime = runtime.clone();
            std::thread::spawn(move || {
                let panel = LocalHost::new(runtime, String::new(), None, || None);
                let local = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                local.block_on(panel.apply(Request::Disconnect {})).unwrap();
            }).join().unwrap();
        }
        true
    };
    let (mut out, mut peer) = tokio::io::duplex(4096);
    complete_pairing(&mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(valid))).await;
    let msg = read_message(&mut peer).await.unwrap().unwrap();
    let MessageBody::PairResponse(response) = msg.body else { panic!() };
    assert!(!response.approved && response.auth_token.is_none());
    assert_eq!(response.reason.as_deref(), Some(deskpane_iroh::approval::ROUTE_CHANGED));
    rt.saves_idle().await;
    assert!(rt.unsaved.lock().unwrap().is_empty());
    assert!(rt.state.lock().await.paired_clients.is_empty());
    let (_dir, restarted) = after_crash(dir.path());
    assert!(restarted.state.lock().await.paired_clients.is_empty());
}

#[tokio::test]
async fn shutdown_retries_a_rollback_that_fails_while_it_waits() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
    let (mut full, _peer) = tokio::io::duplex(1);
    let stall = rt.store.stall_next_save();
    let mut pair = Box::pin(complete_pairing(
        &mut full, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true)),
    ));
    let resume = tokio::select! {
        _ = &mut pair => panic!("ended before commit"),
        resume = stall => resume.unwrap(),
    };
    drop(resume);
    rt.saves.disk.run(|| ()).await.unwrap();
    // Shutdown starts while the session still has to answer, so there is
    // nothing to remove yet. Without its limit, which a slow disk could reach.
    let mut drain = Box::pin(rt.drain_saves());
    tokio::select! {
        biased;
        _ = &mut drain => panic!("did not wait for the pairing"),
        () = std::future::ready(()) => (),
    }
    assert!(rt.unsaved.lock().unwrap().is_empty());
    rt.store.fail_next_write();
    let ((), drained) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(pair, drain)
    }).await.unwrap();
    drained.unwrap();
    assert!(rt.unsaved.lock().unwrap().is_empty());
    let (_dir, restarted) = after_crash(dir.path());
    assert!(restarted.state.lock().await.paired_clients.is_empty());
}

#[tokio::test]
async fn a_received_token_survives_a_crash_of_the_host() {
    {
        let dir = tempfile::tempdir().unwrap();
        let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
        let method = NearbyApproval(None, Arc::new(|| true));
        let (mut out, mut peer) = tokio::io::duplex(4096);
        let pair = complete_pairing(&mut out, &rt, "peer".into(), "Peer".into(), method);
        tokio::pin!(pair);
        let msg = tokio::select! {
            biased;
            msg = read_message(&mut peer) => msg,
            () = &mut pair => read_message(&mut peer).await,
        };
        let MessageBody::PairResponse(response) = msg.unwrap().unwrap().body else { panic!() };
        let (_dir, restarted) = after_crash(dir.path());
        let state = restarted.state.lock().await;
        assert_eq!(state.paired_clients.len(), 1);
        assert_eq!(Some(&state.paired_clients[0].auth_token), response.auth_token.as_ref());
    }
}

/// Every real Host has this runtime, where the rename takes another path.
#[tokio::test(flavor = "multi_thread")]
async fn nearby_pairing_works_on_a_multi_threaded_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
    let runtime = rt.clone();
    let (mut out, mut peer) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        complete_pairing(&mut out, &runtime, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true))).await;
    }).await.unwrap();
    let msg = read_message(&mut peer).await.unwrap().unwrap();
    let MessageBody::PairResponse(response) = msg.body else { panic!() };
    let state = rt.state.lock().await;
    assert!(response.approved && response.auth_token.as_ref() == Some(&state.paired_clients[0].auth_token));
    assert_eq!(rt.store.read_state().unwrap().paired_clients, state.paired_clients);
}

#[tokio::test]
async fn stalled_session_ends_on_heartbeat_timeout_without_connection_close() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = pairing_runtime(HostStore::new(dir.path()).unwrap());
    rt.heartbeat_timeout = Duration::from_millis(50);
    let rt = Arc::new(rt);
    let (mut out, mut peer) = tokio::io::duplex(4096);
    complete_pairing(&mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true))).await;
    let msg = read_message(&mut peer).await.unwrap().unwrap();
    let MessageBody::PairResponse(response) = msg.body else { panic!() };
    let token = response.auth_token.unwrap();

    // Keep the duplex open and silent: `handle_connection` has no `iroh_conn`, so its
    // `lost` future stays pending forever, matching a connection whose `closed()` never wakes.
    let (mut client, server) = tokio::io::duplex(65536);
    let session = tokio::spawn(handle_connection(server, rt.clone()));
    write_message(&mut client, &WireMessage::v1(MessageBody::Hello(deskpane_protocol::Hello {
        client_id: "peer".into(),
        client_name: "Peer".into(),
        auth_token: token,
        capabilities: Capabilities::default(),
        session: None,
    }))).await.unwrap();
    let reply = read_message(&mut client).await.unwrap().unwrap().body;
    assert!(matches!(reply, MessageBody::Welcome(_)), "{reply:?}");

    tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("session should end on heartbeat timeout even if connection close never wakes")
        .unwrap();
    assert!(rt.active_session_client_id.lock().await.is_none());
}

#[tokio::test]
async fn a_device_back_before_its_pairing_is_listed_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
    let (mut out, _peer) = tokio::io::duplex(4096);
    let stall = rt.store.stall_next_save();
    let pair = complete_pairing(&mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true)));
    tokio::pin!(pair);
    let resume = tokio::select! {
        _ = &mut pair => panic!("ended before commit"),
        resume = stall => resume.unwrap(),
    };
    let token = rt.pending_pairings().remove(0).auth_token;
    let (mut client, server) = tokio::io::duplex(65536);
    let session = tokio::spawn(handle_connection(server, rt.clone()));
    write_message(&mut client, &WireMessage::v1(MessageBody::Hello(deskpane_protocol::Hello {
        client_id: "peer".into(),
        client_name: "Peer".into(),
        auth_token: token,
        capabilities: Capabilities::default(),
        session: None,
    }))).await.unwrap();
    let reply = read_message(&mut client);
    tokio::pin!(reply);
    // Let the session check the token while the pairing cannot be saved.
    tokio::select! {
        reply = &mut reply => panic!("answered before the save: {reply:?}"),
        () = tokio::time::sleep(Duration::from_millis(200)) => (),
    }
    drop(resume);
    let ((), reply) = tokio::join!(pair, reply);
    assert!(matches!(reply.unwrap().unwrap().body, MessageBody::Welcome(_)));
    session.abort();
}

/// The client has its token, but the Host has not listed the pairing yet.
#[tokio::test]
async fn a_nearby_device_back_right_after_the_answer_waits_and_can_be_removed() {
    for removed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
        let (tx, answered) = tokio::sync::oneshot::channel();
        *rt.saves.answered.lock().unwrap() = Some(tx);
        let (mut out, mut peer) = tokio::io::duplex(4096);
        let runtime = rt.clone();
        let pair = tokio::spawn(async move {
            complete_pairing(&mut out, &runtime, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true))).await;
        });
        let publish = answered.await.unwrap();
        let msg = read_message(&mut peer).await.unwrap().unwrap();
        let MessageBody::PairResponse(response) = msg.body else { panic!() };
        assert!(response.approved);
        assert!(rt.state.lock().await.paired_clients.is_empty());

        let (mut client, server) = tokio::io::duplex(65536);
        let session = tokio::spawn(handle_connection(server, rt.clone()));
        write_message(&mut client, &WireMessage::v1(MessageBody::Hello(deskpane_protocol::Hello {
            client_id: "peer".into(),
            client_name: "Peer".into(),
            auth_token: response.auth_token.unwrap(),
            capabilities: Capabilities::default(),
            session: None,
        }))).await.unwrap();
        let reply = read_message(&mut client);
        tokio::pin!(reply);
        tokio::select! {
            reply = &mut reply => panic!("answered before the pairing was listed: {reply:?}"),
            () = tokio::time::sleep(Duration::from_millis(200)) => (),
        }
        let removal = removed.then(|| {
            let rt = rt.clone();
            tokio::spawn(async move { rt.revoke_client("peer").await })
        });
        if removed {
            tokio::time::timeout(Duration::from_secs(30), async {
                while !rt.pending_pairings().is_empty() {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
        }
        publish.send(()).unwrap();
        pair.await.unwrap();
        let reply = reply.await.unwrap().unwrap().body;
        if let Some(removal) = removal {
            assert!(matches!(reply, MessageBody::Error(_)), "{reply:?}");
            assert!(removal.await.unwrap().unwrap());
            assert!(rt.state.lock().await.paired_clients.is_empty());
        } else {
            assert!(matches!(reply, MessageBody::Welcome(_)), "{reply:?}");
        }
        assert_eq!(rt.store.read_state().unwrap().paired_clients.is_empty(), removed);
        session.abort();
    }
}

#[tokio::test]
async fn nearby_sends_no_token_if_the_last_step_of_the_save_fails() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(pairing_runtime(HostStore::new(dir.path()).unwrap()));
    let (mut out, mut peer) = tokio::io::duplex(4096);
    let stall = rt.store.stall_next_save();
    let mut pair = Box::pin(complete_pairing(
        &mut out, &rt, "peer".into(), "Peer".into(), NearbyApproval(None, Arc::new(|| true)),
    ));
    let resume = tokio::select! {
        _ = &mut pair => panic!("ended before commit"),
        resume = stall => resume.unwrap(),
    };
    // A file cannot replace a directory.
    let path = dir.path().join("host_state.json");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    drop(resume);
    pair.await;
    let msg = read_message(&mut peer).await.unwrap().unwrap();
    let MessageBody::PairResponse(response) = msg.body else { panic!() };
    assert_eq!(response.reason.as_deref(), Some("pairing_save_failed"));
    assert!(!response.approved && response.auth_token.is_none());
    assert!(rt.state.lock().await.paired_clients.is_empty());
}

#[test]
fn approval_rate_is_global_across_names_and_clients() {
    let mut attempts = LanPrompts::default();
    let now = Instant::now();
    for (t, expected) in [
        (0, true),
        (1, false),
        (7, false),
        (8, true),
        (17, true),
        (59, false),
        (60, true),
    ] {
        assert_eq!(
            allow_prompt(&mut attempts, now + Duration::from_secs(t), "peer"),
            expected
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod policy_echo_tests {
    use super::*;
    use crate::{policy::tests::storage::hosts, session_images::SessionImages};
    use deskpane_protocol::{ClipboardUpdate, Hello};
    use tokio::sync::broadcast::error::TryRecvError;

    // Live policy negotiated, device sync enabled, no relay.
    struct Peer {
        runtime: Arc<HostRuntime>,
        hello: Hello,
        policy: u64,
        confirmed: u64,
        outbound: PrioritizedOutboundQueue,
        images: SessionImages,
        clipboard: ClipboardCoordinator,
        rx: broadcast::Receiver<String>,
    }

    impl Peer {
        async fn new(runtime: &Arc<HostRuntime>, id: &str, token: &str) -> Self {
            let hello = Hello {
                client_id: id.into(),
                client_name: id.into(),
                auth_token: token.into(),
                capabilities: Capabilities {
                    clipboard_text: true,
                    clipboard_policy: Some(0),
                    ..Default::default()
                },
                session: None,
            };
            let policy = runtime.current_clipboard_policy(id).await;
            assert_eq!(policy, 1);
            Self {
                runtime: runtime.clone(),
                images: SessionImages::new(
                    runtime.clone(), runtime.desktop.clone(), hello.clone(), "model".into(),
                ),
                hello,
                policy,
                confirmed: policy,
                outbound: Default::default(),
                clipboard: Default::default(),
                rx: runtime.desktop.subscribe_clipboard_changes(),
            }
        }

        async fn refresh(&mut self) {
            let latest = self.runtime.current_clipboard_policy(&self.hello.client_id).await;
            let mut check = true;
            assert!(refresh_clipboard_queue(
                latest, &mut self.policy, &mut self.confirmed, &mut self.outbound,
                &mut self.images, &mut check, &mut self.clipboard, &mut self.rx, true,
            ));
        }

        async fn copy(&mut self, text: &str) {
            let allowed = local_copy_allowed(
                &self.runtime, &self.hello.client_id, true, self.policy, true, self.confirmed,
            ).await;
            queue_local_text(
                &mut self.clipboard, &mut self.images, &mut self.outbound, "model",
                text.into(), allowed,
            ).await;
        }

        fn expect_policy(&mut self, expected: u64) {
            assert!(matches!(self.outbound.pop().unwrap().body,
                MessageBody::ClipboardPolicy { generation } if generation == expected));
        }

        fn expect_text(&mut self, expected: &str) {
            let MessageBody::ClipboardUpdate(update) = self.outbound.pop().unwrap().body else {
                panic!("expected host text");
            };
            assert_eq!(update.text, expected);
            assert!(self.outbound.is_empty());
        }

        // Stop at the coordinator's write decision, before any desktop operation.
        async fn expect_upload(&mut self, text: &str, expected: bool) {
            let mut state = self.runtime.state.lock().await;
            let allowed = remote_text_allowed(
                &self.runtime, &mut state, &self.hello, true, self.confirmed,
            );
            let update = ClipboardUpdate {
                update_id: Uuid::new_v4().to_string(),
                source_device_id: self.hello.client_id.clone(),
                host_seq: None,
                text: text.into(),
            };
            let before = self.clipboard.current_seq();
            let (ack, write) = self.clipboard.handle_remote_update(&update, allowed);
            assert_eq!((ack.applied, write), (expected, expected));
            assert_eq!(ack.host_seq, before + u64::from(expected));
        }
    }

    async fn reopen_a(writer: &HostRuntime, reader: &HostRuntime) {
        let mut notices = reader.control_tx.subscribe();
        for enabled in [false, true] {
            assert!(writer.set_clipboard_enabled("one", "a", enabled).await.unwrap());
        }
        reader.refresh_state().await.unwrap();
        assert!(matches!(notices.try_recv().unwrap(),
            HostControlCommand::SetClipboardEnabled { client_id, enabled: true }
                if client_id == "one"));
        assert!(matches!(notices.try_recv(), Err(TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn host_queues_policy_before_new_text_without_waiting_for_echo() {
        let (_dir, writer, reader) = hosts();
        let reader = Arc::new(reader);
        let mut a = Peer::new(&reader, "one", "a").await;
        let mut b = Peer::new(&reader, "two", "b").await;
        a.copy("old text").await;
        b.copy("kept").await;
        assert_eq!((a.outbound.len(), b.outbound.len()), (1, 1));

        reopen_a(&writer, &reader).await;
        a.refresh().await;
        b.refresh().await;
        assert_eq!((a.policy, a.confirmed, b.policy, b.confirmed), (2, 0, 1, 1));
        assert_eq!(a.outbound.len(), 1);
        a.copy("new text 🙂").await;
        assert_eq!(a.outbound.len(), 2);
        a.expect_policy(2);
        a.expect_text("new text 🙂");
        assert_eq!(a.confirmed, 0);
        b.expect_text("kept");
        b.copy("goes on").await;
        b.expect_text("goes on");

        for peer in [&mut a, &mut b] {
            peer.copy("before all off").await;
            assert_eq!(peer.outbound.len(), 1);
        }
        let mut notices = reader.control_tx.subscribe();
        reader.set_clipboard_allowed(false).await.unwrap();
        assert!(matches!(notices.try_recv().unwrap(), HostControlCommand::ClipboardPolicyChanged));
        assert!(matches!(notices.try_recv(), Err(TryRecvError::Empty)));
        for peer in [&mut a, &mut b] {
            peer.refresh().await;
            assert_eq!((peer.policy, peer.confirmed), (0, 0));
            peer.expect_policy(0);
            assert!(peer.outbound.is_empty());
            peer.copy("after all off").await;
            assert!(peer.outbound.is_empty());
            peer.expect_upload("sent while all off", false).await;
        }
    }

    #[tokio::test]
    async fn modeled_client_upload_requires_current_echo_after_one_refresh() {
        let (_dir, writer, reader) = hosts();
        let reader = Arc::new(reader);
        let mut a = Peer::new(&reader, "one", "a").await;
        let mut b = Peer::new(&reader, "two", "b").await;
        a.expect_upload("first", true).await;
        reopen_a(&writer, &reader).await;
        a.refresh().await;
        b.refresh().await;
        a.expect_policy(2);
        assert!(a.outbound.is_empty());
        assert_eq!(a.confirmed, 0);
        a.expect_upload("not echoed", false).await;
        confirm_clipboard_policy(1, a.policy, &mut a.confirmed);
        assert_eq!(a.confirmed, 0);
        a.expect_upload("stale echo", false).await;
        a.copy("still goes down").await;
        a.expect_text("still goes down");
        b.expect_upload("independent", true).await;
        confirm_clipboard_policy(2, a.policy, &mut a.confirmed);
        assert_eq!(a.confirmed, 2);
        a.expect_upload("current echo", true).await;
    }
}

#[cfg(test)]
mod text_control_tests {
    use super::*;
    use std::{future::Future, task::{Context, Waker}};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn revocation_drops_an_unstarted_copy_and_abandons_a_partial_frame() {
        assert_eq!(next_text_epoch(u64::MAX), 0);
        assert_eq!(next_text_epoch(0), 0);
        let msg = WireMessage::v1(MessageBody::ClipboardUpdate(deskpane_protocol::ClipboardUpdate {
            update_id: "prefix".into(), source_device_id: "host".into(), text: "private".into(), host_seq: Some(1),
        }));
        for started in [false, true] {
            let (mut writer, mut reader) = tokio::io::duplex(1);
            if !started { writer.write_all(&[42]).await.unwrap(); }
            let epoch = tokio::sync::watch::channel(1).0;
            let mut copy = Box::pin(write_text_frame(&mut writer, &msg, 1, &epoch));
            assert!(copy.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            epoch.send_replace(2);
            epoch.send_replace(3);
            assert_eq!(copy.await.is_err(), started);
            drop(writer);
            let mut bytes = vec![];
            reader.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, [if started { deskpane_protocol::encode_frame(&msg).unwrap()[0] } else { 42 }]);
        }
    }
}
