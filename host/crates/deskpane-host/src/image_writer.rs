//! Puts images on the local clipboard without holding up anything newer.

use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};
use tokio::task::JoinHandle;

const WAITING: u8 = 0;
const WRITING: u8 = 1;
const CANCELLED: u8 = 2;

type Job = JoinHandle<Result<(), String>>;

/// Converting a large image takes a while, replacing the clipboard does not.
/// Newer content cancels the first part and waits for the second, so that the
/// newer content always ends up on the clipboard.
#[derive(Default)]
pub struct ImageWriter {
    job: Option<(Arc<AtomicU8>, Job)>,
}

impl ImageWriter {
    /// Runs `write` on a worker. `write` must call its argument right before
    /// it replaces the clipboard, and give up if that returns false.
    pub fn start(
        &mut self,
        write: impl FnOnce(&(dyn Fn() -> bool + Sync)) -> Result<(), String> + Send + 'static,
    ) {
        self.cancel();
        let phase = Arc::new(AtomicU8::new(WAITING));
        let own = phase.clone();
        let job = tokio::task::spawn_blocking(move || {
            write(&|| {
                own.compare_exchange(WAITING, WRITING, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            })
        });
        self.job = Some((phase, job));
    }

    /// Never resolves while nothing is being written. Safe to drop and call
    /// again.
    pub async fn finished(&mut self) -> Result<(), String> {
        let Some((_, job)) = &mut self.job else {
            return std::future::pending().await;
        };
        let result = job.await;
        self.job = None;
        result.unwrap_or_else(|error| Err(error.to_string()))
    }

    /// Makes room for newer content. Returns the result if the image had
    /// already started to replace the clipboard.
    pub async fn give_way(&mut self) -> Option<Result<(), String>> {
        if self.cancel() {
            return None;
        }
        Some(self.finished().await)
    }

    /// True if nothing was, or will be, written.
    fn cancel(&mut self) -> bool {
        let Some((phase, _)) = &self.job else {
            return true;
        };
        let stopped = phase
            .compare_exchange(WAITING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if stopped {
            self.job = None;
        }
        stopped
    }
}

impl Drop for ImageWriter {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Mutex};

    #[tokio::test]
    async fn newer_content_cancels_the_conversion_but_waits_for_the_write() {
        let clipboard = Arc::new(Mutex::new("old"));
        let mut writer = ImageWriter::default();
        for started in [false, true] {
            *clipboard.lock().unwrap() = "old";
            let (ready_tx, ready) = tokio::sync::oneshot::channel();
            let (go, wait) = mpsc::channel::<()>();
            let target = clipboard.clone();
            writer.start(move |current| {
                if started && !current() {
                    return Err("superseded".into());
                }
                ready_tx.send(()).unwrap();
                wait.recv().unwrap();
                if !started && !current() {
                    return Err("superseded".into());
                }
                *target.lock().unwrap() = "image";
                Ok(())
            });
            ready.await.unwrap();
            if started {
                go.send(()).unwrap();
                assert_eq!(writer.give_way().await, Some(Ok(())));
                assert_eq!(*clipboard.lock().unwrap(), "image");
            } else {
                assert_eq!(writer.give_way().await, None);
                *clipboard.lock().unwrap() = "text";
                go.send(()).unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                assert_eq!(*clipboard.lock().unwrap(), "text");
            }
        }
        assert_eq!(writer.give_way().await, None);
    }
}
