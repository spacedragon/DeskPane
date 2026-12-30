use deskpane_i18n as tr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use deskpane_protocol::{
    AudioStreamStatus, Capabilities, ClipboardAck, ClipboardUpdate,
    ControlState as WireControlState, DisplayInfo, DisplayState, Hello, MessageBody, PairRequest,
    Ping, PrioritizedOutboundQueue, VideoStreamStatus, Welcome, WireMessage, read_message,
    write_message,
};
use parking_lot::Mutex;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc};

use crate::bridge::NativeBridge;
use crate::model::clipboard::TextAccess;
use crate::model::clipboard_owner::{Attempt, Claim};
use crate::model::file_clipboard::{FileGrant, FileSource};
use crate::model::link::{Heartbeats, LinkQuality};
use crate::model::state::TransportKind;
use crate::model::store::PairedHostRecord;
use crate::transport::media::{NetworkVideoMetrics, spawn_iroh_media_receiver};
use crate::transport::{ConnectedTransport, HostTransport, TlsTcpTransport, TransportTarget};

#[cfg(windows)]
mod windows_clipboard;
#[cfg(windows)]
pub use windows_clipboard::ClipboardGrants;

mod delivery;
mod images;
use images::{Dial, Images, is_same_host};
mod permit;
use permit::{Left, Permit, WhilePermitted};
pub use images::{ImageAccess, ImageGrant, ImageJob, ImageProblem, ReadyImage};

// A QUIC desktop can also be reopening an authorized Linux portal. Bound both
// the silence between messages and the entire exchange.
//
// `guest` gets the name of the visitor who has the desktop, if that is why.
async fn desktop_reply(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    over_iroh: bool,
    guest: &mut Option<String>,
) -> Result<Result<Option<WireMessage>, deskpane_protocol::FrameError>, tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(95), async {
        loop {
            let reply = tokio::time::timeout(Duration::from_secs(6), read_reply(reader, guest)).await?;
            if over_iroh
                && let Ok(Some(msg)) = &reply
                && matches!(msg.body, MessageBody::Ping(Ping { seq: 0, sent_at_ms: 0 }))
            {
                continue;
            }
            return Ok(reply);
        }
    })
    .await?
}

/// Like `read_message`, but keeps the optional fields of a refusal.
async fn read_reply(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    guest: &mut Option<String>,
) -> Result<Option<WireMessage>, deskpane_protocol::FrameError> {
    use tokio::io::AsyncReadExt;
    let mut frame = vec![0; 4];
    match reader.read_exact(&mut frame).await {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        read => read?,
    };
    let length = u32::from_be_bytes(frame[..].try_into().unwrap()) as usize;
    // Leave refusing a wrong length to the usual reader below.
    if (1..=deskpane_protocol::MAX_FRAME_BYTES).contains(&length) {
        frame.resize(4 + length, 0);
        reader.read_exact(&mut frame[4..]).await?;
    }
    let msg = read_message(&mut frame.as_slice()).await?;
    if let Some(WireMessage { body: MessageBody::Error(err), .. }) = &msg
        && err.code == deskpane_protocol::ErrorCode::SessionBusy
        && let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&frame[4..])
        && raw["payload"]["holder"] == "guest"
    {
        let name = raw["payload"]["name"].as_str().unwrap_or_default();
        *guest = Some(deskpane_protocol::code::clean_name(name));
    }
    Ok(msg)
}

pub(crate) fn shared_runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("deskpane-net")
            .enable_all()
            .build()
            .expect("failed to build DeskPane Tokio runtime")
    })
}

/// For a Host in the same process as the client. It saves its settings with a
/// disk sync, and a slow disk must not stop the two threads above, which serve
/// the connections of all other tests as well.
#[cfg(test)]
pub(crate) fn host_runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("test-host")
            .enable_all()
            .build()
            .unwrap()
    })
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct PairOutcome {
    pub approved: bool,
    pub host_id: String,
    pub host_name: String,
    pub auth_token: Option<String>,
    pub cert_fingerprint: String,
    pub reason: Option<String>,
}

/// Keep the original grant and the selection known before the offer
/// could wait for the UI or for clipboard ownership.
#[cfg(windows)]
#[derive(Debug, Clone)]
pub struct ImageArrival {
    pub grant: ImageGrant,
    pub selection: Option<(u64, i64)>,
}

#[cfg(not(windows))]
pub type ImageArrival = ImageGrant;

#[derive(Debug, Clone)]
pub enum HostClientEvent {
    Connecting {
        host_id: String,
        address: String,
        port: u16,
    },
    Connected {
        session_id: u64,
        host_id: String,
        transport: TransportKind,
        welcome: Welcome,
        routes: Option<Box<super::RouteRefresh>>,
    },
    RttUpdated {
        session_id: u64,
        quality: LinkQuality,
    },
    DisplayStateChanged(DisplayState),
    ControlStateChanged(u64, u64, WireControlState),
    HostUpdateStatus(u64, deskpane_protocol::HostUpdateStatus),
    VirtualDisplayStatus(deskpane_protocol::VirtualDisplayStatus),
    ClipboardPolicyChanged(u64),
    ClipboardUpdate(u64, Arrived, ClipboardUpdate),
    ClipboardAck(u64, ClipboardAck),
    /// The Host offers an image under the grant that held on arrival.
    ClipboardImageOffer(u64, ImageArrival, deskpane_protocol::ClipboardImageOffer),
    /// The Host wrote or refused an image of ours.
    ClipboardImageAck(u64, deskpane_protocol::ClipboardImageAck),
    ClipboardImageReady(u64, String, ReadyImage),
    ClipboardImageFailed(u64, String, ImageProblem),
    FileClipboardState(u64, Option<FileGrant>),
    /// The Host offers files under the grant that held on arrival.
    FileClipboardUpdate(u64, tokio::sync::watch::Receiver<()>, deskpane_protocol::FileClipboardUpdate),
    FileClipboardAck(u64, deskpane_protocol::FileClipboardAck),
    VideoStreamStatus(VideoStreamStatus),
    VideoHealth(Box<deskpane_protocol::VideoHealth>, Instant, u64, u64),
    VideoGap(u32),
    VideoTrace(bool, Vec<deskpane_protocol::messages::VideoTrace>),
    VideoRequestWritten {
        started: Instant,
        written: Instant,
        connect_to_welcome_ms: u64,
    },
    AppScene(deskpane_protocol::AppScene),
    SceneChanged(deskpane_protocol::Scene),
    PcmAvailable(bool),
    AudioStreamStatus(AudioStreamStatus),
    NetworkVideoMetrics {
        stream_id: u16,
        metrics: NetworkVideoMetrics,
    },
    /// `Disconnected` of the same session follows.
    Refused { session_id: u64, why: Refusal },
    /// If fatal, `Disconnected` of the same session follows.
    HostError {
        session_id: u64,
        message: String,
        fatal: bool,
    },
    /// Can still wait for the UI when another session has replaced this one.
    Disconnected {
        session_id: u64,
        reason: String,
    },
    PairWaiting(u64, String),
    PairApprovalNeeded(u64),
    PairFinished(u64, Result<PairOutcome, String>),
    /// After a failure also with the attempts that are still on disk.
    CodeFinished(
        u64,
        Result<super::code::Granted, super::code::Failure>,
        Option<Vec<crate::model::pending::Pending>>,
    ),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A visitor with this name has the desktop. A paired device may take over.
    Guest(String),
    /// A paired device has it, or somebody this Host does not name.
    InUse,
    /// A paired device took over from this visit.
    TakenOver,
    /// The Host no longer knows this visit.
    VisitOver,
    /// The Host does not share its desktop with this visit, for example because
    /// sharing is not set up there. The visit itself goes on. The text says why.
    NotShared(String),
}

/// How to open a desktop, apart from who connects to whom.
pub(crate) struct Opening {
    /// The user asked for it. Otherwise it is an automatic reconnect.
    pub explicit: bool,
    /// The user has just agreed to disconnect a visitor. Never kept.
    pub take_over: bool,
    pub frosted_preview: bool,
    pub expected_update_host: Option<String>,
    /// A temporary visit has its own key and thus its own transport.
    pub transport: Option<Arc<dyn HostTransport>>,
}

impl Default for Opening {
    fn default() -> Self {
        Self {
            explicit: true,
            take_over: false,
            frosted_preview: true,
            expected_update_host: None,
            transport: None,
        }
    }
}

#[derive(Default)]
struct InputTimes {
    entries: [Option<(u64, Instant)>; 32],
    peak_us: u64,
}

impl InputTimes {
    fn push(&mut self, msg: &WireMessage) {
        if let MessageBody::InputEvent(ev) = &msg.body {
            self.entries[ev.seq as usize % 32] = Some((ev.seq, Instant::now()));
        }
    }
    fn sent(&mut self, seq: u64) {
        if let Some((id, at)) = self.entries[seq as usize % 32]
            && seq == id
        {
            self.peak_us = self.peak_us.max(at.elapsed().as_micros() as u64);
        }
    }
}

// Only the UI can confirm a permission, and only by successfully queuing a
// control declaration. The reader may be several permissions ahead of it.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum TextControl {
    #[default]
    Legacy,
    Locked,
    Paused(u64),
    Waiting(u64),
    Confirmed(u64),
}

impl TextControl {
    fn welcome(enabled: bool, epoch: Option<u64>) -> Self {
        match (enabled, epoch) {
            (true, None) => Self::Legacy,
            (true, Some(n)) if n != 0 => Self::Waiting(n),
            (false, Some(0)) => Self::Paused(0),
            _ => Self::Locked,
        }
    }

    fn notice(self, state: &WireControlState) -> Self {
        use TextControl::*;
        match (self, state.active, state.text_control_epoch) {
            (Legacy, true, _) => Legacy,
            (Waiting(n) | Confirmed(n) | Paused(n), false, Some(0)) => Paused(n),
            (Paused(n), true, Some(next)) if next > n => Waiting(next),
            (Waiting(n) | Confirmed(n), true, Some(same)) if same == n => self,
            // No downgrade on an ambiguous or missing confirmation.
            _ => Locked,
        }
    }

    fn allowed(self) -> bool {
        matches!(self, Self::Legacy | Self::Confirmed(_))
    }

    fn waiting(self) -> Self {
        if let Self::Confirmed(n) = self { Self::Waiting(n) } else { self }
    }
}

