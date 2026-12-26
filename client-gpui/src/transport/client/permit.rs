//! Copies wait here even after they left the queue, since the network may be
//! slow. Whoever hands their bytes to the connection asks again right then.
use super::*;
use crate::model::clipboard_owner::Attempt;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::watch,
    time::{Sleep, sleep},
};

/// A legitimate owner can take longer than one recheck to collect file
/// metadata. Bound the wait because input shares this stream. A lost claim
/// or revoked grant still ends the attempt immediately.
const VERIFY_LIMIT: Duration = Duration::from_millis(500);
const CLAIM_RECHECK: Duration = Duration::from_millis(50);
const LOCK_PAUSE: Duration = Duration::from_millis(1);

/// What a copy leaves under. Never valid again once it ended.
#[derive(Clone)]
pub(super) struct Permit {
    pub claim: Option<Arc<Claim>>,
    pub grant: watch::Receiver<()>,
}

enum Submitted {
    Asked(Poll<io::Result<usize>>),
    Busy,
    Over,
}

/// What became of a copy that left the queue.
#[derive(Debug, PartialEq)]
pub(super) enum Left {
    Yes,
    /// Not a single byte did, and none will.
    Over,
    /// The same, because authorization could not be verified in time.
    InDoubt,
}

/// Serialize the first accepted byte with cancellation. Once the header has
/// started, the writer must finish this frame before appending any cleanup.
pub(super) async fn send_control(
    out: &Mutex<DesktopOutbound>, writer: &mut (impl AsyncWrite + Unpin),
    msg: &WireMessage, current: impl Fn() -> bool,
) -> Result<Left, deskpane_protocol::FrameError> {
    let bytes = deskpane_protocol::framing::encode_frame(msg)?;
    let first = std::future::poll_fn(|cx| {
        let _guard = out.lock();
        if !current() && !is_cleanup(&msg.body) {
            return Poll::Ready(Ok(None));
        }
        Pin::new(&mut *writer).poll_write(cx, &bytes).map(|n| n.map(Some))
    }).await?;
    let Some(n) = first else { return Ok(Left::Over) };
    if n == 0 {
        return Err(io::Error::from(io::ErrorKind::WriteZero).into());
    }
    writer.write_all(&bytes[n..]).await?;
    writer.flush().await?;
    Ok(Left::Yes)
}

impl Permit {
    /// Gives bytes to the connection, which takes them or not, but does not
    /// wait. Meanwhile nobody can take the clipboard or end the grant, so each
    /// takeover is either before the bytes or after them.
    fn submit<S: AsyncWrite + Unpin>(
        &self, out: &Mutex<DesktopOutbound>, stream: &mut S, cx: &mut Context<'_>, bytes: &[u8],
    ) -> Submitted {
        let held = match self.claim.as_ref().map(|claim| claim.try_hold()) {
            None => None,
            Some(Attempt::Held(held)) => Some(held),
            Some(Attempt::Busy) => return Submitted::Busy,
            Some(Attempt::Lost) => return Submitted::Over,
        };
        let Some(mut out) = out.try_lock() else { return Submitted::Busy };
        if self.grant.has_changed().is_err() {
            return Submitted::Over;
        }
        #[cfg(test)]
        super::handover::registration::before_write();
        let sent = Pin::new(stream).poll_write(cx, bytes);
        drop(held);
        // Retire the in-progress flag under the same lock as withdrawal.
        // Pixel transfers on their own streams can run at the same time.
        if matches!(sent, Poll::Ready(Ok(n)) if n == bytes.len())
            && out.writing_text.is_some()
            && out.text_grant.as_ref().is_some_and(|tx| self.grant.same_channel(&tx.subscribe()))
        {
            out.writing_text = None;
        }
        Submitted::Asked(sent)
    }

    /// A short write commits only its prefix. Once any byte has left,
    /// dropping the rest also means abandoning this framed stream.
    pub async fn send<S: AsyncWrite + Unpin>(
        &self, out: &Mutex<DesktopOutbound>, stream: &mut S, mut frame: &[u8], draining: &AtomicBool,
    ) -> io::Result<Left> {
        let mut grant = self.grant.clone();
        let mut busy = None;
        let mut started = false;
        while !frame.is_empty() {
            // Wake on withdrawal even if the writer never becomes ready.
            let submitted = tokio::select! {
                biased;
                _ = grant.changed() => Submitted::Over,
                result = std::future::poll_fn(|cx| {
                    // Another complete notice may already be waiting. Never
                    // submit a fragment on a fairness poll. Use the same
                    // bounded wait as for a claim we cannot verify yet.
                    if draining.load(Ordering::Relaxed) {
                        return Poll::Ready(Submitted::Busy);
                    }
                    match self.submit(out, stream, cx, frame) {
                        Submitted::Asked(Poll::Pending) => {
                            busy = None;
                            Poll::Pending
                        }
                        submitted => Poll::Ready(submitted),
                    }
                }) => result,
                // Other processes cannot wake this task when they take the
                // claim. Recheck even if the socket stays full indefinitely.
                _ = sleep(CLAIM_RECHECK), if self.claim.is_some() => continue,
            };
            let lost = match submitted {
                Submitted::Asked(Poll::Ready(sent)) => {
                    let sent = sent?;
                    if sent == 0 {
                        return Err(io::ErrorKind::WriteZero.into());
                    }
                    frame = &frame[sent..];
                    started = true;
                    busy = None;
                    if !frame.is_empty() {
                        // Poll the reader before submitting another fragment.
                        tokio::task::yield_now().await;
                    }
                    continue;
                }
                Submitted::Over => Left::Over,
                _ if busy.get_or_insert_with(Instant::now).elapsed() < VERIFY_LIMIT => {
                    sleep(LOCK_PAUSE).await;
                    continue;
                }
                _ => Left::InDoubt,
            };
            if started {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            return Ok(lost);
        }
        stream.flush().await?;
        Ok(Left::Yes)
    }
}

/// For the pixels of one image, on a connection of their own. That the Host
/// accepted an image says nothing about later, and every connection, pause and
/// full buffer takes time. The Host drops an image that did not arrive
/// completely.
pub(super) struct WhilePermitted<'a, S> {
    stream: &'a mut S,
    permit: Permit,
    out: &'a Mutex<DesktopOutbound>,
    pause: Option<Pin<Box<Sleep>>>,
}

impl<'a, S> WhilePermitted<'a, S> {
    pub fn new(stream: &'a mut S, permit: Permit, out: &'a Mutex<DesktopOutbound>) -> Self {
        Self { stream, permit, out, pause: None }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WhilePermitted<'_, S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        loop {
            if let Some(pause) = &mut this.pause {
                ready!(pause.as_mut().poll(cx));
                this.pause = None;
            }
            match this.permit.submit(this.out, this.stream, cx, bytes) {
                Submitted::Asked(sent) => return sent,
                Submitted::Over => return Poll::Ready(Err(io::ErrorKind::PermissionDenied.into())),
                // `send_image` gives up if this takes too long.
                Submitted::Busy => this.pause = Some(Box::pin(sleep(LOCK_PAUSE))),
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream).poll_shutdown(cx)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for WhilePermitted<'_, S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, into: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream).poll_read(cx, into)
    }
}
