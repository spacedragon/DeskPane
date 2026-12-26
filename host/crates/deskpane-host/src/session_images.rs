//! The image clipboard of one desktop session.
//!
//! One job runs at a time, for the newest copy in either direction. Anything
//! newer, including text and files, ends the job first.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use deskpane_protocol::{
    ClipboardImageAck, ClipboardImageOffer, ClipboardImageStage, Hello, MessageBody,
};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::{
    clipboard::ClipboardCoordinator, clipboard_image::EncodedImage, desktop::{text_samples::TextQueue, DesktopBackend},
    image_writer::ImageWriter, service_clipboard::{ImageGrant, SUPERSEDED}, session::HostRuntime,
};

/// A slow link still gets a large image across within this time.
const UPLOAD_LIMIT: Duration = Duration::from_secs(300);
/// Some programs announce one copy several times.
const REPEATED: Duration = Duration::from_secs(2);

type Future<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

#[cfg(test)]
mod tests;

/// The client's image, from its offer until it is on the clipboard.
pub(crate) struct Incoming {
    update_id: String,
    host_seq: u64,
}

enum Job {
    /// Reads and encodes the image that was just copied on the Host.
    Reading(Future<Option<(EncodedImage, ImageGrant)>>),
    Receiving(Incoming, Future<Option<EncodedImage>>),
    /// Through the relay, which belongs to another process or task.
    Relaying(Incoming, Future<Result<(), String>>),
    /// Straight to the desktop, see `writer`.
    Writing(Incoming),
}

pub(crate) enum Event {
    Copied,
    Read(Option<(EncodedImage, ImageGrant)>),
    Received(Incoming, Option<EncodedImage>),
    Written(Incoming, Result<(), String>),
}

pub(crate) struct SessionImages {
    #[cfg(target_os = "linux")]
    pub(crate) portal: Option<Arc<crate::linux::Portal>>,
    #[cfg(target_os = "linux")]
    route: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(target_os = "linux")]
    selection: Option<crate::linux::clipboard::Selection>,
    runtime: Arc<HostRuntime>,
    desktop: Arc<dyn DesktopBackend>,
    hello: Hello,
    host_id: String,
    /// Zero without permission.
    generation: u64,
    /// Producer epoch of the relay, independent of its text permission.
    relay_source: u64,
    /// The policy number can recur. Each reader has its own revocable grant.
    read_grant: ImageGrant,
    confirmed: Option<u64>,
    job: Option<Job>,
    #[cfg(test)]
    queued: Option<tokio::sync::oneshot::Sender<()>>,
    writer: ImageWriter,
    copies: Option<broadcast::Receiver<()>>,
    last: Option<(String, Instant)>,
}

