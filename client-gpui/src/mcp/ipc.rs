//! Local-only Unix domain socket server and stdio MCP bridge.
//!
//! No TCP, UDP, or HTTP management port is ever opened. On Unix (including
//! macOS), the socket is created with `0o600` owner-only permissions and every
//! accepted connection has its peer effective UID checked against `geteuid()`.

use std::path::PathBuf;
#[cfg(not(unix))]
use std::path::Path;
#[cfg(not(unix))]
use std::sync::Arc;

#[cfg(not(unix))]
use super::activity::ActivityTracker;
#[cfg(not(unix))]
use super::protocol::McpDispatcher;

/// Whether this platform supports the local owner-only Unix socket MCP
/// listener with verified peer UID checks.
pub const fn local_ipc_supported() -> bool {
    cfg!(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
}

/// Default local Unix domain socket path inside the active DeskPane profile
/// directory (respects `DESKPANE_PROFILE_DIR` for isolated testing).
pub fn default_socket_path() -> PathBuf {
    crate::platform::profile_dir().join("mcp.sock")
}

#[cfg(unix)]
mod unix_ipc {
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    #[cfg(not(target_os = "linux"))]
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use serde::{Deserialize, Serialize};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{mpsc, watch};

    use crate::mcp::activity::{ActivityTracker, CancelReason};
    use crate::mcp::protocol::{JsonRpcRequest, McpDispatcher};
    use crate::transport::client::shared_runtime;

    const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct LocalAgentHandshake {
        pub deskpane_mcp_agent: String,
    }

    pub struct RunningLocalServer {
        socket_path: PathBuf,
        socket_id: Option<(u64, u64)>,
        shutdown_tx: watch::Sender<bool>,
    }

    impl RunningLocalServer {
        pub fn socket_path(&self) -> &Path {
            &self.socket_path
        }

        pub fn stop(self) {
            // Single owner: dropping `self` signals shutdown and unlinks only
            // this instance's socket file.
            drop(self);
        }
    }

    impl Drop for RunningLocalServer {
        fn drop(&mut self) {
            let _ = self.shutdown_tx.send(true);
            cleanup_socket_file_if_owned(&self.socket_path, self.socket_id);
        }
    }

    pub fn start_local_server(
        socket_path: PathBuf,
        dispatcher: Arc<McpDispatcher>,
        activity: Arc<ActivityTracker>,
    ) -> std::io::Result<RunningLocalServer> {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        cleanup_socket_file(&socket_path);

        let std_listener = std::os::unix::net::UnixListener::bind(&socket_path)?;
        let socket_id = socket_inode(&socket_path);
        if let Err(err) = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)) {
            cleanup_socket_file_if_owned(&socket_path, socket_id);
            return Err(err);
        }
        if let Err(err) = std_listener.set_nonblocking(true) {
            cleanup_socket_file_if_owned(&socket_path, socket_id);
            return Err(err);
        }

        // Convert to tokio UnixListener synchronously before spawning so
        // `RunningLocalServer` remains the sole owner of socket file cleanup.
        let listener = {
            let _enter = shared_runtime().enter();
            match UnixListener::from_std(std_listener) {
                Ok(l) => l,
                Err(err) => {
                    cleanup_socket_file_if_owned(&socket_path, socket_id);
                    return Err(err);
                }
            }
        };

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        shared_runtime().spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            continue;
                        };
                        if !peer_matches_current_user(&stream) {
                            tracing::warn!("rejected local MCP connection from different UID");
                            continue;
                        }
                        let dispatcher = Arc::clone(&dispatcher);
                        let activity = Arc::clone(&activity);
                        let shutdown = shutdown_rx.clone();
                        tokio::spawn(handle_connection(stream, dispatcher, activity, shutdown));
                    }
                }
            }
            // Do not unlink the socket path here: `RunningLocalServer::drop`
            // is the sole owner of cleanup so a rapid restart never loses its
            // new listener socket to a previous task exiting late.
        });

        Ok(RunningLocalServer {
            socket_path,
            socket_id,
            shutdown_tx,
        })
    }

    async fn handle_connection(
        stream: UnixStream,
        dispatcher: Arc<McpDispatcher>,
        activity: Arc<ActivityTracker>,
        mut server_shutdown: watch::Receiver<bool>,
    ) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

        let writer_task = tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                if write_half.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if write_half.write_all(b"\n").await.is_err() {
                    break;
                }
                if write_half.flush().await.is_err() {
                    break;
                }
            }
        });

        let conn_id = activity.next_connection_id();
        let mut bound_agent: Option<String> = None;
        let mut conn_guard = None;
        let mut in_flight: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        let mut buf = Vec::new();
        let mut clean_eof = false;

        loop {
            in_flight.retain(|handle| !handle.is_finished());
            buf.clear();
            let mut disconnect = conn_guard
                .as_ref()
                .map(crate::mcp::activity::ConnectionGuard::disconnect_signal);
            let read_result = tokio::select! {
                biased;
                changed = server_shutdown.changed() => {
                    if changed.is_err() || *server_shutdown.borrow() {
                        break;
                    }
                    continue;
                }
                _ = async {
                    if let Some(sig) = &mut disconnect {
                        sig.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    break;
                }
                res = read_bounded_line(&mut reader, &mut buf) => res,
            };

            let line = match read_result {
                Ok(Some(line)) => line,
                Ok(None) => {
                    clean_eof = true;
                    break;
                }
                Err(_) => break,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            if bound_agent.is_none()
                && let Ok(handshake) = serde_json::from_str::<LocalAgentHandshake>(trimmed)
            {
                let id = handshake.deskpane_mcp_agent.trim().to_string();
                if !id.is_empty() {
                    conn_guard = Some(activity.register_connection_with_id(conn_id, id.clone()));
                    bound_agent = Some(id);
                }
                continue;
            }

            let request = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
                Ok(req) => req,
                Err(_) => {
                    dispatcher.record_parse_error(bound_agent.as_deref());
                    let err = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": serde_json::Value::Null,
                        "error": { "code": -32700, "message": "Parse error" }
                    });
                    let _ = out_tx.send(err.to_string());
                    continue;
                }
            };

            // Allow standard MCP clients connecting directly to identify via
            // `initialize.params.clientInfo.name` when no stdio bridge header was sent.
            if bound_agent.is_none() && request.method == "initialize" {
                let candidate = request
                    .params
                    .get("clientInfo")
                    .and_then(|v| v.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(id) = candidate {
                    conn_guard = Some(activity.register_connection_with_id(conn_id, id.clone()));
                    bound_agent = Some(id);
                }
            }

            // Handle `notifications/cancelled` synchronously in receive order so
            // it immediately cancels the pre-registered request slot before any
            // subsequent line is read.
            if request.method == "notifications/cancelled" {
                let _ = dispatcher
                    .handle_request_with_context(bound_agent.as_deref(), Some(conn_id), None, request)
                    .await;
                continue;
            }

            // Pre-register the request slot synchronously BEFORE spawning so an
            // immediately following `notifications/cancelled` can never be lost.
            let pre_reg = request
                .id
                .as_ref()
                .map(|id| activity.register_request(conn_id, id.clone()));
            let pre_cancel = pre_reg
                .as_ref()
                .map(crate::mcp::activity::RequestRegistration::cancellation);

            let dispatcher = Arc::clone(&dispatcher);
            let out_tx = out_tx.clone();
            let agent_id = bound_agent.clone();
            // Dispatch each request concurrently so cancellation or Stop All can
            // interrupt long waits immediately and clients can pipeline requests.
            in_flight.push(tokio::spawn(async move {
                let _pre_reg = pre_reg;
                if let Some(response) = dispatcher
                    .handle_request_with_context(
                        agent_id.as_deref(),
                        Some(conn_id),
                        pre_cancel,
                        request,
                    )
                    .await
                    && let Ok(json) = serde_json::to_string(&response)
                {
                    let _ = out_tx.send(json);
                }
            }));
        }

        if clean_eof {
            // Drain responses for requests sent before client half-close EOF,
            // while still aborting immediately on server shutdown or agent revocation.
            let mut disconnect = conn_guard
                .as_ref()
                .map(crate::mcp::activity::ConnectionGuard::disconnect_signal);
            let drain = async {
                for handle in in_flight.drain(..) {
                    let _ = handle.await;
                }
            };
            tokio::select! {
                biased;
                changed = server_shutdown.changed() => {
                    let _ = changed;
                    activity.cancel_connection(conn_id, CancelReason::McpDisabled);
                }
                reason = async {
                    if let Some(sig) = &mut disconnect {
                        sig.cancelled().await
                    } else {
                        std::future::pending::<CancelReason>().await
                    }
                } => {
                    activity.cancel_connection(conn_id, reason);
                }
                () = drain => {}
            }
        } else {
            let reason = conn_guard
                .as_ref()
                .and_then(|g| g.disconnect_signal().reason())
                .unwrap_or(CancelReason::ClientCancelled);
            activity.cancel_connection(conn_id, reason);
        }

        drop(out_tx);
        drop(conn_guard);
        let _ = writer_task.await;
    }

    async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
        reader: &mut R,
        buf: &mut Vec<u8>,
    ) -> std::io::Result<Option<String>> {
        let mut total = 0usize;
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if total == 0 {
                    return Ok(None);
                }
                break;
            }
            if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if total + take > MAX_LINE_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "MCP frame exceeds maximum size",
                    ));
                }
                buf.extend_from_slice(&available[..take]);
                reader.consume(take);
                break;
            }
            let len = available.len();
            if total + len > MAX_LINE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "MCP frame exceeds maximum size",
                ));
            }
            buf.extend_from_slice(available);
            total += len;
            reader.consume(len);
        }
        Ok(Some(String::from_utf8_lossy(buf).into_owned()))
    }

    fn socket_inode(path: &Path) -> Option<(u64, u64)> {
        let meta = fs::symlink_metadata(path).ok()?;
        meta.file_type().is_socket().then(|| (meta.dev(), meta.ino()))
    }

    fn cleanup_socket_file(path: &Path) {
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(path);
        }
    }

    fn cleanup_socket_file_if_owned(path: &Path, expected_id: Option<(u64, u64)>) {
        if let Some(expected) = expected_id
            && socket_inode(path) == Some(expected)
        {
            let _ = fs::remove_file(path);
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn peer_matches_current_user(stream: &UnixStream) -> bool {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
        rc == 0 && uid == unsafe { libc::geteuid() }
    }

    #[cfg(target_os = "linux")]
    fn peer_matches_current_user(stream: &UnixStream) -> bool {
        stream
            .peer_cred()
            .is_ok_and(|cred| cred.uid() == unsafe { libc::geteuid() })
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    fn peer_matches_current_user(_stream: &UnixStream) -> bool {
        false
    }

    /// Runs the standalone local stdio-to-Unix-socket MCP bridge
    /// (`deskpane-gpui --mcp-stdio --agent <agent_id>`).
    pub fn run_stdio_bridge(agent_id: &str, socket_path: &Path) -> Result<(), String> {
        let agent_id = agent_id.trim();
        if agent_id.is_empty() {
            return Err("Missing required --agent <id> for --mcp-stdio".to_string());
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| format!("Failed to start local MCP bridge runtime: {err}"))?;

        let result = rt.block_on(async move {
            let stream = UnixStream::connect(socket_path).await.map_err(|_| {
                "Local MCP is disabled or DeskPane is not running. Enable Local MCP in DeskPane Settings first."
                    .to_string()
            })?;
            let (read_half, mut write_half) = stream.into_split();

            let handshake = serde_json::to_string(&LocalAgentHandshake {
                deskpane_mcp_agent: agent_id.to_string(),
            })
            .map_err(|err| format!("Failed to serialize handshake: {err}"))?;
            write_half
                .write_all(handshake.as_bytes())
                .await
                .map_err(|err| format!("Failed to send local MCP handshake: {err}"))?;
            write_half
                .write_all(b"\n")
                .await
                .map_err(|err| format!("Failed to send handshake newline: {err}"))?;
            write_half
                .flush()
                .await
                .map_err(|err| format!("Failed to flush local MCP handshake: {err}"))?;

            let mut stdin = BufReader::new(tokio::io::stdin());
            let mut stdout = tokio::io::stdout();
            let mut sock_in = BufReader::new(read_half);

            let to_socket = async {
                let mut line = String::new();
                loop {
                    line.clear();
                    match stdin.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if write_half.write_all(line.as_bytes()).await.is_err() {
                                break;
                            }
                            if write_half.flush().await.is_err() {
                                break;
                            }
                        }
                    }
                }
                // Half-close write side on stdin EOF so the server drains and
                // flushes responses to requests already written before closing.
                let _ = write_half.shutdown().await;
            };

            let from_socket = async {
                let mut line = String::new();
                loop {
                    line.clear();
                    match sock_in.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if stdout.write_all(line.as_bytes()).await.is_err() {
                                break;
                            }
                            if stdout.flush().await.is_err() {
                                break;
                            }
                        }
                    }
                }
            };

            tokio::pin!(to_socket);
            tokio::pin!(from_socket);
            tokio::select! {
                () = &mut from_socket => {}
                () = &mut to_socket => {
                    from_socket.await;
                }
            }
            Ok(())
        });
        // `tokio::io::stdin()` uses a blocking read thread that stays parked
        // until stdin closes; exit promptly when the local socket disconnects.
        rt.shutdown_background();
        result
    }
}

#[cfg(unix)]
pub use unix_ipc::{LocalAgentHandshake, RunningLocalServer, run_stdio_bridge, start_local_server};

#[cfg(not(unix))]
pub struct RunningLocalServer {
    socket_path: PathBuf,
}

#[cfg(not(unix))]
impl RunningLocalServer {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn stop(self) {}
}

#[cfg(not(unix))]
pub fn start_local_server(
    _socket_path: PathBuf,
    _dispatcher: Arc<McpDispatcher>,
    _activity: Arc<ActivityTracker>,
) -> std::io::Result<RunningLocalServer> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Local Unix socket MCP transport is supported on macOS and Unix",
    ))
}

#[cfg(not(unix))]
pub fn run_stdio_bridge(_agent_id: &str, _socket_path: &Path) -> Result<(), String> {
    Err("Local MCP stdio bridge is supported on macOS and Unix".to_string())
}
