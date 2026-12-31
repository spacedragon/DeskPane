//! Keep the existing grant-time broadcast cursors. Only the last unread
//! notification can still describe the current Windows clipboard.
use super::{
    clipboard_image_win32, clipboard_sequence, png_clipboard_formats,
    ClipboardImage, OpenClipboardGuard, Win32ClipboardFormats, CLIPBOARD_IMAGE_TX, CLIPBOARD_TX,
};
use std::num::NonZeroU32;
use std::sync::{atomic::{AtomicU32, Ordering}, Mutex};
use tokio::sync::broadcast;

// A busy clipboard is a hint for an authorized foreground reader only.
// Never put a placeholder value into the ordinary text channel.
static BUSY: std::sync::OnceLock<broadcast::Sender<Selection>> = std::sync::OnceLock::new();

pub(super) fn text_busy(sequence: u32) {
    if let (Some(tx), Some(stamp)) = (BUSY.get(), Selection::new(sequence)) {
        let _ = tx.send(stamp);
    }
}

fn busy_notices() -> broadcast::Receiver<Selection> {
    BUSY.get_or_init(|| broadcast::channel(8).0).subscribe()
}

// A window may already have sampled a private selection but not sent its
// hint yet. Subscribe first, then fence it out by number while the foreground
// grant is still locked. No OpenClipboard or content read at the boundary.
pub(crate) struct BusyCursor {
    pub(crate) notices: broadcast::Receiver<Selection>,
    pub(crate) baseline: Option<Selection>,
}

impl BusyCursor {
    pub(crate) fn capture(text: &broadcast::Receiver<String>) -> Option<Self> {
        if !CLIPBOARD_TX.get()?.owns(text) {
            return None;
        }
        Self::new(busy_notices(), clipboard_sequence())
    }

    pub(crate) fn new(notices: broadcast::Receiver<Selection>, sequence: u32) -> Option<Self> {
        Some(Self { notices, baseline: Some(Selection::new(sequence)?) })
    }

    // Without a reliable grant boundary, keep the previous live-only behavior.
    pub(crate) fn live(text: &broadcast::Receiver<String>) -> Option<Self> {
        CLIPBOARD_TX.get()?.owns(text).then(|| Self { notices: busy_notices(), baseline: None })
    }
}

pub(super) struct Notices<T> {
    pub(super) tx: broadcast::Sender<T>,
    latest: Mutex<u32>,
}

impl<T: Clone> Notices<T> {
    pub(super) fn new(capacity: usize) -> Self {
        Self { tx: broadcast::channel(capacity).0, latest: Mutex::new(0) }
    }

    pub(super) fn send(&self, sequence: u32, value: T) {
        let mut latest = self.latest.lock().unwrap();
        *latest = sequence;
        let _ = self.tx.send(value);
    }

    fn owns(&self, rx: &broadcast::Receiver<T>) -> bool {
        rx.same_channel(&self.tx.subscribe())
    }

    // Called only after a successful recv. If another send raced us, the
    // cursor is no longer at the tail. Never attach its stamp to our value.
    pub(super) fn received(&self, rx: &broadcast::Receiver<T>) -> Option<Selection> {
        let latest = self.latest.lock().unwrap();
        if !self.owns(rx) || !rx.is_empty() {
            return None;
        }
        Selection::new(*latest)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Image,
}

#[derive(Default)]
pub(crate) struct ImageEcho(AtomicU32);

pub(super) static IMAGE_ECHO: ImageEcho = ImageEcho(AtomicU32::new(0));

impl ImageEcho {
    // Only after a successful Host write, with the clipboard still open.
    // Even a windowless writer must have replaced the previous sequence.
    pub(crate) fn finish(
        &self,
        expected: u32,
        writer: isize,
        sequence: impl Fn() -> u32,
        owner: impl FnOnce() -> isize,
        close: impl FnOnce(),
    ) -> u32 {
        let before = sequence();
        let confirmed = owner() == writer && before != expected;
        let stamp = if confirmed { Selection::stable(before, sequence()) } else { 0 };
        self.0.store(stamp, Ordering::SeqCst);
        close();
        // Closing can advance the number, or another app can already have
        // copied something. Preserve the return value, never use it as proof.
        sequence()
    }