impl SessionImages {
    pub fn new(
        runtime: Arc<HostRuntime>,
        desktop: Arc<dyn DesktopBackend>,
        hello: Hello,
        host_id: String,
    ) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            portal: None,
            #[cfg(target_os = "linux")]
            route: None,
            #[cfg(target_os = "linux")]
            selection: None,
            runtime,
            desktop,
            hello,
            host_id,
            generation: 0,
            relay_source: 0,
            read_grant: ImageGrant::default(),
            confirmed: None,
            job: None,
            #[cfg(test)]
            queued: None,
            writer: ImageWriter::default(),
            copies: None,
            last: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn route_changed(&mut self, next: Option<Arc<std::sync::atomic::AtomicBool>>) -> bool {
        let same = match (&self.route, &next) {
            (None, None) => true,
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            _ => false,
        };
        if same { return false; }
        self.route = next;
        self.doubt();
        true
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn route_live(&self) -> bool {
        self.portal.as_ref().is_none_or(|portal| portal.live()
            && self.route.as_ref().is_some_and(|live| live.load(std::sync::atomic::Ordering::Acquire)))
    }

    /// Asks for a fresh confirmation, because permission may have changed
    /// and changed back.
    pub fn doubt(&mut self) {
        self.confirmed = None;
        self.read_grant.end();
        self.runtime.image_transfers.clear();
    }

    /// Client control pauses have no policy transaction. Close the download
    /// and the relay source before the loop can await its next policy check.
    pub fn pause(&mut self) {
        self.doubt();
        if let Some(relay) = &self.runtime.service_clipboard {
            relay.want_images(false);
        }
    }

    #[cfg(test)]
    pub async fn refresh(
        &mut self,
        allowed: bool,
        revision: u64,
        #[cfg(target_os = "linux")] initial: Option<crate::linux::clipboard::InitialImages>,
    ) -> Option<MessageBody> {
        let policy = self.runtime.current_clipboard_policy(&self.hello.client_id).await;
        self.refresh_after_controls(allowed, policy, revision, || true, #[cfg(target_os = "linux")] initial).await
    }

    /// Compares with the permission that holds now. Every confirmation starts
    /// with an empty slate.
    pub async fn refresh_after_controls(
        &mut self,
        allowed: bool,
        policy: u64,
        revision: u64,
        controls_clear: impl FnOnce() -> bool,
        #[cfg(target_os = "linux")] initial: Option<crate::linux::clipboard::InitialImages>,
    ) -> Option<MessageBody> {
        let mut generation = {
            // Policy adoption cannot slip between checking the grant and
            // registering it. Release state before subscribing to the desktop.
            let mut state = self.runtime.state.lock().await;
            let mut generation = if allowed {
                self.runtime.image_generation_locked(&mut state, &self.hello)
            } else {
                0
            };
            // A reopen may have landed since refresh_clipboard_queue,
            // even if that sample saw a closed clipboard. Leave the new
            // source intact until its notice or copy advances the queue.
            // A current denial must still tear down the reader immediately.
            if generation != 0 && (policy == 0
                || policy != self.runtime.clipboard_policy(&state, &self.hello.client_id))
            {
                return None;
            }
            if generation == self.generation && self.confirmed == Some(revision)
                && self.read_grant.holds()
            {
                return None;
            }
            #[cfg(windows)]
            if generation != 0 && generation == self.generation && self.read_grant.lost_desktop()
                && self.runtime.service_clipboard.as_ref().is_none_or(|relay|
                    !relay.owns_image_source(&self.hello.client_id, self.relay_source, &self.read_grant))
            {
                return None;
            }
            // A tick can see the restored state before the session has
            // delivered the preceding pause. Check the cursor under the
            // policy lock, before promising a new reader. A live relay
            // source can only survive queued policy notices: control and
            // device withdrawals stop it synchronously.
            if generation != 0 && !controls_clear()
                && self.runtime.service_clipboard.as_ref().is_none_or(|relay| relay.image_generation() == 0)
            {
                generation = 0;
            }
            self.read_grant.end();
            if generation != 0 {
                self.read_grant = self.runtime.image_transfers.start_reader(&self.hello.client_id);
            } else if let Some(relay) = &self.runtime.service_clipboard {
                // Stop under the same lock as policy adoption so this
                // decision cannot stop a subsequent reopen.
                relay.want_images(false);
            }
            generation
        };
        self.job = None;
        #[cfg(target_os = "linux")]
        { self.selection = None; }
        self.writer = ImageWriter::default();
        self.runtime.image_transfers.clear();
        self.last = None;
        self.confirmed = Some(revision);
        self.copies = None;
        let relay = self.runtime.service_clipboard.as_ref();
        if let Some(relay) = relay {
            if generation == 0 {
                self.relay_source = 0;
            } else {
                self.relay_source = relay.bind_images(&self.hello.client_id, generation, &self.read_grant);
                if self.relay_source == 0 {
                    self.read_grant.end();
                    generation = 0;
                }
            }
        }
        self.generation = generation;
        // A relay reports images together with text.
        if generation != 0 && relay.is_none() {
            #[cfg(target_os = "linux")]
            if self.route_live() {
                self.copies = initial.and_then(|i| i.receiver(generation, self.route.as_ref()));
            }
            if self.copies.is_none() {
                self.copies = self.desktop.subscribe_clipboard_image_changes();
            }
        }
        Some(MessageBody::ClipboardImageState { revision, enabled: generation != 0 })
    }

    /// Safe to drop and call again.
    pub async fn next(&mut self) -> Event {
        let copied = async {
            while let Some(copies) = &mut self.copies {
                match copies.recv().await {
                    Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => return,
                    Err(broadcast::error::RecvError::Closed) => self.copies = None,
                }
            }
            std::future::pending().await
        };
        let job = async {
            let event = match &mut self.job {
                None => return std::future::pending().await,
                Some(Job::Reading(read)) => Event::Read(read.await),
                Some(Job::Receiving(incoming, image)) => {
                    let image = image.await;
                    Event::Received(incoming.take(), image)
                }
                Some(Job::Relaying(incoming, write)) => {
                    let result = write.await;
                    Event::Written(incoming.take(), result)
                }
                Some(Job::Writing(incoming)) => {
                    let result = self.writer.finished().await;
                    Event::Written(incoming.take(), result)
                }
            };
            self.job = None;
            event
        };
        tokio::select! {
            event = job => event,
            () = copied => Event::Copied,
        }
    }

    /// Let the session process buffered text before starting another read, or
    /// writing an upload. Writes and the relay's ordered stream are independent
    /// of it. Nobody takes text from `changes` while there is a relay.
    pub fn waiting_for_text(&self, changes: &dyn TextQueue) -> bool {
        changes.has_text() && match self.job {
            Some(Job::Reading(_)) => true,
            Some(Job::Receiving(..)) => self.runtime.service_clipboard.is_none(),
            _ => false,
        }
    }

    /// An upload is on its way, or complete and waiting for queued copies.
    pub fn receiving(&self) -> bool {
        matches!(self.job, Some(Job::Receiving(..)))
    }

    pub fn relayed(&self, source: Option<u64>, image: EncodedImage) -> Event {
        Event::Read((self.relay_source != 0 && source == Some(self.relay_source))
            .then(|| (image, self.read_grant.clone())))
    }

    pub async fn handle(
        &mut self,
        event: Event,
        text: &mut ClipboardCoordinator,
        changes: Option<&dyn TextQueue>,
    ) -> Vec<MessageBody> {
        self.handle_unless(event, text, changes, &|| false).await
    }

    /// `newer` tells whether files, or a copy from the relay, are queued.
    pub async fn handle_unless(
        &mut self,
        event: Event,
        text: &mut ClipboardCoordinator,
        // Only direct reads race a separate text broadcast.
        changes: Option<&dyn TextQueue>,
        newer: &(dyn Fn() -> bool + Sync),
    ) -> Vec<MessageBody> {
        match event {
            Event::Copied => {
                if self.confirmed.is_none() || self.generation == 0
                    || self.runtime.image_clipboard_generation(&self.hello).await != self.generation
                    || !self.read_grant.holds()
                {
                    return Vec::new();
                }
                // These are hints to read the current clipboard, including
                // everything retained after Lagged. Cut the batch BEFORE
                // capturing a selection so a later change cannot be lost.
                if let Some(rx) = self.copies.as_mut().filter(|rx| !rx.is_empty()) {
                    *rx = rx.resubscribe();
                }
                #[cfg(target_os = "linux")]
                let selection = if let Some(portal) = &self.portal {
                    if !self.route_live() || self.generation == 0
                        || self.runtime.image_clipboard_generation(&self.hello).await != self.generation
                    {
                        return Vec::new();
                    }
                    let Some(selection) = portal.image_selection() else { return Vec::new() };
                    self.selection = Some(selection.clone());
                    Some(selection)
                } else { None };
                // Still needed to recognize an echo once the image is read.
                let last = self.last.take();
                let out = self.give_way(text).await;
                self.last = last;
                let desktop = self.desktop.clone();
                let (runtime, hello, generation) = (self.runtime.clone(), self.hello.clone(), self.generation);
                let grant = self.read_grant.clone();
                #[cfg(test)]
                let queued = self.queued.take();
                self.job = Some(Job::Reading(Box::pin(async move {
                    // Queued text can delay the first poll past a withdrawal.
                    // The state is handed over in the order of asking. This
                    // future rests while the session does something else, so
                    // let a task take the turn. Otherwise the session could
                    // wait behind it forever. The grant covers what follows.
                    let current = tokio::spawn(async move {
                        runtime.image_clipboard_generation(&hello).await
                    });
                    if current.await.ok() != Some(generation) || !grant.holds() {
                        return None;
                    }
                    // Dropping a JoinHandle detaches the work. Only the
                    // future owns this marker, so cancellation reaches the
                    // blocking queue even without a policy change.
                    let owner = Arc::new(());
                    let active = Arc::downgrade(&owner);
                    let permission = grant.clone();
                    let read = tokio::task::spawn_blocking(move || {
                        if active.strong_count() == 0 || !permission.holds() {
                            return Ok(None);
                        }
                        #[cfg(target_os = "linux")]
                        if let Some(selection) = selection {
                            let image = selection.read(&active)?;
                            return image.map(|i| EncodedImage::encode(&i).map_err(|e| e.to_string())).transpose();
                        }
                        let image = desktop.read_clipboard_image()?;
                        image.map(|i| EncodedImage::encode(&i).map_err(|e| e.to_string())).transpose()
                    });
                    #[cfg(test)]
                    if let Some(queued) = queued {
                        let _ = queued.send(());
                    }
                    match read.await {
                        Ok(Ok(image)) => image.map(|image| (image, grant)),
                        Ok(Err(error)) => {
                            tracing::info!(%error, "the copied image is not shared");
                            None
                        }
                        Err(_) => None,
                    }
                })));
                out
            }
            Event::Read(None) => Vec::new(),
            Event::Read(Some((image, grant))) => {
                // Pixels were read under this grant, so check it once more.
                if !grant.holds() || !self.still_allowed().await || self.repeats(&image) {
                    return Vec::new();
                }
                // Either select can return the read first, even on its first
                // poll. A notice racing the snapshot starts its own read.
                if self.copies.as_ref().is_some_and(|rx| !rx.is_empty()) {
                    return Vec::new();
                }
                // Text could predate the image or have replaced it. Drop these
                // pixels and let a fresh read after the queued text decide.
                if changes.is_some_and(|queue| queue.has_text()) {
                    return Box::pin(self.handle(Event::Copied, text, None)).await;
                }
                let mut out = self.give_way(text).await;
                let update_id = Uuid::new_v4().to_string();
                if !self.runtime.image_transfers.offer_download(
                    &self.hello.client_id,
                    self.generation,
                    &update_id,
                    image.clone(),
                    grant,
                    #[cfg(target_os = "linux")]
                    self.selection.clone(),
                ) {
                    return out;
                }
                // Direct notices already superseded the old download. Even
                // identical pixels need a new slot there. Keep suppression
                // for client writes and the relay's ordered copies.
                if self.runtime.service_clipboard.is_some() {
                    self.remember(&image, text);
                }
                out.push(MessageBody::ClipboardImageOffer(image.offer(
                    update_id,
                    self.host_id.clone(),
                    Some(text.next_seq()),
                )));
                out
            }
            Event::Received(incoming, None) => vec![incoming.rejected("transfer_failed")],
            Event::Received(incoming, Some(image)) => {
                self.runtime.image_transfers.finish(&incoming.update_id);
                let grant = self.runtime.image_transfers.grant(&self.hello.client_id);
                if !self.still_allowed().await {
                    return vec![incoming.rejected("not_allowed")];
                }
                // Copies up to here are queued. The relay refuses the image if
                // another one arrives before the image does.
                let copies = self.runtime.service_clipboard.as_ref().map_or(0, |relay| relay.copies());
                // As for a read, and after the last wait here. What the user
                // copied is newer than the upload. It goes first, and
                // `give_way` then rejects the upload. An echo does not, so
                // the image waits instead of being dropped.
                if newer()
                    || self.copies.as_ref().is_some_and(|rx| !rx.is_empty())
                    || (self.runtime.service_clipboard.is_none() && changes.is_some_and(|queue| queue.has_text()))
                {
                    self.job = Some(Job::Receiving(incoming, Box::pin(std::future::ready(Some(image)))));
                    return Vec::new();
                }
                self.remember(&image, text);
                self.job = Some(if self.runtime.service_clipboard.is_some() {
                    let (runtime, generation) = (self.runtime.clone(), self.relay_source);
                    Job::Relaying(incoming, Box::pin(async move {
                        runtime.service_clipboard.as_ref().expect("checked").write_image_at(generation, copies, image).await
                    }))
                } else {
                    let desktop = self.desktop.clone();
                    #[cfg(target_os = "linux")]
                    let selection = self.selection.clone();
                    self.writer.start(move |current| {
                        #[cfg(target_os = "linux")]
                        if let Some(selection) = selection {
                            return selection.write(&image, &|| grant.holds() && current());
                        }
                        desktop.set_clipboard_image(&image, &|| grant.holds() && current())
                    });
                    Job::Writing(incoming)
                });
                Vec::new()
            }
            Event::Written(incoming, Err(error)) if error == SUPERSEDED => {
                // The user copied something newer, which may be this image.
                self.last = None;
                vec![incoming.rejected(SUPERSEDED)]
            }
            Event::Written(incoming, result) => vec![incoming.written(result)],
        }
    }

    /// The client copied an image and asks whether to upload it. It must have
    /// confirmed the present policy, or the copy may be older than that.
    pub async fn offer(
        &mut self,
        offer: ClipboardImageOffer,
        confirmed: bool,
        text: &mut ClipboardCoordinator,
    ) -> Vec<MessageBody> {
        let mut incoming = Incoming { update_id: offer.update_id.clone(), host_seq: 0 };
        #[cfg(target_os = "linux")]
        let selection = self.portal.as_ref().and_then(|p| p.image_selection());
        #[cfg(target_os = "linux")]
        let confirmed = confirmed && (self.portal.is_none()
            || (self.route_live() && selection.as_ref().is_some_and(|s| s.current())));
        if !confirmed || self.generation == 0
            || self.runtime.image_clipboard_generation(&self.hello).await != self.generation
        {
            incoming.host_seq = text.current_seq();
            return vec![incoming.rejected("not_allowed")];
        }
        let mut out = self.give_way(text).await;
        #[cfg(target_os = "linux")]
        { self.selection = selection; }
        incoming.host_seq = text.next_seq();
        let image = self.runtime.image_transfers.expect_upload(
            &self.hello.client_id,
            self.generation,
            offer,
            #[cfg(target_os = "linux")]
            self.selection.clone(),
        );
        out.push(incoming.ack(ClipboardImageStage::Accepted, None));
        self.job = Some(Job::Receiving(incoming, Box::pin(async move {
            tokio::time::timeout(UPLOAD_LIMIT, image).await.ok()?.ok()
        })));
        out
    }

    /// The client is done with a download, whatever came of it.
    pub fn acknowledged(&mut self, ack: &ClipboardImageAck) {
        if ack.stage != ClipboardImageStage::Accepted {
            self.runtime.image_transfers.finish(&ack.update_id);
        }
    }

    /// The user copied text on the Host. If an image is still being read, it
    /// may be the newer one, so look at the clipboard again.
    pub async fn local_text(&mut self, text: &mut ClipboardCoordinator) -> Vec<MessageBody> {
        if matches!(self.job, Some(Job::Reading(_))) {
            self.last = None;
            return Box::pin(self.handle(Event::Copied, text, None)).await;
        }
        self.give_way(text).await
    }

    /// Makes room for something newer. An image that is already replacing the
    /// clipboard finishes first, so that it cannot land on top.
    pub async fn give_way(&mut self, text: &mut ClipboardCoordinator) -> Vec<MessageBody> {
        self.last = None;
        text.forget_last();
        self.runtime.image_transfers.clear();
        match self.job.take() {
            None | Some(Job::Reading(_)) => Vec::new(),
            Some(Job::Receiving(incoming, _)) => vec![incoming.rejected("superseded")],
            // The relay itself puts newer content after the image.
            Some(Job::Relaying(incoming, _)) => {
                if let Some(relay) = &self.runtime.service_clipboard {
                    relay.cancel_image();
                }
                vec![incoming.rejected("superseded")]
            }
            Some(Job::Writing(incoming)) => vec![match self.writer.give_way().await {
                Some(result) => incoming.written(result),
                None => incoming.rejected("superseded"),
            }],
        }
    }

    pub async fn can_send(&mut self, update_id: &str) -> bool {
        self.still_allowed().await
            && self.runtime.image_transfers.can_offer(&self.hello.client_id, update_id, self.generation)
    }

    pub async fn still_allowed(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        if self.portal.is_some() && (!self.route_live() || !self.selection.as_ref().is_some_and(|s| s.current())) {
            return false;
        }
        self.confirmed.is_some() && self.generation != 0
            && self.runtime.image_clipboard_generation(&self.hello).await == self.generation
            && self.read_grant.holds()
    }

    fn repeats(&self, image: &EncodedImage) -> bool {
        self.last.as_ref().is_some_and(|(sha, at)| sha == image.sha256() && at.elapsed() < REPEATED)
    }

    fn remember(&mut self, image: &EncodedImage, text: &mut ClipboardCoordinator) {
        self.last = Some((image.sha256().to_owned(), Instant::now()));
        text.forget_last();
    }
}

impl Incoming {
    fn take(&mut self) -> Self {
        Self { update_id: std::mem::take(&mut self.update_id), host_seq: self.host_seq }
    }

    fn ack(&self, stage: ClipboardImageStage, reason: Option<&str>) -> MessageBody {
        MessageBody::ClipboardImageAck(ClipboardImageAck {
            update_id: self.update_id.clone(),
            host_seq: self.host_seq,
            stage,
            reason: reason.map(Into::into),
        })
    }

    fn rejected(&self, reason: &str) -> MessageBody {
        self.ack(ClipboardImageStage::Rejected, Some(reason))
    }

    fn written(&self, result: Result<(), String>) -> MessageBody {
        match result {
            Ok(()) => self.ack(ClipboardImageStage::Applied, None),
            Err(error) => {
                tracing::info!(%error, "the received image is not on the clipboard");
                self.rejected("write_failed")
            }
        }
    }
}