// A grant lives only until the next local intent, Host state or disconnect.
// Dropping its sole sender also cancels deferred clipboard transfers, even
// when the UI hasn't drained the network events yet.
#[derive(Default)]
struct DesktopOutbound {
    #[cfg(test)]
    pause_cleanup: Option<handover::CleanupPause>,
    queue: PrioritizedOutboundQueue,
    delivery: delivery::Delivery,
    media: Option<tokio::task::JoinHandle<()>>,
    revision: u64,
    controlling: bool,
    /// The UI has queued control but has not finished checking ownership.
    starting_control: usize,
    clipboard_disabled: bool,
    /// Host-wide policy is independent of this device's ClipboardToggle.
    /// None is the legacy protocol, which cannot report a withdrawal.
    clipboard_policy: Option<u64>,
    text_control: TextControl,
    // Even a mixed-version connection with text locked may still use the
    // shared owner/lease for images and files under their separate grants.
    other_formats: bool,
    grant: Option<FileSource>,
    /// The newest offer of files that left under `grant`.
    offered_files: Option<String>,
    /// Copied text leaves only under this grant. It ends here as soon as the
    /// Host ends control, while the UI may not have heard about that yet.
    text_grant: Option<tokio::sync::watch::Sender<()>>,
    /// The Host can send before the UI asks for a grant. End the generation
    /// on withdrawal, even if the UI never saw that permission.
    text_generation: u64,
    /// After local withdrawal even an enabled Host must wait for a new grant.
    text_paused_locally: bool,
    /// A reported loss of control binds even a caller that immediately asks
    /// again. Only queued control clears it, independently of the saved opt-in.
    text_control_paused: bool,
    /// Like the Host, remember control through repeated hidden-picture
    /// reports even while device sync is off and there is no text grant.
    background_text: bool,
    /// The latest Host pause the UI still has to process. Earlier events
    /// (including ACKs that refresh access) cannot claim the resumed grant.
    pending_text_pause: Option<u64>,
    /// The turn of this session to use the clipboard. A copy that has not
    /// left when the turn ends never does.
    claim: Option<Arc<Claim>>,
    /// Counts the turns.
    turn: u64,
    /// Copied text was discarded, and the UI does not know yet.
    text_withdrawn: bool,
    /// The writer took a text update but has not submitted its last byte.
    writing_text: Option<String>,
    images: Images,
    /// The job that waits for the Host to answer about this image.
    image_answers: Option<(String, mpsc::UnboundedSender<deskpane_protocol::ClipboardImageStage>)>,
    host_control: bool,
    /// The displays of the Host changed, and control was not confirmed since.
    displays_changed: bool,
}

impl DesktopOutbound {
    fn host_policy(&mut self, generation: u64) -> bool {
        // Even an enabled-to-enabled change ends the old grant. The Host
        // may have closed and reopened before its session could report it.
        self.end_text();
        self.invalidate();
        self.end_images();
        // Echo on the same ordered stream, ahead of any newly granted copy.
        // If the queue is full of control messages, fail closed.
        let queued = self.queue.push(WireMessage::v1(MessageBody::ClipboardPolicy { generation }));
        self.clipboard_policy = Some(if queued { generation } else { 0 });
        queued
    }

    fn retire_text_grant(&mut self) {
        self.text_generation += 1;
        self.text_grant = None;
    }

    fn end_text(&mut self) {
        self.retire_text_grant();
        self.text_withdrawn |= self.queue.discard_clipboard_text();
        self.text_withdrawn |= self.writing_text.take().is_some();
    }

    fn control_event(&mut self, id: u64, state: WireControlState) -> HostClientEvent {
        self.host_control(&state);
        if !state.active {
            self.pending_text_pause = Some(self.text_generation);
        }
        HostClientEvent::ControlStateChanged(id, self.text_generation, state)
    }

    /// Nothing may be granted before the Host allows control.
    fn host_control(&mut self, state: &WireControlState) {
        if self.delivery.failed { return; }
        if state.reason == "display_changed" && !state.active {
            self.text_control = self.text_control.waiting();
        } else {
            let next = self.text_control.notice(state);
            if state.active && next != self.text_control {
                self.end_text();
            }
            self.text_control = next;
        }
        if state.active {
            self.host_control = true;
            self.displays_changed = false;
            return;
        }
        if state.reason == "display_changed" {
            self.displays_changed = true;
        } else {
            self.host_control = false;
        }
        if self.background_text {
            self.background_text = false;
            self.text_control_paused = true;
        }
        self.invalidate();
        self.end_images();
        self.end_text();
    }

    fn grant_text(&mut self) -> Option<TextGrant> {
        if !self.text_control.allowed() { return None; }
        self.grant_lease()
    }

    fn grant_lease(&mut self) -> Option<TextGrant> {
        if self.text_grant.is_some() {
            self.end_text();
        }
        self.start_text()
    }

    fn text_allowed(&self) -> bool {
        !self.delivery.failed && self.host_control && !self.displays_changed && !self.clipboard_disabled
            && !self.text_control_paused
            && self.clipboard_policy != Some(0)
    }

    fn start_text(&mut self) -> Option<TextGrant> {
        if !self.text_allowed() {
            return None;
        }
        self.text_paused_locally = false;
        let (tx, rx) = tokio::sync::watch::channel(());
        self.text_grant = Some(tx);
        Some(TextGrant(rx))
    }

    fn holds_text(&self, grant: &TextGrant) -> bool {
        self.text_grant.as_ref().is_some_and(|tx| grant.0.same_channel(&tx.subscribe()))
    }

    /// Whether text that is read now could leave under `grant`.
    fn text_access(&self, grant: &TextGrant) -> TextAccess {
        match self.text_control {
            _ if !self.holds_text(grant) => TextAccess::Ended,
            TextControl::Locked => TextAccess::Locked,
            control if control.allowed() => TextAccess::Allowed,
            _ => TextAccess::Ended,
        }
    }

    /// False if `grant` has ended. The text is then dropped.
    fn push_text(&mut self, grant: &TextGrant, msg: WireMessage) -> bool {
        matches!(msg.body, MessageBody::ClipboardUpdate(_)) && self.text_control.allowed()
            && self.holds_text(grant) && self.queue.push(msg)
    }

    /// What a copy that just left the queue may be sent under.
    fn permit(&self, copy: &MessageBody) -> Option<Permit> {
        let grant = match copy {
            MessageBody::ClipboardUpdate(_) => self.text_grant.as_ref(),
            MessageBody::ClipboardImageOffer(_) => self.image_grant(),
            _ => self.grant.as_ref().map(|source| &source.signal),
        };
        Some(Permit { claim: self.claim.clone(), grant: grant?.subscribe() })
    }

    /// A copy left the queue, but the connection never got any of it.
    fn dropped(&mut self, copy: &MessageBody, left: Left, original: &Permit) {
        if self.turn_lost() {
            self.end_turn();
        } else if left == Left::InDoubt
            // The UI may have replaced the grant while we took the lock.
            && self.permit(copy).is_some_and(|now| now.grant.same_channel(&original.grant))
        {
            // The user interface learns that the Host does not have it.
            match copy {
                MessageBody::ClipboardUpdate(_) => {
                    self.end_text();
                    self.text_withdrawn = true;
                }
                MessageBody::ClipboardImageOffer(_) => self.renew_images(),
                _ => {}
            }
        }
    }

    fn arrived(&self) -> Arrived {
        Arrived {
            policy: self.clipboard_policy,
            turn: self.has_turn().then_some(self.turn),
            text_generation: (self.starting_control == 0 && self.text_control.allowed()
                && self.text_allowed() && !self.text_paused_locally)
                .then_some(self.text_generation),
        }
    }

    fn still_holds(&self, arrived: Arrived) -> bool {
        self.text_control.allowed() && arrived.policy == self.clipboard_policy && arrived.turn == Some(self.turn)
            && arrived.text_generation == Some(self.text_generation)
    }

    /// Whether nobody took the clipboard since `claim`.
    fn has_turn(&self) -> bool {
        self.claim.as_ref().is_none_or(|claim| claim.holds())
    }

    // Busy does not end the turn. Doing so would replace the file grant
    // without giving the UI its new receiver. Permit still needs a positive
    // check before every write and rejects the copy if verification times out.
    fn turn_lost(&self) -> bool {
        self.claim.as_ref().is_some_and(|claim| matches!(claim.try_hold(), Attempt::Lost))
    }

    /// Ends every grant that copies of this side or of the Host travel under,
    /// and takes back what waits. The Host still allows what it allowed, so
    /// new grants replace them. Returns that for files.
    fn end_turn(&mut self) -> Option<FileGrant> {
        self.turn += 1;
        self.end_text();
        self.renew_images();
        self.queue.discard_file_clipboard();
        self.offered_files = None;
        let grant = self.grant.as_mut()?;
        *grant = FileSource::new();
        Some(grant.subscribe())
    }

    fn pop(&mut self) -> Option<WireMessage> {
        if self.starting_control != 0 || self.delivery.failed { return None; }
        loop {
            let msg = self.queue.pop()?;
            if is_copy(&msg.body) && self.turn_lost() {
                self.text_withdrawn |= matches!(msg.body, MessageBody::ClipboardUpdate(_));
                self.end_turn();
                continue;
            }
            if !matches!(msg.body, MessageBody::ClipboardUpdate(_))
                || self.text_control.allowed() && self.text_grant.is_some()
            {
                return Some(msg);
            }
            self.text_withdrawn = true;
        }
    }

    fn close(&mut self) {
        if let Some(media) = self.media.take() {
            media.abort();
        }
        self.host_control = false;
        self.invalidate();
        self.end_images();
        self.images = Images::Unsupported;
        self.end_text();
    }

    /// The Host refused an offer of files. That ends the grant only if the
    /// offer went out under it and is still the newest. Older Hosts withdraw
    /// the permission itself with an answer that names no offer.
    fn refuse_files(&mut self, update_id: &str) {
        if update_id.is_empty() || self.offered_files.as_deref() == Some(update_id) {
            self.invalidate();
        }
    }

    fn invalidate(&mut self) {
        self.grant = None;
        self.offered_files = None;
        self.queue.discard_file_clipboard();
    }

    fn push(&mut self, msg: WireMessage) {
        self.push_from_ui(msg, None);
    }

