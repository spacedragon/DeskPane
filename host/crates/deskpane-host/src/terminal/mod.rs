//! Independent terminal sessions. One authenticated connection drives one
//! shell and never touches the desktop control slot, displays or media.

mod pty;
#[cfg(windows)]
pub(crate) use pty::FileUser;
mod registry;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_protocol::{
    decode_terminal_bytes, encode_terminal_bytes, read_message, write_message, ErrorCode,
    ErrorMessage, FrameError, Hello, MessageBody, Pong, TerminalExit, TerminalOutput,
    TerminalResume, WireMessage, DEFAULT_HEARTBEAT_INTERVAL_MS,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::session::{HostControlCommand, HostRuntime};
pub(crate) use registry::Rejection;
use registry::{Attachment, TerminalInstance};
pub use registry::{TerminalRegistry, MAX_TERMINALS_PER_CLIENT};

const FINAL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const CLOSE_CONFIRM_TIMEOUT: Duration =
    registry::DRAIN_AFTER_EXIT.saturating_add(Duration::from_secs(1));

pub struct TerminalOpen {
    pub cols: u16,
    pub rows: u16,
    pub resume: Option<TerminalResume>,
}

/// Why a connection stopped serving its terminal.
enum End {
    /// Keep the shell for a short reconnect.
    Detach(&'static str),
    /// Another connection of the same identity took the terminal over.
    Replaced,
    /// The shell has exited and the client was told.
    Exited,
    /// The client closed the tab.
    Closed,
    /// Authorization was withdrawn.
    Revoked(Rejection),
    Invalid(String),
}

pub async fn handle_terminal_session<S>(
    stream: &mut S,
    runtime: Arc<HostRuntime>,
    hello: Hello,
    open: TerminalOpen,
    control_rx: broadcast::Receiver<HostControlCommand>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let attachment = match open_terminal(&runtime, &hello, open).await {
        Ok(attachment) => attachment,
        Err((code, message)) => {
            tracing::info!(client_id = %hello.client_id, ?code, %message, "terminal refused");
            let _ = tokio::time::timeout(
                FINAL_WRITE_TIMEOUT,
                write_message(stream, &error_message(code, message)),
            )
            .await;
            return;
        }
    };
    let session_id = attachment.instance.id.clone();
    let reason = match serve(stream, &runtime, &hello, attachment, control_rx).await {
        End::Detach(reason) => reason,
        End::Replaced => "resumed by another connection",
        End::Exited => "shell exited",
        End::Invalid(_) => "invalid message",
        End::Closed => "closed by client",
        End::Revoked(_) => {
            runtime.terminals.close(&hello.client_id, &session_id);
            "authorization withdrawn"
        }
    };
    tracing::info!(%session_id, client_id = %hello.client_id, reason, "terminal connection ended");
}

async fn open_terminal(
    runtime: &HostRuntime,
    hello: &Hello,
    open: TerminalOpen,
) -> Result<Attachment, Rejection> {
    if !hello.capabilities.terminal {
        return Err((
            ErrorCode::TerminalUnavailable,
            "this client does not support interactive terminals; upgrade DeskPane".into(),
        ));
    }
    runtime.authorize_terminal(hello).await?;
    let registry = &runtime.terminals;
    let size = pty::PtySize {
        cols: open.cols,
        rows: open.rows,
    };
    if let Some(resume) = open.resume {
        let instance = registry
            .get_owned(&hello.client_id, &resume.session_id)
            .ok_or_else(|| {
                (
                    ErrorCode::TerminalSessionNotFound,
                    "terminal has expired, was closed, or belongs to another device".to_string(),
                )
            })?;
        return registry.attach(instance, size, Some(resume.after_output_seq));
    }

    registry.check_capacity(&hello.client_id)?;
    let spawned = tokio::task::spawn_blocking(move || pty::spawn(size))
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result)
        .map_err(|message| (ErrorCode::TerminalUnavailable, message))?;
    let instance = registry.register(&hello.client_id, size, spawned)?;
    let attachment = registry.attach(instance, size, None)?;
    // Revocation may have swept the registry while the shell was starting.
    if let Err(rejection) = runtime.authorize_terminal(hello).await {
        registry.close(&hello.client_id, &attachment.instance.id);
        return Err(rejection);
    }
    Ok(attachment)
}

async fn serve<S>(
    stream: &mut S,
    runtime: &HostRuntime,
    hello: &Hello,
    attachment: Attachment,
    control_rx: broadcast::Receiver<HostControlCommand>,
) -> End
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (host_id, host_name) = {
        let state = runtime.state.lock().await;
        (state.host_id.clone(), state.host_name.clone())
    };
    let welcome = WireMessage::v1(MessageBody::Welcome(deskpane_protocol::Welcome {
        session_id: attachment.instance.id.clone(),
        host_id,
        host_name,
        capabilities: deskpane_protocol::Capabilities {
            keyboard: false,
            mouse_absolute: false,
            mouse_relative: false,
            clipboard_text: false,
            terminal: true,
            diagnostic_ids: hello.capabilities.diagnostic_ids,
            ..Default::default()
        },
        heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
        heartbeat_timeout_ms: runtime.heartbeat_timeout.as_millis() as u32,
        control_enabled: false,
        clipboard_enabled: false,
        selected_display: None,
        displays: Vec::new(),
        terminal: Some(attachment.welcome.clone()),
        file_transfer: None,
        app_catalog: None,
        remote_app: None,
        physical_interfaces: None,
        route_ticket: None,
    }));
    tracing::info!(
        session_id = %attachment.instance.id,
        client_id = %hello.client_id,
        resumed = attachment.welcome.resumed,
        "terminal attached"
    );

