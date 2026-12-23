use std::io::{Read, Write};
use std::sync::Arc;
use std::thread;

use tokio::sync::{mpsc, oneshot};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::FileUser;

/// Chunks queued between a PTY pipe and the async side, in each direction.
const PIPE_QUEUE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

pub struct SpawnedPty {
    pub handle: Arc<dyn TerminalPty>,
    /// Bounded. Awaiting a slot pushes back on one connection only.
    pub input_tx: mpsc::Sender<Vec<u8>>,
    pub output_rx: mpsc::Receiver<Vec<u8>>,
    pub exit_rx: oneshot::Receiver<Option<i32>>,
}

/// A bounded, owned pseudo-terminal. Implementations must not inherit SYSTEM
/// or an elevated administrator token; platform spawning enforces that rule.
/// Dropping the last reference also kills the shell and its descendants.
pub trait TerminalPty: Send + Sync {
    fn resize(&self, size: PtySize) -> Result<(), String>;
    /// Kill the shell and its descendants and release the console. Idempotent.
    /// Output already produced can still be drained from `output_rx`.
    fn kill(&self);
}

/// Blocking: call from a blocking thread.
pub fn spawn(size: PtySize) -> Result<SpawnedPty, String> {
    #[cfg(unix)]
    {
        unix::spawn(size)
    }
    #[cfg(windows)]
    {
        windows::spawn(size)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = size;
        Err("terminal is unsupported on this platform".into())
    }
}

/// PTY pipes are blocking. A shell that stops reading must not stall an async
/// worker that other sessions, heartbeats and revocation depend on.
fn pump_input(mut writer: impl Write + Send + 'static) -> Result<mpsc::Sender<Vec<u8>>, String> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(PIPE_QUEUE);
    thread::Builder::new()
        .name("deskpane-pty-writer".into())
        .spawn(move || {
            while let Some(bytes) = rx.blocking_recv() {
                if writer
                    .write_all(&bytes)
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
        })
        .map_err(|e| format!("failed to start terminal writer: {e}"))?;
    Ok(tx)
}

fn pump_output(mut reader: impl Read + Send + 'static) -> Result<mpsc::Receiver<Vec<u8>>, String> {
    let (tx, rx) = mpsc::channel(PIPE_QUEUE);
    thread::Builder::new()
        .name("deskpane-pty-reader".into())
        .spawn(move || {
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.blocking_send(buffer[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| format!("failed to start terminal reader: {e}"))?;
    Ok(rx)
}

fn watch_exit(
    wait: impl FnOnce() -> Option<i32> + Send + 'static,
) -> Result<oneshot::Receiver<Option<i32>>, String> {
    let (tx, rx) = oneshot::channel();
    thread::Builder::new()
        .name("deskpane-pty-wait".into())
        .spawn(move || {
            let _ = tx.send(wait());
        })
        .map_err(|e| format!("failed to start terminal wait thread: {e}"))?;
    Ok(rx)
}