    fn push_from_ui(&mut self, mut msg: WireMessage, observed: Option<u64>) {
        if self.delivery.failed { return; }
        let mut confirmation = None;
        if let MessageBody::ControlState(state) = &mut msg.body {
            // A caller cannot supply its own wire stamp. Bind the UI observation
            // at enqueue, never at dequeue or when the reader learns of a grant.
            if state.active && self.host_control && self.pending_text_pause.is_none()
                && let TextControl::Waiting(n) | TextControl::Confirmed(n) = self.text_control
                && observed == Some(n)
            {
                confirmation = Some(n);
            }
            state.text_control_epoch = confirmation;
        }
        // What ends access counts at once. What starts it counts only if the
        // Host will hear of it.
        let (control, sync) = match &msg.body {
            MessageBody::ControlState(state) => {
                // Waiting alone cannot start control. A queued activation or
                // a live grant can continue without granting a new copy.
                self.background_text = !state.active && state.reason == "awaiting_picture"
                    && self.host_control && !self.displays_changed && !self.text_control_paused
                    && (self.controlling || self.background_text || self.text_grant.is_some());
                if !state.active && !self.background_text {
                    self.text_control = self.text_control.waiting();
                    if !self.text_control_paused {
                        self.text_control_paused = true;
                        self.end_text();
                    }
                }
                (Some(state.active), None)
            }
            MessageBody::ClipboardToggle(toggle) => (None, Some(toggle.enabled)),
            // These need their grant.
            MessageBody::ClipboardPolicy { .. }
            | MessageBody::ClipboardUpdate(_)
            | MessageBody::ClipboardImageOffer(_)
            | MessageBody::ClipboardImageAck(_)
            | MessageBody::FileClipboardUpdate(_)
            | MessageBody::FileClipboardAck(_) => return,
            _ => {
                self.enqueue(msg);
                return;
            }
        };
        if sync == Some(false) {
            self.clipboard_disabled = true;
            self.end_text();
        }
        self.invalidate();
        self.end_images();
        let queued = self.enqueue(msg);
        // The Host counts only what it receives. A refused request leaves
        // control or sync off here, so an earlier number cannot grant anything.
        self.revision += u64::from(queued);
        if let Some(active) = control {
            self.controlling = active && queued;
            if active && !queued && self.text_grant.is_none() && !self.text_control_paused {
                self.text_control_paused = true;
                self.end_text();
            }
            // This confirms control for the new displays, as on the Host.
            if active && queued {
                if let Some(epoch) = confirmation {
                    self.text_control = TextControl::Confirmed(epoch);
                } else if matches!(self.text_control, TextControl::Confirmed(_)) {
                    self.text_control = self.text_control.waiting();
                    self.end_text();
                }
                self.text_control_paused = false;
                self.displays_changed = false;
                // The UI may still have Host notices ahead of its first
                // copy. It cannot write until it acquires the actual grant.
                self.text_paused_locally = false;
            }
        }
        if sync == Some(true) && queued {
            self.clipboard_disabled = false;
        }
    }

    fn confirm(&mut self, revision: u64, enabled: bool) -> Option<FileGrant> {
        self.invalidate();
        if !enabled || !self.controlling || self.clipboard_disabled || revision != self.revision
            || self.clipboard_policy == Some(0)
        {
            return None;
        }
        Some(self.grant.insert(FileSource::new()).subscribe())
    }
}

/// What held when a copy of the Host arrived. The user interface can be late.
/// It must not use the copy under a permission or a turn that began since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrived {
    pub(crate) policy: Option<u64>,
    /// Nothing if another session had the clipboard.
    pub(crate) turn: Option<u64>,
    /// Nothing while text was disabled, even if it resumes before delivery.
    pub(crate) text_generation: Option<u64>,
}

fn is_copy(body: &MessageBody) -> bool {
    matches!(
        body,
        MessageBody::ClipboardUpdate(_)
            | MessageBody::ClipboardImageOffer(_)
            | MessageBody::FileClipboardUpdate(_)
    )
}

/// See `HostSessionClient::text_stop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextStop {
    /// Until the session connects again. Images and files may still leave,
    /// unless the Host takes `only_text`.
    Locked { only_text: bool },
    /// The Host paused, and may have resumed since. The UI has yet to hear.
    Paused,
}

/// The right to send copied text. Never valid again once it ended.
#[derive(Debug, Clone)]
pub struct TextGrant(tokio::sync::watch::Receiver<()>);

impl TextGrant {
    // The transport retires the channel when control changes. The worker
    // must not take the outbound lock: a native write can already hold it.
    #[cfg(target_os = "linux")]
    pub(crate) fn linux_text_permission(&self, access: TextAccess) -> tokio::sync::watch::Receiver<()> {
        if access == TextAccess::Allowed {
            self.0.clone()
        } else {
            // A live shared lease may only authorize other formats.
            tokio::sync::watch::channel(()).1
        }
    }

    pub fn is_live(&self) -> bool {
        self.0.has_changed().is_ok()
    }
}

fn is_cleanup(body: &MessageBody) -> bool {
    matches!(body, MessageBody::ReleaseAllInput(_) | MessageBody::StopStream(_)
        | MessageBody::StopAudioStream(_)
        | MessageBody::Gamepad(deskpane_protocol::GamepadMessage { state: None, .. }))
}

struct ActiveSessionHandle {
    dial: Arc<Dial>,
    input_times: Arc<Mutex<InputTimes>>,
    outbound: Arc<Mutex<DesktopOutbound>>,
    outbound_notify: Arc<Notify>,
    cancel_tx: mpsc::UnboundedSender<Vec<WireMessage>>,
    /// Ends the right to come back as well.
    ending: Arc<AtomicBool>,
}

/// A writer can be awake already. Fence dequeue itself until the UI has
/// taken its turn and baseline, without holding a mutex across local I/O.
#[must_use]
pub struct PendingControl {
    outbound: Arc<Mutex<DesktopOutbound>>,
    notify: Arc<Notify>,
}

impl Drop for PendingControl {
    fn drop(&mut self) {
        self.outbound.lock().starting_control -= 1;
        self.notify.notify_one();
    }
}

struct RevokeOnDrop(Arc<Mutex<DesktopOutbound>>);

impl Drop for RevokeOnDrop {
    fn drop(&mut self) {
        self.0.lock().close();
    }
}

const TAKEN_OVER: &str = "taken_over";
/// The only answer that ends a visit. A Host without this visit sends it.
const UNKNOWN_CLIENT: &str = "deskpane:invalid_token";

/// Whether the Host gave the desktop to a paired device. It can do that at any
/// time, also before its Welcome.
fn was_taken_over(connection: Option<&deskpane_iroh::Connection>) -> bool {
    use deskpane_iroh::iroh::endpoint::ConnectionError::ApplicationClosed;
    matches!(connection.and_then(|c| c.close_reason()),
        Some(ApplicationClosed(close)) if close.reason == TAKEN_OVER.as_bytes())
}

