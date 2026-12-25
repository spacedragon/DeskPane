//! Pass through the real QUIC control stream, observing successful writes.
//! A Host rejection alone would not prove that a stale update stayed local.
use super::transport::{
    BoxFuture, BoxedHostStream, ConnectedTransport, HostTransport, IrohTransport, TransportError,
    TransportTarget,
};
use deskpane_protocol::{MessageBody, framing::decode_frame};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, ready},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;

#[derive(Default, Clone)]
pub(super) struct Updates {
    pub(super) images: Arc<Mutex<Vec<String>>>,
    pub(super) answers: Arc<Mutex<Vec<deskpane_protocol::ClipboardImageAck>>>,
    pub(super) streams: Arc<Mutex<Vec<String>>>,
    pub(super) stop_upload: Arc<Mutex<Option<Option<std::task::Waker>>>>,
    ids: Arc<Mutex<Vec<String>>>,
    // Record only the negotiated flags. Never retain the Hello or identity.
    pub(super) image_advertised: Arc<Mutex<Option<bool>>>,
    pub(super) clipboard_advertised: Arc<Mutex<Option<bool>>>,
    pub(super) paste_writes: Arc<Mutex<usize>>,
    expected: Arc<Mutex<Option<uuid::Uuid>>>,
    held: Arc<Mutex<Option<Option<std::task::Waker>>>>,
    pub(super) echoes: Arc<Mutex<Vec<u64>>>,
    echo_pause: Arc<Mutex<Option<Pause>>>,
    pause: Arc<Mutex<Option<Pause>>>,
}

struct Pause {
    header: Option<std::sync::mpsc::Sender<()>>,
    remaining_header: usize,
    release: oneshot::Receiver<()>,
}

impl Updates {
    // Delay transport reads without changing, injecting or dropping frames.
    #[allow(dead_code)]
    pub(super) fn hold_reads(&self, hold: bool) {
        let mut held = self.held.lock().unwrap();
        if hold {
            assert!(held.replace(None).is_none());
        } else if let Some(waker) = held.take().unwrap() {
            waker.wake();
        }
    }

    #[allow(dead_code)]
    pub(super) fn split_echo(&self) -> (std::sync::mpsc::Receiver<()>, oneshot::Sender<()>) {
        let barrier = self.split_next();
        *self.echo_pause.lock().unwrap() = self.pause.lock().unwrap().take();
        barrier
    }

    // Match the synthetic marker in memory. No clipboard values go to logs.
    #[allow(dead_code)]
    pub(super) fn marker(&self) -> String {
        let marker = uuid::Uuid::new_v4();
        *self.expected.lock().unwrap() = Some(marker);
        marker.to_string()
    }

    // Only the controller fixture needs a deliberately split frame.
    #[allow(dead_code)]
    pub(super) fn split_next(&self) -> (std::sync::mpsc::Receiver<()>, oneshot::Sender<()>) {
        let (header, written) = std::sync::mpsc::channel();
        let (resume, release) = oneshot::channel();
        *self.pause.lock().unwrap() = Some(Pause {
            header: Some(header),
            remaining_header: 4,
            release,
        });
        (written, resume)
    }

    #[allow(dead_code)]
    pub(super) fn count(&self) -> usize {
        self.ids.lock().unwrap().len()
    }

    pub(super) fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.ids.lock().unwrap())
    }
}

pub(super) struct Observed(pub Arc<IrohTransport>, pub Updates);

impl HostTransport for Observed {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let mut link = self.0.connect(target).await?;
            link.stream = Box::new(Stream {
                inner: link.stream,
                remaining: 0,
                raw: false,
                answer: None,
                sent: 0,
                update: None,
                paused: None,
                paste: false,
                echo: None,
                updates: self.1.clone(),
            });
            Ok(link)
        })
    }
}

