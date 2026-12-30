//! Copied images of a desktop session.
//!
//! The control stream only carries offers and answers. The pixels use an own
//! connection of low priority, so they never hold up input or text. Whatever
//! ends the grant ends the work under it as well.

use std::{io, sync::{LazyLock, Weak}};

use deskpane_host::{
    clipboard_image::{EncodedImage, ImageError},
    file_transfer::VideoQueuePressure,
    image_transfer::{receive_image, send_image},
};
use deskpane_protocol::{
    ClipboardImageAck, ClipboardImageDirection, ClipboardImageOffer, ClipboardImageStage,
    SessionRequest,
};
use tokio::sync::{Semaphore, watch};

use super::*;
use crate::bridge::{PendingImage, PreparedImage};

/// The Host answers offers at once.
const ACCEPT_LIMIT: Duration = Duration::from_secs(10);
/// It then converts the image before it writes it.
const WRITE_LIMIT: Duration = Duration::from_secs(30);
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);

/// Large images need a lot of memory, so convert one at a time.
static CONVERTING: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// The right to share copied images. Like `TextGrant`, but it exists only once
/// the Host has confirmed it for the present state of control and sync.
pub type ImageGrant = TextGrant;

#[derive(Debug, Default)]
pub(super) enum Images {
    /// Not negotiated.
    #[default]
    Unsupported,
    /// Something changed, and the Host has not said yet what holds now.
    Unconfirmed,
    Denied,
    Granted(watch::Sender<()>),
}

/// What the session may do with a copied image right now.
#[derive(Debug, Clone)]
pub enum ImageAccess {
    No,
    /// The Host is about to say.
    Unconfirmed,
    Granted(ImageGrant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProblem {
    TooLarge,
    Failed,
}

/// An image that can go on the local clipboard. The first to ask gets it.
#[derive(Clone)]
pub struct ReadyImage(Arc<Mutex<Option<PreparedImage>>>);

impl ReadyImage {
    pub fn new(image: PreparedImage) -> Self {
        Self(Arc::new(Mutex::new(Some(image))))
    }

    pub fn take(&self) -> Option<PreparedImage> {
        self.0.lock().take()
    }
}

impl std::fmt::Debug for ReadyImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReadyImage")
    }
}

/// Work on one image. Dropping it ends the work.
#[derive(Debug)]
pub struct ImageJob {
    task: tokio::task::AbortHandle,
    /// The task goes on until it next waits. An upload looks at this before
    /// it makes its offer.
    wanted: Arc<()>,
}

impl Drop for ImageJob {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What an own connection needs to reach the same Host as the same client.
pub(super) struct Dial {
    pub transport: Arc<dyn HostTransport>,
    pub record: PairedHostRecord,
    pub client_id: String,
    pub client_name: String,
}

impl Dial {
    async fn open(&self, update_id: &str, direction: ClipboardImageDirection) -> io::Result<ConnectedTransport> {
        let mut target = TransportTarget::new(
            self.record.address.clone(),
            self.record.port,
            Some(self.record.cert_fingerprint.clone()),
        );
        target.stream_priority = Some(deskpane_iroh::FILE_STREAM_PRIORITY);
        let mut connected = self.transport.connect(&target).await.map_err(|err| {
            if matches!(err, crate::transport::TransportError::FingerprintMismatch { .. }) {
                self.transport.identity_changed(&self.record);
            }
            io::Error::other(err)
        })?;
        if !is_same_host(&self.record, &connected) {
            self.transport.identity_changed(&self.record);
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.transport.watch_close(&self.record, &mut connected);
        let hello = WireMessage::v1(MessageBody::Hello(Hello {
            client_id: connected.client_id(self.client_id.clone()),
            client_name: self.client_name.clone(),
            auth_token: self.record.auth_token.clone(),
            capabilities: Capabilities {
                keyboard: false,
                mouse_absolute: false,
                mouse_relative: false,
                clipboard_text: false,
                clipboard_image: true,
                diagnostic_ids: true,
                ..Default::default()
            },
            session: Some(SessionRequest::ClipboardImage { update_id: update_id.into(), direction }),
        }));
        let welcome = async {
            write_message(&mut connected.stream, &hello).await.map_err(io::Error::other)?;
            read_message(&mut connected.stream).await.map_err(io::Error::other)
        };
        let welcome = tokio::time::timeout(HANDSHAKE_LIMIT, welcome).await??;
        match welcome.map(|msg| msg.body) {
            Some(MessageBody::Welcome(welcome)) if welcome.capabilities.clipboard_image => Ok(connected),
            Some(MessageBody::Error(error)) => {
                self.transport.refusal(&self.record, &error);
                Err(io::ErrorKind::ConnectionRefused.into())
            }
            _ => Err(io::ErrorKind::ConnectionRefused.into()),
        }
    }
}

/// The certificate or key must be the one from pairing.
pub(super) fn is_same_host(record: &PairedHostRecord, connected: &ConnectedTransport) -> bool {
    let iroh = connected.transport_kind == TransportKind::Iroh;
    let peer = &connected.peer_fingerprint;
    !record.cert_fingerprint.is_empty()
        && if iroh {
            let id = match record.host_id.strip_prefix(crate::model::store::VISIT) {
                Some(visit) => visit.split_once('-').map(|(id, _)| id),
                None => record.host_id.strip_prefix(deskpane_iroh::PREFIX),
            };
            id == Some(peer) && record.cert_fingerprint == *peer
        } else {
            !record.host_id.starts_with(deskpane_iroh::PREFIX) && !crate::model::store::is_visit(&record.host_id)
        }
}

/// Runs slow work on an image on a worker, one at a time.
async fn convert<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ImageError> + Send + 'static,
) -> Result<T, ImageProblem> {
    let turn = CONVERTING.clone().acquire_owned().await.map_err(|_| ImageProblem::Failed)?;
    let done = tokio::task::spawn_blocking(move || {
        // Also if nobody waits any more, because the memory is still in use.
        let _turn = turn;
        work()
    });
    match done.await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(ImageError::TooLarge)) => Err(ImageProblem::TooLarge),
        Ok(Err(error)) => {
            tracing::info!(%error, "a copied image is not usable");
            Err(ImageProblem::Failed)
        }
        Err(_) => Err(ImageProblem::Failed),
    }
}