    // Reading, writing and supervision are separate futures. A peer that stops
    // reading can block its own writer without delaying revocation.
    let (reader, writer) = tokio::io::split(stream);
    let activity = Mutex::new(Instant::now());
    let (pong_tx, pong_rx) = mpsc::channel(8);
    let (final_tx, final_rx) = oneshot::channel();
    let inbound = read_client(reader, &attachment, &activity, pong_tx);
    let outbound = write_client(
        writer,
        &attachment,
        welcome,
        pong_rx,
        final_rx,
        runtime,
        hello,
    );
    let supervisor = supervise(runtime, hello, &attachment, &activity, control_rx);
    tokio::pin!(outbound);
    let end = tokio::select! {
        biased;
        end = supervisor => end,
        end = inbound => end,
        end = &mut outbound => return end,
    };
    let last = match &end {
        End::Revoked((code, message)) => Some(error_message(*code, message.clone())),
        End::Invalid(message) => Some(error_message(ErrorCode::InvalidMessage, message.clone())),
        End::Replaced => Some(error_message(
            ErrorCode::TerminalClosed,
            "this terminal was resumed by another connection".into(),
        )),
        End::Closed => {
            // Removing the session prevents resumes, but requesting a kill is
            // not proof of exit. Keep the original writer (and any partial
            // output frame) alive until the PTY wait thread reports exit.
            runtime.terminals.close(&hello.client_id, &attachment.instance.id);
            let _ = tokio::time::timeout(CLOSE_CONFIRM_TIMEOUT, outbound).await;
            return End::Closed;
        }
        End::Detach(_) | End::Exited => None,
    };
    if let Some(last) = last {
        // The writer finishes its current frame first, so framing stays valid.
        let _ = final_tx.send(last);
        let _ = tokio::time::timeout(FINAL_WRITE_TIMEOUT, outbound).await;
    }
    end
}

async fn supervise(
    runtime: &HostRuntime,
    hello: &Hello,
    attachment: &Attachment,
    activity: &Mutex<Instant>,
    mut control_rx: broadcast::Receiver<HostControlCommand>,
) -> End {
    let mut attached = attachment.attachment_rx.clone();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            command = control_rx.recv() => match command {
                Err(broadcast::error::RecvError::Closed) => return End::Detach("host stopping"),
                // Check the saved state rather than the message. A lagged
                // receiver may have missed the one that mattered.
                _ => if let Err(rejection) = runtime.authorize_terminal(hello).await {
                    return End::Revoked(rejection);
                },
            },
            _ = attached.changed() => {
                if !attachment.instance.is_attached(attachment.id) {
                    if let Err(rejection) = runtime.authorize_terminal(hello).await {
                        return End::Revoked(rejection);
                    }
                    return End::Replaced;
                }
            }
            _ = tick.tick() => {
                if activity.lock().unwrap().elapsed() > runtime.heartbeat_timeout {
                    return End::Detach("heartbeat timeout");
                }
            }
        }
    }
}

