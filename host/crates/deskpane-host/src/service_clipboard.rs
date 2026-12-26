//! Clipboard relay between an authenticated control session and the user's
//! desktop. No clipboard APIs or windows are needed in the SYSTEM process.
use crate::{clipboard::WriteFailure, clipboard_image::EncodedImage, desktop::DesktopBackend};
use deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES;
#[cfg(windows)]
use crate::desktop::windows::selection::{BusyCursor, Order, Selection};
#[cfg(not(windows))]
type BusyCursor = ();
use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};

#[cfg(any(windows, test))]
mod text_pipe;

pub struct Write {
    pub text: String,
    pub result: oneshot::Sender<bool>,
}

// The writer and the expiring request compete for the same claim. A
// separate is_closed check cannot exclude a timeout just before dispatch.
#[derive(Clone, Default)]
struct WriteClaim(Arc<AtomicBool>);

impl WriteClaim {
    fn try_claim(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }

    // Only the sole writer may release, and only before any possible effect.
    fn release(&self) {
        self.0.store(false, Ordering::Release);
    }
}

struct PendingWrite {
    write: Write,
    claim: WriteClaim,
}

/// Something the user copied on the Host. One channel carries both kinds, so
/// that the session sees them in the order in which they were copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCopy {
    Text(String),
    Image(EncodedImage),
    /// Something newer that does not go to the client from here, such as
    /// files. It only ends an older image that is still on its way.
    Unshared,
}

/// An image for the user's clipboard. Convert it on a worker, for example with
/// `ImageWriter`, so that text can still overtake it. The session no longer
/// wants the image once `result` is closed.
pub struct ImageWrite {
    pub image: EncodedImage,
    pub result: oneshot::Sender<bool>,
    pub grant: ImageGrant,
    overtaken: Overtaken,
}

impl ImageWrite {
    /// Neither withdrawn by the session nor older than a copy of the user.
    fn wanted(&self) -> bool {
        !self.result.is_closed() && !self.overtaken.0.load(Ordering::SeqCst)
    }

    /// The user copied something newer, so this image was not written.
    #[cfg(windows)]
    pub(crate) fn overtake(&self) {
        self.overtaken.0.store(true, Ordering::SeqCst);
    }
}

/// Set once the user has copied something newer than this image.
#[derive(Clone, Default)]
struct Overtaken(Arc<AtomicBool>);

/// Why an image was not written if the user copied something newer.
pub(crate) const SUPERSEDED: &str = "superseded";

/// The permission an image arrived under. Unlike the generation, it can be
/// asked from the worker that converts the image.
#[derive(Clone, Default)]
pub struct ImageGrant(Arc<AtomicU8>);

impl ImageGrant {
    const ACTIVE: u8 = 0;
    const ENDED: u8 = 1;
    #[cfg(windows)]
    const DESKTOP_LOST: u8 = 2;

    /// Ask right before replacing the clipboard.
    pub fn holds(&self) -> bool {
        self.0.load(Ordering::SeqCst) == Self::ACTIVE
    }

    pub(crate) fn end(&mut self) {
        // Keep the reason on outstanding clones even if the source is
        // subsequently removed or replaced. Neither state can become live.
        std::mem::take(self).0.fetch_max(Self::ENDED, Ordering::SeqCst);
    }

    #[cfg(windows)]
    fn lose_desktop(&self) {
        let _ = self.0.compare_exchange(Self::ACTIVE, Self::DESKTOP_LOST, Ordering::SeqCst, Ordering::SeqCst);
    }

    #[cfg(windows)]
    pub(crate) fn lost_desktop(&self) -> bool {
        self.0.load(Ordering::SeqCst) == Self::DESKTOP_LOST
    }
}

