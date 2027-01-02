//! Carries one clipboard image over its own authenticated connection.
//!
//! The desktop session registers what it expects or offers. A second
//! connection of the same client then claims exactly that, once per upload.
//! Ending the registration also ends a transfer that is still running.

use std::{io, sync::Mutex, time::Duration};

use deskpane_protocol::{
    write_message, Capabilities, ClipboardImageDirection, ClipboardImageOffer, ErrorCode,
    ErrorMessage, Hello, MessageBody, Welcome, WireMessage, CLIPBOARD_IMAGE_MAX_BYTES,
    DEFAULT_HEARTBEAT_INTERVAL_MS,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{oneshot, watch},
};
use uuid::Uuid;

use crate::{
    clipboard_image::EncodedImage,
    file_transfer::pacer::{FileTrafficPacer, VideoQueuePressure},
    service_clipboard::ImageGrant,
    session::HostRuntime,
};

/// Without any progress for this long, the other side is gone.
const STALLED: Duration = Duration::from_secs(10);

fn stalled() -> io::Error {
    io::ErrorKind::TimedOut.into()
}

/// Writes the image behind video and input, then waits until the receiver has
/// it. Closing earlier could discard the last bytes.
pub async fn send_image<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    png: &[u8],
    pressure: &VideoQueuePressure,
) -> io::Result<()> {
    send_while_current(stream, png, pressure, || true).await
}

async fn send_while_current<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    png: &[u8],
    pressure: &VideoQueuePressure,
    current: impl Fn() -> bool,
) -> io::Result<()> {
    let mut pacer = FileTrafficPacer::new();
    let mut rest = png;
    while !rest.is_empty() {
        let step = pacer.next_step(pressure.snapshot());
        if !step.yield_before_send.is_zero() {
            tokio::time::sleep(step.yield_before_send).await;
        }
        let (chunk, later) = rest.split_at(step.chunk_bytes.min(rest.len()));
        if !current() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        tokio::time::timeout(STALLED, stream.write_all(chunk)).await.map_err(|_| stalled())??;
        rest = later;
        let pause = FileTrafficPacer::delay_for_sent_bytes(chunk.len(), &step);
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
    }
    tokio::time::timeout(STALLED, async {
        stream.flush().await?;
        let _ = stream.read(&mut [0]).await;
        Ok(())
    })
    .await
    .map_err(|_| stalled())?
}

