//! Keep stderr (including a redirected file or pipe) off media threads.
use deskpane_media_win::pipeline::monotonic_us;
use std::io::{self, Write};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender},
    Arc, Weak,
};
use std::time::Duration;

const CAPACITY: usize = 1024;
const MAX_RECORD: usize = 64 * 1024;

struct Queue {
    tx: SyncSender<Vec<u8>>,
    dropped: Arc<AtomicU64>,
}

#[derive(Clone)]
pub(crate) struct Writer(Weak<Queue>);

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // fmt submits one formatted event per write_all. Consume the entire
        // record even on overflow so the caller never retries or logs an error.
        if let Some(q) = self.0.upgrade() {
            if bytes.len() > MAX_RECORD || q.tx.try_send(bytes.to_vec()).is_err() {
                q.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct Guard {
    queue: Option<Arc<Queue>>,
    done: Receiver<()>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        // The global subscriber lives forever. Disconnect it and give queued
        // diagnostics a chance to drain, even if the output has stopped.
        self.queue.take();
        let _ = self.done.recv_timeout(Duration::from_millis(250));
    }
}

pub(crate) fn start(mut output: impl Write + Send + 'static) -> io::Result<(Writer, Guard)> {
    let (tx, rx) = mpsc::sync_channel(CAPACITY);
    let (finished, done) = mpsc::channel();
    let dropped = Arc::new(AtomicU64::new(0));
    let queue = Arc::new(Queue {
        tx,
        dropped: dropped.clone(),
    });
    std::thread::Builder::new()
        .name("host-log".into())
        .spawn(move || {
            for record in rx {
                let before = tracing::enabled!(target: "video_timing", tracing::Level::TRACE)
                    .then(monotonic_us);
                let result = output.write_all(&record);
                if result.is_err() {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                // Never recurse through tracing from its own output thread.
                if let Some(before) = before {
                    let after = monotonic_us();
                    if after - before >= 20_000 {
                        let _ = writeln!(
                            output,
                            "host_log slow_write begin_us={before} end_us={after}"
                        );
                    }
                }
                let count = dropped.swap(0, Ordering::Relaxed);
                if count != 0 && writeln!(output, "host_log dropped={count}").is_err() {
                    dropped.fetch_add(count, Ordering::Relaxed);
                }
            }
            let _ = output.flush();
            let _ = finished.send(());
        })?;
    Ok((
        Writer(Arc::downgrade(&queue)),
        Guard {
            queue: Some(queue),
            done,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Blocked {
        output: Vec<u8>,
        entered: mpsc::Sender<()>,
        release: Receiver<()>,
        flushed: mpsc::Sender<Vec<u8>>,
    }

    impl Write for Blocked {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.output.is_empty() {
                self.entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed.send(std::mem::take(&mut self.output)).unwrap();
            Ok(())
        }
    }

    #[test]
    fn a_stuck_sink_drops_whole_records_and_reports_loss_on_recovery() {
        let (entered, ready) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let (flushed, output) = mpsc::channel();
        let (mut log, guard) = start(Blocked {
            output: Vec::new(),
            entered,
            release,
            flushed,
        })
        .unwrap();
        log.write_all(b"first\n").unwrap();
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        log.write_all(&vec![0; MAX_RECORD + 1]).unwrap();
        for _ in 0..CAPACITY {
            log.write_all(b"kept\n").unwrap();
        }
        log.write_all(b"overflow\n").unwrap();
        resume.send(()).unwrap();
        drop(guard);
        let bytes = output.recv_timeout(Duration::from_secs(5)).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("first\n"));
        assert!(text.contains("host_log dropped=2\n"));
        assert_eq!(text.matches("kept\n").count(), CAPACITY);
        assert!(!text.contains("overflow"));
    }
}