/// Converting an 8K image and passing it to the helper takes a while.
const IMAGE_WRITE_LIMIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct State {
    allowed: bool,
    requested: bool,
    generation: u64,
    pending: Option<PendingWrite>,
    images: bool,
    // Text can remain enabled through many image-only control cycles.
    image_epoch: u64,
    reader: Option<(String, ImageGrant)>,
    pending_image: Option<ImageWrite>,
    /// Of the last image, which the user's process may have taken by now.
    last_image: Overtaken,
    /// How often the user's process passed on a copy.
    copies: u64,
    image_grant: ImageGrant,
    foreground_changes: Option<broadcast::Receiver<String>>,
    #[cfg(windows)]
    foreground_busy: Option<BusyCursor>,
    // Protected by the state lock. An ordinary-desktop probe can fail in
    // another branch or on a worker between two successful refreshes.
    #[cfg(windows)]
    foreground_text_lost: std::cell::Cell<bool>,
    foreground_images: Option<broadcast::Receiver<()>>,
    #[cfg(windows)]
    foreground_image_baseline: Option<Selection>,
}

pub struct ServiceClipboard {
    state: Mutex<State>,
    ordinary: fn() -> bool,
    changes: broadcast::Sender<(u64, LocalCopy)>,
    foreground: Option<Arc<dyn DesktopBackend>>,
    #[cfg(windows)]
    pub(crate) text_invalidated: tokio::sync::Notify,
    // Runs right before and right after `renew_text`, with true for after,
    // where otherwise only another thread could publish.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) test_renewing: Option<Box<dyn Fn(&Self, bool) + Send + Sync>>,
    #[cfg(all(windows, test))]
    pub(crate) test_image_sequence: Option<Box<dyn Fn() -> u32 + Send + Sync>>,
    #[cfg(all(windows, test))]
    pub(crate) test_busy: Option<Box<dyn Fn() -> Option<BusyCursor> + Send + Sync>>,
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
            foreground: None,
            #[cfg(windows)]
            text_invalidated: Default::default(),
            #[cfg(test)]
            test_renewing: None,
            #[cfg(all(windows, test))]
            test_image_sequence: None,
            #[cfg(all(windows, test))]
            test_busy: None,
        }
    }

    pub(crate) fn with_foreground(mut self, desktop: Arc<dyn DesktopBackend>) -> Self {
        self.foreground = Some(desktop);
        self
    }

    fn change(&self, update: impl FnOnce(&mut State)) {
        let mut state = self.state.lock().unwrap();
        update(&mut state);
        state.generation = state.generation.wrapping_add(1).max(1);
        state.pending = None;
        state.pending_image = None;
        state.image_grant.end();
        // A policy reopen can produce a copy before the session receives
        // the policy notice. Start a new source, retaining its device.
        if let Some((_, reader)) = &mut state.reader {
            reader.end();
        }
        self.capture_text(&mut state);
        self.capture_images(&mut state);
    }

    /// Text is confirmed while the source is already open for images or files.
    /// Those did not need the confirmation, so whatever text was read for them
    /// must not count. The new generation makes the user's process start over.
    /// Images keep their epoch, grant and waiting write. File offers share the
    /// generation, but the declaration that confirms text restarts them anyway.
    pub(crate) fn renew_text(&self) {
        #[cfg(test)]
        if let Some(publish) = &self.test_renewing {
            publish(self, false);
        }
        let mut state = self.state.lock().unwrap();
        state.generation = state.generation.wrapping_add(1).max(1);
        state.pending = None;
        self.capture_text(&mut state);
        drop(state);
        #[cfg(test)]
        if let Some(publish) = &self.test_renewing {
            publish(self, true);
        }
    }

    fn capture_text(&self, state: &mut State) {
        // Capture the exact queue boundary at grant time. The forwarding
        // task may next run after both private and newly shared copies.
        if let Some(desktop) = &self.foreground {
            // A real regrant has its own captured cursors and boundary.
            #[cfg(windows)]
            state.foreground_text_lost.set(false);
            state.foreground_changes = (self.active_generation(state) != 0)
                .then(|| desktop.subscribe_clipboard_changes());
            #[cfg(windows)]
            {
                state.foreground_busy = state.foreground_changes.as_ref().and_then(|text| {
                    #[cfg(test)]
                    if let Some(capture) = &self.test_busy {
                        return capture();
                    }
                    BusyCursor::capture(text)
                });
            }
        }
    }

    /// A copy made before images were wanted must not count later.
    fn capture_images(&self, state: &mut State) {
        if state.images && state.allowed && state.requested {
            // The first image subscription can share the initial text
            // number. Never reuse it after an image-only pause.
            state.image_epoch = state.image_epoch.saturating_add(1).max(state.generation);
        }
        let wanted = self.active_images(state) != 0;
        state.foreground_images = self.foreground.as_ref()
            .filter(|_| wanted)
            .and_then(|desktop| desktop.subscribe_clipboard_image_changes());
        #[cfg(windows)]
        {
            // Subscribe before sampling under the grant lock. Images can
            // reopen without text and before the relay next runs.
            state.foreground_image_baseline = state.foreground_images.as_ref().and_then(|images| {
                #[cfg(test)]
                if let Some(sequence) = &self.test_image_sequence {
                    return Selection::boundary(sequence);
                }
                Order::image_baseline(images)
            });
        }
    }

    #[cfg(windows)]
    pub(crate) fn fresh_foreground_image(&self, grant: u64, stamp: Selection) -> bool {
        let state = self.state.lock().unwrap();
        // Never infer a missing boundary from the first arriving hint.
        grant != 0 && state.foreground_image_baseline.is_some_and(|baseline| stamp != baseline)
            && grant == self.active_images(&state)
    }

    pub fn allow(&self, allowed: bool) {
        self.change(|s| s.allowed = allowed);
    }
    pub fn requested(&self, requested: bool) {
        self.change(|s| s.requested = requested);
    }
    /// Whether this desktop could honor the saved preference. Welcome
    /// precedes the client's control declaration and must not start a reader.
    pub(crate) fn available(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.allowed && self.ordinary_desktop(&state)
    }

    pub fn allowed(&self) -> bool {
        self.state.lock().unwrap().allowed
    }

    /// Zero means the user process must not access the clipboard. Every
    /// subscription starts with a fresh baseline, never a clipboard dump.
    pub fn generation(&self) -> u64 {
        self.active_generation(&self.state.lock().unwrap())
    }

    // One real observation under the state lock covers both channels.
    // A new image reader can bind before text consumes its wakeup.
    fn ordinary_desktop(&self, _state: &State) -> bool {
        let ordinary = (self.ordinary)();
        #[cfg(windows)]
        if !ordinary {
            if self.foreground.is_some() && !_state.foreground_text_lost.replace(true) {
                self.text_invalidated.notify_one();
            }
            // Also in the service. The helper reads and writes under the
            // epoch, which must not come back with the desktop.
            if _state.images {
                if let Some((_, reader)) = &_state.reader {
                    reader.lose_desktop();
                }
                _state.image_grant.lose_desktop();
            }
        }
        ordinary
    }

    // A remembered loss blocks old text work without probing the desktop
    // or revoking an image reader that has since rebound.
    #[cfg(windows)]
    pub(crate) fn text_generation(&self) -> u64 {
        let state = self.state.lock().unwrap();
        if state.foreground_text_lost.get() {
            return 0;
        }
        self.active_generation(&state)
    }

    fn active_generation(&self, s: &State) -> u64 {
        if s.allowed && s.requested && self.ordinary_desktop(s) {
            s.generation
        } else {
            0
        }
    }

    pub(crate) fn refresh_foreground(
        &self,
        generation: &mut u64,
        changes: &mut broadcast::Receiver<String>,
    ) -> Option<BusyCursor> {
        let mut state = self.state.lock().unwrap();
        let current = self.active_generation(&state);
        #[cfg(windows)]
        let current = if state.foreground_text_lost.get() {
            // Pass through zero even if the desktop already came back.
            // Only rearm after the loop has dropped its pending receiver.
            if *generation != 0 || current == 0 {
                0
            } else {
                state.foreground_text_lost.set(false);
                state.foreground_changes = None;
                state.foreground_busy = None;
                current
            }
        } else { current };
        if current == 0 {
            state.foreground_changes = None;
            #[cfg(windows)]
            { state.foreground_busy = None; }
        }
        if *generation != current {
            *generation = current;
            *changes = state.foreground_changes.take()
                .unwrap_or_else(|| changes.resubscribe());
            #[cfg(windows)]
            return state.foreground_busy.take();
        }
        None
    }

    /// Like `refresh_foreground`. The result labels what `changes` reports.
    pub(crate) fn refresh_foreground_images(&self, changes: &mut Option<broadcast::Receiver<()>>) -> u64 {
        let mut state = self.state.lock().unwrap();
        if let Some(fresh) = state.foreground_images.take() {
            *changes = Some(fresh);
        }
        let current = self.active_images(&state);
        #[cfg(windows)]
        if current == 0 {
            // Desktop access can lapse without changing the image epoch.
            state.foreground_image_baseline = None;
        }
        current
    }

    pub async fn write(&self, text: &str) -> Result<(), String> {
        self.write_at(self.generation(), text).await.map_err(WriteFailure::reason)
    }

    pub(crate) async fn write_at(&self, generation: u64, text: &str) -> Result<(), WriteFailure> {
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES || text.contains('\0') {
            return Err(WriteFailure::NotWritten("invalid clipboard text".into()));
        }
        let (result, ack) = oneshot::channel();
        let claim = WriteClaim::default();
        {
            let mut state = self.state.lock().unwrap();
            if generation != state.generation || !state.allowed || !state.requested || !self.ordinary_desktop(&state) {
                return Err(WriteFailure::NotWritten("clipboard unavailable on this desktop".into()));
            }
            // Newer content always wins.
            state.pending_image = None;
            state.pending = Some(PendingWrite {
                write: Write { text: text.into(), result },
                claim: claim.clone(),
            });
        }
        let unavailable = "clipboard helper unavailable";
        // Drop the receiver before competing for the claim. Even if a pipe
        // poll then releases it, the next poll must see a closed receiver.
        let outcome = tokio::time::timeout(Duration::from_millis(650), ack).await;
        match outcome {
            Ok(Ok(true)) => Ok(()),
            // Claiming here also prevents a helper or a parked foreground
            // closure from starting this write after we report failure.
            _ if claim.try_claim() => Err(WriteFailure::NotWritten(unavailable.into())),
            // A handoff or synchronous write may outlive the timeout.
            _ => Err(WriteFailure::Uncertain(unavailable.into())),
        }
    }

    pub fn take_write(&self) -> Option<Write> {
        let (_, pending) = self.take_write_with_generation()?;
        pending.claim.try_claim().then_some(pending.write)
    }

    fn take_write_with_generation(&self) -> Option<(u64, PendingWrite)> {
        let mut state = self.state.lock().unwrap();
        let next = state.pending.take()?;
        (state.allowed && state.requested && !next.write.result.is_closed() && self.ordinary_desktop(&state))
            .then_some((state.generation, next))
    }

    /// Taking the text and its grant is one operation. The foreground relay
    /// may then have to wait for an image without holding the state lock.
    pub(crate) fn take_foreground_write(&self) -> Option<impl FnOnce(&dyn DesktopBackend) + '_> {
        let (generation, PendingWrite { write, claim }) = self.take_write_with_generation()?;
        Some(move |desktop: &dyn DesktopBackend| {
            // Serialize only the synchronous write with changes of grant.
            let state = self.state.lock().unwrap();
            let applied = generation != 0
                && generation == self.active_generation(&state)
                && !write.result.is_closed()
                && claim.try_claim()
                && {
                    let result = desktop.set_clipboard_text(&write.text).map_err(WriteFailure::direct);
                    if matches!(result, Err(WriteFailure::NotWritten(_))) {
                        claim.release();
                    }
                    result.is_ok()
                };
            drop(state);
            let _ = write.result.send(applied);
        })
    }

    fn valid_text(text: &str) -> bool {
        text.len() <= MAX_CLIPBOARD_TEXT_BYTES && !text.contains('\0')
    }

    /// False if the text does not count, because it was read for an earlier
    /// `generation`.
    pub fn publish(&self, generation: u64, text: String) -> bool {
        let mut state = self.state.lock().unwrap();
        let counts = generation != 0 && Self::valid_text(&text)
            && generation == self.active_generation(&state);
        if counts {
            self.copied(&mut state);
            let _ = self.changes.send((generation, LocalCopy::Text(text)));
        }
        counts
    }

    /// The user's process has a copy that is newer than every image on its
    /// way. Those end here and now: once it has handed the copy over, it no
    /// longer guards it, and the session may take a while to look at it. The
    /// foreground relay reports the session's own writes as well, and orders
    /// copies by their selection instead.
    fn copied(&self, state: &mut State) {
        if self.foreground.is_none() {
            state.copies += 1;
            state.last_image.0.store(true, Ordering::SeqCst);
            state.pending_image = None;
        }
    }

    /// Ask before looking whether a copy is queued, for `write_image_at`.
    pub(crate) fn copies(&self) -> u64 {
        self.state.lock().unwrap().copies
    }

    #[cfg(windows)]
    pub(crate) fn publish_foreground_text(
        &self, generation: u64, text: String, order: &mut Order, stamp: Selection, current: u32,
    ) -> bool {
        if generation == 0 || !Self::valid_text(&text) {
            return false;
        }
        // The final probe, bookkeeping and broadcast share the state lock.
        // The caller has already sampled the selection outside this lock.
        let state = self.state.lock().unwrap();
        if state.foreground_text_lost.get() || generation != self.active_generation(&state)
            || !order.accept(generation, stamp, current)
        {
            return false;
        }
        let _ = self.changes.send((generation, LocalCopy::Text(text)));
        true
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(u64, LocalCopy)> {
        self.changes.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn copies_drained(&self) -> bool {
        self.changes.receiver_count() == 1 && self.changes.is_empty()
    }

    pub(crate) fn copy_generation(&self, copy: &LocalCopy) -> u64 {
        match copy {
            LocalCopy::Text(_) => self.generation(),
            LocalCopy::Image(_) | LocalCopy::Unshared => self.image_generation(),
        }
    }

    /// Set by the session while its client may receive images.
    pub fn want_images(&self, wanted: bool) {
        let mut state = self.state.lock().unwrap();
        self.set_images(&mut state, wanted);
    }

    fn set_images(&self, state: &mut State, wanted: bool) {
        let changed = state.images != wanted;
        state.images = wanted;
        if !wanted {
            if let Some((_, mut reader)) = state.reader.take() {
                reader.end();
            }
            state.pending_image = None;
            state.image_grant.end();
        }
        if changed {
            self.capture_images(state);
        }
    }

    pub(crate) fn stop_images_for(&self, client: &str) {
        let mut state = self.state.lock().unwrap();
        if state.reader.as_ref().is_some_and(|(id, _)| id == client) {
            self.set_images(&mut state, false);
        }
    }

    // Called under the session policy lock. The sole desktop session
    // may renew its own lapsed source, never a subsequent binding (even
    // one with the same client id) or an explicit image opt-out.
    #[cfg(windows)]
    pub(crate) fn owns_image_source(&self, client: &str, epoch: u64, grant: &ImageGrant) -> bool {
        let state = self.state.lock().unwrap();
        state.images && state.image_epoch == epoch && state.reader.as_ref()
            .is_some_and(|(id, old)| id == client && Arc::ptr_eq(&old.0, &grant.0))
    }

    /// Bind the session to the producer's epoch. Only a fresh source
    /// already opened by a policy change may have buffered its first copy.
    pub(crate) fn bind_images(&self, client: &str, generation: u64, grant: &ImageGrant) -> u64 {
        let mut state = self.state.lock().unwrap();
        if generation == 0 || generation != self.active_generation(&state) || !grant.holds() {
            return 0;
        }
        if !state.reader.as_ref().is_some_and(|(id, old)| id == client && old.holds()) {
            self.set_images(&mut state, false);
        }
        state.reader = Some((client.into(), grant.clone()));
        self.set_images(&mut state, true);
        self.active_images(&state)
    }

    fn active_images(&self, state: &State) -> u64 {
        if state.images && state.image_epoch != u64::MAX && state.image_grant.holds()
            && state.reader.as_ref().is_none_or(|(_, grant)| grant.holds())
            && self.active_generation(state) != 0
        {
            state.image_epoch
        } else {
            0
        }
    }

    /// Capture before reading pixels. Zero forbids access. This epoch
    /// can change without affecting text or its pending writes.
    pub fn image_generation(&self) -> u64 {
        let state = self.state.lock().unwrap();
        self.active_images(&state)
    }

    pub async fn write_image(&self, image: EncodedImage) -> Result<(), String> {
        self.write_image_at(self.image_generation(), self.copies(), image).await
    }

    /// Resolves once the image is on the user's clipboard. Dropping the
    /// future withdraws the image. An image that arrived under an earlier
    /// `generation` is refused, and so is one that is older than a copy the
    /// user made after the first `copies`.
    pub(crate) async fn write_image_at(
        &self, generation: u64, copies: u64, image: EncodedImage,
    ) -> Result<(), String> {
        let (result, applied) = oneshot::channel();
        let overtaken = Overtaken::default();
        {
            let mut state = self.state.lock().unwrap();
            if generation == 0 || generation != self.active_images(&state) {
                return Err("clipboard unavailable on this desktop".into());
            }
            if copies != state.copies {
                return Err(SUPERSEDED.into());
            }
            let grant = state.image_grant.clone();
            state.last_image = overtaken.clone();
            state.pending_image = Some(ImageWrite { image, result, grant, overtaken: overtaken.clone() });
        }
        match tokio::time::timeout(IMAGE_WRITE_LIMIT, applied).await {
            Ok(Ok(true)) => Ok(()),
            _ if overtaken.0.load(Ordering::SeqCst) => Err(SUPERSEDED.into()),
            Ok(Ok(false)) => Err("the user process could not write the image".into()),
            Ok(Err(_)) => Err("the image was withdrawn".into()),
            Err(_) => Err("clipboard helper unavailable".into()),
        }
    }

    /// Withdraws an image that the user process has not taken yet.
    pub fn cancel_image(&self) {
        self.state.lock().unwrap().pending_image = None;
    }

    pub fn take_image_write(&self) -> Option<ImageWrite> {
        self.take_image_write_with_generation().1
    }

    /// The image and the generation it belongs to, as of one moment.
    pub(crate) fn take_image_write_with_generation(&self) -> (u64, Option<ImageWrite>) {
        let mut state = self.state.lock().unwrap();
        let id = self.active_images(&state);
        let next = state.pending_image.take().filter(|write| id != 0 && write.wanted());
        (id, next)
    }

    /// Whether an image that was taken under `generation` may still replace
    /// the clipboard. Every copy that arrived before says no.
    #[cfg(windows)]
    pub(crate) fn wants_image(&self, generation: u64, write: &ImageWrite) -> bool {
        let state = self.state.lock().unwrap();
        generation != 0 && generation == self.active_images(&state) && write.wanted()
    }

    /// `generation` is the `image_generation` from before the image was read.
    pub fn publish_image(&self, generation: u64, image: EncodedImage) {
        let mut state = self.state.lock().unwrap();
        if generation != 0 && generation == self.active_images(&state) {
            self.copied(&mut state);
            let _ = self.changes.send((generation, LocalCopy::Image(image)));
        }
    }

    /// The user copied something newer than any image on its way, and the
    /// session learns no more than that. `generation` as for `publish_image`.
    pub fn publish_unshared(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if generation != 0 && generation == self.active_images(&state) {
            self.copied(&mut state);
            let _ = self.changes.send((generation, LocalCopy::Unshared));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    async fn renewed_text_leaves_images_alone() {
        use crate::clipboard_image::ClipboardImage;
        let image = ClipboardImage::new(1, 1, vec![1, 2, 3, 255]).unwrap();
        let image = EncodedImage::encode(&image).unwrap();
        let relay = ServiceClipboard::new(true, || true);
        let mut rx = relay.subscribe();
        relay.requested(true);
        relay.want_images(true);
        let (text, images) = (relay.generation(), relay.image_generation());
        // The first poll queues the image. No other task has to run for that.
        let mut writing = Box::pin(relay.write_image(image.clone()));
        tokio::select! {
            biased;
            done = &mut writing => panic!("nobody took the image: {done:?}"),
            () = std::future::ready(()) => (),
        }
        relay.renew_text();
        assert_ne!(relay.generation(), text);
        assert_eq!(relay.image_generation(), images);
        // Text that does not count ends no image either.
        relay.publish(text, "read before".into());
        let write = relay.take_image_write().unwrap();
        assert!(write.grant.holds());
        write.result.send(true).unwrap();
        assert!(writing.await.is_ok());
        relay.publish_image(images, image.clone());
        relay.publish(relay.generation(), "copied after".into());
        assert_eq!(rx.try_recv().unwrap(), (images, LocalCopy::Image(image)));
        assert_eq!(rx.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("copied after".into())));
        assert!(rx.try_recv().is_err());
        // Nothing opens by renewing alone.
        relay.requested(false);
        relay.renew_text();
        assert_eq!((relay.generation(), relay.image_generation()), (0, 0));
    }

    /// Even a lock that the session itself missed ends the images under way.
    #[cfg(windows)]
    #[tokio::test]
    async fn images_of_the_service_do_not_survive_a_locked_screen() {
        use crate::clipboard_image::ClipboardImage;
        static UNLOCKED: AtomicBool = AtomicBool::new(true);
        let image = ClipboardImage::new(1, 1, vec![1, 2, 3, 255]).unwrap();
        let image = EncodedImage::encode(&image).unwrap();
        let relay = ServiceClipboard::new(true, || UNLOCKED.load(Ordering::SeqCst));
        let mut rx = relay.subscribe();
        relay.requested(true);
        let text = relay.generation();
        let reader = ImageGrant::default();
        let id = relay.bind_images("mac", text, &reader);
        assert_ne!(id, 0);
        assert_eq!(relay.image_generation(), id);

        UNLOCKED.store(false, Ordering::SeqCst);
        // The poll of the user's process.
        assert_eq!(relay.image_generation(), 0);
        UNLOCKED.store(true, Ordering::SeqCst);
        assert_eq!(relay.image_generation(), 0);
        assert!(reader.lost_desktop());
        relay.publish_image(id, image.clone());
        relay.publish_unshared(id);
        assert!(relay.write_image_at(id, relay.copies(), image.clone()).await.is_err());
        assert!(rx.try_recv().is_err());
        assert_eq!(relay.generation(), text, "text starts over by its own rules");

        // The session binds again, and only copies after that count.
        assert!(relay.owns_image_source("mac", id, &reader));
        let next = relay.bind_images("mac", text, &ImageGrant::default());
        assert!(next != 0 && next != id);
        relay.publish_image(id, image.clone());
        relay.publish_image(next, image.clone());
        assert_eq!(rx.try_recv().unwrap(), (next, LocalCopy::Image(image)));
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
