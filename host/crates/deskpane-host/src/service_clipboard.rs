//! Clipboard relay between an authenticated control session and the user's
//! desktop. No clipboard APIs or windows are needed in the SYSTEM process.
use crate::clipboard_image::EncodedImage;
use deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES;
use std::{sync::Mutex, time::Duration};
use tokio::sync::{broadcast, oneshot};

pub struct Write {
    pub text: String,
    pub result: oneshot::Sender<bool>,
}

/// Something the user copied on the Host. One channel carries both kinds, so
/// that the session sees them in the order in which they were copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCopy {
    Text(String),
    Image(EncodedImage),
}

/// An image for the user's clipboard. Convert it on a worker, for example with
/// `ImageWriter`, so that text can still overtake it. The session no longer
/// wants the image once `result` is closed.
pub struct ImageWrite {
    pub image: EncodedImage,
    pub result: oneshot::Sender<bool>,
}

/// Converting an 8K image and passing it to the helper takes a while.
const IMAGE_WRITE_LIMIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct State {
    allowed: bool,
    requested: bool,
    generation: u64,
    pending: Option<Write>,
    images: bool,
    pending_image: Option<ImageWrite>,
}

pub struct ServiceClipboard {
    state: Mutex<State>,
    ordinary: fn() -> bool,
    changes: broadcast::Sender<(u64, LocalCopy)>,
}

impl ServiceClipboard {
    pub fn new(allowed: bool, ordinary: fn() -> bool) -> Self {
        Self {
            state: Mutex::new(State {
                allowed,
                ..Default::default()
            }),
            ordinary,
            changes: broadcast::channel(8).0,
        }
    }

    fn change(&self, update: impl FnOnce(&mut State)) {
        let mut state = self.state.lock().unwrap();
        update(&mut state);
        state.generation = state.generation.wrapping_add(1).max(1);
        state.pending = None;
        state.pending_image = None;
    }

    pub fn allow(&self, allowed: bool) {
        self.change(|s| s.allowed = allowed);
    }
    pub fn requested(&self, requested: bool) {
        self.change(|s| s.requested = requested);
    }
    pub fn allowed(&self) -> bool {
        self.state.lock().unwrap().allowed
    }

    /// Zero means the user process must not access the clipboard. Every
    /// subscription starts with a fresh baseline, never a clipboard dump.
    pub fn generation(&self) -> u64 {
        let s = self.state.lock().unwrap();
        if s.allowed && s.requested && (self.ordinary)() {
            s.generation
        } else {
            0
        }
    }

    pub async fn write(&self, text: &str) -> Result<(), String> {
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES || text.contains('\0') {
            return Err("invalid clipboard text".into());
        }
        let (result, ack) = oneshot::channel();
        {
            let mut state = self.state.lock().unwrap();
            if !state.allowed || !state.requested || !(self.ordinary)() {
                return Err("clipboard unavailable on this desktop".into());
            }
            // Newer content always wins.
            state.pending_image = None;
            state.pending = Some(Write {
                text: text.into(),
                result,
            });
        }
        if matches!(
            tokio::time::timeout(Duration::from_millis(650), ack).await,
            Ok(Ok(true))
        ) {
            Ok(())
        } else {
            Err("clipboard helper unavailable".into())
        }
    }

    pub fn take_write(&self) -> Option<Write> {
        let mut state = self.state.lock().unwrap();
        let next = state.pending.take()?;
        (state.allowed && state.requested && !next.result.is_closed() && (self.ordinary)())
            .then_some(next)
    }

