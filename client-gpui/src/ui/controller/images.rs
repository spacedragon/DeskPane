//! What the user copies goes to the Host, and images that the Host copied come
//! here. At most one image travels in each direction, always the newest.
//!
//! This does not need the window or the rest of the controller, so that tests
//! can run it against a real Host session.
use super::clipboard_access::GuardedClipboard;
use deskpane_host::file_transfer::VideoQueuePressure;
use deskpane_protocol::{ClipboardImageAck, ClipboardImageOffer, ClipboardImageStage};

use crate::bridge::PendingImage;
use crate::model::{
    clipboard::{ClipboardLease, ClipboardSyncController, ImageSharing, LocalClipboard, News, TextTooLarge},
    clipboard_owner::Held,
    paste::Undelivered,
};
use crate::transport::client::ImageArrival;
use crate::transport::{
    HostSessionClient, ImageAccess, ImageGrant, ImageJob, ImageProblem, ReadyImage, TextGrant,
};

#[derive(Default)]
pub(super) struct SessionImages {
    outgoing: Option<Outgoing>,
    incoming: Option<Incoming>,
}

struct Outgoing {
    update_id: String,
    grant: ImageGrant,
    job: ImageJob,
}

/// An image of the Host on its way. It goes on the clipboard only if nothing
/// else was copied and no permission ended since it was offered.
struct Incoming {
    offer: ClipboardImageOffer,
    grant: ImageGrant,
    generation: u64,
    expected: i64,
    _job: ImageJob,
}

/// The parts of the session that clipboard sync works with.
pub(super) struct Session<'a> {
    pub client: &'a HostSessionClient,
    pub clip: &'a mut ClipboardSyncController,
    pub lease: &'a ClipboardLease,
    pub local: &'a mut dyn LocalClipboard,
    pub text_grant: Option<&'a TextGrant>,
    pub pressure: &'a VideoQueuePressure,
}

/// What became of a copy that the user made here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sent {
    /// There is none, or it is an image that has yet to be converted.
    Nothing,
    Text,
    TextTooLarge,
}

impl SessionImages {
    /// Call after every change of access to the clipboard.
    pub fn sync(&mut self, s: &mut Session) {
        let access = if s.lease.permitted() { s.client.image_access() } else { ImageAccess::No };
        s.clip.images = match access {
            ImageAccess::No => ImageSharing::No,
            ImageAccess::Unconfirmed => ImageSharing::Unknown,
            ImageAccess::Granted(_) => ImageSharing::Yes,
        };
        self.incoming.take_if(|image| !image.grant.is_live() || !s.lease.holds(image.generation));
        if let Some(image) = self.outgoing.take_if(|image| !s.lease.permitted() || !image.grant.is_live()) {
            s.clip.image_failed(&image.update_id, Undelivered::Failed);
        }
    }

    pub fn send_copy(&mut self, s: &mut Session, _held: &Held) -> Sent {
        let mut local = GuardedClipboard { local: &mut *s.local, client: s.client, grant: s.text_grant };
        let news = s.clip.poll(&mut local);
        self.send(s, news)
    }

    pub fn send(&mut self, s: &mut Session, news: Option<News>) -> Sent {
        let Some(news) = news else { return Sent::Nothing };
        // Whatever the Host copied before must not replace it.
        self.incoming = None;
        match news {
            News::Text(Err(TextTooLarge)) => Sent::TextTooLarge,
            News::Text(Ok(msg)) => {
                self.outgoing = None;
                if s.text_grant.is_some_and(|grant| s.client.send_clipboard_text(grant, msg)) {
                    return Sent::Text;
                }
                s.clip.withdrawn();
                Sent::Nothing
            }
            News::Image { update_id, read } => {
                self.outgoing = Self::share(s, &update_id, read);
                if self.outgoing.is_none() {
                    s.clip.image_failed(&update_id, Undelivered::Failed);
                }
                Sent::Nothing
            }
        }
    }

    fn share(s: &Session, update_id: &str, read: PendingImage) -> Option<Outgoing> {
        let ImageAccess::Granted(grant) = s.client.image_access() else { return None };
        #[cfg(windows)]
        if !s.local.accepts_image_grant(&grant) {
            return None;
        }
        let (source, pressure) = (s.clip.local_device_id.clone(), s.pressure.clone());
        let job = s.client.share_image(&grant, update_id.into(), source, read, pressure)?;
        Some(Outgoing { update_id: update_id.into(), grant, job })
    }

    /// An image of ours has yet to reach the Host's clipboard.
    pub fn is_sending(&self, s: &Session) -> bool {
        self.outgoing.is_some() && s.clip.unconfirmed()
    }