async fn read_client<R: AsyncRead + Unpin>(
    mut reader: R,
    attachment: &Attachment,
    activity: &Mutex<Instant>,
    pong_tx: mpsc::Sender<WireMessage>,
) -> End {
    let instance: &TerminalInstance = &attachment.instance;
    loop {
        let message = match read_message(&mut reader).await {
            Ok(Some(message)) => message,
            Ok(None) => return End::Detach("connection closed"),
            Err(FrameError::Io(_)) => return End::Detach("connection lost"),
            Err(error) => return End::Invalid(error.to_string()),
        };
        *activity.lock().unwrap() = Instant::now();
        match message.body {
            MessageBody::Ping(ping) => {
                // Full means the peer is not reading the earlier replies.
                let _ = pong_tx.try_send(WireMessage::v1(MessageBody::Pong(Pong {
                    seq: ping.seq,
                    sent_at_ms: ping.sent_at_ms,
                })));
            }
            MessageBody::TerminalInput(input) => {
                let bytes = match decode_terminal_bytes(&input.data) {
                    Ok(bytes) => bytes,
                    Err(error) => return End::Invalid(error),
                };
                // Input goes only to the connection that owns the terminal,
                // and is dropped, never saved, once the shell has ended.
                if instance.is_attached(attachment.id) && instance.exit().is_none() {
                    let _ = instance.input_tx.send(bytes).await;
                    *activity.lock().unwrap() = Instant::now();
                }
            }
            MessageBody::TerminalResize(size) if instance.is_attached(attachment.id) => {
                instance.try_resize(pty::PtySize {
                    cols: size.cols,
                    rows: size.rows,
                });
            }
            MessageBody::TerminalClose(_) if instance.is_attached(attachment.id) => {
                return End::Closed;
            }
            _ => {}
        }
    }
}

async fn write_client<W: AsyncWrite + Unpin>(
    mut writer: W,
    attachment: &Attachment,
    welcome: WireMessage,
    mut pong_rx: mpsc::Receiver<WireMessage>,
    mut final_rx: oneshot::Receiver<WireMessage>,
    runtime: &HostRuntime,
    hello: &Hello,
) -> End {
    const LOST: End = End::Detach("connection lost");
    let instance: &TerminalInstance = &attachment.instance;
    let mut output_rx = attachment.output_rx.clone();
    let mut sent = attachment.resume_after;
    if write_message(&mut writer, &welcome).await.is_err() {
        return LOST;
    }
    loop {
        if let Ok(last) = final_rx.try_recv() {
            let _ = write_message(&mut writer, &last).await;
            return LOST;
        }
        while let Ok(pong) = pong_rx.try_recv() {
            if write_message(&mut writer, &pong).await.is_err() {
                return LOST;
            }
        }
        output_rx.mark_unchanged();
        // Read the exit first: once it is set, no more output is appended.
        let exit = instance.exit();
        if let Some((chunk, truncated)) = instance.next_after(sent) {
            let message = WireMessage::v1(MessageBody::TerminalOutput(TerminalOutput {
                session_id: instance.id.clone(),
                seq: chunk.seq,
                data: encode_terminal_bytes(&chunk.bytes),
                // Produced before this connection attached.
                replay: attachment.welcome.resumed
                    && chunk.seq < attachment.welcome.next_output_seq,
                truncated,
            }));
            if write_message(&mut writer, &message).await.is_err() {
                return LOST;
            }
            sent = chunk.seq;
            instance.delivered(attachment.id, sent);
            continue;
        }
        if let Some(exit) = exit {
            // Revocation terminates the shell immediately. The exit watcher can
            // win the race with the control supervisor, so do not report that
            // forced exit as an ordinary shell exit before rechecking policy.
            if let Err(rejection) = runtime.authorize_terminal(hello).await {
                let _ = write_message(
                    &mut writer,
                    &error_message(rejection.0, rejection.1.clone()),
                )
                .await;
                return End::Revoked(rejection);
            }
            // A failed wait or a lost wait thread cannot confirm termination.
            if exit.exit_code.is_none() {
                let error = error_message(
                    ErrorCode::TerminalUnavailable,
                    "could not confirm shell exit".into(),
                );
                let _ = write_message(&mut writer, &error).await;
                return LOST;
            }
            let message = WireMessage::v1(MessageBody::TerminalExit(TerminalExit {
                session_id: instance.id.clone(),
                exit_code: exit.exit_code,
                reason: deskpane_i18n::session_diagnostic(
                    &exit.reason,
                    hello.capabilities.diagnostic_ids,
                )
                .into(),
            }));
            let _ = write_message(&mut writer, &message).await;
            return End::Exited;
        }
        tokio::select! {
            biased;
            last = &mut final_rx => {
                if let Ok(last) = last {
                    let _ = write_message(&mut writer, &last).await;
                }
                return LOST;
            }
            Some(pong) = pong_rx.recv() => {
                if write_message(&mut writer, &pong).await.is_err() {
                    return LOST;
                }
            }
            changed = output_rx.changed() => if changed.is_err() {
                return LOST;
            },
        }
    }
}

fn error_message(code: ErrorCode, message: String) -> WireMessage {
    WireMessage::v1(MessageBody::Error(ErrorMessage {
        code,
        message,
        fatal: true,
    }))
}
