//! Windows foreground reads. A dropped receiver cancels a queued worker
//! and every subsequent open attempt, including retries after a busy board.
use super::*;
use crate::desktop::windows::selection::BusyCursor;
use std::sync::Weak;
use tokio::sync::broadcast::{error::RecvError, Receiver};

pub(super) trait NativeSource {
    fn recognizes(&self, text: &Receiver<String>, images: Option<&Receiver<()>>) -> bool;
    fn live_text(&self, changes: &Receiver<String>) -> Option<BusyCursor> {
        BusyCursor::live(changes)
    }
    fn current(&self, kind: Kind) -> u32;
    fn text(&self, rx: &Receiver<String>) -> Option<Selection>;
    fn image(&self, rx: &Receiver<()>) -> Option<Selection>;
    fn read_image(&self, grant: u64, stamp: Selection) -> oneshot::Receiver<Option<EncodedImage>>;
    fn read_text(&self, grant: u64, stamp: Selection) -> oneshot::Receiver<Option<String>>;
}

pub(super) struct Windows(pub Weak<HostRuntime>);

impl Windows {
    fn start<T: Send + 'static>(
        &self,
        grant: u64,
        generation: fn(&ServiceClipboard) -> u64,
        read: impl FnOnce(&dyn Fn() -> bool) -> Option<T> + Send + 'static,
    ) -> oneshot::Receiver<Option<T>> {
        let runtime = self.0.clone();
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let current = || {
                grant != 0 && runtime.upgrade().is_some_and(|runtime| {
                    runtime.service_clipboard.as_ref().is_some_and(|relay| generation(relay) == grant)
                }) && !tx.is_closed()
            };
            let value = read(&current);
            let _ = tx.send(value);
        });
        rx
    }
}

impl NativeSource for Windows {
    fn recognizes(&self, text: &Receiver<String>, images: Option<&Receiver<()>>) -> bool {
        Order::for_source(text, images).is_some()
    }

    fn current(&self, kind: Kind) -> u32 { Selection::current(kind) }
    fn text(&self, rx: &Receiver<String>) -> Option<Selection> { Order::text(rx) }
    fn image(&self, rx: &Receiver<()>) -> Option<Selection> { Order::image(rx) }

    fn read_image(&self, grant: u64, stamp: Selection) -> oneshot::Receiver<Option<EncodedImage>> {
        self.start(grant, ServiceClipboard::image_generation, move |current| {
            let image = stamp.read_image(current)?;
            EncodedImage::encode(&image).ok()
        })
    }

    fn read_text(&self, grant: u64, stamp: Selection) -> oneshot::Receiver<Option<String>> {
        self.start(grant, ServiceClipboard::text_generation, move |current| stamp.read_text(current))
    }
}

#[derive(Default)]
pub(super) struct TextRetry {
    grant: u64,
    busy: Option<BusyCursor>,
    pending: Option<(Selection, oneshot::Receiver<Option<String>>)>,
}

impl TextRetry {
    pub(super) fn refresh(
        &mut self,
        grant: u64,
        source: Option<&dyn NativeSource>,
        changes: &Receiver<String>,
        captured: Option<BusyCursor>,
    ) {
        if self.grant != grant {
            self.grant = grant;
            self.pending = None;
            self.busy = source.filter(|_| grant != 0).and_then(|s| captured.or_else(|| {
                // Zero at grant or returning to the ordinary desktop. Subscribe
                // before sampling once, without replacing a known grant number.
                let mut live = s.live_text(changes)?;
                live.baseline = Selection::new(s.current(Kind::Text));
                Some(live)
            }));
        }
    }

    pub(super) async fn next(
        &mut self,
        relay: &ServiceClipboard,
        changes: &mut Receiver<String>,
        source: Option<&dyn NativeSource>,
        order: &Order,
    ) -> Option<(Result<String, RecvError>, Option<Selection>)> {
        let (Some(source), Some(busy)) = (source, &mut self.busy) else {
            let result = changes.recv().await;
            return Some((result, source.and_then(|s| s.text(changes))));
        };
        // A late window delivery can still describe private stock. If even
        // refresh had no number, consume the first verified stamp as the
        // boundary for both channels, never as a copy or a reason to read.
        let after_boundary = |baseline: &mut Option<Selection>, stamp: &Selection| {
            if let Some(first) = *baseline {
                return *stamp != first;
            }
            if Some(*stamp) == Selection::new(source.current(Kind::Text)) {
                *baseline = Some(*stamp);
            }
            false
        };
        let result = loop {
            tokio::select! {
                biased;
                _ = relay.text_invalidated.notified() => return None,
                result = changes.recv() => break result,
                text = async {
                    match &mut self.pending {
                        Some((stamp, rx)) => (*stamp, rx.await.ok().flatten()),
                        None => std::future::pending().await,
                    }
                } => {
                    self.pending = None;
                    // A failed preflight may have seen a revoked grant.
                    return text.1.map(|value| (Ok(value), Some(text.0)));
                }
                hint = busy.notices.recv() => {
                    let stamp = match hint {
                        Ok(stamp) => stamp,
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break changes.recv().await,
                    };
                    if self.grant != relay.text_generation() {
                        return None;
                    }
                    if after_boundary(&mut busy.baseline, &stamp)
                        && Some(stamp) == Selection::new(source.current(Kind::Text))
                        && !order.published(self.grant, stamp)
                        && !matches!(self.pending, Some((s, _)) if s == stamp)
                    {
                        self.pending = Some((stamp, source.read_text(self.grant, stamp)));
                    }
                }
            }
        };
        let stamp = result.as_ref().ok().and_then(|_| source.text(changes));
        if stamp.is_some() && busy.baseline.is_none() && self.grant != relay.text_generation() {
            return None;
        }
        Some((result, stamp.filter(|s| after_boundary(&mut busy.baseline, s))))
    }

    pub(super) fn cancel(&mut self) {
        self.pending = None;
    }
}