/// Reads exactly `size` bytes. Memory grows with what really arrives.
pub async fn receive_image<S: AsyncRead + Unpin>(stream: &mut S, size: u32) -> io::Result<Vec<u8>> {
    if size > CLIPBOARD_IMAGE_MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = Vec::new();
    let mut stream = stream.take(u64::from(size));
    while data.len() < size as usize {
        let read = tokio::time::timeout(STALLED, stream.read_buf(&mut data));
        if read.await.map_err(|_| stalled())?? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(data)
}

enum Work {
    Upload(ClipboardImageOffer, oneshot::Sender<EncodedImage>),
    Download(EncodedImage, ImageGrant),
    /// The one connection that may upload this image has started.
    Claimed,
}

#[cfg(target_os = "linux")]
use crate::linux::clipboard::Selection;

struct Slot {
    #[cfg(target_os = "linux")]
    selection: Option<Selection>,
    client_id: String,
    update_id: String,
    generation: u64,
    work: Work,
    /// Dropped with the slot, which ends a running transfer.
    alive: watch::Sender<()>,
}

impl Slot {
    fn matches(&self, client_id: &str, update_id: &str, generation: u64) -> bool {
        generation != 0 && self.generation == generation
            && self.client_id == client_id && self.update_id == update_id
            && !matches!(&self.work, Work::Download(_, grant) if !grant.holds())
    }
}

/// The newest image on its way in either direction. Only one desktop session
/// runs at a time, and only its latest copy matters.
#[derive(Default)]
pub struct ImageTransfers {
    slot: Mutex<Option<Slot>>,
    // Independent of the write permit. The sole desktop session registers
    // its read permission under the same state lock as policy adoption.
    reading: Mutex<Option<(String, ImageGrant)>>,
    // Policy withdrawal must stop native access before the desktop
    // session gets around to reading its control command.
    #[cfg(target_os = "linux")]
    pub(crate) route: Mutex<Option<(String, std::sync::Arc<std::sync::atomic::AtomicBool>)>>,
    /// Whose image is about to be written, without a relay.
    writing: Mutex<Option<(String, ImageGrant)>>,
}

impl ImageTransfers {
    pub(crate) fn start_reader(&self, client_id: &str) -> ImageGrant {
        let grant = ImageGrant::default();
        let mut reading = self.reading.lock().unwrap();
        if let Some((_, mut old)) = reading.replace((client_id.into(), grant.clone())) {
            old.end();
        }
        grant
    }

    fn replace(&self, client_id: &str, update_id: &str, generation: u64, work: Work,
        #[cfg(target_os = "linux")] selection: Option<Selection>) -> bool {
        let mut slot = self.slot.lock().unwrap();
        // Withdrawal ends the grant before clearing this slot. A late
        // publication must neither resurrect it nor evict a newer download.
        if matches!(&work, Work::Download(_, grant) if !grant.holds()) {
            return false;
        }
        *slot = Some(Slot {
            #[cfg(target_os = "linux")]
            selection,
            client_id: client_id.into(),
            update_id: update_id.into(),
            generation,
            work,
            alive: watch::channel(()).0,
        });
        true
    }

    /// The receiver fails if the upload breaks off or is no longer wanted.
    pub fn expect_upload(
        &self,
        client_id: &str,
        generation: u64,
        offer: ClipboardImageOffer,
        #[cfg(target_os = "linux")] selection: Option<Selection>,
    ) -> oneshot::Receiver<EncodedImage> {
        let (done, image) = oneshot::channel();
        let update_id = offer.update_id.clone();
        self.replace(client_id, &update_id, generation, Work::Upload(offer, done),
            #[cfg(target_os = "linux")] selection);
        image
    }

    pub(crate) fn offer_download(&self, client_id: &str, generation: u64, update_id: &str,
        image: EncodedImage, grant: ImageGrant,
        #[cfg(target_os = "linux")] selection: Option<Selection>) -> bool {
        self.replace(client_id, update_id, generation, Work::Download(image, grant),
            #[cfg(target_os = "linux")] selection)
    }

    pub fn finish(&self, update_id: &str) {
        self.slot.lock().unwrap().take_if(|slot| slot.update_id == update_id);
    }

    pub(crate) fn can_offer(&self, client_id: &str, update_id: &str, generation: u64) -> bool {
        self.slot.lock().unwrap().as_ref().is_some_and(|slot| {
            slot.matches(client_id, update_id, generation) && matches!(slot.work, Work::Download(..))
        })
    }

    /// Permission to put an image that has arrived on the clipboard. Take it
    /// before checking the permission of the session.
    pub(crate) fn grant(&self, client_id: &str) -> ImageGrant {
        let grant = ImageGrant::default();
        *self.writing.lock().unwrap() = Some((client_id.into(), grant.clone()));
        grant
    }

    /// Permission ended for every client. Unlike `clear`, this also stops an
    /// image that has arrived but is not on the clipboard yet.
    pub fn withdraw(&self) {
        if let Some((_, mut grant)) = self.reading.lock().unwrap().take() {
            grant.end();
        }
        #[cfg(target_os = "linux")]
        if let Some((_, live)) = self.route.lock().unwrap().take() {
            live.store(false, std::sync::atomic::Ordering::Release);
        }
        if let Some((_, mut grant)) = self.writing.lock().unwrap().take() {
            grant.end();
        }
        self.clear();
    }

    /// The same for one client.
    pub fn clear_client(&self, client_id: &str) {
        if let Some((_, mut grant)) = self.reading.lock().unwrap().take_if(|(id, _)| id == client_id) {
            grant.end();
        }
        #[cfg(target_os = "linux")]
        if let Some((_, live)) = self.route.lock().unwrap().take_if(|(id, _)| id == client_id) {
            live.store(false, std::sync::atomic::Ordering::Release);
        }
        if let Some((_, mut grant)) = self.writing.lock().unwrap().take_if(|(id, _)| id == client_id) {
            grant.end();
        }
        self.slot.lock().unwrap().take_if(|slot| slot.client_id == client_id);
    }

    pub fn clear(&self) {
        *self.slot.lock().unwrap() = None;
    }

    fn claim(
        &self,
        client_id: &str,
        update_id: &str,
        generation: u64,
        direction: ClipboardImageDirection,
    ) -> Option<(Work, watch::Receiver<()>)> {
        let mut slot = self.slot.lock().unwrap();
        let slot = slot.as_mut().filter(|slot| slot.matches(client_id, update_id, generation))?;
        let work = match (&slot.work, direction) {
            (Work::Upload(..), ClipboardImageDirection::Upload) => {
                std::mem::replace(&mut slot.work, Work::Claimed)
            }
            (Work::Download(image, grant), ClipboardImageDirection::Download) => {
                Work::Download(image.clone(), grant.clone())
            }
            _ => return None,
        };
        Some((work, slot.alive.subscribe()))
    }

    #[cfg(test)]
    pub(crate) fn claim_download(
        &self,
        client: &str,
        id: &str,
        generation: u64,
    ) -> Option<(EncodedImage, watch::Receiver<()>)> {
        let (work, alive) = self.claim(client, id, generation, ClipboardImageDirection::Download)?;
        let Work::Download(image, _) = work else { unreachable!() };
        Some((image, alive))
    }

    #[cfg(test)]
    pub(crate) fn claim_upload(&self, client: &str, id: &str, generation: u64) -> Option<oneshot::Sender<EncodedImage>> {
        let (work, _) = self.claim(client, id, generation, ClipboardImageDirection::Upload)?;
        let Work::Upload(_, done) = work else { unreachable!() };
        Some(done)
    }
}

pub(crate) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    runtime: &HostRuntime,
    hello: Hello,
    update_id: String,
    direction: ClipboardImageDirection,
) {
    let generation = runtime.image_clipboard_generation(&hello).await;
    let claimed = hello
        .capabilities
        .clipboard_image
        .then(|| runtime.image_transfers.claim(&hello.client_id, &update_id, generation, direction))
        .flatten();
    let Some((work, mut alive)) = claimed else {
        let refusal = WireMessage::v1(MessageBody::Error(ErrorMessage {
            code: ErrorCode::Unsupported,
            message: "this clipboard image is not available".into(),
            fatal: true,
        }));
        let _ = write_message(stream, &refusal).await;
        return;
    };
    #[cfg(target_os = "linux")]
    let stream = &mut {
        let slots = runtime.image_transfers.slot.lock().unwrap();
        let Some(slot) = slots.as_ref().filter(|slot| alive.same_channel(&slot.alive.subscribe())) else {
            return;
        };
        if runtime.shares_through_portal() && slot.selection.is_none() {
            return;
        }
        crate::linux::image::Checked { stream, selection: slot.selection.clone(), alive: alive.clone() }
    };
    let registered = alive.clone();
    let transfer = async {
        let (host_id, host_name) = {
            let state = runtime.state.lock().await;
            (state.host_id.clone(), state.host_name.clone())
        };
        let welcome = WireMessage::v1(MessageBody::Welcome(Welcome {
            route_ticket: None,
            session_id: format!("image_{}", Uuid::new_v4()),
            host_id,
            host_name,
            capabilities: Capabilities {
                keyboard: false,
                mouse_absolute: false,
                mouse_relative: false,
                clipboard_text: false,
                clipboard_image: true,
                diagnostic_ids: hello.capabilities.diagnostic_ids,
                ..Default::default()
            },
            heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
            heartbeat_timeout_ms: runtime.heartbeat_timeout.as_millis() as u32,
            control_enabled: false,
            clipboard_enabled: false,
            selected_display: None,
            displays: Vec::new(),
            terminal: None,
            file_transfer: None,
            app_catalog: None,
            remote_app: None,
            physical_interfaces: None,
        }));
        write_message(stream, &welcome).await.map_err(io::Error::other)?;
        match work {
            Work::Upload(offer, done) => {
                let png = receive_image(stream, offer.size_bytes).await?;
                let image = EncodedImage::from_offer(&offer, png).map_err(io::Error::other)?;
                let _ = done.send(image);
                Ok(())
            }
            Work::Download(image, grant) => {
                send_while_current(stream, image.png(), &runtime.video_pressure, || {
                    grant.holds() && registered.has_changed().is_ok()
                }).await
            }
            Work::Claimed => unreachable!("never handed out"),
        }
    };
    tokio::select! {
        biased;
        _ = alive.changed() => tracing::debug!("clipboard image transfer is no longer wanted"),
        result = transfer => if let Err(error) = result {
            tracing::info!(%error, "clipboard image transfer failed");
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard_image::ClipboardImage;
    use ClipboardImageDirection::{Download, Upload};

    fn image() -> EncodedImage {
        EncodedImage::encode(&ClipboardImage::new(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 255]).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn only_the_registered_client_can_claim_the_current_image() {
        let transfers = ImageTransfers::default();
        let offer = image().offer("up".into(), "mac".into(), None);
        let mut wanted = transfers.expect_upload("mac", 7, offer.clone(), #[cfg(target_os = "linux")] None);
        for (client, id, generation, direction) in [
            ("other", "up", 7, Upload),
            ("mac", "guess", 7, Upload),
            ("mac", "up", 8, Upload),
            ("mac", "up", 0, Upload),
            ("mac", "up", 7, Download),
        ] {
            assert!(transfers.claim(client, id, generation, direction).is_none());
        }
        let (_work, mut alive) = transfers.claim("mac", "up", 7, Upload).unwrap();
        assert!(transfers.claim("mac", "up", 7, Upload).is_none(), "used once");
        assert!(wanted.try_recv().is_err());
        let grant = transfers.grant("mac");
        // Another client's revocation changes nothing.
        transfers.clear_client("other");
        assert!(grant.holds());
        transfers.finish("older");
        assert!(alive.has_changed().is_ok());
        let read = transfers.start_reader("mac");
        assert!(transfers.offer_download("mac", 7, "down", image(), read, #[cfg(target_os = "linux")] None));
        assert!(alive.changed().await.is_err(), "a newer copy ends the transfer");
        let (_work, alive) = transfers.claim("mac", "down", 7, Download).unwrap();
        transfers.clear_client("mac");
        assert!(alive.has_changed().is_err() && !grant.holds());
        let grant = transfers.grant("mac");
        assert!(grant.holds());
        transfers.withdraw();
        assert!(!grant.holds());
        assert!(transfers.claim("mac", "down", 7, Download).is_none());
    }

    #[tokio::test]
    async fn a_revoked_reader_can_neither_claim_nor_replace_a_download() {
        let transfers = ImageTransfers::default();
        let old = transfers.start_reader("peer");
        let publish = |id, grant| transfers.offer_download(
            "peer", 7, id, image(), grant, #[cfg(target_os = "linux")] None,
        );
        assert!(publish("old", old.clone()));
        // Pause withdrawal between revoking the grant and clearing the slot.
        old.clone().end();
        assert!(transfers.slot.lock().unwrap().is_some());
        assert!(!transfers.can_offer("peer", "old", 7));
        assert!(transfers.claim("peer", "old", 7, Download).is_none());
        transfers.clear_client("peer");
        assert!(publish("new", transfers.start_reader("peer")));
        assert!(!publish("late", old));
        assert!(transfers.claim("peer", "new", 7, Download).is_some());
    }

    #[tokio::test]
    async fn a_short_or_oversized_stream_is_refused() {
        assert!(receive_image(&mut &[1u8, 2][..], 3).await.is_err());
        assert!(receive_image(&mut &[1u8][..], CLIPBOARD_IMAGE_MAX_BYTES + 1).await.is_err());
        // Bytes after the announced length are left alone.
        assert_eq!(receive_image(&mut &[1u8, 2, 3][..], 2).await.unwrap(), [1, 2]);
    }

    #[tokio::test]
    async fn the_sender_waits_until_everything_was_read() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let data: Vec<u8> = (0..300_000).map(|i| i as u8).collect();
        let expected = data.clone();
        let sender = tokio::spawn(async move { send_image(&mut a, &data, &Default::default()).await });
        let got = receive_image(&mut b, expected.len() as u32).await.unwrap();
        assert!(got == expected);
        assert!(!sender.is_finished());
        drop(b);
        sender.await.unwrap().unwrap();
    }
}