    pub fn publish(&self, generation: u64, text: String) {
        if generation != 0
            && text.len() <= MAX_CLIPBOARD_TEXT_BYTES
            && !text.contains('\0')
            && generation == self.generation()
        {
            let _ = self.changes.send((generation, LocalCopy::Text(text)));
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(u64, LocalCopy)> {
        self.changes.subscribe()
    }

    /// Set by the session while its client may receive images.
    pub fn want_images(&self, wanted: bool) {
        let mut state = self.state.lock().unwrap();
        state.images = wanted;
        if !wanted {
            state.pending_image = None;
        }
    }

    /// Zero means that nobody wants images, so the user process must not even
    /// read them. Otherwise the same as `generation`.
    pub fn image_generation(&self) -> u64 {
        let wanted = self.state.lock().unwrap().images;
        if wanted { self.generation() } else { 0 }
    }

    /// Resolves once the image is on the user's clipboard. Dropping the
    /// future withdraws the image.
    pub async fn write_image(&self, image: EncodedImage) -> Result<(), String> {
        if self.image_generation() == 0 {
            return Err("clipboard unavailable on this desktop".into());
        }
        let (result, applied) = oneshot::channel();
        self.state.lock().unwrap().pending_image = Some(ImageWrite { image, result });
        match tokio::time::timeout(IMAGE_WRITE_LIMIT, applied).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err("the user process could not write the image".into()),
            Ok(Err(_)) => Err("superseded".into()),
            Err(_) => Err("clipboard helper unavailable".into()),
        }
    }

    /// Withdraws an image that the user process has not taken yet.
    pub fn cancel_image(&self) {
        self.state.lock().unwrap().pending_image = None;
    }

    pub fn take_image_write(&self) -> Option<ImageWrite> {
        let next = self.state.lock().unwrap().pending_image.take()?;
        (self.image_generation() != 0 && !next.result.is_closed()).then_some(next)
    }

    /// `generation` is the `image_generation` from before the image was read.
    pub fn publish_image(&self, generation: u64, image: EncodedImage) {
        if generation != 0 && generation == self.image_generation() {
            let _ = self.changes.send((generation, LocalCopy::Image(image)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    #[tokio::test]
    async fn rejects_secure_desktop_stale_sessions_and_local_opt_out() {
        static DEFAULT: AtomicBool = AtomicBool::new(true);
        let relay = Arc::new(ServiceClipboard::new(true, || {
            DEFAULT.load(Ordering::SeqCst)
        }));
        let mut rx = relay.subscribe();
        assert_eq!(relay.generation(), 0);
        relay.requested(true);
        let id = relay.generation();
        assert_ne!(id, 0);
        relay.publish(id, "本地".into());
        assert_eq!(rx.recv().await.unwrap(), (id, LocalCopy::Text("本地".into())));
        let copy = relay.clone();
        let task = tokio::spawn(async move { copy.write("remote").await });
        tokio::task::yield_now().await;
        let write = relay.take_write().unwrap();
        assert_eq!(write.text, "remote");
        write.result.send(true).unwrap();
        assert!(task.await.unwrap().is_ok());
        DEFAULT.store(false, Ordering::SeqCst);
        assert_eq!(relay.generation(), 0);
        relay.publish(id, "private".into());
        assert!(relay.write("private").await.is_err());
        DEFAULT.store(true, Ordering::SeqCst);
        relay.requested(false);
        relay.requested(true);
        relay.publish(id, "stale".into());
        relay.publish(relay.generation(), "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1));
        relay.allow(false);
        assert!(relay.write("disabled").await.is_err());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn images_need_a_client_that_wants_them_and_give_way_to_text() {
        use crate::clipboard_image::ClipboardImage;
        let image = ClipboardImage::new(1, 1, vec![1, 2, 3, 255]).unwrap();
        let image = EncodedImage::encode(&image).unwrap();
        let relay = Arc::new(ServiceClipboard::new(true, || true));
        let mut rx = relay.subscribe();
        relay.requested(true);
        assert_eq!(relay.image_generation(), 0);
        relay.publish_image(relay.generation(), image.clone());
        assert!(relay.write_image(image.clone()).await.is_err());
        assert!(rx.try_recv().is_err());

        relay.want_images(true);
        let id = relay.image_generation();
        relay.publish_image(id, image.clone());
        assert_eq!(rx.try_recv().unwrap(), (id, LocalCopy::Image(image.clone())));

        let start = |relay: &Arc<ServiceClipboard>| {
            let (relay, image) = (relay.clone(), image.clone());
            tokio::spawn(async move { relay.write_image(image).await })
        };
        let task = start(&relay);
        tokio::task::yield_now().await;
        relay.take_image_write().unwrap().result.send(true).unwrap();
        assert!(task.await.unwrap().is_ok());

        // Text that arrives first is written instead of the waiting image.
        let task = start(&relay);
        tokio::task::yield_now().await;
        let text = relay.clone();
        let text = tokio::spawn(async move { text.write("newer").await });
        assert!(task.await.unwrap().is_err());
        assert!(relay.take_image_write().is_none());
        relay.take_write().unwrap().result.send(true).unwrap();
        assert!(text.await.unwrap().is_ok());

        // Withdrawn permission voids what is waiting and what was read.
        let task = start(&relay);
        tokio::task::yield_now().await;
        relay.allow(false);
        relay.allow(true);
        assert!(task.await.unwrap().is_err());
        relay.publish_image(id, image.clone());
        relay.want_images(false);
        relay.publish_image(relay.generation(), image.clone());
        assert!(rx.try_recv().is_err());
    }
}
