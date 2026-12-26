use super::*;
use crate::clipboard_image::{png_size, EncodedImage, ImageError, PNG_START_BYTES};
use crate::desktop::windows::{
    clipboard_image_win32, clipboard_sequence, read_win32_clipboard_image,
    write_relayed_clipboard_image,
};
use crate::image_writer::ImageWriter;
use crate::service_clipboard::ServiceClipboard;
use deskpane_protocol::{CLIPBOARD_IMAGE_MAX_BYTES, MAX_CLIPBOARD_TEXT_BYTES};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use windows_sys::Win32::System::{DataExchange::*, Memory::*};

// One short transaction per poll on its own authenticated pipe. The sentinel
// distinguishes "no change" from copying empty text.
async fn send(pipe: &mut (impl AsyncWriteExt + Unpin), text: Option<&str>) -> Result<()> {
    match text {
        None => pipe.write_u32(u32::MAX).await,
        Some(s) if s.len() <= MAX_CLIPBOARD_TEXT_BYTES && !s.contains('\0') => {
            pipe.write_u32(s.len() as _).await?;
            pipe.write_all(s.as_bytes()).await
        }
        _ => Err(denied()),
    }
}

async fn receive(pipe: &mut (impl AsyncReadExt + Unpin)) -> Result<Option<String>> {
    let size = pipe.read_u32().await?;
    if size == u32::MAX {
        return Ok(None);
    }
    if size as usize > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(denied());
    }
    let mut bytes = vec![0; size as usize];
    pipe.read_exact(&mut bytes).await?;
    if bytes.contains(&0) {
        return Err(denied());
    }
    Ok(Some(String::from_utf8(bytes).map_err(|_| denied())?))
}

pub async fn exchange(
    pipe: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    relay: &ServiceClipboard,
) -> Result<()> {
    let id = relay.exchange_text_write(pipe).await?;
    // Publishing ends an older image, so the helper may count on that once it
    // has the answer. It hears if the session will not learn of the text.
    let known = match receive(pipe).await? {
        Some(text) => relay.publish(id, text),
        None => true,
    };
    pipe.write_u8(u8::from(known)).await
}

#[cfg(test)]
#[tokio::test]
async fn text_pipe_round_trip_in_memory() {
    use crate::service_clipboard::LocalCopy;

    let relay = ServiceClipboard::new(true, || true);
    relay.requested(true);
    let id = relay.generation();
    let mut changes = relay.subscribe();
    for remote in [Some(""), Some("A"), None] {
        let (mut pipe, mut tray) = tokio::io::duplex(32);
        let ((), server, ()) = tokio::join!(biased;
            async {
                if let Some(text) = remote {
                    relay.write_at(id, text).await.unwrap();
                }
            },
            exchange(&mut pipe, &relay),
            async {
                assert_eq!(tray.read_u64().await.unwrap(), id);
                assert_eq!(receive(&mut tray).await.unwrap().as_deref(), remote);
                tray.write_u8(u8::from(remote.is_some())).await.unwrap();
                send(&mut tray, remote.is_none().then_some("local")).await.unwrap();
                assert_eq!(tray.read_u8().await.unwrap(), 1);
            },
        );
        server.unwrap();
        if remote.is_none() {
            assert_eq!(changes.try_recv().unwrap(), (id, LocalCopy::Text("local".into())));
        }
        assert!(changes.try_recv().is_err());
    }
}

unsafe fn read_text(hwnd: HWND, ordinary: fn() -> bool) -> Result<Option<String>> {
    checked(OpenClipboard(hwnd))?;
    let text = (|| {
        if !ordinary() || GetClipboardOwner() == hwnd || crate::desktop::windows::pairing_clipboard() {
            return None;
        }
        let mem = GetClipboardData(13); // CF_UNICODETEXT
        if mem.is_null() {
            return None;
        }
        let units = (GlobalSize(mem) / 2).min(MAX_CLIPBOARD_TEXT_BYTES + 1);
        if units == 0 {
            return None;
        }
        let ptr = GlobalLock(mem);
        if ptr.is_null() {
            return None;
        }
        let words = std::slice::from_raw_parts(ptr.cast::<u16>(), units);
        let text = words
            .iter()
            .position(|&c| c == 0)
            .and_then(|n| String::from_utf16(&words[..n]).ok());
        GlobalUnlock(mem);
        text.filter(|s| s.len() <= MAX_CLIPBOARD_TEXT_BYTES && ordinary())
    })();
    CloseClipboard();
    Ok(text)
}

/// Text copied since `baseline`, which then moves on. If another program holds
/// the clipboard it stays, so that the next round finds the same copy.
unsafe fn local_text(
    hwnd: HWND,
    id: u64,
    baseline: &mut (u64, u32),
    ordinary: fn() -> bool,
) -> Option<String> {
    let seq = GetClipboardSequenceNumber();
    if baseline.0 == id && baseline.1 != 0 {
        if seq == baseline.1 {
            return None;
        }
        let text = read_text(hwnd, ordinary).ok()?;
        *baseline = (id, seq);
        return text;
    }
    *baseline = (id, seq);
    None
}

async fn poll(
    hwnd: HWND,
    baseline: &mut (u64, u32),
    helper: &Helper,
    mut pipe: impl AsyncReadExt + AsyncWriteExt + Unpin,
) -> Result<()> {
    let ordinary = helper.ordinary;
    ask(&mut pipe, &Request::Clipboard {}).await?;
    let id = pipe.read_u64().await?;
    let remote = receive(&mut pipe).await?;
    let mut applied = false;
    let mut local = None;
    if id == 0 || !ordinary() {
        *baseline = (0, 0);
    } else if let Some(text) = remote {
        // Newer text stops an image that is still being converted, or waits
        // for one that is already replacing the clipboard.
        helper.give_way().await;
        unsafe {
            applied = ui::copy_on(hwnd, text, false, ordinary).is_ok();
            *baseline = (id, GetClipboardSequenceNumber());
        }
        if applied {
            helper.passed_on(baseline.1);
        }
    } else {
        local = unsafe { local_text(hwnd, id, baseline, ordinary) };
    }
    pipe.write_u8(u8::from(applied)).await?;
    if !ordinary() {
        local = None;
        *baseline = (0, 0);
    }
    send(&mut pipe, local.as_deref()).await?;
    let known = pipe.read_u8().await? == 1;
    if local.is_some() && known {
        helper.passed_on(baseline.1);
    } else if !applied {
        helper.kept_back(baseline.1);
    }
    Ok(())
}