    pub(crate) fn external(
        &self,
        kind: Kind,
        sequence: impl Fn() -> u32,
        owner: impl FnOnce() -> isize,
        listener: impl FnOnce() -> isize,
    ) -> u32 {
        let before = sequence();
        let hwnd = owner();
        // Only an ownerless image can need the fallback. Text (including
        // busy recovery) and an explicit external owner never consult it.
        if (hwnd != 0 && hwnd == listener())
            || (kind == Kind::Image && hwnd == 0 && before == self.0.load(Ordering::SeqCst))
        {
            return 0;
        }
        Selection::stable(before, sequence())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection(NonZeroU32);

impl Selection {
    pub(crate) fn new(sequence: u32) -> Option<Self> {
        NonZeroU32::new(sequence).map(Self)
    }

    pub(super) fn stable(before: u32, after: u32) -> u32 {
        if before == after { before } else { 0 }
    }

    // Even a Host-owned selection is a boundary. Sample only the raw
    // sequence here, leaving owner and echo checks to actual notices.
    pub(crate) fn boundary(sequence: impl Fn() -> u32) -> Option<Self> {
        Self::new(Self::stable(sequence(), sequence()))
    }

    // A worker may start long after the notice, or wait for OpenClipboard.
    // The read itself also checks text/file precedence with the clipboard open.
    pub(super) fn read<T>(
        self,
        sequence: impl Fn() -> u32,
        own: impl Fn() -> bool,
        read: &mut (dyn FnMut() -> Option<T> + '_),
    ) -> Option<T> {
        if sequence() != self.0.get() || own() {
            return None;
        }
        let value = read()?;
        (!own() && sequence() == self.0.get()).then_some(value)
    }

    // Both workers use the same bounded open loop. A failed preflight
    // must not take the lock away from a newer selection, even briefly.
    pub(super) fn sample<G, T>(
        self,
        attempts: u32,
        current: impl Fn() -> u32,
        mut open: impl FnMut() -> Option<G>,
        pause: impl Fn(),
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        for attempt in 0..attempts {
            if attempt != 0 {
                pause();
            }
            if current() != self.0.get() {
                break;
            }
            if let Some(_guard) = open() {
                // A null handle is "not yet", like a busy clipboard: the
                // owner renders on demand. Keep looking while this
                // selection still stands, instead of dropping the copy.
                if let Some(value) = self.read(current, || false, &mut read) {
                    return Some(value);
                }
            }
        }
        None
    }

    fn with_clipboard<T>(
        self,
        kind: Kind,
        authorized: impl Fn() -> bool,
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        // Busy text is reported again. An image is not, and another program
        // can take a while over a large one.
        let (attempts, pause_ms) = match kind {
            Kind::Image => (super::COPY_RETRIES + 1, super::COPY_RETRY_MS),
            Kind::Text => (5, 4),
        };
        self.sample(
            attempts,
            || if authorized() { Self::current(kind) } else { 0 },
            OpenClipboardGuard::try_read,
            || std::thread::sleep(std::time::Duration::from_millis(pause_ms.into())),
            read,
        )
    }

    pub(crate) fn read_image(self, authorized: impl Fn() -> bool) -> Option<ClipboardImage> {
        let raw = self.with_clipboard(Kind::Image, authorized, || {
            clipboard_image_win32::take_raw_image(&Win32ClipboardFormats, &png_clipboard_formats())
        })?;
        clipboard_image_win32::decode_raw_image(raw).ok()
    }

    pub(crate) fn read_text(self, authorized: impl Fn() -> bool) -> Option<String> {
        self.with_clipboard(Kind::Text, authorized, || {
            if unsafe { super::IsClipboardFormatAvailable(super::CF_HDROP) } != 0 {
                return None;
            }
            super::read_open_text()
        })
    }

    pub(crate) fn current(kind: Kind) -> u32 {
        IMAGE_ECHO.external(
            kind,
            clipboard_sequence,
            || unsafe { super::GetClipboardOwner() } as isize,
            || super::LISTENER_WINDOW.load(Ordering::SeqCst),
        )
    }
}

/// Each relay has a single immutable backend. A different relay starts fresh.
#[derive(Default)]
pub(crate) struct Order {
    last: Option<(u64, Selection)>,
}

impl Order {
    pub(crate) fn for_source(
        text: &broadcast::Receiver<String>,
        images: Option<&broadcast::Receiver<()>>,
    ) -> Option<Self> {
        let native = CLIPBOARD_TX.get().is_some_and(|tx| tx.owns(text))
            || images.is_some_and(|rx| CLIPBOARD_IMAGE_TX.get().is_some_and(|tx| tx.owns(rx)));
        native.then(Self::default)
    }

    // Check before dispatch. If the window has not yet been created, keep
    // conservative suppression even if it appears during the write.
    pub(crate) fn filters_owner(rx: &broadcast::Receiver<String>) -> bool {
        CLIPBOARD_TX.get().is_some_and(|tx| tx.owns(rx))
            && super::LISTENER_WINDOW.load(super::Ordering::SeqCst) != 0
    }

    pub(crate) fn text(rx: &broadcast::Receiver<String>) -> Option<Selection> {
        CLIPBOARD_TX.get()?.received(rx)
    }

    pub(crate) fn image_baseline(rx: &broadcast::Receiver<()>) -> Option<Selection> {
        if !CLIPBOARD_IMAGE_TX.get()?.owns(rx) {
            return None;
        }
        Selection::boundary(clipboard_sequence)
    }

    pub(crate) fn image(rx: &broadcast::Receiver<()>) -> Option<Selection> {
        CLIPBOARD_IMAGE_TX.get()?.received(rx)
    }

    pub(crate) fn published(&self, grant: u64, selection: Selection) -> bool {
        self.last == Some((grant, selection))
    }

    // Windows numbers can wrap. Require equality with the live selection
    // instead of ordering the numbers or comparing text / pixel content.
    pub(crate) fn accept(&mut self, grant: u64, selection: Selection, current: u32) -> bool {
        let key = (grant, selection);
        if grant == 0 || current != selection.0.get() || self.last == Some(key) {
            return false;
        }
        self.last = Some(key);
        true
    }
}
