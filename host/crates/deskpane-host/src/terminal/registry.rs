//! Terminals that outlive their connection, and the bounded output they keep.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use deskpane_protocol::{
    ErrorCode, TerminalWelcome, TERMINAL_MAX_OUTPUT_CHUNK_BYTES, TERMINAL_REPLAY_BUFFER_BYTES,
};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use uuid::Uuid;

use super::pty;

/// Running shells one paired identity may hold, attached or not.
pub const MAX_TERMINALS_PER_CLIENT: usize = 16;
const MAX_TERMINALS: usize = 64;
/// An attached client that falls this far behind slows its own shell down
/// instead of losing output. Less than the replay buffer by design.
const MAX_UNDELIVERED_BYTES: usize = TERMINAL_REPLAY_BUFFER_BYTES / 2;
pub(super) const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(3);

pub type Rejection = (ErrorCode, String);

#[derive(Clone)]
pub struct TerminalRegistry {
    inner: Arc<RegistryInner>,
}

struct RegistryInner {
    sessions: Mutex<HashMap<String, Arc<TerminalInstance>>>,
    retention: Duration,
}

pub(super) struct TerminalInstance {
    pub id: String,
    client_id: String,
    pty: Arc<dyn pty::TerminalPty>,
    pub input_tx: mpsc::Sender<Vec<u8>>,
    state: Mutex<InstanceState>,
    /// Bumped whenever there is new output or an exit to read.
    output_tx: watch::Sender<u64>,
    attachment_tx: watch::Sender<u64>,
    room: Notify,
}