/// One image transaction, including conversion in the user process. The
/// session gives up on an image after as long.
pub(super) const IMAGE_EXCHANGE_LIMIT: Duration = Duration::from_secs(15);
pub(super) const IMAGE_PIPE_BUFFER: usize = 1 << 20;
const NO_IMAGE: u32 = u32::MAX;
/// Instead of an image: the user copied something that the session does not
/// get, such as files. It still replaces an older image that is on its way.
const UNSHARED: u32 = u32::MAX - 1;

/// The helper's answers about an image for the user's clipboard.
const REFUSED: u8 = 0;
/// Converted, or later written.
const DONE: u8 = 1;
/// The user copied something since the session last heard of a copy.
const OVERTAKEN: u8 = 2;

/// What the user copied, as the helper passes it on.
enum Copy {
    Image(EncodedImage),
    Unshared,
}

async fn send_copy(pipe: &mut (impl AsyncWriteExt + Unpin), copy: Option<&Copy>) -> Result<()> {
    match copy {
        Some(Copy::Unshared) => pipe.write_u32(UNSHARED).await,
        Some(Copy::Image(image)) => send_image(pipe, Some(image.png())).await,
        None => send_image(pipe, None).await,
    }
}

async fn send_image(pipe: &mut (impl AsyncWriteExt + Unpin), png: Option<&[u8]>) -> Result<()> {
    match png {
        None => pipe.write_u32(NO_IMAGE).await,
        Some(png) if png.len() <= CLIPBOARD_IMAGE_MAX_BYTES as usize => {
            pipe.write_u32(png.len() as _).await?;
            pipe.write_all(png).await
        }
        _ => Err(denied()),
    }
}

async fn receive_image(pipe: &mut (impl AsyncReadExt + Unpin)) -> Result<Option<EncodedImage>> {
    match pipe.read_u32().await? {
        NO_IMAGE => Ok(None),
        size => receive_png(pipe, size).await.map(Some),
    }
}

