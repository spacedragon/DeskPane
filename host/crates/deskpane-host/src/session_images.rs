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
    clipboard::ClipboardCoordinator, clipboard_image::EncodedImage, desktop::DesktopBackend,
    image_writer::ImageWriter, session::HostRuntime,
};

/// A slow link still gets a large image across within this time.
const UPLOAD_LIMIT: Duration = Duration::from_secs(300);
/// Some programs announce one copy several times.
const REPEATED: Duration = Duration::from_secs(2);

type Future<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

/// The client's image, from its offer until it is on the clipboard.
pub(crate) struct Incoming {
    update_id: String,
    host_seq: u64,
}

enum Job {
    /// Reads and encodes the image that was just copied on the Host.
    Reading(Future<Option<EncodedImage>>),
    Receiving(Incoming, Future<Option<EncodedImage>>),
    /// Through the relay, which belongs to another process or task.
    Relaying(Incoming, Future<Result<(), String>>),
    /// Straight to the desktop, see `writer`.
    Writing(Incoming),
}

pub(crate) enum Event {
    Copied,
    Read(Option<EncodedImage>),
    Received(Incoming, Option<EncodedImage>),
    Written(Incoming, Result<(), String>),
}

pub(crate) struct SessionImages {
    runtime: Arc<HostRuntime>,
    desktop: Arc<dyn DesktopBackend>,
    hello: Hello,
    host_id: String,
    /// Zero without permission.
    generation: u64,
    confirmed: Option<u64>,
    job: Option<Job>,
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
            runtime,
            desktop,
            hello,
            host_id,
            generation: 0,
            confirmed: None,
            job: None,
            writer: ImageWriter::default(),
            copies: None,
            last: None,
        }
    }

    /// Asks for a fresh confirmation, because permission may have changed
    /// and changed back.
    pub fn doubt(&mut self) {
        self.confirmed = None;
    }

    /// Compares with the permission that holds now. Every confirmation starts
    /// with an empty slate.
    pub async fn refresh(&mut self, allowed: bool, revision: u64) -> Option<MessageBody> {
        let generation = if allowed {
            self.runtime.image_clipboard_generation(&self.hello).await
        } else {
            0
        };
        if generation == self.generation && self.confirmed == Some(revision) {
            return None;
        }
        self.job = None;
        self.writer = ImageWriter::default();
        self.runtime.image_transfers.clear();
        self.last = None;
        self.generation = generation;
        self.confirmed = Some(revision);
        self.copies = None;
        let relay = self.runtime.service_clipboard.as_ref();
        if let Some(relay) = relay {
            relay.want_images(generation != 0);
        }
        // A relay reports images together with text.
        if generation != 0 && relay.is_none() {
            self.copies = self.desktop.subscribe_clipboard_image_changes();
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

    pub async fn handle(&mut self, event: Event, text: &mut ClipboardCoordinator) -> Vec<MessageBody> {
        match event {
            Event::Copied => {
                // Still needed to recognize an echo once the image is read.
                let last = self.last.take();
                let out = self.give_way(text).await;
                self.last = last;
                let desktop = self.desktop.clone();
                self.job = Some(Job::Reading(Box::pin(async move {
                    let read = tokio::task::spawn_blocking(move || {
                        let image = desktop.read_clipboard_image()?;
                        image.map(|i| EncodedImage::encode(&i).map_err(|e| e.to_string())).transpose()
                    });
                    match read.await {
                        Ok(Ok(image)) => image,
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
            Event::Read(Some(image)) => {
                // Pixels were read under this grant, so check it once more.
                if !self.still_allowed().await || self.repeats(&image) {
                    return Vec::new();
                }
                let mut out = self.give_way(text).await;
                let update_id = Uuid::new_v4().to_string();
                self.runtime.image_transfers.offer_download(
                    &self.hello.client_id,
                    self.generation,
                    &update_id,
                    image.clone(),
                );
                self.remember(&image, text);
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
                if !self.still_allowed().await {
                    return vec![incoming.rejected("not_allowed")];
                }
                self.remember(&image, text);
                self.job = Some(if self.runtime.service_clipboard.is_some() {
                    let runtime = self.runtime.clone();
                    Job::Relaying(incoming, Box::pin(async move {
                        runtime.service_clipboard.as_ref().expect("checked").write_image(image).await
                    }))
                } else {
                    let desktop = self.desktop.clone();
                    self.writer.start(move |current| desktop.set_clipboard_image(&image, current));
                    Job::Writing(incoming)
                });
                Vec::new()
            }
            Event::Written(incoming, result) => vec![incoming.written(result)],
        }
    }

    /// The client copied an image and asks whether to upload it.
    pub async fn offer(
        &mut self,
        offer: ClipboardImageOffer,
        text: &mut ClipboardCoordinator,
    ) -> Vec<MessageBody> {
        let mut incoming = Incoming { update_id: offer.update_id.clone(), host_seq: 0 };
        if !self.still_allowed().await {
            incoming.host_seq = text.current_seq();
            return vec![incoming.rejected("not_allowed")];
        }
        let mut out = self.give_way(text).await;
        incoming.host_seq = text.next_seq();
        let image = self.runtime.image_transfers.expect_upload(
            &self.hello.client_id,
            self.generation,
            offer,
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
            return Box::pin(self.handle(Event::Copied, text)).await;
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

    async fn still_allowed(&mut self) -> bool {
        self.generation != 0
            && self.runtime.image_clipboard_generation(&self.hello).await == self.generation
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