struct InstanceState {
    chunks: VecDeque<OutputChunk>,
    buffered_bytes: usize,
    next_seq: u64,
    /// Last sequence handed to the attached client's connection.
    delivered_seq: u64,
    undelivered_bytes: usize,
    exit: Option<ExitSnapshot>,
    attached: Option<u64>,
    size: pty::PtySize,
    detached_at: Option<Instant>,
    next_attachment: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OutputChunk {
    pub seq: u64,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(super) struct ExitSnapshot {
    pub exit_code: Option<i32>,
    pub reason: String,
}

/// Detaches on drop, so a connection cancelled at any await still starts the
/// expiry of its terminal.
pub(super) struct Attachment {
    registry: TerminalRegistry,
    pub instance: Arc<TerminalInstance>,
    pub id: u64,
    /// Last output the client already had when it attached.
    pub resume_after: u64,
    pub welcome: TerminalWelcome,
    pub output_rx: watch::Receiver<u64>,
    pub attachment_rx: watch::Receiver<u64>,
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if self.instance.detach(self.id) {
            self.registry.schedule_expiry(&self.instance.id);
        }
    }
}

impl TerminalRegistry {
    pub fn new(retention: Duration) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                sessions: Mutex::new(HashMap::new()),
                retention,
            }),
        }
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<String, Arc<TerminalInstance>>> {
        self.inner.sessions.lock().unwrap()
    }

    /// Terminals still held, including ones waiting for a reconnect and
    /// recently exited ones whose final output may be replayed.
    pub fn session_count(&self) -> usize {
        self.sessions().len()
    }

    /// Terminals whose shell is still running.
    pub fn running_count(&self) -> usize {
        self.sessions()
            .values()
            .filter(|i| i.exit().is_none())
            .count()
    }

    /// Count live shells only. Exited sessions can still have replay data.
    pub(crate) fn live_counts(&self) -> (usize, usize) {
        let mut counts = (0, 0);
        for instance in self.sessions().values() {
            let state = instance.state.lock().unwrap();
            if state.exit.is_none() {
                if state.attached.is_some() {
                    counts.0 += 1;
                } else {
                    counts.1 += 1;
                }
            }
        }
        counts
    }

    pub(super) fn check_capacity(&self, client_id: &str) -> Result<(), Rejection> {
        Self::capacity(&self.sessions(), client_id)
    }

    fn capacity(
        sessions: &HashMap<String, Arc<TerminalInstance>>,
        client_id: &str,
    ) -> Result<(), Rejection> {
        let own = sessions
            .values()
            .filter(|i| i.client_id == client_id && i.exit().is_none())
            .count();
        if own >= MAX_TERMINALS_PER_CLIENT || sessions.len() >= MAX_TERMINALS {
            return Err((
                ErrorCode::TerminalUnavailable,
                format!(
                    "too many open terminals; close one first (limit {MAX_TERMINALS_PER_CLIENT} per device)"
                ),
            ));
        }
        Ok(())
    }

    pub(super) fn register(
        &self,
        client_id: &str,
        size: pty::PtySize,
        spawned: pty::SpawnedPty,
    ) -> Result<Arc<TerminalInstance>, Rejection> {
        let instance = Arc::new(TerminalInstance {
            id: format!("term_{}", Uuid::new_v4()),
            client_id: client_id.to_string(),
            pty: spawned.handle,
            input_tx: spawned.input_tx,
            state: Mutex::new(InstanceState {
                chunks: VecDeque::new(),
                buffered_bytes: 0,
                next_seq: 1,
                delivered_seq: 0,
                undelivered_bytes: 0,
                exit: None,
                attached: None,
                size,
                detached_at: Some(Instant::now()),
                next_attachment: 0,
            }),
            output_tx: watch::channel(0).0,
            attachment_tx: watch::channel(0).0,
            room: Notify::new(),
        });
        {
            let mut sessions = self.sessions();
            Self::capacity(&sessions, client_id)?;
            sessions.insert(instance.id.clone(), instance.clone());
        }
        tokio::spawn(collect_output(
            self.clone(),
            instance.clone(),
            spawned.output_rx,
            spawned.exit_rx,
        ));
        Ok(instance)
    }

    pub(super) fn get_owned(
        &self,
        client_id: &str,
        session_id: &str,
    ) -> Option<Arc<TerminalInstance>> {
        self.sessions()
            .get(session_id)
            .filter(|i| i.client_id == client_id && !i.expired(self.inner.retention))
            .cloned()
    }

    fn close_where(&self, mut matches: impl FnMut(&TerminalInstance) -> bool) -> usize {
        let mut removed = Vec::new();
        self.sessions().retain(|_, instance| {
            let close = matches(instance);
            if close {
                removed.push(instance.clone());
            }
            !close
        });
        for instance in &removed {
            instance.terminate();
        }
        removed.len()
    }

    pub fn close(&self, client_id: &str, session_id: &str) -> bool {
        self.close_where(|i| i.id == session_id && i.client_id == client_id) != 0
    }

    /// End every terminal of one identity, including detached ones.
    pub fn close_client(&self, client_id: &str) -> usize {
        self.close_where(|i| i.client_id == client_id)
    }

    /// The local user disconnected or paused remote control, or the Host stops.
    pub fn close_all(&self) -> usize {
        self.close_where(|_| true)
    }

    fn schedule_expiry(&self, session_id: &str) {
        // Absent only while the runtime itself is being torn down, which
        // drops the registry and with it every shell.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let registry = self.clone();
        let session_id = session_id.to_string();
        handle.spawn(async move {
            let retention = registry.inner.retention;
            tokio::time::sleep(retention).await;
            if registry.close_where(|i| i.id == session_id && i.expired(retention)) != 0 {
                tracing::info!(session_id, "detached terminal expired");
            }
        });
    }

    pub(super) fn attach(
        &self,
        instance: Arc<TerminalInstance>,
        size: pty::PtySize,
        resume_after: Option<u64>,
    ) -> Result<Attachment, Rejection> {
        let after = resume_after.unwrap_or(0);
        let (attachment, lost_output) = {
            let mut state = instance.state.lock().unwrap();
            if after >= state.next_seq {
                return Err((
                    ErrorCode::InvalidMessage,
                    "terminal output sequence is ahead of this Host".into(),
                ));
            }
            state.next_attachment += 1;
            let id = state.next_attachment;
            state.attached = Some(id);
            state.detached_at = None;
            state.delivered_seq = after;
            state.undelivered_bytes = state
                .chunks
                .iter()
                .filter(|c| c.seq > after)
                .map(|c| c.bytes.len())
                .sum();
            let buffer_start_seq = state.first_seq();
            // Wakes the connection this one replaces.
            instance.attachment_tx.send_replace(id);
            let attachment = Attachment {
                registry: self.clone(),
                id,
                resume_after: after,
                welcome: TerminalWelcome {
                    session_id: instance.id.clone(),
                    resumed: resume_after.is_some(),
                    cols: size.cols,
                    rows: size.rows,
                    retention_ms: self.inner.retention.as_millis() as u64,
                    buffer_start_seq,
                    next_output_seq: state.next_seq,
                },
                output_rx: instance.output_tx.subscribe(),
                attachment_rx: instance.attachment_tx.subscribe(),
                instance: instance.clone(),
            };
            (attachment, after + 1 < buffer_start_seq)
        };
        instance.room.notify_waiters();
        if instance.exit().is_none() {
            if lost_output && size.rows > 1 {
                // A size change makes the screen be drawn again instead of
                // patching a grid the client no longer has.
                instance.try_resize(pty::PtySize {
                    rows: size.rows - 1,
                    ..size
                });
            }
            instance.try_resize(size);
        }
        Ok(attachment)
    }
}