/// Checks the length and the PNG header first, never the pixels. Memory only
/// grows with what arrives, not with what the other side announces.
async fn receive_png(pipe: &mut (impl AsyncReadExt + Unpin), size: u32) -> Result<EncodedImage> {
    if size > CLIPBOARD_IMAGE_MAX_BYTES || (size as usize) < PNG_START_BYTES {
        return Err(denied());
    }
    let mut png = vec![0; PNG_START_BYTES];
    pipe.read_exact(&mut png).await?;
    png_size(&png).map_err(|_| denied())?;
    let rest = u64::from(size) - PNG_START_BYTES as u64;
    AsyncReadExt::take(&mut *pipe, rest).read_to_end(&mut png).await?;
    if png.len() != size as usize {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    EncodedImage::from_png_bytes(png).map_err(|_| denied())
}

/// SYSTEM side of one image transaction. It passes PNG bytes on and never
/// decodes them: the user helper converts, and the client checks every
/// pixel of what the helper read.
///
/// An image for the user's clipboard is offered with the current image
/// generation. Once the helper has converted it, it asks again, and may only
/// write if the session still wants this image under that generation. Only
/// a write that happened confirms it. A copy that the session has not heard of
/// yet wins over the image, which the session then reports as superseded.
/// Then the helper may pass on a copy the user made, which counts only under
/// the generation it was read under.
pub async fn exchange_image(
    pipe: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    relay: &ServiceClipboard,
) -> Result<()> {
    // Together, so that an image never goes out under the number of an earlier
    // round. The round can end while the helper has yet to read the number.
    let (id, write) = relay.take_image_write_with_generation();
    pipe.write_u64(id).await?;
    let write = write.filter(|write| relay.wants_image(id, write));
    send_image(pipe, write.as_ref().map(|w| &w.image.png()[..])).await?;
    if let Some(mut write) = write {
        let mut answer = pipe.read_u8().await?;
        if answer == DONE {
            let go = relay.wants_image(id, &write);
            pipe.write_u8(u8::from(go)).await?;
            answer = if go {
                tokio::select! {
                    answer = pipe.read_u8() => answer?,
                    // The end of the pipe tells a helper that waits for a
                    // busy clipboard to give up.
                    () = write.result.closed() => return Err(io::ErrorKind::ConnectionAborted.into()),
                }
            } else {
                REFUSED
            };
        }
        if answer == OVERTAKEN {
            write.overtake();
        }
        let _ = write.result.send(answer == DONE);
    }
    match pipe.read_u32().await? {
        NO_IMAGE => (),
        // Not even read if it belongs to a round that is over.
        _ if id == 0 || relay.image_generation() != id => return Err(denied()),
        UNSHARED => relay.publish_unshared(id),
        size => relay.publish_image(id, receive_png(pipe, size).await?),
    }
    pipe.write_u8(1).await
}

type Convert = Arc<dyn Fn(&EncodedImage) -> std::result::Result<Vec<u8>, ImageError> + Send + Sync>;

/// State of the user helper that its text and image loops share.
pub(super) struct Helper {
    writer: tokio::sync::Mutex<ImageWriter>,
    /// Held while a copy is passed on, so that text and images reach the
    /// session in the order in which the user copied them.
    publishing: tokio::sync::Mutex<()>,
    /// Image generation and clipboard sequence last accounted for.
    images: std::sync::Mutex<(u64, u32)>,
    /// Clipboard sequence of text that the text loop does not pass on.
    kept_back: AtomicU32,
    ordinary: fn() -> bool,
    /// Verifies the PNG and builds the bitmap that goes next to it.
    convert: Convert,
}

impl Helper {
    pub(super) fn new(ordinary: fn() -> bool, convert: Convert) -> Self {
        Self {
            writer: Default::default(),
            publishing: Default::default(),
            images: Default::default(),
            kept_back: Default::default(),
            ordinary,
            convert,
        }
    }

    pub(super) async fn give_way(&self) {
        if let Some(Err(error)) = self.writer.lock().await.give_way().await {
            tracing::debug!("clipboard image not written: {error}");
        }
    }

    /// Text that the session sent, or has taken from the user, is not news to
    /// it, so it does not win over an image that comes after.
    fn passed_on(&self, sequence: u32) {
        let mut seen = self.images.lock().unwrap();
        // Unless the user copied again since then.
        if seen.1 != 0 && clipboard_sequence() == sequence {
            seen.1 = sequence;
        }
    }

    /// Text that the session does not get, for example because it is too long.
    /// The image loop then says that there is something newer.
    fn kept_back(&self, sequence: u32) {
        self.kept_back.store(sequence, Ordering::SeqCst);
    }

    /// Converts on a worker, asks the SYSTEM side whether the image is still
    /// wanted, and writes it only if no copy was made since the last look. The
    /// session does not know of one that was made after that.
    async fn apply(
        &self,
        pipe: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
        id: u64,
        image: EncodedImage,
    ) -> Result<()> {
        let expected = {
            let mut seen = self.images.lock().unwrap();
            if seen.0 != id || seen.1 == 0 {
                *seen = (id, clipboard_sequence());
            }
            seen.1
        };
        let overtaken = || clipboard_sequence() != expected;
        if overtaken() {
            return pipe.write_u8(OVERTAKEN).await;
        }
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<bool>();
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<Option<u32>>();
        let ended = Arc::new(AtomicBool::new(false));
        let gone = ended.clone();
        let (convert, ordinary) = (self.convert.clone(), self.ordinary);
        self.writer.lock().await.start(move |current| {
            let dib = convert(&image).map_err(|error| error.to_string())?;
            let _ = ready_tx.send(());
            // A closed pipe or a timeout drops the sender: no write.
            let go = go_rx.recv_timeout(IMAGE_EXCHANGE_LIMIT).unwrap_or(false);
            let written = if go {
                let wait = || ordinary() && !gone.load(Ordering::SeqCst);
                write_relayed_clipboard_image(image.png(), &dib, expected, &wait, &|| {
                    wait() && current()
                })
            } else {
                Err("the session no longer wants this image".into())
            };
            let _ = done_tx.send(written.as_ref().ok().copied());
            written.map(drop)
        });
        let ready = ready_rx.await.is_ok() && (self.ordinary)();
        if !ready {
            return pipe.write_u8(REFUSED).await;
        }
        pipe.write_u8(DONE).await?;
        let go = pipe.read_u8().await? == 1;
        let _ = go_tx.send(go);
        if !go {
            return Ok(());
        }
        let written = tokio::select! {
            biased;
            written = &mut done_rx => written,
            // Nothing is due before the answer, so the session is gone.
            _ = pipe.read_u8() => {
                ended.store(true, Ordering::SeqCst);
                done_rx.await
            }
        };
        let written = written.ok().flatten();
        if let Some(sequence) = written {
            // Our own write is not a copy to report back. Text of the session
            // may have replaced it by now and been accounted for, which stays.
            let mut seen = self.images.lock().unwrap();
            if seen.1 == expected {
                seen.1 = sequence;
            }
        }
        pipe.write_u8(match written {
            Some(_) => DONE,
            None if overtaken() => OVERTAKEN,
            None => REFUSED,
        })
        .await
    }

    /// An image, encoded as PNG, or files that the user copied since the last
    /// look, with the sequence of that copy. A new generation only takes a
    /// baseline.
    async fn local_copy(&self, id: u64) -> Option<(u32, Copy)> {
        let sequence = clipboard_sequence();
        let before = {
            let mut seen = self.images.lock().unwrap();
            if id == 0 || seen.0 != id || seen.1 == 0 {
                *seen = (id, sequence);
                return None;
            }
            if seen.1 == sequence {
                return None;
            }
            // Text is up to the text loop. Until it is done with it, no image
            // may replace it.
            let has = |format| unsafe { IsClipboardFormatAvailable(format) } != 0;
            if has(clipboard_image_win32::CF_UNICODETEXT)
                && !has(clipboard_image_win32::CF_HDROP)
                && self.kept_back.load(Ordering::SeqCst) != sequence
            {
                return None;
            }
            std::mem::replace(&mut *seen, (id, sequence))
        };
        if !(self.ordinary)() {
            return None;
        }
        let Ok(raw) = read_win32_clipboard_image() else {
            // Another program holds the clipboard. Look again next time.
            *self.images.lock().unwrap() = before;
            return None;
        };
        let Some(raw) = raw else {
            // Files, or text that was kept back. They count before anything
            // offered next to them.
            let newer = [clipboard_image_win32::CF_HDROP, clipboard_image_win32::CF_UNICODETEXT]
                .iter()
                .any(|&format| unsafe { IsClipboardFormatAvailable(format) } != 0);
            return newer.then_some((sequence, Copy::Unshared));
        };
        let image = tokio::task::spawn_blocking(move || {
            let pixels = clipboard_image_win32::decode_raw_image(raw).ok()?;
            EncodedImage::encode(&pixels).ok()
        })
        .await
        .ok()??;
        Some((sequence, Copy::Image(image)))
    }

    /// The user helper's side of one image transaction.
    pub(super) async fn exchange(
        &self,
        pipe: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    ) -> Result<bool> {
        let id = pipe.read_u64().await?;
        if let Some(image) = receive_image(pipe).await? {
            if id == 0 {
                return Err(denied());
            }
            self.apply(pipe, id, image).await?;
        }
        let local = self.local_copy(id).await;
        let _order = self.publishing.lock().await;
        // A newer copy, which the text loop may already have passed on, or a
        // switch to a secure desktop voids what was read.
        let local =
            local.filter(|(sequence, _)| clipboard_sequence() == *sequence && (self.ordinary)());
        send_copy(pipe, local.as_ref().map(|(_, copy)| copy)).await?;
        pipe.read_u8().await?;
        Ok(id != 0)
    }
}

async fn ask(pipe: &mut (impl AsyncWriteExt + Unpin), request: &Request) -> Result<()> {
    let command = serde_json::to_vec(request)?;
    pipe.write_u16(command.len() as _).await?;
    pipe.write_all(&command).await
}

async fn poll_images(
    helper: &Helper,
    mut pipe: impl AsyncReadExt + AsyncWriteExt + Unpin,
) -> Result<bool> {
    ask(&mut pipe, &Request::ClipboardImage {}).await?;
    helper.exchange(&mut pipe).await
}

/// This thread belongs to the interactive user process. In particular the
/// SYSTEM agent never renders or parses Win32 clipboard handles.
pub fn start(hwnd: HWND) {
    let window = hwnd as usize;
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let helper = Helper::new(ordinary, Arc::new(clipboard_image_win32::dibv5_for));
        runtime.block_on(run(window as HWND, &helper, connect));
    });
}