/// The shared messages do not know these optional fields yet. See "One-time
/// code exchange" in `protocol/schema.md`.
async fn write_hello(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    hello: &WireMessage,
    explicit: bool,
    take_over: bool,
) -> Result<(), deskpane_protocol::FrameError> {
    use tokio::io::AsyncWriteExt;
    hello.validate().map_err(deskpane_protocol::FrameError::Validation)?;
    let mut json = serde_json::to_value(hello)?;
    let payload = &mut json["payload"];
    payload["capabilities"]["guest_takeover"] = true.into();
    if !explicit {
        payload["automatic"] = true.into();
    }
    if explicit && take_over {
        payload["take_over"] = true.into();
    }
    let body = serde_json::to_vec(&json)?;
    writer.write_u32(body.len() as u32).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

const FINISH_FRAME: Duration = Duration::from_millis(250);
const DRAIN_REPLIES: Duration = Duration::from_millis(500);

#[derive(Clone)]
struct Closing {
    host: String,
    deadline: Instant,
    // The receiver lives in the network task through the final read.
    cancel: mpsc::UnboundedSender<Vec<WireMessage>>,
}

impl Closing {
    fn pending(&self) -> bool {
        !self.cancel.is_closed() && Instant::now() < self.deadline
    }
}

pub struct HostSessionClient {
    transport: Arc<dyn HostTransport>,
    event_tx: Sender<HostClientEvent>,
    pair_task: Mutex<Option<tokio::task::AbortHandle>>,
    active: Mutex<Option<ActiveSessionHandle>>,
    closing: Mutex<Vec<Closing>>,
    media_bridge: Mutex<Option<Arc<NativeBridge>>>,
    /// Whether text on the local clipboard can be used at all.
    local_clipboard: AtomicBool,
    local_images: AtomicBool,
    #[cfg(windows)]
    pub(crate) image_selection: Arc<dyn Fn() -> Option<(u64, i64)> + Send + Sync>,
    session_seq: AtomicU64,
    active_session_id: Arc<AtomicU64>,
    /// Every Hello that was sent: whether it was automatic, and whether it
    /// asked to take over from a visitor.
    #[cfg(test)]
    pub(crate) hellos: Arc<Mutex<Vec<(bool, bool)>>>,
}

impl HostSessionClient {
    /// How often a desktop was dialled, with or without an answer.
    #[cfg(test)]
    pub(crate) fn dials(&self) -> u64 {
        self.session_seq.load(Ordering::SeqCst)
    }

    pub fn new(transport: Arc<dyn HostTransport>) -> (Self, Receiver<HostClientEvent>) {
        let (event_tx, event_rx) = async_channel::unbounded();
        (
            Self {
                transport,
                event_tx,
                pair_task: Mutex::new(None),
                active: Mutex::new(None),
                closing: Mutex::default(),
                media_bridge: Mutex::new(None),
                local_clipboard: AtomicBool::new(true),
                local_images: AtomicBool::new(false),
                #[cfg(windows)]
                image_selection: Arc::new(NativeBridge::clipboard_image_selection),
                session_seq: AtomicU64::new(0),
                active_session_id: Arc::new(AtomicU64::new(0)),
                #[cfg(test)]
                hellos: Arc::default(),
            },
            event_rx,
        )
    }

    /// Terminals dial through the same transport, see `IrohTransport`.
    pub fn transport(&self) -> Arc<dyn HostTransport> {
        self.transport.clone()
    }

    pub fn set_media_bridge(&self, bridge: Arc<NativeBridge>) {
        *self.media_bridge.lock() = Some(bridge);
    }

    /// Applies to later connections. Without it the client offers no
    /// clipboard capability, neither for text nor for files or images.
    pub fn set_local_clipboard(&self, supported: bool) {
        self.local_clipboard.store(supported, Ordering::SeqCst);
    }

    pub fn with_default_tls() -> (Self, Receiver<HostClientEvent>) {
        Self::new(Arc::new(TlsTcpTransport))
    }

    pub fn connect(&self, record: PairedHostRecord, client_id: String, client_name: String) {
        self.connect_desktop(record, client_id, client_name, Opening::default());
    }

    pub(crate) fn connect_desktop(&self, record: PairedHostRecord, client_id: String, client_name: String, opening: Opening) -> u64 {
        let Opening { explicit, take_over, frosted_preview, expected_update_host, transport } = opening;
        let transport = transport.unwrap_or_else(|| self.transport.clone());
        let record = record.effective_pairing(&client_id).into_owned();
        let client_id = record.client_id(client_id);
        self.disconnect();
        let previous = self.wait_for_closing(Some(&record.host_id));
        let connecting = Instant::now();

        let session_id = self.session_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.active_session_id.store(session_id, Ordering::SeqCst);

        let outbound = Arc::new(Mutex::new(DesktopOutbound::default()));
        let overload = outbound.lock().delivery.overload.clone();
        let outbound_notify = Arc::new(Notify::new());
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();

        let input_times = Arc::new(Mutex::new(InputTimes::default()));
        let ending = Arc::new(AtomicBool::new(false));
        *self.active.lock() = Some(ActiveSessionHandle {
            ending: ending.clone(),
            dial: Arc::new(Dial {
                transport: transport.clone(),
                record: record.clone(),
                client_id: client_id.clone(),
                client_name: client_name.clone(),
            }),
            input_times: input_times.clone(),
            outbound: outbound.clone(),
            outbound_notify: outbound_notify.clone(),
            cancel_tx,
        });

        #[cfg(test)]
        let hellos = self.hellos.clone();
        let event_tx = self.event_tx.clone();
        let active_session_id = self.active_session_id.clone();
        let media_bridge = self.media_bridge.lock().clone();
        let local_clipboard = self.local_clipboard.load(Ordering::SeqCst);
        let local_images = local_clipboard && self.local_images.load(Ordering::SeqCst);
        #[cfg(windows)]
        let image_selection = self.image_selection.clone();

        shared_runtime().spawn(async move {
            let revoke = RevokeOnDrop(outbound.clone());
            let is_current = || active_session_id.load(Ordering::SeqCst) == session_id;
            let emit = |ev: HostClientEvent| {
                let tx = event_tx.clone();
                let active_id = active_session_id.clone();
                async move {
                    if active_id.load(Ordering::SeqCst) == session_id {
                        let _ = tx.send(ev).await;
                    }
                }
            };

            emit(HostClientEvent::Connecting {
                host_id: record.host_id.clone(),
                address: record.route_label(),
                port: record.port,
            })
            .await;

            let mut target = TransportTarget::new(
                record.address.clone(),
                record.port,
                Some(record.cert_fingerprint.clone()),
            );
            target.wanted = true;

            let mut connected = tokio::select! {
                _ = cancel_rx.recv() => return,
                // The Host has only one desktop slot. Other Hosts can dial immediately.
                res = async {
                    previous.await;
                    transport.connect(&target).await
                } => match res {
                    Ok(c) => c,
                    Err(e) => {
                        if matches!(e, super::TransportError::FingerprintMismatch { .. }) {
                            transport.identity_changed(&record);
                        }
                        emit(HostClientEvent::Disconnected {
                            session_id,
                            reason: e.to_string(),
                        })
                        .await;
                        return;
                    }
                }
            };

            if !is_current() {
                return;
            }

            let transport_kind = connected.transport_kind;
            let client_id = connected.client_id(client_id);
            if !is_same_host(&record, &connected) {
                transport.identity_changed(&record);
                emit(HostClientEvent::Disconnected {
                    session_id,
                    reason: tr::host_identity_changed().into(),
                })
                .await;
                return;
            }
            transport.watch_close(&record, &mut connected);
            if let Some(guard) = &mut connected.endpoint {
                guard.ending = ending.clone();
            }
            let iroh_conn = connected.iroh_connection.clone();
            let (mut reader, mut writer) = tokio::io::split(connected.stream);

            let mut capabilities = if transport_kind == TransportKind::Iroh {
                Capabilities {
                    video_stream: true,
                    audio_stream: true,
                    pcm_s16le: true,
                    host_scene: true,
                    gamepad: cfg!(any(windows, target_os = "macos")),
                    app_scene: true,
                    gpui_bt601_surface: true,
                    video_visibility: true,
                    frosted_preview,
                    desktop_input: true,
                    hevc_recovery: true,
                    video_policy: true,
                    adaptive_encoding: cfg!(target_os = "macos"),
                    adaptive_encoding_steps: cfg!(target_os = "macos"),
                    virtual_display: true,
                    // This asks the hardware decoder, which unit tests leave alone.
                    office_chroma_444: !cfg!(test) && NativeBridge::supports_hevc_444_decode(),
                    ..Capabilities::default()
                }
            } else {
                Capabilities::default()
            };
            capabilities.diagnostic_ids = true;
            capabilities.control_state = true;
            capabilities.host_update = Some(String::new());
            capabilities.host_update_commit = expected_update_host.is_some();
            capabilities.file_transfer = true;
            // Legacy Hosts must not send offers before a confirmed grant.
            capabilities.file_clipboard_state = local_clipboard;
            capabilities.clipboard_text = local_clipboard;
            capabilities.clipboard_policy = local_clipboard.then_some(0);
            capabilities.text_control_epoch = local_clipboard.then_some(0);
            capabilities.clipboard_image = local_images;
            let explicit_iroh = explicit && transport_kind == TransportKind::Iroh;
            let hello = WireMessage::v1(MessageBody::Hello(Hello {
                client_id,
                client_name,
                auth_token: record.auth_token.clone(),
                capabilities,
                // Background retries must never open a desktop consent dialog.
                session: explicit_iroh.then_some(deskpane_protocol::SessionRequest::Desktop),
            }));

            let write_res = tokio::select! {
                _ = cancel_rx.recv() => return,
                res = write_hello(&mut writer, &hello, explicit, take_over) => res,
            };
            #[cfg(test)]
            if write_res.is_ok() {
                hellos.lock().push((!explicit, explicit && take_over));
            }
            if let Err(e) = write_res {
                if was_taken_over(iroh_conn.as_ref()) {
                    emit(HostClientEvent::Refused { session_id, why: Refusal::TakenOver }).await;
                }
                emit(HostClientEvent::Disconnected {
                    session_id,
                    reason: tr::hello_send_failed(&e),
                })
                .await;
                return;
            }

            let mut guest = None;
            let welcome_res = tokio::select! {
                _ = cancel_rx.recv() => return,
                res = desktop_reply(&mut reader, transport_kind == TransportKind::Iroh, &mut guest) => res,
            };
            let welcome = match welcome_res {
                Ok(Ok(Some(msg))) => match msg.body {
                    MessageBody::Welcome(w) => w,
                    MessageBody::Error(err) => {
                        transport.refusal(&record, &err);
                        let message = tr::peer_message(&err.message).to_owned();
                        use deskpane_protocol::ErrorCode::{SessionBusy, Unauthorized};
                        let why = match (err.code, guest) {
                            (SessionBusy, Some(name)) => Some(Refusal::Guest(name)),
                            (SessionBusy, None) if err.message == TAKEN_OVER => Some(Refusal::TakenOver),
                            (SessionBusy, None) => Some(Refusal::InUse),
                            (Unauthorized, _) if !crate::model::store::is_visit(&record.host_id) => None,
                            (Unauthorized, _) if err.message == UNKNOWN_CLIENT => Some(Refusal::VisitOver),
                            (Unauthorized, _) => Some(Refusal::NotShared(message.clone())),
                            _ => None,
                        };
                        emit(match why {
                            Some(why) => HostClientEvent::Refused { session_id, why },
                            None => HostClientEvent::HostError { session_id, message, fatal: err.fatal },
                        })
                        .await;
                        emit(HostClientEvent::Disconnected {
                            session_id,
                            reason: tr::host_refused(tr::peer_message(&err.message)),
                        })
                        .await;
                        return;
                    }
                    other => {
                        emit(HostClientEvent::Disconnected {
                            session_id,
                            reason: tr::handshake_unexpected(format!("{other:?}")),
                        })
                        .await;
                        return;
                    }
                },
                ended => {
                    if was_taken_over(iroh_conn.as_ref()) {
                        emit(HostClientEvent::Refused { session_id, why: Refusal::TakenOver }).await;
                    }
                    let reason = match ended {
                        Ok(Err(e)) => tr::handshake_read_failed(&e),
                        Err(_) => tr::welcome_timeout().to_string(),
                        _ => tr::host_closed_handshake().to_string(),
                    };
                    emit(HostClientEvent::Disconnected { session_id, reason }).await;
                    return;
                }
            };

            if !is_current() {
                return;
            }

            // A provisional process can reuse the transport key but have
            // different Host state. Reject it before adopting routes, enabling
            // control or accepting any messages from that desktop.
            if expected_update_host.is_some_and(|expected| expected != welcome.host_id) {
                transport.identity_changed(&record);
                emit(HostClientEvent::Disconnected {
                    session_id,
                    reason: tr::host_identity_changed().into(),
                })
                .await;
                return;
            }

            if let Some(guard) = &mut connected.endpoint {
                guard.accepted();
            }
            let app_scene = welcome.capabilities.app_scene;
            let host_scene = welcome.capabilities.host_scene;
            let pcm = welcome.capabilities.pcm_s16le;
            let connect_to_welcome_ms = connecting.elapsed().as_millis() as u64;
            let heartbeat_interval =
                Duration::from_millis(welcome.heartbeat_interval_ms.max(500) as u64);
            let heartbeat_timeout =
                Duration::from_millis(welcome.heartbeat_timeout_ms.max(2000) as u64);

            let routes = iroh_conn.as_ref().and_then(|conn| {
                super::RouteRefresh::after_welcome(&record, conn, welcome.route_ticket.as_deref())
            });
            let file_state = welcome.capabilities.file_clipboard_state
                && welcome.capabilities.file_clipboard
                && welcome.capabilities.clipboard_text
                && welcome.capabilities.keyboard
                && welcome.capabilities.mouse_absolute;
            let text_supported = local_clipboard && welcome.capabilities.clipboard_text;
            let live_policy = text_supported && welcome.capabilities.clipboard_policy.is_some();
            let image_state = local_images && live_policy && welcome.capabilities.clipboard_image;
            {
                let mut out = outbound.lock();
                if image_state && is_current() {
                    out.images = Images::Unconfirmed;
                }
                out.host_control = welcome.control_enabled;
                out.other_formats = file_state || image_state;
                out.text_control = match welcome.capabilities.text_control_epoch {
                    Some(_) if !live_policy || !welcome.capabilities.keyboard
                        || !welcome.capabilities.mouse_absolute => TextControl::Locked,
                    epoch => TextControl::welcome(welcome.control_enabled, epoch),
                };
                out.clipboard_disabled |= !welcome.clipboard_enabled;
                out.clipboard_policy = if text_supported {
                    welcome.capabilities.clipboard_policy
                } else {
                    Some(0)
                };
            }
            emit(HostClientEvent::Connected {
                session_id,
                routes: routes.map(Box::new),
                host_id: record.host_id.clone(),
                transport: transport_kind,
                welcome,
            })
            .await;

            // Attach QUIC Uni-Stream media receiver for iroh connections when NativeBridge is mounted.
            let media_task = match (iroh_conn, media_bridge) {
                (Some(conn), Some(bridge)) => {
                    let tx_gap = event_tx.clone();
                    let active_gap = active_session_id.clone();
                    let on_need_idr = Arc::new(move |epoch: u32| {
                        if active_gap.load(Ordering::SeqCst) == session_id {
                            let _ = tx_gap.try_send(HostClientEvent::VideoGap(epoch));
                        }
                    });
                    let tx_metrics = event_tx.clone();
                    let active_id_metrics = active_session_id.clone();
                    let on_metrics = Arc::new(move |stream_id: u16, metrics: NetworkVideoMetrics| {
                        if active_id_metrics.load(Ordering::SeqCst) == session_id {
                            let _ = tx_metrics.try_send(HostClientEvent::NetworkVideoMetrics {
                                stream_id,
                                metrics,
                            });
                        }
                    });
                    let tx_trace=event_tx.clone();
                    let active_trace=active_session_id.clone();
                    let on_trace=Arc::new(move |rows| {
                        if active_trace.load(Ordering::SeqCst)==session_id {
                            let _=tx_trace.try_send(HostClientEvent::VideoTrace(false,rows));
                        }
                    });
                    let active = active_session_id.clone();
                    Some(spawn_iroh_media_receiver(conn, bridge, on_need_idr, on_metrics, on_trace,
                        move || active.load(Ordering::SeqCst) == session_id))
                }
                _ => None,
            };
            if let Some(task) = media_task {
                let mut out = outbound.lock();
                if is_current() { out.media = Some(task); } else { task.abort(); }
            }

            let mut ping_seq: u64 = 0;
            let mut probes = Heartbeats::default();
            let losses = || connected.iroh_connection.as_ref().map(|c| c.stats().lost_packets);
            let mut last_rx = Instant::now();
            let mut ping_timer = tokio::time::interval(heartbeat_interval);
            ping_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut watchdog_timer = tokio::time::interval(Duration::from_millis(500));

            let next = deskpane_protocol::framing::read_next(reader);
            tokio::pin!(next);

            // Keep a single writer alive across reads, including short writes
            // and lock retries. Cancellation must finish or abandon its frame.
            // Extra polls between read bursts are for input, heartbeats and
            // shutdown. A copy still needs a normal reader-first poll.
            let draining = AtomicBool::new(false);
            let mut send = Box::pin(async {
                loop {
                    let next_msg = {
                        let mut out = outbound.lock();
                        if is_current() { out.pop() } else { None }.map(|msg| {
                            let permit = is_copy(&msg.body).then(|| out.permit(&msg.body));
                            out.writing_text = match &msg.body {
                                MessageBody::ClipboardUpdate(update) => Some(update.update_id.clone()),
                                _ => None,
                            };
                            (msg, permit)
                        })
                    };
                    match next_msg {
                        // Its grant is gone, so there is nothing to send it under.
                        Some((_, Some(None))) => {}
                        Some((msg, permit)) => {
                            let permit = permit.flatten();
                            if let MessageBody::InputEvent(ev) = &msg.body { input_times.lock().sent(ev.seq); }
                            let video_start = matches!(msg.body, MessageBody::StartStream(_)).then(Instant::now);
                            let write = async {
                                let Some(permit) = &permit else {
                                    return permit::send_control(&outbound, &mut writer, &msg, is_current).await;
                                };
                                #[cfg(test)]
                                let pause = outbound.lock().pause_cleanup.take();
                                let frame = deskpane_protocol::framing::encode_frame(&msg)?;
                                let left = permit.send(&outbound, &mut writer, &frame, &draining).await?;
                                #[cfg(test)]
                                if left == Left::InDoubt && let Some((reached, resume)) = pause {
                                    reached.send(()).unwrap();
                                    resume.await.unwrap();
                                }
                                Ok::<_, deskpane_protocol::FrameError>(left)
                            };
                            tokio::pin!(write);
                            tokio::select! {
                                biased;
                                cleanup = cancel_rx.recv() => {
                                    // Never append an exit request to a truncated frame.
                                    if !matches!(tokio::time::timeout(FINISH_FRAME, write).await, Ok(Ok(_))) {
                                        break Ok(None);
                                    }
                                    break Ok(cleanup);
                                }
                                result = &mut write => {
                                    match result {
                                        Err(e) => break Err(tr::send_failed(&e)),
                                        Ok(Left::Yes) => {
                                            if matches!(&msg.body, MessageBody::ClipboardToggle(t) if !t.enabled) {
                                                outbound.lock().delivery.wrote_off();
                                            }
                                            #[cfg(test)]
                                            wire_log::note(true, &msg.body);
                                        }
                                        Ok(left) => {
                                            if let Some(permit) = &permit {
                                                outbound.lock().dropped(&msg.body, left, permit);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(started) = video_start {
                                emit(HostClientEvent::VideoRequestWritten {
                                    started,
                                    written: Instant::now(),
                                    connect_to_welcome_ms,
                                }).await;
                            }
                            // Check for a withdrawal before the next frame, even
                            // on older Hosts that only report pauses.
                            tokio::task::yield_now().await;
                        }
                        None => tokio::select! {
                            biased;
                            cleanup = cancel_rx.recv() => break Ok(cleanup),
                            _ = outbound_notify.notified() => {}
                        },
                    }
                }
            });

            // A blocked writer must not stall Host policy or control events.
            // Keep the partially read frame pinned across all writer wakeups.
            // Read first so a ready revocation always takes effect before the
            // writer's turn. Bound the burst even for an always-ready reader
            // that never spends Tokio's cooperative budget.
            const READ_BURST: usize = 16;
            let mut received = 0;
            let shutdown = loop {
                tokio::select! {
                    biased;
                    _ = overload.notified() => break Err(delivery::overloaded()),
                    _ = ping_timer.tick() => {
                        ping_seq = ping_seq.wrapping_add(1);
                        if let Some(quality) = probes.sent(ping_seq, Instant::now(), losses()) {
                            emit(HostClientEvent::RttUpdated { session_id, quality }).await;
                        }
                        outbound.lock().push(WireMessage::v1(MessageBody::Ping(Ping {
                            seq: ping_seq,
                            sent_at_ms: now_epoch_ms(),
                        })));
                        outbound_notify.notify_one();
                    }
                    _ = watchdog_timer.tick() => {
                        if outbound.lock().delivery.stalled(heartbeat_timeout) {
                            break Err(tr::send_failed("desktop clipboard withdrawal timed out"));
                        }
                        if is_silent(last_rx, Instant::now(), heartbeat_timeout) {
                            break Err(tr::heartbeat_timeout().to_string());
                        }
                    }
                    (reader, incoming) = &mut next => {
                        next.set(deskpane_protocol::framing::read_next(reader));
                        match incoming {
                            Ok(Some(msg)) => {
                                last_rx = Instant::now();
                                #[cfg(test)]
                                wire_log::note(false, &msg.body);
                                match msg.body {
                                    MessageBody::Pong(pong) => {
                                        if let Some(quality) = probes.pong(pong.seq, Instant::now(), losses()) {
                                            emit(HostClientEvent::RttUpdated { session_id, quality }).await;
                                        }
                                    }
                                    MessageBody::Ping(ping) => {
                                        outbound.lock().push(WireMessage::v1(MessageBody::Pong(
                                            deskpane_protocol::Pong {
                                                seq: ping.seq,
                                                sent_at_ms: ping.sent_at_ms,
                                            }
                                        )));
                                        outbound_notify.notify_one();
                                    }
                                    MessageBody::DisplayState(ds) => {
                                        emit(HostClientEvent::DisplayStateChanged(ds)).await;
                                    }
                                    MessageBody::ControlState(cs) => {
                                        let event = outbound.lock().control_event(session_id, cs);
                                        emit(event).await;
                                    }
                                    MessageBody::HostUpdateStatus(status) => {
                                        emit(HostClientEvent::HostUpdateStatus(session_id, status)).await;
                                    }
                                    MessageBody::VirtualDisplayStatus(status) => {
                                        emit(HostClientEvent::VirtualDisplayStatus(status)).await;
                                    }
                                    MessageBody::ClipboardPolicy { generation } if live_policy => {
                                        if !outbound.lock().host_policy(generation) {
                                            break Err(delivery::overloaded());
                                        }
                                        outbound_notify.notify_one();
                                        emit(HostClientEvent::ClipboardPolicyChanged(session_id)).await;
                                    }
                                    MessageBody::ClipboardUpdate(cu) => {
                                        let arrived = outbound.lock().arrived();
                                        if arrived.policy != Some(0) {
                                            emit(HostClientEvent::ClipboardUpdate(session_id, arrived, cu)).await;
                                        }
                                    }
                                    MessageBody::ClipboardAck(ack) => {
                                        emit(HostClientEvent::ClipboardAck(session_id, ack)).await;
                                    }
                                    MessageBody::ClipboardImageState { revision, enabled } if image_state => {
                                        outbound.lock().confirm_images(revision, enabled);
                                    }
                                    MessageBody::ClipboardImageOffer(offer) if image_state => {
                                        #[cfg(windows)]
                                        let selection = image_selection();
                                        // Without a grant the offer is older than what ended it.
                                        let access = outbound.lock().image_access();
                                        if let ImageAccess::Granted(grant) = access {
                                            #[cfg(windows)]
                                            let grant = ImageArrival { grant, selection };
                                            emit(HostClientEvent::ClipboardImageOffer(session_id, grant, offer)).await;
                                        }
                                    }
                                    MessageBody::ClipboardImageAck(ack) if image_state => {
                                        outbound.lock().image_answered(&ack);
                                        if ack.stage != deskpane_protocol::ClipboardImageStage::Accepted {
                                            emit(HostClientEvent::ClipboardImageAck(session_id, ack)).await;
                                        }
                                    }
                                    MessageBody::FileClipboardState { revision, enabled } if file_state => {
                                        let grant = outbound.lock().confirm(revision, enabled);
                                        emit(HostClientEvent::FileClipboardState(session_id, grant)).await;
                                    }
                                    MessageBody::FileClipboardUpdate(fcu) => {
                                        let grant = outbound.lock().grant.as_ref().map(|source| source.signal.subscribe());
                                        if let Some(grant) = grant {
                                            emit(HostClientEvent::FileClipboardUpdate(session_id, grant, fcu)).await;
                                        }
                                    }
                                    MessageBody::FileClipboardAck(ack) => {
                                        if !ack.applied {
                                            outbound.lock().refuse_files(&ack.update_id);
                                        }
                                        emit(HostClientEvent::FileClipboardAck(session_id, ack)).await;
                                    }
                                    MessageBody::VideoTrace(rows) => emit(HostClientEvent::VideoTrace(true,rows)).await,
                                    MessageBody::VideoHealth(health) => {
                                        let peak = std::mem::take(&mut input_times.lock().peak_us);
                                        emit(HostClientEvent::VideoHealth(health,Instant::now(),peak,session_id)).await;
                                    }
                                    MessageBody::VideoStreamStatus(status) => {
                                        emit(HostClientEvent::VideoStreamStatus(status)).await;
                                    }
                                    MessageBody::AppScene(state) if app_scene => emit(HostClientEvent::AppScene(state)).await,
                                    MessageBody::SceneChanged(scene) if host_scene => emit(HostClientEvent::SceneChanged(scene)).await,
                                    MessageBody::PcmAvailable(ok) if pcm => emit(HostClientEvent::PcmAvailable(ok)).await,
                                    MessageBody::AudioStreamStatus(status) => {
                                        emit(HostClientEvent::AudioStreamStatus(status)).await;
                                    }
                                    MessageBody::Error(err) => {
                                        transport.refusal(&record, &err);
                                        let fatal = err.fatal;
                                        let msg_text = tr::peer_message(&err.message).to_owned();
                                        emit(HostClientEvent::HostError {
                                            session_id,
                                            message: msg_text.clone(),
                                            fatal,
                                        }).await;
                                        if fatal {
                                            break Err(tr::host_error(&msg_text));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Ok(None) => break Err(tr::host_closed_connection().to_string()),
                            Err(e) => break Err(tr::connection_lost(&e)),
                        }
                        received += 1;
                        if received == READ_BURST {
                            // One nonblocking poll also drives cancellation
                            // and its close timeout. Neither future is reset.
                            draining.store(true, Ordering::Relaxed);
                            tokio::select! {
                                biased;
                                result = &mut send => break result,
                                _ = std::future::ready(()) => {}
                            }
                            draining.store(false, Ordering::Relaxed);
                            received = 0;
                            tokio::task::yield_now().await;
                        }
                    }
                    result = &mut send => break result,
                }
            };
            drop(send);
            // Retire clipboard work before the UI can observe a disconnect.
            drop(revoke);

            #[cfg(test)]
            wire_log::push(wire_log::Wire::End(match &shutdown {
                Ok(_) => "ended here".into(),
                Err(reason) => {
                    let cause = connected.iroh_connection.as_ref().and_then(|c| c.close_reason());
                    format!("{reason}, {cause:?}")
                }
            }));
            match shutdown {
                // Close before the streams end. The Host reads the code of the
                // close only while it still waits for a message.
                Ok(_) if ending.load(Ordering::SeqCst) => drop(connected.endpoint.take()),
                Ok(Some(cleanup)) => {
                    // A flush only submits bytes locally. Keep EndpointGuard alive
                    // until the Host ends its reply stream, even if it sends more
                    // status frames first. Older Hosts need no new acknowledgement.
                    // Allow 500 ms after up to 250 ms finishing an in-flight frame.
                    let _ = tokio::time::timeout(DRAIN_REPLIES, async {
                        use tokio::io::AsyncWriteExt;
                        for msg in cleanup {
                            write_message(&mut writer, &msg).await?;
                        }
                        writer.shutdown().await?;
                        while let (reader, Ok(Some(message))) = (&mut next).await {
                            if let MessageBody::Error(error) = message.body {
                                transport.refusal(&record, &error);
                            }
                            next.set(deskpane_protocol::framing::read_next(reader));
                            // A continuously ready peer must not starve the timer.
                            tokio::task::yield_now().await;
                        }
                        Ok::<_, deskpane_protocol::FrameError>(())
                    }).await;
                }
                Ok(None) => {}
                Err(reason) => {
                    if was_taken_over(connected.iroh_connection.as_ref()) {
                        emit(HostClientEvent::Refused { session_id, why: Refusal::TakenOver }).await;
                    }
                    emit(HostClientEvent::Disconnected { session_id, reason }).await;
                }
            }
        });
        session_id
    }

    /// False if it will not leave, because `grant` ended or the queue is full.
    pub(crate) fn send_file_clipboard(&self, grant: &tokio::sync::watch::Receiver<()>, msg: WireMessage) -> bool {
        if !matches!(msg.body, MessageBody::FileClipboardUpdate(_) | MessageBody::FileClipboardAck(_)) {
            return false;
        }
        self.active.lock().as_ref().is_some_and(|handle| {
            let mut outbound = handle.outbound.lock();
            if !outbound.grant.as_ref().is_some_and(|source| grant.same_channel(&source.signal.subscribe())) {
                return false;
            }
            let offer = match &msg.body {
                MessageBody::FileClipboardUpdate(offer) => Some(offer.update_id.clone()),
                _ => None,
            };
            let queued = outbound.queue.push(msg);
            if queued && offer.is_some() {
                outbound.offered_files = offer;
            }
            handle.outbound_notify.notify_one();
            queued
        })
    }

    pub fn send(&self, msg: WireMessage) {
        let guard = self.active.lock();
        if let Some(handle) = guard.as_ref() {
            handle.input_times.lock().push(&msg);
            handle.outbound.lock().push(msg);
            handle.outbound_notify.notify_one();
        }
    }

    pub fn send_batch(&self, msgs: Vec<WireMessage>) {
        drop(self.queue_batch(msgs, false, None));
    }

    /// Queue the UI's control change after it applied a Welcome or Host notice.
    /// Pass the observed (session id, text epoch), if any. Drop the result only
    /// after refreshing clipboard ownership and establishing the local baseline.
    pub fn queue_control(
        &self,
        msgs: Vec<WireMessage>,
        input: &crate::model::input::InputSessionController,
        observed: Option<(u64, u64)>,
    ) -> Option<PendingControl> {
        let taking = msgs.iter().any(|m| matches!(&m.body, MessageBody::ControlState(s) if s.active));
        let visible = taking && input.has_control() && input.video_signal_active;
        self.queue_batch(msgs, taking, if visible { observed } else { None })
    }

    fn queue_batch(
        &self,
        msgs: Vec<WireMessage>,
        taking_control: bool,
        observed: Option<(u64, u64)>,
    ) -> Option<PendingControl> {
        if msgs.is_empty() { return None; }
        let guard = self.active.lock();
        let handle = guard.as_ref()?;
        let mut q = handle.outbound.lock();
        let starting = taking_control && q.text_grant.is_none();
        let epoch = observed.and_then(|(id, n)| self.is_current_session(id).then_some(n));
        for msg in msgs {
            handle.input_times.lock().push(&msg);
            q.push_from_ui(msg, epoch);
        }
        if starting && q.controlling {
            q.starting_control += 1;
            return Some(PendingControl {
                outbound: handle.outbound.clone(), notify: handle.outbound_notify.clone(),
            });
        }
        drop(q);
        handle.outbound_notify.notify_one();
        None
    }

    /// Allows copied text to leave, until the Host ends control or
    /// `withdraw_clipboard_text`. Ends any earlier grant. None while the Host
    /// allows no control. The caller answers for control on this side.
    pub fn grant_clipboard_text(&self) -> Option<TextGrant> {
        self.active.lock().as_ref()?.outbound.lock().grant_text()
    }

    pub(crate) fn consume_control(&self, id: u64, generation: u64, active: bool) -> bool {
        let session = self.active.lock();
        let Some(handle) = session.as_ref().filter(|_| self.is_current_session(id)) else { return false };
        let mut out = handle.outbound.lock();
        if !active && out.pending_text_pause == Some(generation) {
            out.pending_text_pause = None;
        }
        true
    }

    pub(crate) fn grant_ui_clipboard_text(&self) -> Option<TextGrant> {
        let session = self.active.lock();
        let mut out = session.as_ref()?.outbound.lock();
        if out.pending_text_pause.is_some() { return None; }
        if out.other_formats && out.text_control == TextControl::Locked {
            // This is a shared lease only. text_access keeps text from being
            // read under it. push_text, pop and arrival stamps independently
            // enforce the text fence for the whole connection.
            return out.grant_lease();
        }
        out.grant_text()
    }

    /// Ask right before copied text is read. The network may have ended the
    /// grant since the user interface last looked.
    pub(crate) fn text_access(&self, grant: Option<&TextGrant>) -> TextAccess {
        let active = self.active.lock();
        let (Some(handle), Some(grant)) = (active.as_ref(), grant) else { return TextAccess::Ended };
        handle.outbound.lock().text_access(grant)
    }

    /// Whether the Host heard that sync is on for this device, or will. False
    /// after a full queue refused to take that message, or without a session.
    pub(crate) fn sync_is_on(&self) -> bool {
        self.active.lock().as_ref().is_some_and(|handle| {
            let out = handle.outbound.lock();
            !out.delivery.failed && !out.clipboard_disabled
        })
    }

    /// This device syncs the clipboard, but the Host has it off for everyone.
    /// Only Hosts of earlier versions have a switch for that.
    pub(crate) fn clipboard_off_on_host(&self) -> bool {
        self.active.lock().as_ref().is_some_and(|handle| {
            let out = handle.outbound.lock();
            !out.clipboard_disabled && out.clipboard_policy == Some(0)
        })
    }

    /// Why copied text cannot leave, though both sides share the clipboard.
    /// None if either does not, or while the UI knows that it has no control.
    pub(crate) fn text_stop(&self) -> Option<TextStop> {
        let active = self.active.lock();
        let out = active.as_ref()?.outbound.lock();
        let paused = out.pending_text_pause.is_some();
        if out.clipboard_disabled || out.clipboard_policy == Some(0) || !(paused || out.text_allowed()) {
            return None;
        }
        match out.text_control {
            TextControl::Locked => Some(TextStop::Locked { only_text: !out.other_formats }),
            _ => paused.then_some(TextStop::Paused),
        }
    }

    /// The only way for copied text to leave. False if it will not.
    pub fn send_clipboard_text(&self, grant: &TextGrant, msg: WireMessage) -> bool {
        self.active.lock().as_ref().is_some_and(|handle| {
            let sent = handle.outbound.lock().push_text(grant, msg);
            handle.outbound_notify.notify_one();
            sent
        })
    }

    /// The session uses the clipboard under `claim` from now on.
    pub(crate) fn begin_clipboard_turn(&self, claim: Option<Arc<Claim>>) {
        if let Some(handle) = self.active.lock().as_ref() {
            handle.outbound.lock().claim = claim;
        }
    }

    /// Another session uses the clipboard, or did meanwhile. Nothing that
    /// began before counts any more: no waiting message, no transfer, and no
    /// grant. Returns the new grant for files, if the Host allows them.
    pub(crate) fn end_clipboard_turn(&self) -> Option<FileGrant> {
        self.active.lock().as_ref()?.outbound.lock().end_turn()
    }

    /// Ends the grant and takes back text that has not left yet. Returns
    /// whether there was any since the last call, also if the Host ended
    /// control meanwhile.
    pub(crate) fn withdraw_clipboard_text(&self) -> bool {
        self.end_local_text(false)
    }

    /// Access refresh precedes enqueueing ClipboardToggle. Keep this stop
    /// under the toggle alone so it ends when enabling sync is queued, even
    /// if the Host is still paused and the UI cannot get a grant yet.
    pub(crate) fn disable_clipboard_text(&self) -> bool {
        self.end_local_text(true)
    }

    fn end_local_text(&self, disabling_sync: bool) -> bool {
        self.active.lock().as_ref().is_some_and(|handle| {
            let mut out = handle.outbound.lock();
            // The reader may already have retired the grant. In that case
            // the UI is catching up, possibly after control has returned.
            if out.text_grant.is_some() {
                if disabling_sync {
                    out.clipboard_disabled = true;
                } else {
                    out.text_paused_locally = true;
                }
                out.end_text();
            }
            std::mem::take(&mut out.text_withdrawn)
        })
    }

    /// Cancel a refused paste's text only if its original grant still has
    /// unsent bytes. The final write and this decision use the same lock.
    /// A fully submitted frame cannot be recalled.
    pub(crate) fn cancel_pending_text(&self, grant: &TextGrant, update_id: &str) -> Option<TextGrant> {
        let active = self.active.lock();
        let mut out = active.as_ref()?.outbound.lock();
        if !out.holds_text(grant) {
            return None;
        }
        let queued = out.queue.discard_clipboard_update(update_id);
        if !queued && out.writing_text.as_deref() != Some(update_id) {
            return None;
        }
        // A queued target can only have an earlier frame in progress. Wake
        // that writer too, so a partial prefix still terminates the stream.
        // Later copies stay queued and take their permit at dequeue.
        out.writing_text = None;
        out.retire_text_grant();
        out.start_text()
    }

    pub(crate) fn is_current_session(&self, id: u64) -> bool {
        self.active_session_id.load(Ordering::SeqCst) == id
    }

    pub(crate) fn clipboard_still_holds(&self, id: u64, arrived: Arrived) -> bool {
        self.active.lock().as_ref().is_some_and(|handle| {
            self.is_current_session(id) && handle.outbound.lock().still_holds(arrived)
        })
    }

    /// Reject stale events before dispatch. Windows also checks the original
    /// watch channel at each native operation, so withdrawal can proceed
    /// during clipboard waits. Other platforms serialize the whole write.
    pub(crate) fn write_clipboard_text(
        &self,
        id: u64,
        arrived: Arrived,
        grant: &TextGrant,
        write: impl FnOnce() -> Option<i64>,
    ) -> Option<i64> {
        let outbound = self.active.lock().as_ref()?.outbound.clone();
        let out = outbound.lock();
        if !self.is_current_session(id) || !out.still_holds(arrived) || !out.holds_text(grant) {
            return None;
        }
        #[cfg(windows)]
        drop(out);
        write()
    }

    pub(crate) fn has_pending_shutdown(&self) -> bool {
        self.closing.lock().iter().any(Closing::pending)
    }

    /// Snapshot pending closes, including any desktop closed just before Quit.
    /// GPUI can await the result without entering a Tokio runtime.
    pub(crate) fn wait_for_shutdown(&self) -> impl Future<Output = ()> + use<> {
        self.wait_for_closing(None)
    }

    fn wait_for_closing(&self, host: Option<&str>) -> impl Future<Output = ()> + use<> {
        let mut closing = self.closing.lock();
        closing.retain(Closing::pending);
        let pending: Vec<_> = closing.iter()
            .filter(|c| host.is_none_or(|id| c.host == id))
            .cloned().collect();
        async move {
            if pending.is_empty() { return; }
            let _ = shared_runtime().spawn(async move {
                // All tasks are already running. Absolute deadlines prevent
                // repeated quits or several desktops from adding wait time.
                for c in pending {
                    let _ = tokio::time::timeout_at(c.deadline.into(), c.cancel.closed()).await;
                }
            }).await;
        }
    }

    pub fn disconnect(&self) {
        self.shutdown(None);
    }

    /// Sends one final control message (e.g. removing the virtual display on
    /// explicit exit) before closing the session.
    pub fn disconnect_after_sending(&self, msg: WireMessage) {
        self.shutdown(Some(msg));
    }

    /// Lets go of the last session with this Host. Until then it keeps the
    /// record and the endpoint, also after the connection has ended.
    pub fn release(&self, host_id: &str) {
        let is_last = |handle: &ActiveSessionHandle| handle.dial.record.host_id == host_id;
        if self.active.lock().as_ref().is_some_and(is_last) {
            self.shutdown(None);
        }
    }

    /// The next disconnect of this session also gives up the right to return.
    pub fn end_visit_on_disconnect(&self) {
        if let Some(handle) = self.active.lock().as_ref() {
            handle.ending.store(true, Ordering::SeqCst);
        }
    }

    /// Tells the Host that a visit without a connection will not return. It
    /// only shortens the time that the Host would wait, so nobody waits for it.
    pub fn end_absent_visit(record: PairedHostRecord, transport: Arc<dyn HostTransport>) {
        shared_runtime().spawn(async move {
            use tokio::io::AsyncWriteExt;
            let target = TransportTarget::new(
                record.address.clone(),
                record.port,
                Some(record.cert_fingerprint.clone()),
            );
            let Ok(mut connected) = transport.connect(&target).await else { return };
            // The Host reads the reason of a close only while it waits for a
            // message, so begin one and never finish it.
            let _ = connected.stream.write_all(&[0, 0]).await;
            let _ = connected.stream.flush().await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            // Close before the stream ends, for the same reason.
            if let Some(guard) = connected.endpoint.take() {
                guard.ending.store(true, Ordering::SeqCst);
            }
        });
    }

    fn shutdown(&self, final_msg: Option<WireMessage>) {
        if let Some(handle) = self.active.lock().take() {
            let mut out = handle.outbound.lock();
            self.active_session_id.store(0, Ordering::SeqCst);
            out.close();
            // Cancellation bypasses the normal queue. Preserve only teardown
            // messages, never stale input, clipboard data or a new stream.
            let mut cleanup = Vec::new();
            while let Some(msg) = out.queue.pop() {
                if is_cleanup(&msg.body) {
                    cleanup.push(msg);
                }
            }
            cleanup.extend(final_msg);
            if handle.cancel_tx.send(cleanup).is_ok() {
                self.closing.lock().push(Closing {
                    host: handle.dial.record.host_id.clone(),
                    deadline: Instant::now() + FINISH_FRAME + DRAIN_REPLIES,
                    cancel: handle.cancel_tx,
                });
            }
        }
    }

    /// Runs a one-shot pairing request asynchronously and emits `HostClientEvent::PairFinished`.
    pub fn pair(
        &self,
        address: String,
        port: u16,
        expected_fingerprint: Option<String>,
        client_id: String,
        client_name: String,
        pairing_code: Option<String>,
        generation: u64,
    ) {
        self.cancel_pairing();
        let transport = self.transport.clone();
        let event_tx = self.event_tx.clone();
        let task = shared_runtime().spawn(async move {
            let res = perform_pairing(
                transport,
                address,
                port,
                expected_fingerprint,
                client_id,
                client_name,
                pairing_code.map_or_else(
                    || PairMode::Lan(generation, event_tx.clone()),
                    |code| PairMode::Code(code, Some((generation, event_tx.clone()))),
                ),
            )
            .await;
            let _ = event_tx
                .send(HostClientEvent::PairFinished(generation, res))
                .await;
        });
        *self.pair_task.lock() = Some(task.abort_handle());
    }

    /// Runs one exchange of a code and emits `HostClientEvent::CodeFinished`.
    pub fn exchange(
        &self,
        codes: super::code::Codes,
        request: super::code::Request,
        generation: u64,
    ) {
        self.cancel_pairing();
        let event_tx = self.event_tx.clone();
        let task = shared_runtime().spawn(async move {
            let result = codes.run(request).await;
            let saved = match &result {
                Ok(_) => None,
                Err(_) => {
                    let store = codes.pending.clone();
                    tokio::task::spawn_blocking(move || store.peek()).await.ok()
                }
            };
            let _ = event_tx.send(HostClientEvent::CodeFinished(generation, result, saved)).await;
        });
        *self.pair_task.lock() = Some(task.abort_handle());
    }

    pub fn cancel_pairing(&self) {
        if let Some(task) = self.pair_task.lock().take() {
            task.abort();
        }
    }

    /// Blocking/async helper for tests and direct callers.
    pub async fn pair_async(
        transport: Arc<dyn HostTransport>,
        address: String,
        port: u16,
        expected_fingerprint: Option<String>,
        client_id: String,
        client_name: String,
        pairing_code: String,
    ) -> Result<PairOutcome, String> {
        perform_pairing(
            transport,
            address,
            port,
            expected_fingerprint,
            client_id,
            client_name,
            PairMode::Code(pairing_code, None),
        )
        .await
    }
}

impl Drop for HostSessionClient {
    fn drop(&mut self) {
        self.cancel_pairing();
        self.disconnect();
    }
}

enum PairMode {
    Code(String, Option<(u64, Sender<HostClientEvent>)>),
    Lan(u64, Sender<HostClientEvent>),
}

async fn perform_pairing(
    transport: Arc<dyn HostTransport>,
    address: String,
    port: u16,
    expected_fingerprint: Option<String>,
    client_id: String,
    client_name: String,
    mode: PairMode,
) -> Result<PairOutcome, String> {
    let mut target = TransportTarget::new(address, port, expected_fingerprint);
    target.lan_approval = matches!(mode, PairMode::Lan(..));
    if target.lan_approval
        && (!target.address.starts_with(deskpane_iroh::PREFIX)
            || target.expected_fingerprint.is_none())
    {
        return Err(tr::reselect_lan_device().into());
    }
    let first = pair_once(&*transport, &target, &client_id, &client_name, &mode).await?;
    // Only a pinned peer's explicit pre-review failure is safe to redial.
    // The first endpoint has already been dropped. No retry on EOF or a decision.
    if target.lan_approval && first.route_pending() {
        return pair_once(&*transport, &target, &client_id, &client_name, &mode).await;
    }
    Ok(first)
}

impl PairOutcome {
    fn route_pending(&self) -> bool {
        !self.approved
            && self.auth_token.is_none()
            && self.reason.as_deref() == Some(deskpane_iroh::approval::ROUTE_PENDING)
    }
}

#[test]
fn only_a_negative_pre_review_route_result_permits_redial() {
    let mut outcome = PairOutcome {
        approved: false,
        host_id: String::new(),
        host_name: String::new(),
        auth_token: None,
        cert_fingerprint: String::new(),
        reason: None,
    };
    assert!(!outcome.route_pending());
    for reason in [
        "pairing_busy",
        "pairing_rejected_by_host",
        "pairing_approval_timeout",
        "pairing_cancelled",
        deskpane_iroh::approval::ROUTE_INVALID,
        deskpane_iroh::approval::ROUTE_CHANGED,
        deskpane_iroh::approval::REQUEST_INVALID,
    ] {
        outcome.reason = Some(reason.into());
        assert!(!outcome.route_pending());
    }
    outcome.reason = Some(deskpane_iroh::approval::ROUTE_PENDING.into());
    assert!(outcome.route_pending());
    outcome.approved = true;
    assert!(!outcome.route_pending());
    outcome.approved = false;
    outcome.auth_token = Some(String::new());
    assert!(!outcome.route_pending());
}

#[tokio::test]
async fn a_slow_legacy_host_can_approve_the_original_code_request() {
    use crate::transport::{BoxFuture, TransportError};
    struct Legacy;
    impl HostTransport for Legacy {
        fn name(&self) -> &'static str {
            "legacy"
        }
        fn connect<'a>(
            &'a self,
            _: &'a TransportTarget,
        ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
            Box::pin(async {
                let (client, mut host) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    let request = read_message(&mut host).await.unwrap().unwrap();
                    assert!(
                        matches!(request.body, MessageBody::PairRequest(r) if r.pairing_code == "123456")
                    );
                    let reply = deskpane_protocol::PairResponse {
                        approved: true,
                        host_id: "legacy".into(),
                        host_name: "Host".into(),
                        auth_token: Some("token".into()),
                        reason: None,
                    };
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    write_message(
                        &mut host,
                        &WireMessage::v1(MessageBody::PairResponse(reply)),
                    )
                    .await
                    .unwrap();
                });
                Ok(ConnectedTransport {
                    stream: Box::new(client),
                    transport_kind: TransportKind::Lan,
                    peer_fingerprint: "ab".repeat(32),
                    endpoint: None,
                    iroh_connection: None,
                })
            })
        }
    }
    let (client, events) = HostSessionClient::new(Arc::new(Legacy));
    client.pair(
        "localhost".into(),
        39450,
        None,
        "id".into(),
        "Visitor".into(),
        Some("123456".into()),
        7,
    );
    assert!(matches!(
        events.recv().await,
        Ok(HostClientEvent::PairApprovalNeeded(7))
    ));
    assert!(
        matches!(events.recv().await, Ok(HostClientEvent::PairFinished(7, Ok(r))) if r.approved)
    );
}

// The stream can still contain a complete authenticated frame after QUIC
// reports closure. Keep polling the original read, including its deadline.
async fn nearby_reply<T>(
    read: impl Future<Output = T>,
    watch: impl Future<Output = deskpane_iroh::approval::ReviewEnd>,
) -> Result<T, String> {
    use deskpane_iroh::approval::ReviewEnd;
    tokio::pin!(read);
    tokio::select! {
        biased;
        end = watch => match end {
            ReviewEnd::Closed => {
                tracing::info!("nearby pairing: connection closed while reading reply");
                Ok(read.await)
            }
            ReviewEnd::Lost => {
                tracing::warn!("nearby pairing: LAN review expired");
                Err(tr::lan_path_lost().into())
            }
        },
        result = &mut read => Ok(result),
    }
}

#[cfg(test)]
mod nearby_final {
    use super::*;

    fn approved() -> WireMessage {
        WireMessage::v1(MessageBody::PairResponse(deskpane_protocol::PairResponse {
            approved: true,
            host_id: "host".into(),
            host_name: "Host".into(),
            auth_token: Some("fixture".into()),
            reason: None,
        }))
    }

    #[tokio::test]
    async fn host_closes_after_buffering_the_complete_reply() {
        use deskpane_iroh::{Endpoint, EndpointAddr, RelayMode, approval, iroh::endpoint::presets};
        let endpoint = || Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host = endpoint().alpns(vec![approval::ALPN.to_vec()]).bind().await.unwrap();
        let client = endpoint().bind().await.unwrap();
        let remote = EndpointAddr::new(host.id()).with_ip_addr(host.bound_sockets()[0]);
        let (conn, peer) = tokio::join!(client.connect(remote, approval::ALPN), async {
            host.accept().await.unwrap().await.unwrap()
        });
        let conn = conn.unwrap();
        assert_eq!(conn.remote_id(), host.id());
        let (mut request, mut response) = conn.open_bi().await.unwrap();
        let tag = approval::send(&mut request, &conn, "Visitor").await.unwrap();
        let (mut send, mut recv) = peer.accept_bi().await.unwrap();
        assert_eq!(approval::receive(&mut recv, &peer).await.unwrap().1, tag);
        write_message(&mut send, &approved()).await.unwrap();
        send.finish().unwrap();
        // Delay the reader until the peer has seen the ACK and closed.
        tokio::time::timeout(Duration::from_secs(3), send.stopped()).await.unwrap().unwrap();
        peer.close(0u32.into(), b"");
        tokio::time::timeout(Duration::from_secs(3), conn.closed()).await.unwrap();
        let msg = nearby_reply(read_message(&mut response), approval::path_lost(&conn))
            .await.unwrap().unwrap().unwrap();
        assert!(matches!(msg.body, MessageBody::PairResponse(r) if r.approved));
    }

    #[tokio::test]
    async fn expired_review_wins_over_a_ready_reply() {
        use deskpane_iroh::approval::ReviewEnd;
        assert!(nearby_reply(async { approved() }, async { ReviewEnd::Lost }).await.is_err());
    }

    #[tokio::test]
    async fn closing_does_not_turn_a_truncated_frame_into_success() {
        use deskpane_iroh::approval::ReviewEnd;
        let read = nearby_reply(read_message(&mut &[0, 0, 0, 1][..]), async { ReviewEnd::Closed }).await;
        assert!(matches!(read, Ok(Err(_))));
    }
}

async fn pair_once(
    transport: &dyn HostTransport,
    target: &TransportTarget,
    client_id: &str,
    client_name: &str,
    mode: &PairMode,
) -> Result<PairOutcome, String> {
    let mut connected = transport.connect(target).await.map_err(|e| e.to_string())?;
    let cert_fingerprint = connected.peer_fingerprint.clone();

    let mut lan_path = None;
    match mode {
        PairMode::Lan(generation, tx) => {
            let c = connected
                .iroh_connection
                .as_ref()
                .ok_or(tr::lan_unverifiable())?;
            if c.remote_id().to_string() != cert_fingerprint
                || target.expected_fingerprint.as_ref() != Some(&cert_fingerprint)
            {
                return Err(tr::lan_identity_changed().into());
            }
            let path = deskpane_iroh::approval::verified_path(c).ok_or(tr::lan_direct_lost())?;
            let sa = path.peer();
            let addr = deskpane_iroh::parse_ticket(
                target
                    .address
                    .strip_prefix(deskpane_iroh::PREFIX)
                    .ok_or(tr::rediscover_device())?,
            )?;
            if addr.id != c.remote_id() || !addr.ip_addrs().any(|a| *a == sa) {
                return Err(tr::lan_address_mismatch().into());
            }
            lan_path = Some((c, deskpane_iroh::approval::Review::client(path)));
            let tag = deskpane_iroh::approval::send(&mut connected.stream, c, client_name).await?;
            tx.send(HostClientEvent::PairWaiting(*generation, tag))
                .await
                .map_err(|_| tr::pairing_cancelled_here())?;
        }
        PairMode::Code(pairing_code, _) => {
            let clean_code: String = pairing_code
                .trim()
                .chars()
                .filter(|c| *c != '-' && !c.is_whitespace())
                .collect();

            if clean_code.len() != 6 || !clean_code.bytes().all(|b| b.is_ascii_digit()) {
                return Err(tr::enter_six_digits().into());
            }
            let req = WireMessage::v1(MessageBody::PairRequest(PairRequest {
                client_id: connected.client_id(client_id.to_owned()),
                client_name: client_name.to_owned(),
                pairing_code: clean_code,
            }));
            write_message(&mut connected.stream, &req)
                .await
                .map_err(|e| tr::pair_send_failed(&e))?;
        }
    }
    let response =
        tokio::time::timeout(Duration::from_secs(65), read_message(&mut connected.stream));
    let msg = if let Some((conn, review)) = &mut lan_path {
        nearby_reply(response, review.watch(conn)).await?
    } else if let PairMode::Code(_, Some((generation, tx))) = mode {
        // rc.5 has no intermediate response. If the reply is slow, show a
        // hint while continuing the same read, even across a partial frame.
        tokio::pin!(response);
        tokio::select! {
            biased;
            result = &mut response => result,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                let _ = tx.try_send(HostClientEvent::PairApprovalNeeded(*generation));
                response.await
            }
        }
    } else {
        response.await
    }
    .map_err(|_| tr::pair_confirm_timeout().to_string())?
    .map_err(|e| if target.lan_approval {
        tracing::warn!("nearby pairing: reply read failed");
        tr::lan_path_lost().to_string()
    } else {
        tr::pair_read_failed(&e)
    })?
    .ok_or_else(|| if target.lan_approval {
        tracing::warn!("nearby pairing: stream ended before reply");
        tr::lan_pair_closed_early().to_string()
    } else {
        tr::host_closed_before_paired().to_string()
    })?;

    // Trust the pinned stream and the host's checked handoff. Use only
    // evidence gathered during review, never a fresh sample after delivery.
    if let Some((_, review)) = lan_path
        && matches!(&msg.body, MessageBody::PairResponse(r) if r.approved)
    {
        tracing::info!(path = ?review.reply_path(), "nearby pairing: received approval");
        if *review.reply_path() == deskpane_iroh::approval::ReplyPath::Changed {
            tracing::warn!("nearby pairing: unverified path change during review");
            return Err(tr::lan_path_lost().into());
        }
    }
    match msg.body {
        MessageBody::PairResponse(resp) => Ok(PairOutcome {
            approved: resp.approved,
            host_id: if connected.transport_kind == TransportKind::Iroh {
                format!("iroh:{cert_fingerprint}")
            } else if resp.host_id.starts_with(deskpane_iroh::PREFIX) {
                return Err(tr::tls_identity_invalid().into());
            } else {
                resp.host_id
            },
            host_name: resp.host_name,
            auth_token: resp.auth_token,
            cert_fingerprint,
            reason: resp.reason,
        }),
        _ => Err(tr::pair_reply_unexpected().into()),
    }
}

/// Formats a DisplayInfo label: localized display number, then the device name in parentheses.
pub fn format_display_label(index: usize, disp: &DisplayInfo) -> String {
    let clean_name = disp.name.trim_start_matches("\\\\.\\");
    if clean_name.is_empty() {
        tr::display_number(index + 1)
    } else {
        tr::display_number_name(index + 1, clean_name)
    }
}

#[tokio::test]
async fn only_quic_desktops_wait_for_portal_heartbeats() {
    let pending = WireMessage::v1(MessageBody::Ping(Ping { seq: 0, sent_at_ms: 0 }));
    let denied = WireMessage::v1(MessageBody::Error(deskpane_protocol::ErrorMessage {
        code: deskpane_protocol::ErrorCode::Unauthorized,
        message: "cancelled".into(),
        fatal: true,
    }));
    let mut bytes = Vec::new();
    for msg in [&pending, &pending, &denied] {
        write_message(&mut bytes, msg).await.unwrap();
    }
    for (over_iroh, expected) in [(true, denied), (false, pending)] {
        let received = desktop_reply(&mut bytes.as_slice(), over_iroh, &mut None).await.unwrap().unwrap();
        assert_eq!(received, Some(expected));
    }
}

/// Whether a Host that was last heard at `last` counts as lost.
fn is_silent(last: Instant, now: Instant, timeout: Duration) -> bool {
    now.saturating_duration_since(last) > timeout
}

/// The scenarios with a lost network wait for the real loss. This is the limit.
#[test]
fn a_host_is_lost_after_6_seconds_of_silence() {
    let timeout = Duration::from_millis(deskpane_protocol::DEFAULT_HEARTBEAT_TIMEOUT_MS.into());
    let last = Instant::now();
    let after = |ms| is_silent(last, last + Duration::from_millis(ms), timeout);
    assert_eq!([0, 3_000, 6_000, 6_001].map(after), [false, false, false, true]);
}

#[cfg(test)]
pub(crate) mod wire_log;
#[cfg(test)]
mod file_clipboard;

#[cfg(test)]
mod file_handover;

#[cfg(test)]
mod clipboard_limit;

#[cfg(test)]
mod clipboard_policy;

#[cfg(test)]
mod handover;

#[cfg(test)]
mod text_grant;

#[cfg(test)]
pub(crate) mod shutdown;

#[cfg(all(test, deskpane_isolated_tests, target_os = "macos"))]
mod delivery_tests;