impl TextGrant {
    async fn ended(mut self) {
        while self.0.changed().await.is_ok() {}
    }
}

impl DesktopOutbound {
    /// Whatever the Host allowed no longer counts. It will say what does.
    pub(super) fn end_images(&mut self) {
        if !matches!(self.images, Images::Unsupported) {
            self.images = Images::Unconfirmed;
        }
        self.image_answers = None;
        self.queue.discard_clipboard_images();
    }

    pub(super) fn image_grant(&self) -> Option<&watch::Sender<()>> {
        if let Images::Granted(grant) = &self.images { Some(grant) } else { None }
    }

    /// See `end_turn`.
    pub(super) fn renew_images(&mut self) {
        if let Images::Granted(grant) = &mut self.images {
            *grant = watch::channel(()).0;
        }
        self.image_answers = None;
        self.queue.discard_clipboard_images();
    }

    /// `revision` counts the changes of control and sync that the Host knew.
    pub(super) fn confirm_images(&mut self, revision: u64, enabled: bool) {
        self.end_images();
        if matches!(self.images, Images::Unsupported) || revision != self.revision {
            return;
        }
        let allowed = enabled
            && self.controlling
            && self.host_control
            && !self.displays_changed
            && !self.clipboard_disabled
            && self.clipboard_policy.is_some_and(|policy| policy != 0);
        self.images = if allowed { Images::Granted(watch::channel(()).0) } else { Images::Denied };
    }

    pub(super) fn image_access(&self) -> ImageAccess {
        match &self.images {
            Images::Unsupported | Images::Denied => ImageAccess::No,
            Images::Unconfirmed => ImageAccess::Unconfirmed,
            Images::Granted(tx) => ImageAccess::Granted(TextGrant(tx.subscribe())),
        }
    }

    fn holds_images(&self, grant: &ImageGrant) -> bool {
        matches!(&self.images, Images::Granted(tx) if grant.0.same_channel(&tx.subscribe()))
    }

    /// False if `grant` has ended. The message is then dropped.
    pub(super) fn push_image(&mut self, grant: &ImageGrant, body: MessageBody) -> bool {
        self.holds_images(grant) && self.queue.push(WireMessage::v1(body))
    }

    /// Tells the job that waits for it.
    pub(super) fn image_answered(&self, ack: &ClipboardImageAck) {
        if let Some((id, answers)) = &self.image_answers
            && *id == ack.update_id
        {
            let _ = answers.send(ack.stage);
        }
    }
}