struct Stream {
    inner: BoxedHostStream,
    raw: bool,
    answer: Option<deskpane_protocol::ClipboardImageAck>,
    sent: usize,
    remaining: usize,
    update: Option<String>,
    paused: Option<Pause>,
    paste: bool,
    echo: Option<u64>,
    updates: Updates,
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let updates = self.updates.clone();
        let mut held = updates.held.lock().unwrap();
        if let Some(w) = held.as_mut() {
            *w = Some(cx.waker().clone());
            return Poll::Pending;
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.raw && self.remaining == 0 {
            if self.sent == 0 && self.updates.stop_upload.lock().unwrap().is_some() {
                let n =
                    ready!(Pin::new(&mut self.inner).poll_write(cx, &buf[..buf.len().min(1024)]))?;
                self.sent += n;
                return Poll::Ready(Ok(n));
            }
            if let Some(waker) = self.updates.stop_upload.lock().unwrap().as_mut() {
                *waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            return Pin::new(&mut self.inner).poll_write(cx, buf);
        }
        // write_message starts write_all with one complete encoded frame.
        // Retain only its update ID across short writes, never frame contents.
        if self.remaining == 0 {
            self.remaining = buf.len();
            let body = decode_frame(buf).unwrap().body;
            if let MessageBody::ClipboardImageOffer(offer) = &body {
                self.updates
                    .images
                    .lock()
                    .unwrap()
                    .push(offer.update_id.clone());
            }
            if let MessageBody::ClipboardImageAck(ack) = &body {
                self.answer = Some(ack.clone());
            }
            if let MessageBody::Hello(hello) = &body {
                if let Some(deskpane_protocol::SessionRequest::ClipboardImage {
                    update_id, ..
                }) = &hello.session
                {
                    self.raw = true;
                    self.updates.streams.lock().unwrap().push(update_id.clone());
                }
                let c = &hello.capabilities;
                *self.updates.image_advertised.lock().unwrap() = Some(c.clipboard_image);
                *self.updates.clipboard_advertised.lock().unwrap() = Some(
                    c.clipboard_text
                        || c.clipboard_image
                        || c.file_clipboard
                        || c.file_clipboard_state
                        || c.clipboard_policy.is_some(),
                );
            }
            self.paste = matches!(&body, MessageBody::InputEvent(event)
            if matches!(event.event, deskpane_protocol::InputEvent::Key {
                key: deskpane_protocol::KeyCode::KeyV, pressed: true, ..
            }));
            if let MessageBody::ClipboardPolicy { generation } = body {
                self.echo = Some(generation);
                let pause = self.updates.echo_pause.lock().unwrap().take();
                self.paused = pause;
            }
            if let MessageBody::ClipboardUpdate(update) = body {
                if let Some(expected) = self.updates.expected.lock().unwrap().take() {
                    assert!(
                        update.text == expected.to_string(),
                        "different selection on wire"
                    );
                }
                self.update = Some(update.update_id);
                let pause = self.updates.pause.lock().unwrap().take();
                self.paused = pause;
            }
        }
        let mut bytes = buf;
        if let Some(pause) = self.paused.as_mut() {
            if pause.header.is_some() {
                bytes = &buf[..pause.remaining_header];
            } else {
                ready!(Pin::new(&mut pause.release).poll(cx)).unwrap();
                self.paused = None;
            }
        }
        let n = ready!(Pin::new(&mut self.inner).poll_write(cx, bytes))?;
        if let Some(pause) = self.paused.as_mut() {
            pause.remaining_header -= n;
            if pause.remaining_header == 0 {
                pause.header.take().unwrap().send(()).unwrap();
            }
        }
        self.remaining -= n;
        if self.remaining == 0
            && let Some(ack) = self.answer.take()
        {
            self.updates.answers.lock().unwrap().push(ack);
        }
        if self.remaining == 0
            && let Some(g) = self.echo.take()
        {
            self.updates.echoes.lock().unwrap().push(g);
        }
        if self.remaining == 0 && self.paste {
            *self.updates.paste_writes.lock().unwrap() += 1;
        }
        if self.remaining == 0
            && let Some(id) = self.update.take()
        {
            self.updates.ids.lock().unwrap().push(id);
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