    /// The Host sent something it copied. Whichever arrives later wins, as for
    /// text. If our offer has yet to leave, the Host's copy is the later one,
    /// and our image never leaves. After that our image replaces it, because
    /// the Host answers an offer before it sends anything it copies later.
    /// An echo or a repetition (not `news`) ends nothing. Returns whether the
    /// Host's copy stands.
    pub fn give_way(&mut self, s: &mut Session, news: bool) -> bool {
        if news && let Some(Outgoing { update_id, grant, job }) = self.outgoing.take() {
            if let Some(job) = s.client.withdraw_image(&update_id, job) {
                self.outgoing = Some(Outgoing { update_id, grant, job });
            } else {
                s.clip.image_superseded(&update_id);
            }
        }
        !self.is_sending(s)
    }

    /// Text of the Host is on the clipboard, which is newer than its image.
    pub fn host_text_written(&mut self) {
        self.incoming = None;
    }

    pub fn offered(
        &mut self, s: &mut Session, held: &Held, arrival: ImageArrival, offer: ClipboardImageOffer,
    ) -> Sent {
        self.incoming = None;
        #[cfg(windows)]
        let ImageArrival { grant, selection } = arrival;
        #[cfg(not(windows))]
        let grant = arrival;
        if !s.lease.permitted() || !grant.is_live() {
            return Sent::Nothing;
        }
        let news = s.clip.is_image_news(&offer);
        self.give_way(s, news);
        // The user may have copied something since the last look.
        #[cfg(windows)]
        let start = selection.and_then(|(epoch, count)| {
            // hold() can already have consumed the first reliable sequence.
            // It must never turn an unknown arrival into a known one.
            ((s.client.image_selection)() == Some((epoch, count)) && s.local.download_count() == Some(count))
                .then_some(count)
        });
        let sent = self.send_copy(s, held);
        #[cfg(windows)]
        let expected = s.clip.host_image_download_count(offer.host_seq, start, s.local)
            .filter(|_| s.local.accepts_image_grant(&grant));
        #[cfg(not(windows))]
        let expected = s.clip.wants_host_image(offer.host_seq).then(|| s.local.change_count());
        let Some(expected) = expected else {
            refuse(s, &grant, &offer, "superseded");
            return sent;
        };
        s.clip.host_has_image(&offer.sha256);
        let generation = s.lease.generation();
        self.incoming = s
            .client
            .fetch_image(&grant, offer.clone())
            .map(|job| Incoming { offer, grant, generation, expected, _job: job });
        sent
    }

    /// Returns also whether the image is on the clipboard. Call `sync` before.
    pub fn ready(
        &mut self, s: &mut Session, held: &Held, session: u64, update_id: &str, image: &ReadyImage,
    ) -> (Sent, bool) {
        let Some(incoming) = self.incoming.take_if(|image| image.offer.update_id == update_id) else {
            return (Sent::Nothing, false);
        };
        #[cfg(windows)]
        let generation = incoming.generation;
        let Incoming { offer, grant, expected, .. } = incoming;
        let sent = self.send_copy(s, held);
        if !s.clip.wants_host_image(offer.host_seq) {
            refuse(s, &grant, &offer, "superseded");
            return (sent, false);
        }
        let written = image.take().and_then(|image| {
            let local = &mut *s.local;
            #[cfg(windows)]
            if !s.lease.holds(generation) || !local.accepts_image_grant(&grant) {
                return None;
            }
            s.client.write_clipboard_image(session, &grant, || local.write_image(image, expected))
        });
        let Some(count) = written else {
            refuse(s, &grant, &offer, "write_failed");
            return (sent, false);
        };
        s.clip.host_image_written(offer.host_seq.unwrap_or(0), count);
        s.client.answer_image(&grant, &offer, ClipboardImageStage::Applied, None);
        (sent, true)
    }

    pub fn answered(&mut self, s: &mut Session, ack: &ClipboardImageAck) {
        s.clip.handle_host_image_ack(ack);
        self.outgoing.take_if(|image| image.update_id == ack.update_id);
    }

    /// Returns whether an image of ours is too large.
    pub fn failed(&mut self, s: &mut Session, update_id: &str, problem: ImageProblem) -> bool {
        if let Some(incoming) = self.incoming.take_if(|image| image.offer.update_id == update_id) {
            refuse(s, &incoming.grant, &incoming.offer, "transfer_failed");
            return false;
        }
        if self.outgoing.take_if(|image| image.update_id == update_id).is_none() {
            return false;
        }
        let too_large = problem == ImageProblem::TooLarge;
        s.clip.image_failed(update_id, if too_large { Undelivered::ImageTooLarge } else { Undelivered::Failed });
        too_large
    }
}

fn refuse(s: &Session, grant: &ImageGrant, offer: &ClipboardImageOffer, reason: &str) {
    s.client.answer_image(grant, offer, ClipboardImageStage::Rejected, Some(reason));
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests;