struct Upload {
    dial: Arc<Dial>,
    outbound: Arc<Mutex<DesktopOutbound>>,
    notify: Arc<Notify>,
    grant: ImageGrant,
    update_id: String,
    pressure: VideoQueuePressure,
    wanted: Weak<()>,
}

impl Upload {
    async fn run(&self, source: String, read: PendingImage) -> Result<(), ImageProblem> {
        const GONE: ImageProblem = ImageProblem::Failed;
        let image = convert(move || EncodedImage::encode(&read()?)).await?;
        let mut answers = {
            let (tx, rx) = mpsc::unbounded_channel();
            let mut out = self.outbound.lock();
            // See `withdraw_image`.
            if self.wanted.strong_count() == 0 {
                return Err(GONE);
            }
            let offer = image.offer(self.update_id.clone(), source, None);
            if !out.push_image(&self.grant, MessageBody::ClipboardImageOffer(offer)) {
                return Err(GONE);
            }
            out.image_answers = Some((self.update_id.clone(), tx));
            rx
        };
        self.notify.notify_one();
        let answer = tokio::time::timeout(ACCEPT_LIMIT, answers.recv()).await;
        match answer.map_err(|_| GONE)?.ok_or(GONE)? {
            ClipboardImageStage::Accepted => {}
            // The answer itself reaches the controller in order.
            _ => return Ok(()),
        }
        let permit = {
            let out = self.outbound.lock();
            if !out.holds_images(&self.grant) || !out.has_turn() {
                return Err(GONE);
            }
            Permit { claim: out.claim.clone(), grant: self.grant.0.clone() }
        };
        let upload = async {
            let mut connected = self.dial.open(&self.update_id, ClipboardImageDirection::Upload).await?;
            let mut stream = WhilePermitted::new(&mut connected.stream, permit, &self.outbound);
            send_image(&mut stream, image.png(), &self.pressure).await
        };
        tokio::select! {
            biased;
            // Something newer replaced it.
            answer = answers.recv() => return answer.map(|_| ()).ok_or(GONE),
            sent = upload => if let Err(error) = sent {
                tracing::info!(%error, "a copied image was not uploaded");
                self.answer(0, ClipboardImageStage::Rejected, Some("transfer_failed"));
                return Err(GONE);
            },
        }
        let written = tokio::time::timeout(WRITE_LIMIT, answers.recv()).await;
        written.map_err(|_| GONE)?.map(|_| ()).ok_or(GONE)
    }

    fn answer(&self, host_seq: u64, stage: ClipboardImageStage, reason: Option<&str>) {
        self.outbound.lock().push_image(&self.grant, answer(&self.update_id, host_seq, stage, reason));
        self.notify.notify_one();
    }
}

fn answer(update_id: &str, host_seq: u64, stage: ClipboardImageStage, reason: Option<&str>) -> MessageBody {
    MessageBody::ClipboardImageAck(ClipboardImageAck {
        update_id: update_id.into(),
        host_seq,
        stage,
        reason: reason.map(Into::into),
    })
}

async fn download(dial: &Dial, offer: ClipboardImageOffer) -> Result<PreparedImage, ImageProblem> {
    let png = async {
        let mut connected = dial.open(&offer.update_id, ClipboardImageDirection::Download).await?;
        // Dropping the connection then tells the Host that all of it is here.
        receive_image(&mut connected.stream, offer.size_bytes).await
    };
    let png = png.await.map_err(|error| {
        tracing::info!(%error, "a copied image was not downloaded");
        ImageProblem::Failed
    })?;
    convert(move || NativeBridge::clipboard_prepare_image(EncodedImage::from_offer(&offer, png)?)).await
}

impl HostSessionClient {
    /// Applies to later connections, see `set_local_clipboard`.
    pub fn set_local_images(&self, supported: bool) {
        self.local_images.store(supported, Ordering::SeqCst);
    }

    pub fn image_access(&self) -> ImageAccess {
        self.active.lock().as_ref().map_or(ImageAccess::No, |handle| handle.outbound.lock().image_access())
    }

    #[cfg(all(test, any(windows, target_os = "macos")))]
    pub(crate) fn image_diagnostics(&self) -> String {
        let active = self.active.lock();
        let Some(handle) = active.as_ref() else { return "disconnected".into() };
        let outbound = handle.outbound.lock();
        let state = match outbound.images {
            Images::Unsupported => "unsupported",
            Images::Unconfirmed => "unconfirmed",
            Images::Denied => "denied",
            Images::Granted(_) => "granted",
        };
        format!("{state} revision={}", outbound.revision)
    }