/// Both loops of the helper, until the window is gone.
async fn run<P: AsyncReadExt + AsyncWriteExt + Unpin>(
    hwnd: HWND,
    helper: &Helper,
    connect: impl Fn(Channel) -> Result<P>,
) {
    let open = || unsafe { IsWindow(hwnd) != 0 };
    let text = async {
        let mut baseline = (0, 0);
        while open() {
            // Waiting for an image to be passed on does not count against the
            // text transaction.
            let order = helper.publishing.lock().await;
            let result = tokio::time::timeout(Duration::from_millis(400), async {
                poll(hwnd, &mut baseline, helper, connect(Channel::Clipboard)?).await
            })
            .await;
            drop(order);
            let ms = if matches!(result, Ok(Ok(()))) {
                120
            } else {
                baseline = (0, 0);
                350
            };
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    };
    let images = async {
        while open() {
            let result = tokio::time::timeout(IMAGE_EXCHANGE_LIMIT, async {
                poll_images(helper, connect(Channel::ClipboardImage)?).await
            })
            .await;
            // Look less often while no session wants images.
            let ms = if matches!(result, Ok(Ok(true))) { 150 } else { 400 };
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    };
    tokio::join!(text, images);
}

#[cfg(test)]
mod pipe_tests;
#[cfg(test)]
mod session_tests;

/// Both sides of the image relay over an in-memory pipe, with real Win32
/// clipboard calls in a child process that first moves into a window
/// station of its own. The named pipe, its ACL and the caller checks are
/// those of text and are not exercised here.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard_image::ClipboardImage;
    use crate::desktop::windows::clipboard_image_private_station_tests::{
        CHILD, enter_private_station, run_in_child,
    };
    use crate::desktop::windows::busy_clipboard_station_tests::Rival;
    use crate::desktop::windows::{
        get_win32_clipboard_text, set_win32_clipboard_files, set_win32_clipboard_text,
        write_win32_clipboard_image, ReaderWindow,
    };
    use crate::service_clipboard::LocalCopy;
    use std::sync::{Condvar, Mutex};
    use tokio::sync::{broadcast, mpsc};
    use windows_sys::Win32::System::StationsAndDesktops::SetThreadDesktop;

    fn sample(seed: u8) -> (ClipboardImage, EncodedImage) {
        let rgba = (0..23u32 * 9)
            .flat_map(|i| [seed, i as u8, (i * 7) as u8, 40 + (i % 200) as u8])
            .collect();
        let image = ClipboardImage::new(23, 9, rgba).unwrap();
        let encoded = EncodedImage::encode(&image).unwrap();
        (image, encoded)
    }

    /// Another application copies an image.
    fn copy_image(image: &ClipboardImage) {
        let dib = clipboard_image_win32::rgba_to_dibv5(image.width(), image.height(), image.rgba())
            .unwrap();
        let png = EncodedImage::encode(image).unwrap();
        write_win32_clipboard_image(png.png(), &dib, clipboard_sequence(), &|| true).unwrap();
    }

    fn clipboard_image() -> Option<ClipboardImage> {
        let raw = read_win32_clipboard_image().unwrap()?;
        clipboard_image_win32::decode_raw_image(raw).ok()
    }

    /// Holds the helper's conversion until released.
    #[derive(Default)]
    struct Pause {
        held: Mutex<bool>,
        released: Condvar,
    }

    impl Pause {
        fn hold(&self) {
            *self.held.lock().unwrap() = true;
        }
        fn release(&self) {
            *self.held.lock().unwrap() = false;
            self.released.notify_all();
        }
        fn wait(&self) {
            let held = self.held.lock().unwrap();
            drop(self.released.wait_while(held, |held| *held).unwrap());
        }
    }

    static ASKED: AtomicU32 = AtomicU32::new(0);
    static HOLD_ANSWER: AtomicBool = AtomicBool::new(false);

    /// Always the ordinary desktop.
    fn asked() -> bool {
        ASKED.fetch_add(1, Ordering::SeqCst);
        while HOLD_ANSWER.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    struct Rig {
        relay: Arc<ServiceClipboard>,
        helper: Arc<Helper>,
        pause: Arc<Pause>,
        converting: mpsc::UnboundedReceiver<()>,
        copies: broadcast::Receiver<(u64, LocalCopy)>,
    }

    impl Rig {
        fn new() -> Self {
            let relay = Arc::new(ServiceClipboard::new(true, || true));
            relay.requested(true);
            relay.want_images(true);
            let pause = Arc::new(Pause::default());
            let (started, converting) = mpsc::unbounded_channel();
            let held = pause.clone();
            // The private station has no input desktop, so it never counts
            // as the ordinary one. Everything else is as in production.
            let helper = Arc::new(Helper::new(
                asked,
                Arc::new(move |image: &EncodedImage| {
                    let _ = started.send(());
                    held.wait();
                    clipboard_image_win32::dibv5_for(image)
                }),
            ));
            let copies = relay.subscribe();
            Self {
                relay,
                helper,
                pause,
                converting,
                copies,
            }
        }

        /// One transaction between the SYSTEM side and the helper.
        fn transact(&self) -> tokio::task::JoinHandle<(Result<()>, Result<bool>)> {
            let (relay, helper) = (self.relay.clone(), self.helper.clone());
            tokio::spawn(async move {
                let (mut system, mut user) = tokio::io::duplex(1 << 16);
                // As with a real pipe, one side ends with the other.
                tokio::join!(
                    async move { exchange_image(&mut system, &relay).await },
                    async move { helper.exchange(&mut user).await }
                )
            })
        }

        async fn settle(&self) {
            let (system, user) = self.transact().await.unwrap();
            system.unwrap();
            user.unwrap();
        }

        fn send(
            &self,
            image: &EncodedImage,
        ) -> tokio::task::JoinHandle<std::result::Result<(), String>> {
            let (relay, image) = (self.relay.clone(), image.clone());
            let mut write = Box::pin(async move { relay.write_image(image).await });
            // The relay has the image when this returns.
            let mut now = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(std::future::Future::poll(write.as_mut(), &mut now).is_pending());
            tokio::spawn(write)
        }

        /// Forgets conversions that started earlier.
        fn drain(&mut self) {
            while self.converting.try_recv().is_ok() {}
        }

        #[track_caller]
        fn no_copy(&mut self) {
            let next = self.copies.try_recv();
            assert!(
                matches!(next, Err(broadcast::error::TryRecvError::Empty)),
                "{next:?}"
            );
        }
    }

    /// Writes happen on runtime threads, which must stay in the station.
    fn station_runtime(desktop: usize) -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .on_thread_start(move || {
                if unsafe { SetThreadDesktop(desktop as _) } == 0 {
                    std::process::abort();
                }
            })
            .build()
            .unwrap()
    }

    #[test]
    fn private_pairing_copies_stay_out_of_both_clipboard_pipes() {
        run_in_child("winsvc::clipboard::tests::private_copies_child");
    }

    #[test]
    #[ignore = "started by private_pairing_copies_stay_out_of_both_clipboard_pipes"]
    fn private_copies_child() {
        use crate::desktop::windows::{clipboard_image_private_station_tests::copy_png, copy_pairing_text};
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let desktop = enter_private_station();
        let window = ReaderWindow::new();
        let mut baseline = (0, 0);
        let mut text = || unsafe { local_text(window.handle(), 7, &mut baseline, || true) };
        set_win32_clipboard_text("before").unwrap();
        assert_eq!(text(), None);
        copy_pairing_text("482913").unwrap();
        assert_eq!(text(), None);
        set_win32_clipboard_text("after").unwrap();
        assert_eq!(text().as_deref(), Some("after"));

        station_runtime(desktop).block_on(async {
            let mut rig = Rig::new();
            rig.settle().await;
            // No text format to hide the PNG by taking precedence over it.
            let (_, png) = sample(42);
            copy_png(png.png(), true);
            rig.settle().await;
            rig.no_copy();
            copy_png(png.png(), false);
            rig.settle().await;
            assert_eq!(rig.copies.try_recv().unwrap().1, LocalCopy::Image(png));
        });
    }

    #[test]
    fn helper_reads_a_copy_again_that_another_program_was_reading() {
        run_in_child("winsvc::clipboard::tests::busy_child");
    }

    #[test]
    #[ignore = "started by helper_reads_a_copy_again_that_another_program_was_reading"]
    fn busy_child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let desktop = enter_private_station();
        let window = ReaderWindow::new();
        let look = |baseline: &mut _| unsafe { local_text(window.handle(), 7, baseline, || true) };

        // A different owner, e.g. the review window, can publish a local
        // secret. A normal copy must still work immediately afterwards.
        crate::desktop::windows::copy_pairing_text("482913").unwrap();
        assert_eq!(get_win32_clipboard_text().unwrap(), None);
        unsafe {
            assert_ne!(OpenClipboard(window.handle()), 0);
            assert!(!GetClipboardData(13).is_null());
            for name in ["DeskPane.PrivatePairing.v1", "CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"] {
                let format = RegisterClipboardFormatW(wide(name).as_ptr());
                let mem = GetClipboardData(format);
                assert!(!mem.is_null(), "{name}");
                let value = GlobalLock(mem).cast::<u32>();
                assert!(!value.is_null());
                assert_eq!(*value, 0);
                GlobalUnlock(mem);
            }
            CloseClipboard();
        }
        set_win32_clipboard_text("before").unwrap();
        assert_eq!(get_win32_clipboard_text().unwrap().as_deref(), Some("before"));
        let mut baseline = (0, 0);
        assert_eq!(look(&mut baseline), None);
        let first = (7, clipboard_sequence());
        assert_eq!(baseline, first);
        set_win32_clipboard_text("copy").unwrap();
        let rival = Rival::open(desktop);
        assert_eq!(look(&mut baseline), None);
        assert_eq!(baseline, first, "copy lost");
        assert!(rival.close(), "closed under the other program");
        assert_eq!(look(&mut baseline).as_deref(), Some("copy"));
        assert_eq!(baseline, (7, clipboard_sequence()));

        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let helper = Helper::new(|| true, Arc::new(clipboard_image_win32::dibv5_for));
        let local = || runtime.block_on(helper.local_copy(7));
        assert!(local().is_none());
        let (image, _) = sample(1);
        copy_image(&image);
        let rival = Rival::open(desktop);
        assert!(local().is_none());
        assert!(rival.close(), "closed under the other program");
        let (sequence, Copy::Image(read)) = local().expect("copy lost") else { panic!() };
        assert_eq!(sequence, clipboard_sequence());
        assert_eq!(read.decode().unwrap(), image);
        assert!(local().is_none());
    }

    #[test]
    fn text_right_after_an_image_does_not_block_the_next_image() {
        run_in_child("winsvc::clipboard::tests::text_after_image_child");
    }

    #[test]
    #[ignore = "started by text_right_after_an_image_does_not_block_the_next_image"]
    fn text_after_image_child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let desktop = enter_private_station();
        station_runtime(desktop).block_on(text_after_image());
    }

    /// The client sends an image, then text, then another image. The text loop
    /// is done with the text before the image loop hears of its own write.
    async fn text_after_image() {
        let rig = Rig::new();
        let window = ReaderWindow::new();
        set_win32_clipboard_text("before").unwrap();
        rig.settle().await;
        let before = clipboard_sequence();
        let id = rig.relay.image_generation();

        // Up to the moment before the image replaces the clipboard.
        let (mut system, mut user) = tokio::io::duplex(1 << 16);
        let mut exchange = Box::pin(rig.helper.exchange(&mut user));
        tokio::select! {
            biased;
            _ = &mut exchange => panic!("done already"),
            () = async {
                system.write_u64(id).await.unwrap();
                send_image(&mut system, Some(sample(1).1.png())).await.unwrap();
                assert_eq!(system.read_u8().await.unwrap(), DONE);
                HOLD_ANSWER.store(true, Ordering::SeqCst);
                let asks = ASKED.load(Ordering::SeqCst) + 1;
                system.write_u8(1).await.unwrap();
                while ASKED.load(Ordering::SeqCst) < asks {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            } => (),
        }
        // From here on the image loop rests, and the image is written.
        HOLD_ANSWER.store(false, Ordering::SeqCst);
        while clipboard_sequence() == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let (mut agent, tray) = tokio::io::duplex(1 << 10);
        let mut baseline = (7, before);
        let (polled, ()) = tokio::join!(
            poll(window.handle(), &mut baseline, &rig.helper, tray),
            async {
                let length = agent.read_u16().await.unwrap();
                agent.read_exact(&mut vec![0; length.into()]).await.unwrap();
                agent.write_u64(7).await.unwrap();
                send(&mut agent, Some("newer")).await.unwrap();
                assert_eq!(agent.read_u8().await.unwrap(), 1);
                assert_eq!(receive(&mut agent).await.unwrap(), None);
                agent.write_u8(1).await.unwrap();
            }
        );
        polled.unwrap();
        assert_eq!(get_win32_clipboard_text().unwrap().as_deref(), Some("newer"));
        assert_ne!(
            rig.helper.kept_back.load(Ordering::SeqCst),
            clipboard_sequence(),
            "text of the session is not a copy that stays here"
        );

        // Now the image loop goes on. It has nothing to report.
        let (exchanged, ()) = tokio::join!(exchange, async {
            assert_eq!(system.read_u8().await.unwrap(), DONE);
            assert_eq!(system.read_u32().await.unwrap(), NO_IMAGE);
            system.write_u8(1).await.unwrap();
        });
        assert!(exchanged.unwrap());

        // This thread handles no messages, and Windows would wait for the owner
        // of the text before the clipboard is emptied.
        drop(window);
        let (image, png) = sample(2);
        let write = rig.send(&png);
        rig.settle().await;
        assert_eq!(write.await.unwrap(), Ok(()));
        assert_eq!(clipboard_image(), Some(image));
    }

    #[test]
    fn image_relay_in_private_window_station() {
        run_in_child("winsvc::clipboard::tests::child");
    }

    #[test]
    #[ignore = "started by image_relay_in_private_window_station"]
    fn child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let desktop = enter_private_station();
        station_runtime(desktop).block_on(relay_scenarios(desktop));
    }

    async fn relay_scenarios(desktop: usize) {
        let mut rig = Rig::new();
        let (a, _) = sample(1);
        copy_image(&a);

        // A new grant takes a baseline: what was there before is not sent.
        rig.settle().await;
        rig.no_copy();

        // A copy on the Host desktop reaches the session as PNG, once.
        let (b, _) = sample(2);
        copy_image(&b);
        rig.settle().await;
        let (id, copy) = rig.copies.try_recv().unwrap();
        assert_eq!(id, rig.relay.image_generation());
        let LocalCopy::Image(sent) = copy else {
            panic!("{copy:?}")
        };
        assert_eq!(sent.decode().unwrap(), b);
        rig.settle().await;
        rig.no_copy();

        // An image from the session lands on the clipboard and is confirmed,
        // but is not reported back.
        let (c, c_png) = sample(3);
        let write = rig.send(&c_png);
        rig.settle().await;
        assert_eq!(write.await.unwrap(), Ok(()));
        assert_eq!(clipboard_image(), Some(c.clone()));
        rig.settle().await;
        rig.no_copy();

        // Newer text while the image is still converting: the image gives
        // way, is never written, and is not confirmed.
        let (_, d_png) = sample(4);
        rig.drain();
        rig.pause.hold();
        let write = rig.send(&d_png);
        let transaction = rig.transact();
        rig.converting.recv().await.unwrap();
        rig.helper.give_way().await;
        set_win32_clipboard_text("newer text").unwrap();
        rig.pause.release();
        let (system, user) = transaction.await.unwrap();
        system.unwrap();
        user.unwrap();
        assert!(write.await.unwrap().is_err());
        assert_eq!(
            get_win32_clipboard_text().unwrap().as_deref(),
            Some("newer text")
        );
        rig.settle().await;
        rig.no_copy();

        // The image loop has now seen the text, but it is up to the text loop.
        // Until that has passed it on, no image replaces it.
        for passed_on in [false, true] {
            let (image, png) = sample(5);
            if passed_on {
                rig.helper.passed_on(clipboard_sequence());
            }
            let write = rig.send(&png);
            rig.settle().await;
            if passed_on {
                assert_eq!(write.await.unwrap(), Ok(()));
                assert_eq!(clipboard_image(), Some(image));
            } else {
                assert_eq!(write.await.unwrap(), Err("superseded".into()));
                assert_eq!(get_win32_clipboard_text().unwrap().as_deref(), Some("newer text"));
            }
            rig.no_copy();
        }
        // Text that stays here still ends an image on its way.
        set_win32_clipboard_text("kept back").unwrap();
        rig.helper.kept_back(clipboard_sequence());
        rig.settle().await;
        assert!(matches!(rig.copies.try_recv(), Ok((_, LocalCopy::Unshared))));
        rig.settle().await;
        rig.no_copy();

        // Permission withdrawn mid-conversion: refused, the clipboard keeps
        // what the user copied meanwhile, and that copy is never sent.
        copy_image(&c);
        rig.settle().await;
        let (_, LocalCopy::Image(sent)) = rig.copies.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(sent.decode().unwrap(), c);
        let (_, e_png) = sample(5);
        rig.drain();
        rig.pause.hold();
        let write = rig.send(&e_png);
        let transaction = rig.transact();
        rig.converting.recv().await.unwrap();
        let before = clipboard_sequence();
        rig.relay.allow(false);
        let (f, _) = sample(6);
        copy_image(&f);
        rig.relay.allow(true);
        rig.pause.release();
        let (system, user) = transaction.await.unwrap();
        assert!(system.is_err() && user.is_err(), "a copy for a round that is over");
        assert!(write.await.unwrap().is_err());
        assert_ne!(clipboard_sequence(), before);
        assert_eq!(clipboard_image(), Some(f.clone()));
        rig.settle().await;
        rig.no_copy();
        let (g, _) = sample(7);
        copy_image(&g);
        rig.settle().await;
        let (_, LocalCopy::Image(sent)) = rig.copies.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(sent.decode().unwrap(), g);

        // The session cancels while the helper converts: nothing is written.
        let (_, h_png) = sample(8);
        rig.drain();
        rig.pause.hold();
        let write = rig.send(&h_png);
        let transaction = rig.transact();
        rig.converting.recv().await.unwrap();
        let before = clipboard_sequence();
        write.abort();
        assert!(write.await.unwrap_err().is_cancelled());
        rig.pause.release();
        let (system, user) = transaction.await.unwrap();
        system.unwrap();
        user.unwrap();
        assert_eq!(clipboard_sequence(), before);
        assert_eq!(clipboard_image(), Some(g.clone()));

        // The SYSTEM side gives up while the helper converts: the helper
        // never writes once it can no longer ask.
        let (_, i_png) = sample(9);
        rig.drain();
        rig.pause.hold();
        let write = rig.send(&i_png);
        let (mut system, mut user) = tokio::io::duplex(1 << 16);
        let helper = rig.helper.clone();
        let user_side = tokio::spawn(async move { helper.exchange(&mut user).await });
        let gave_up = tokio::time::timeout(
            Duration::from_millis(300),
            exchange_image(&mut system, &rig.relay),
        )
        .await;
        assert!(gave_up.is_err());
        drop(system);
        let before = clipboard_sequence();
        rig.pause.release();
        assert!(user_side.await.unwrap().is_err());
        assert!(write.await.unwrap().is_err());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(clipboard_sequence(), before);
        assert_eq!(clipboard_image(), Some(g.clone()));

        // A conversion that fails is reported and leaves the clipboard.
        let write = rig.send(&EncodedImage::from_png_bytes(damaged(&i_png)).unwrap());
        rig.settle().await;
        assert!(write.await.unwrap().is_err());
        assert_eq!(clipboard_image(), Some(g.clone()));

        // Files are not passed on, but the session hears that something newer
        // is there.
        let files = [std::path::PathBuf::from(r"C:\DeskPane\test.txt")];
        set_win32_clipboard_files(&files).unwrap();
        rig.settle().await;
        let id = rig.relay.image_generation();
        assert_eq!(rig.copies.try_recv().unwrap(), (id, LocalCopy::Unshared));
        rig.settle().await;
        rig.no_copy();

        // A copy that the session has not heard of yet wins over its image,
        // before and during the conversion.
        for during in [false, true] {
            let (theirs, _) = sample(12);
            let (_, png) = sample(13);
            rig.drain();
            rig.pause.hold();
            if !during {
                copy_image(&theirs);
            }
            let write = rig.send(&png);
                let transaction = rig.transact();
            if during {
                rig.converting.recv().await.unwrap();
                copy_image(&theirs);
            }
            rig.pause.release();
            let (system, user) = transaction.await.unwrap();
            system.unwrap();
            user.unwrap();
            assert_eq!(write.await.unwrap(), Err("superseded".into()));
            assert_eq!(clipboard_image(), Some(theirs.clone()));
            let (_, LocalCopy::Image(sent)) = rig.copies.try_recv().unwrap() else { panic!() };
            assert_eq!(sent.decode().unwrap(), theirs);
            rig.no_copy();
        }
        // The SYSTEM side goes while the helper waits for another program to
        // close the clipboard. The helper does not try again.
        set_win32_clipboard_text("theirs").unwrap();
        rig.helper.passed_on(clipboard_sequence());
        let before = clipboard_sequence();
        let (_, png) = sample(15);
        rig.drain();
        let rival = Rival::open(desktop);
        let (mut system, mut user) = tokio::io::duplex(1 << 16);
        let mut exchange = Box::pin(rig.helper.exchange(&mut user));
        let asks = tokio::select! {
            biased;
            _ = &mut exchange => panic!("done already"),
            asks = async {
                system.write_u64(id).await.unwrap();
                send_image(&mut system, Some(png.png())).await.unwrap();
                assert_eq!(system.read_u8().await.unwrap(), DONE);
                HOLD_ANSWER.store(true, Ordering::SeqCst);
                let asks = ASKED.load(Ordering::SeqCst) + 1;
                system.write_u8(1).await.unwrap();
                while ASKED.load(Ordering::SeqCst) < asks {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                asks
            } => asks,
        };
        drop(system);
        // Now it notices, before the writer has its answer.
        tokio::select! {
            biased;
            _ = &mut exchange => panic!("the writer is still waiting"),
            () = std::future::ready(()) => (),
        }
        HOLD_ANSWER.store(false, Ordering::SeqCst);
        assert!(exchange.await.is_err());
        assert_eq!(ASKED.load(Ordering::SeqCst), asks, "tried again");
        assert!(rival.close());
        assert_eq!(clipboard_sequence(), before);

        // Text of the session itself is not such a copy.
        set_win32_clipboard_text("from the session").unwrap();
        rig.helper.passed_on(clipboard_sequence());
        let (g, png) = sample(14);
        let write = rig.send(&png);
        rig.settle().await;
        assert_eq!(write.await.unwrap(), Ok(()));
        assert_eq!(clipboard_image(), Some(g));

        // Nobody wants images: the helper does not even look.
        rig.relay.want_images(false);
        let (j, _) = sample(10);
        copy_image(&j);
        let (system, user) = rig.transact().await.unwrap();
        system.unwrap();
        assert!(!user.unwrap());
        rig.relay.want_images(true);
        rig.settle().await;
        rig.no_copy();

        stale_and_hostile_peers(&mut rig).await;
        set_win32_clipboard_text("done").unwrap();
    }

    fn damaged(image: &EncodedImage) -> Vec<u8> {
        let mut png = image.png().to_vec();
        let middle = png.len() / 2;
        png[middle] ^= 0xFF;
        png
    }

    /// Speaks the helper's part by hand.
    async fn stale_and_hostile_peers(rig: &mut Rig) {
        let (_, k_png) = sample(11);

        // A copy read under an earlier generation is refused unread.
        let (mut system, mut user) = tokio::io::duplex(1 << 16);
        let relay = rig.relay.clone();
        let system_side = tokio::spawn(async move { exchange_image(&mut system, &relay).await });
        assert_ne!(user.read_u64().await.unwrap(), 0);
        assert_eq!(user.read_u32().await.unwrap(), NO_IMAGE);
        rig.relay.allow(false);
        rig.relay.allow(true);
        user.write_u32(k_png.png().len() as u32).await.unwrap();
        assert!(system_side.await.unwrap().is_err());
        rig.no_copy();

        // The SYSTEM side passes PNG bytes on without decoding them; the
        // client checks the pixels. It refuses what is not PNG, or too long.
        let corrupt = damaged(&k_png);
        for (bytes, accepted) in [(corrupt.clone(), true), (b"not a png".to_vec(), false)] {
            let (mut system, mut user) = tokio::io::duplex(1 << 16);
            // Queue the whole frame before the reader can reject its length
            // and close the pipe while the test is still writing the payload.
            send_image(&mut user, Some(&bytes)).await.unwrap();
            assert_eq!(exchange_image(&mut system, &rig.relay).await.is_ok(), accepted);
        }
        let (_, LocalCopy::Image(passed)) = rig.copies.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(&passed.png()[..], &corrupt[..]);
        assert!(passed.decode().is_err());
        rig.no_copy();
        let (mut system, mut user) = tokio::io::duplex(1 << 16);
        let relay = rig.relay.clone();
        let system_side = tokio::spawn(async move { exchange_image(&mut system, &relay).await });
        user.read_u64().await.unwrap();
        user.read_u32().await.unwrap();
        user.write_u32(CLIPBOARD_IMAGE_MAX_BYTES + 1).await.unwrap();
        assert!(system_side.await.unwrap().is_err());

        // Without images wanted, the SYSTEM side takes none.
        rig.relay.want_images(false);
        let (mut system, mut user) = tokio::io::duplex(1 << 16);
        send_image(&mut user, Some(k_png.png())).await.unwrap();
        let error = exchange_image(&mut system, &rig.relay).await.unwrap_err();
        assert_eq!(error.kind(), denied().kind());
        assert_eq!(user.read_u64().await.unwrap(), 0);
        assert_eq!(user.read_u32().await.unwrap(), NO_IMAGE);
        // The length alone suffices to reject the copy. The PNG is unread.
        user.shutdown().await.unwrap();
        let mut unread = Vec::new();
        system.read_to_end(&mut unread).await.unwrap();
        assert_eq!(unread, k_png.png().as_ref());
        rig.relay.want_images(true);
        rig.no_copy();

        // The helper refuses an image offered without a generation.
        let (mut system, mut user) = tokio::io::duplex(1 << 16);
        system.write_u64(0).await.unwrap();
        send_image(&mut system, Some(k_png.png())).await.unwrap();
        assert!(rig.helper.exchange(&mut user).await.is_err());
    }
}