impl InstanceState {
    fn first_seq(&self) -> u64 {
        self.chunks.front().map_or(self.next_seq, |c| c.seq)
    }

    fn has_room(&self) -> bool {
        // Nobody attached: the shell keeps running and old output is dropped.
        self.attached.is_none() || self.undelivered_bytes < MAX_UNDELIVERED_BYTES
    }

    fn append(&mut self, bytes: &[u8]) {
        for part in bytes.chunks(TERMINAL_MAX_OUTPUT_CHUNK_BYTES) {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.buffered_bytes += part.len();
            self.undelivered_bytes += part.len();
            self.chunks.push_back(OutputChunk {
                seq,
                bytes: part.to_vec(),
            });
        }
        while self.buffered_bytes > TERMINAL_REPLAY_BUFFER_BYTES {
            // has_room() bounds what an attached client can have outstanding,
            // apart from one read already in progress. Never drop that.
            let keep = self.attached.is_some() && self.first_seq() > self.delivered_seq;
            let Some(oldest) = (!keep).then(|| self.chunks.pop_front()).flatten() else {
                break;
            };
            self.buffered_bytes -= oldest.bytes.len();
            if oldest.seq > self.delivered_seq {
                self.undelivered_bytes -= oldest.bytes.len();
            }
        }
    }

    /// The next chunk after `seq`, and whether older output was dropped.
    fn next_after(&self, seq: u64) -> Option<(OutputChunk, bool)> {
        let truncated = seq + 1 < self.first_seq();
        let mut chunk = self.chunks.iter().find(|c| c.seq > seq)?.clone();
        if truncated {
            drop_partial_sequence(&mut chunk.bytes);
        }
        Some((chunk, truncated))
    }

    fn delivered(&mut self, seq: u64) {
        let sent: usize = self
            .chunks
            .iter()
            .filter(|c| c.seq > self.delivered_seq && c.seq <= seq)
            .map(|c| c.bytes.len())
            .sum();
        self.undelivered_bytes = self.undelivered_bytes.saturating_sub(sent);
        self.delivered_seq = self.delivered_seq.max(seq);
    }
}

/// Chunk edges are arbitrary. After a gap, start at the first line or escape
/// so that the tail of a cut UTF-8 or control sequence is not printed.
fn drop_partial_sequence(bytes: &mut Vec<u8>) {
    let start = bytes
        .iter()
        .position(|b| matches!(b, b'\n' | 0x1b))
        .or_else(|| bytes.iter().position(|b| b & 0xc0 != 0x80))
        .unwrap_or(bytes.len());
    bytes.drain(..start);
}

impl TerminalInstance {
    fn append_output(&self, bytes: &[u8]) {
        self.state.lock().unwrap().append(bytes);
        self.wake_reader();
    }