    /// Converts, offers and uploads what the user just copied. The answer of
    /// the Host arrives as `ClipboardImageAck`. Anything that goes wrong
    /// before that arrives as `ClipboardImageFailed`.
    pub fn share_image(
        &self,
        grant: &ImageGrant,
        update_id: String,
        source: String,
        read: PendingImage,
        pressure: VideoQueuePressure,
    ) -> Option<ImageJob> {
        let guard = self.active.lock();
        let handle = guard.as_ref()?;
        let wanted = Arc::new(());
        let upload = Upload {
            dial: handle.dial.clone(),
            outbound: handle.outbound.clone(),
            notify: handle.outbound_notify.clone(),
            grant: grant.clone(),
            update_id: update_id.clone(),
            pressure,
            wanted: Arc::downgrade(&wanted),
        };
        let mut job = self.image_job(grant, update_id, async move { upload.run(source, read).await }, |_, ()| None);
        job.wanted = wanted;
        Some(job)
    }

    /// Ends an upload whose offer has not left, so that it never will. Gives
    /// the job back if the Host has the offer, or is about to.
    pub fn withdraw_image(&self, update_id: &str, job: ImageJob) -> Option<ImageJob> {
        let outbound = self.active.lock().as_ref()?.outbound.clone();
        let mut out = outbound.lock();
        if out.image_answers.as_ref().is_some_and(|(id, _)| id == update_id) {
            if !out.queue.discard_clipboard_image_offer(update_id) {
                return Some(job);
            }
            out.image_answers = None;
        }
        // Still under the lock that the offer needs.
        drop(job);
        None
    }

    /// Downloads and prepares an image that the Host offered. It arrives as
    /// `ClipboardImageReady`, or `ClipboardImageFailed`.
    pub fn fetch_image(&self, grant: &ImageGrant, offer: ClipboardImageOffer) -> Option<ImageJob> {
        let dial = self.active.lock().as_ref()?.dial.clone();
        let update_id = offer.update_id.clone();
        Some(self.image_job(
            grant,
            update_id.clone(),
            async move { download(&dial, offer).await },
            move |session, image| {
                Some(HostClientEvent::ClipboardImageReady(session, update_id, ReadyImage::new(image)))
            },
        ))
    }

    fn image_job<T: Send + 'static>(
        &self,
        grant: &ImageGrant,
        update_id: String,
        work: impl Future<Output = Result<T, ImageProblem>> + Send + 'static,
        done: impl FnOnce(u64, T) -> Option<HostClientEvent> + Send + 'static,
    ) -> ImageJob {
        let session = self.active_session_id.load(Ordering::SeqCst);
        let (current, events, ended) = (self.active_session_id.clone(), self.event_tx.clone(), grant.clone().ended());
        let task = shared_runtime().spawn(async move {
            let result = tokio::select! {
                biased;
                () = ended => Err(ImageProblem::Failed),
                result = work => result,
            };
            let event = match result {
                Ok(value) => done(session, value),
                Err(problem) => Some(HostClientEvent::ClipboardImageFailed(session, update_id, problem)),
            };
            if let Some(event) = event
                && current.load(Ordering::SeqCst) == session
            {
                let _ = events.send(event).await;
            }
        });
        ImageJob { task: task.abort_handle(), wanted: Arc::default() }
    }

    /// Tells the Host what became of its image.
    pub fn answer_image(&self, grant: &ImageGrant, offer: &ClipboardImageOffer, stage: ClipboardImageStage, reason: Option<&str>) {
        if let Some(handle) = self.active.lock().as_ref() {
            let body = answer(&offer.update_id, offer.host_seq.unwrap_or(0), stage, reason);
            handle.outbound.lock().push_image(grant, body);
            handle.outbound_notify.notify_one();
        }
    }

    /// Like `write_clipboard_text`, for an image under its own grant.
    pub(crate) fn write_clipboard_image(
        &self,
        id: u64,
        grant: &ImageGrant,
        write: impl FnOnce() -> Option<i64>,
    ) -> Option<i64> {
        let outbound = self.active.lock().as_ref()?.outbound.clone();
        let out = outbound.lock();
        if !self.is_current_session(id) || !out.holds_images(grant) {
            return None;
        }
        #[cfg(windows)]
        drop(out);
        write()
    }
}

#[cfg(all(test, deskpane_isolated_tests))]
mod tests;