    fn wake_reader(&self) {
        self.output_tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    async fn wait_for_room(&self) {
        loop {
            let notified = self.room.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().unwrap().has_room() {
                return;
            }
            notified.await;
        }
    }

    pub fn next_after(&self, seq: u64) -> Option<(OutputChunk, bool)> {
        self.state.lock().unwrap().next_after(seq)
    }

    pub fn delivered(&self, attachment_id: u64, seq: u64) {
        {
            let mut state = self.state.lock().unwrap();
            if state.attached != Some(attachment_id) {
                return;
            }
            state.delivered(seq);
        }
        self.room.notify_waiters();
    }

    pub fn exit(&self) -> Option<ExitSnapshot> {
        self.state.lock().unwrap().exit.clone()
    }

    pub fn is_attached(&self, attachment_id: u64) -> bool {
        self.state.lock().unwrap().attached == Some(attachment_id)
    }

    fn expired(&self, retention: Duration) -> bool {
        let state = self.state.lock().unwrap();
        state.attached.is_none()
            && state
                .detached_at
                .is_some_and(|at| at.elapsed() >= retention)
    }

    fn detach(&self, attachment_id: u64) -> bool {
        {
            let mut state = self.state.lock().unwrap();
            if state.attached != Some(attachment_id) {
                return false;
            }
            state.attached = None;
            state.detached_at = Some(Instant::now());
        }
        self.room.notify_waiters();
        true
    }

    fn terminate(&self) {
        self.pty.kill();
        self.room.notify_waiters();
    }

    /// Unchanged sizes are skipped: ConPTY answers every resize with a full
    /// repaint, which would resend what a resuming client already shows.
    pub fn try_resize(&self, size: pty::PtySize) {
        let mut state = self.state.lock().unwrap();
        if std::mem::replace(&mut state.size, size) == size {
            return;
        }
        if let Err(error) = self.pty.resize(size) {
            tracing::debug!(session_id = %self.id, %error, "terminal resize failed");
        }
    }

    /// Returns whether nobody is attached to receive the exit.
    fn finish(&self, exit: ExitSnapshot) -> bool {
        let detached = {
            let mut state = self.state.lock().unwrap();
            state.exit = Some(exit);
            if state.attached.is_none() {
                state.detached_at = Some(Instant::now());
            }
            state.attached.is_none()
        };
        self.wake_reader();
        detached
    }
}

async fn collect_until_eof(instance: &TerminalInstance, output_rx: &mut mpsc::Receiver<Vec<u8>>) {
    loop {
        instance.wait_for_room().await;
        match output_rx.recv().await {
            Some(bytes) => instance.append_output(&bytes),
            None => return,
        }
    }
}

async fn collect_output(
    registry: TerminalRegistry,
    instance: Arc<TerminalInstance>,
    mut output_rx: mpsc::Receiver<Vec<u8>>,
    mut exit_rx: oneshot::Receiver<Option<i32>>,
) {
    let exited = tokio::select! {
        code = &mut exit_rx => Some(code),
        () = collect_until_eof(&instance, &mut output_rx) => None,
    };
    let exit_code = match exited {
        Some(code) => code,
        None => exit_rx.await,
    };
    // The shell is gone. End whatever it left running and close the console,
    // which lets the final output reach end-of-file.
    instance.pty.kill();
    let _ = tokio::time::timeout(
        DRAIN_AFTER_EXIT,
        collect_until_eof(&instance, &mut output_rx),
    )
    .await;
    if instance.finish(ExitSnapshot {
        exit_code: exit_code.ok().flatten(),
        reason: "deskpane:process_exited".into(),
    }) {
        registry.schedule_expiry(&instance.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> InstanceState {
        InstanceState {
            chunks: VecDeque::new(),
            buffered_bytes: 0,
            next_seq: 1,
            delivered_seq: 0,
            undelivered_bytes: 0,
            exit: None,
            attached: Some(1),
            size: pty::PtySize { cols: 80, rows: 24 },
            detached_at: None,
            next_attachment: 1,
        }
    }

    #[test]
    fn replay_buffer_is_bounded_and_reports_the_gap() {
        let mut s = state();
        s.attached = None;
        for _ in 0..40 {
            s.append(&[b'x'; TERMINAL_MAX_OUTPUT_CHUNK_BYTES]);
        }
        assert!(s.buffered_bytes <= TERMINAL_REPLAY_BUFFER_BYTES);
        assert_eq!(s.next_seq, 41);
        let (chunk, truncated) = s.next_after(0).unwrap();
        assert!(truncated);
        assert_eq!(chunk.seq, s.first_seq());
        assert!(!s.next_after(39).unwrap().1);
        assert!(s.next_after(40).is_none());
        assert_eq!(s.undelivered_bytes, s.buffered_bytes);
    }

    #[test]
    fn attached_client_applies_backpressure_and_detached_does_not() {
        let mut s = state();
        while s.has_room() {
            s.append(&[b'x'; 1000]);
        }
        assert!(s.undelivered_bytes < TERMINAL_REPLAY_BUFFER_BYTES);
        let last = s.next_seq - 1;
        s.delivered(last);
        assert!(s.has_room());
        assert_eq!(s.undelivered_bytes, 0);
        // Attaching to a full buffer must not lose the chunk being read.
        let mut full = state();
        full.attached = None;
        for _ in 0..8 {
            full.append(&[b'x'; TERMINAL_MAX_OUTPUT_CHUNK_BYTES]);
        }
        full.attached = Some(1);
        full.append(b"in progress");
        assert!(!full.next_after(0).unwrap().1 && !full.has_room());
        // Repeated or stale acknowledgements do not underflow.
        s.delivered(1);
        assert_eq!((s.undelivered_bytes, s.delivered_seq), (0, last));
        while s.has_room() {
            s.append(&[b'x'; 1000]);
        }
        s.attached = None;
        assert!(s.has_room());
    }

    #[test]
    fn output_after_a_gap_starts_on_a_clean_boundary() {
        for (input, expected) in [
            (&b"31mred\r\nnext"[..], &b"\nnext"[..]),
            (b"tail\x1b[0mok", b"\x1b[0mok"),
            (b"\xbd\xa0abc", b"abc"),
            (b"\xbd", b""),
        ] {
            let mut bytes = input.to_vec();
            drop_partial_sequence(&mut bytes);
            assert_eq!(bytes, expected);
        }
    }
}
