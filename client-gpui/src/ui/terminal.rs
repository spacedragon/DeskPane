//! Standalone terminal window for one paired Host. Each tab owns a connection
//! and a shell, and none of them touches the graphical session.

use deskpane_i18n as tr;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::bridge::NativeBridge;
use crate::mcp::McpService;
use crate::mcp::activity::CancelReason;
use crate::mcp::sessions::{
    TerminalMirror, TerminalOpError, TerminalSessionStatus, TerminalSink, TerminalSinkFuture,
};
use crate::model::store::PairedHostRecord;
use crate::model::terminal::{
    CellPosition, CellRun, DEFAULT_BG, DEFAULT_FG, TerminalEmulator, TerminalModifiers,
    describe_refusal, encode_paste, encode_terminal_key, refusal_ends_shell,
};
use crate::transport::{
    HostTransport, InputRejected, OutboundGuard, TerminalClientEvent, TerminalConnection,
    TerminalEvent, TerminalResumeState,
};
use crate::ui::theme::tokens;

const KEY_CONTEXT: &str = "DeskPaneTerminal";
const FONT_FAMILY: &str = crate::ui::chrome::MONOSPACE;
const DEFAULT_FONT_SIZE: f32 = 13.0;
const TAB_BAR_HEIGHT: f32 = 42.0;
const TOOLBAR_HEIGHT: f32 = 38.0;
const STATUS_HEIGHT: f32 = 44.0;
const PADDING_X: f32 = 12.0;
const PADDING_Y: f32 = 10.0;
/// Until the window has been laid out once.
const INITIAL_SIZE: (u16, u16) = (100, 30);
/// A window being dragged changes size many times, and every change makes a
/// Windows console repaint its whole screen.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// The window framework uses Tab to move focus and Copy for selected labels.
/// In a terminal those keys belong to the shell. Call once at startup.
pub fn bind_terminal_keys(cx: &mut App) {
    cx.bind_keys(
        ["tab", "shift-tab", "cmd-c", "ctrl-c"]
            .map(|key| KeyBinding::new(key, NoAction {}, Some(KEY_CONTEXT))),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalStatus {
    Connecting,
    Online,
    Reconnecting,
    Exited,
    Error,
}

impl TerminalStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Connecting => tr::connecting(),
            Self::Online => tr::connected(),
            Self::Reconnecting => tr::recovering(),
            Self::Exited => tr::exited(),
            Self::Error => tr::disconnected(),
        }
    }

    fn color(self) -> u32 {
        match self {
            Self::Connecting | Self::Reconnecting => tokens::WARNING_BRIGHT,
            Self::Online => tokens::SUCCESS_BRIGHT,
            Self::Exited => 0xA1A1AA,
            Self::Error => 0xF87171,
        }
    }
}

// Translate persistent status text at render time. Keep shell output and peer text intact.
enum TerminalDetail {
    Label(fn() -> &'static str),
    Exit(deskpane_protocol::TerminalExit),
    Retry(String, u64),
    Failure(Option<deskpane_protocol::ErrorCode>, String),
}

impl TerminalDetail {
    fn text(&self) -> String {
        match self {
            Self::Label(label) => label().into(),
            Self::Exit(exit) => match exit.exit_code {
                Some(code) => tr::shell_exit(code),
                None => tr::shell_ended(tr::peer_message(&exit.reason)),
            },
            Self::Retry(reason, seconds) => tr::resume_after(reason, seconds),
            Self::Failure(Some(code), reason) => describe_refusal(*code, reason),
            Self::Failure(None, reason) => reason.clone(),
        }
    }
}

enum UserTerminalCommand {
    Resize {
        tab_id: u64,
        session_id: String,
        cols: u16,
        rows: u16,
        allow: OutboundGuard,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), TerminalOpError>>>,
    },
    Close {
        tab_id: u64,
        session_id: String,
        allow: OutboundGuard,
        /// `Ok(true)` when the shell had already exited before closing the tab;
        /// `Ok(false)` when an online tab was removed and the caller must await
        /// wire-level close confirmation from `TerminalConnection::wait_closed`.
        reply: Option<tokio::sync::oneshot::Sender<Result<bool, TerminalOpError>>>,
    },
}

struct UserTerminalSink {
    connection: Arc<TerminalConnection>,
    mirror: Arc<TerminalMirror>,
    cmd_tx: async_channel::Sender<UserTerminalCommand>,
    tab_id: u64,
}

/// Disarms a queued UI command if its awaiting future is dropped (e.g. on
/// timeout or cancellation) before the UI thread confirms it.
struct CancelCommandOnDrop {
    active: Arc<std::sync::atomic::AtomicBool>,
    disarmed: bool,
}

impl CancelCommandOnDrop {
    fn new() -> (Self, Arc<std::sync::atomic::AtomicBool>) {
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        (
            Self {
                active: Arc::clone(&active),
                disarmed: false,
            },
            active,
        )
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for CancelCommandOnDrop {
    fn drop(&mut self) {
        if !self.disarmed {
            self.active.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl TerminalSink for UserTerminalSink {
    fn send_input(&self, bytes: &[u8]) -> Result<(), InputRejected> {
        if self.mirror.status() != TerminalSessionStatus::Online {
            return Err(InputRejected::NotConnected);
        }
        self.connection.send_input(bytes)
    }

    fn send_input_guarded(
        &self,
        bytes: &[u8],
        allow: OutboundGuard,
    ) -> Result<(), InputRejected> {
        if self.mirror.status() != TerminalSessionStatus::Online {
            return Err(InputRejected::NotConnected);
        }
        self.connection.send_input_guarded(bytes, allow)
    }

    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.cmd_tx.try_send(UserTerminalCommand::Resize {
            tab_id: self.tab_id,
            session_id: self.mirror.session_id.clone(),
            cols,
            rows,
            allow: Arc::new(|| true),
            reply: None,
        });
    }

    fn resize_guarded<'a>(
        &'a self,
        cols: u16,
        rows: u16,
        allow: OutboundGuard,
    ) -> TerminalSinkFuture<'a, Result<(), TerminalOpError>> {
        Box::pin(async move {
            if !allow() {
                return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
            }
            let (mut drop_guard, cmd_alive) = CancelCommandOnDrop::new();
            let guarded_allow: OutboundGuard = Arc::new(move || {
                cmd_alive.load(std::sync::atomic::Ordering::SeqCst) && allow()
            });
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.cmd_tx
                .try_send(UserTerminalCommand::Resize {
                    tab_id: self.tab_id,
                    session_id: self.mirror.session_id.clone(),
                    cols,
                    rows,
                    allow: guarded_allow,
                    reply: Some(tx),
                })
                .map_err(|_| TerminalOpError::SessionNotFound)?;
            let res = rx.await.unwrap_or(Err(TerminalOpError::SessionNotFound));
            if res.is_ok() {
                drop_guard.disarm();
            }
            res
        })
    }

    fn close(&self) {
        let _ = self.cmd_tx.try_send(UserTerminalCommand::Close {
            tab_id: self.tab_id,
            session_id: self.mirror.session_id.clone(),
            allow: Arc::new(|| true),
            reply: None,
        });
    }

    fn close_guarded<'a>(
        &'a self,
        allow: OutboundGuard,
    ) -> TerminalSinkFuture<'a, Result<(), TerminalOpError>> {
        Box::pin(async move {
            if !allow() {
                return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
            }
            let (mut drop_guard, cmd_alive) = CancelCommandOnDrop::new();
            let guarded_allow: OutboundGuard = Arc::new(move || {
                cmd_alive.load(std::sync::atomic::Ordering::SeqCst) && allow()
            });
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.cmd_tx
                .try_send(UserTerminalCommand::Close {
                    tab_id: self.tab_id,
                    session_id: self.mirror.session_id.clone(),
                    allow: guarded_allow,
                    reply: Some(tx),
                })
                .map_err(|_| TerminalOpError::SessionNotFound)?;
            let already_exited = rx.await.unwrap_or(Err(TerminalOpError::SessionNotFound))?;
            drop_guard.disarm();
            if already_exited {
                return Ok(());
            }
            // Wait until the Host confirms shell closure (or report transport
            // failure / timeout instead of falsely claiming `closed = true`).
            match self.connection.wait_closed().await {
                crate::transport::TerminalCloseOutcome::Confirmed => Ok(()),
                crate::transport::TerminalCloseOutcome::TransportFailed => {
                    Err(TerminalOpError::CloseUnconfirmed)
                }
                crate::transport::TerminalCloseOutcome::TimedOut => Err(TerminalOpError::Timeout),
            }
        })
    }
}

struct TerminalTab {
    used: Instant,
    id: u64,
    connection: Arc<TerminalConnection>,
    mcp: Arc<McpService>,
    mcp_mirror: Arc<TerminalMirror>,
    /// True once this tab has completed at least one shell handshake, so a
    /// subsequent non-resumed shell gets a brand-new MCP session ID and mirror.
    shell_initialized: bool,
    /// Last grid size driven by the local window layout; tracks changes so
    /// repaints do not clobber a remote MCP resize.
    last_layout_size: Option<(u16, u16)>,
    /// True once a remote MCP resize has been applied, so the first window
    /// layout pass records the initial grid size without clobbering it.
    remote_resized: bool,
    emulator: TerminalEmulator,
    status: TerminalStatus,
    detail: TerminalDetail,
    /// Present while the Host may still have this tab's shell.
    session_id: Option<String>,
    last_output_seq: u64,
    retention: Duration,
    lost_at: Option<Instant>,
    attempts: u32,
    /// (anchor, head), both included. Head is None until the mouse moves.
    selection: Option<(CellPosition, Option<CellPosition>)>,
    reconnect: Option<Task<()>>,
    resize: Option<Task<()>>,
    _events: Task<()>,
}

impl Drop for TerminalTab {
    fn drop(&mut self) {
        // End the remote shell explicitly here even if a Sink clone still holds
        // a temporary Arc<TerminalConnection> while awaiting close confirmation.
        self.connection.close();
        let session_id = self.mcp_mirror.session_id.clone();
        let host_id = self.mcp_mirror.host_id.clone();
        self.mcp.sessions.unregister_terminal(&session_id);
        self.mcp.notify_terminal_closed(&host_id, &session_id);
    }
}

impl TerminalTab {
    fn selected(&self) -> Option<(CellPosition, CellPosition)> {
        let (anchor, head) = self.selection?;
        let head = head?;
        Some((anchor.min(head), anchor.max(head)))
    }

    fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selected()?;
        Some(self.emulator.selection_text(start, end))
    }

    /// Resumes the shell if there is one, otherwise starts a new one.
    fn connect(&mut self) {
        self.reconnect = None;
        let resume = self
            .session_id
            .clone()
            .map(|session_id| TerminalResumeState {
                session_id,
                after_output_seq: self.last_output_seq,
            });
        self.connection.connect(self.emulator.size(), resume);
    }
}

pub struct TerminalWorkspaceView {
    host: PairedHostRecord,
    client_id: String,
    client_name: String,
    transport: Arc<dyn HostTransport>,
    mcp: Arc<McpService>,
    mcp_pairing: Option<uuid::Uuid>,
    mcp_cmd_tx: async_channel::Sender<UserTerminalCommand>,
    _mcp_cmd_task: Task<()>,
    tabs: Vec<TerminalTab>,
    active_tab: usize,
    next_tab_id: u64,
    focus_handle: FocusHandle,
    font_size: f32,
    /// Text an input method is still composing. It has not been sent.
    marked_text: Option<String>,
    notice: Option<fn() -> &'static str>,
    grid: Option<Grid>,
    selecting: bool,
    scroll_remainder: f32,
}

/// Where the cells were last painted.
#[derive(Clone, Copy, PartialEq)]
struct Grid {
    bounds: Bounds<Pixels>,
    cell: Size<Pixels>,
}

impl Grid {
    fn size(&self) -> (u16, u16) {
        let cells = |length: Pixels, cell: Pixels, min: f32, max: f32| {
            (length / cell).floor().clamp(min, max) as u16
        };
        // The limits are those of the protocol, or tighter.
        (
            cells(self.bounds.size.width, self.cell.width, 20.0, 500.0),
            cells(self.bounds.size.height, self.cell.height, 5.0, 200.0),
        )
    }

    fn origin(&self, (row, col): CellPosition) -> Point<Pixels> {
        point(
            self.bounds.origin.x + self.cell.width * f32::from(col),
            self.bounds.origin.y + self.cell.height * f32::from(row),
        )
    }

    fn span(&self, at: CellPosition, width: u16) -> Bounds<Pixels> {
        Bounds {
            origin: self.origin(at),
            size: size(self.cell.width * f32::from(width), self.cell.height),
        }
    }

    fn cell_at(&self, position: Point<Pixels>) -> CellPosition {
        let (cols, rows) = self.size();
        let offset = position - self.bounds.origin;
        let index = |offset: Pixels, cell: Pixels, count: u16| {
            (offset / cell).floor().clamp(0.0, f32::from(count - 1)) as u16
        };
        (
            index(offset.y, self.cell.height, rows),
            index(offset.x, self.cell.width, cols),
        )
    }
}

/// Everything one frame paints, read from the emulator in one go.
struct Frame {
    grid: Grid,
    font_size: Pixels,
    rows: Vec<Vec<CellRun>>,
    selection: Option<(CellPosition, CellPosition)>,
    cursor: Option<CellPosition>,
    focused: bool,
    marked: Option<(CellPosition, String)>,
}

fn terminal_font() -> Font {
    font(FONT_FAMILY)
}

impl TerminalWorkspaceView {
    pub fn new(
        host: PairedHostRecord,
        client_id: String,
        client_name: String,
        transport: Arc<dyn HostTransport>,
        mcp: Arc<McpService>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let (mcp_cmd_tx, mcp_cmd_rx) = async_channel::unbounded::<UserTerminalCommand>();
        let window_handle = window.window_handle();
        let mcp_cmd_task = cx.spawn(async move |this, cx| {
            while let Ok(cmd) = mcp_cmd_rx.recv().await {
                let alive = cx.update(|cx| {
                    window_handle
                        .update(cx, |_, window, cx| {
                            let _ = this.update(cx, |view, cx| {
                                view.handle_mcp_command(cmd, window, cx);
                            });
                        })
                        .is_ok()
                });
                if !alive {
                    break;
                }
            }
        });
        let mut view = Self {
            mcp_pairing: mcp.sessions.pairing_for(&host, &client_id),
            host,
            client_id,
            client_name,
            transport,
            mcp,
            mcp_cmd_tx,
            _mcp_cmd_task: mcp_cmd_task,
            tabs: Vec::new(),
            active_tab: 0,
            next_tab_id: 1,
            focus_handle,
            font_size: DEFAULT_FONT_SIZE,
            marked_text: None,
            notice: None,
            grid: None,
            selecting: false,
            scroll_remainder: 0.0,
        };
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && let Some(tab) = this.active_tab_mut() {
                tab.used = Instant::now();
                cx.notify();
            }
        }).detach();
        view.add_tab(cx);
        view
    }

    fn add_tab(&mut self, cx: &mut Context<Self>) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let (connection, events) = TerminalConnection::new(
            self.host.clone(),
            self.client_id.clone(),
            self.client_name.clone(),
            self.transport.clone(),
        );
        let connection = Arc::new(connection);
        let events = cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                let alive = this
                    .update(cx, |view, cx| view.handle_event(id, event, cx))
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });
        let (cols, rows) = self.grid.map_or(INITIAL_SIZE, |grid| grid.size());
        let shell_gen = uuid::Uuid::new_v4().simple();
        let mcp_mirror = Arc::new(TerminalMirror::new(
            format!("tab:{}:{id}:{shell_gen}", self.host.host_id),
            self.host.host_id.clone(),
            crate::mcp::sessions::TerminalOwner::UserTab,
            cols,
            rows,
        ));
        let sink = Arc::new(UserTerminalSink {
            connection: Arc::clone(&connection),
            mirror: Arc::clone(&mcp_mirror),
            cmd_tx: self.mcp_cmd_tx.clone(),
            tab_id: id,
        });
        if let Some(pairing) = self.mcp_pairing {
            self.mcp.sessions.register_user_terminal_with_mirror(
                pairing, Arc::clone(&mcp_mirror), sink,
            );
        }
        let mut tab = TerminalTab {
            used: Instant::now(),
            id,
            connection,
            mcp: Arc::clone(&self.mcp),
            mcp_mirror,
            shell_initialized: false,
            last_layout_size: self.grid.map(|g| g.size()),
            remote_resized: false,
            emulator: TerminalEmulator::new(cols, rows),
            status: TerminalStatus::Connecting,
            detail: TerminalDetail::Label(tr::terminal_connecting),
            session_id: None,
            last_output_seq: 0,
            retention: Duration::ZERO,
            lost_at: None,
            attempts: 0,
            selection: None,
            reconnect: None,
            resize: None,
            _events: events,
        };
        tab.connect();
        self.tabs.push(tab);
        self.activate(self.tabs.len() - 1, cx);
    }

    // The macOS Dock menu is the only caller of these two.
    #[cfg(target_os = "macos")]
    pub(super) fn recent_online(&self) -> Option<(&PairedHostRecord, u64, Instant)> {
        let tab = self.tabs.iter().filter(|t| t.status == TerminalStatus::Online).max_by_key(|t| t.used)?;
        Some((&self.host, tab.id, tab.used))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn select_online(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        let Some(index) = self.tabs.iter().position(|t| t.id == id && t.status == TerminalStatus::Online) else { return false };
        if index == self.active_tab {
            self.tabs[index].used = Instant::now();
            cx.notify();
            return true;
        }
        self.activate(index, cx);
        true
    }

    fn active_tab(&self) -> Option<&TerminalTab> {
        self.tabs.get(self.active_tab)
    }

    fn active_tab_mut(&mut self) -> Option<&mut TerminalTab> {
        self.tabs.get_mut(self.active_tab)
    }

    fn tab_mut(&mut self, id: u64) -> Option<&mut TerminalTab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    fn activate(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.tabs.len() {
            self.active_tab = index;
            self.tabs[index].used = Instant::now();
            self.marked_text = None;
            self.notice = None;
            self.selecting = false;
            self.scroll_remainder = 0.0;
            cx.notify();
        }
    }

    fn handle_mcp_command(
        &mut self,
        cmd: UserTerminalCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd {
            UserTerminalCommand::Resize {
                tab_id,
                session_id,
                cols,
                rows,
                allow,
                reply,
            } => {
                // Re-check authorization on the UI thread immediately before resizing.
                let res = if !allow() {
                    Err(TerminalOpError::Cancelled(CancelReason::Revoked))
                } else if let Some(tab) = self.tab_mut(tab_id)
                    && tab.mcp_mirror.session_id == session_id
                {
                    if tab.status != TerminalStatus::Online {
                        Err(TerminalOpError::NotConnected)
                    } else {
                        let cols = cols.clamp(20, 500);
                        let rows = rows.clamp(5, 200);
                        tab.resize = None;
                        tab.remote_resized = true;
                        tab.emulator.resize(cols, rows);
                        tab.selection = None;
                        tab.mcp_mirror.set_size(cols, rows);
                        tab.connection.resize_guarded(cols, rows, allow);
                        cx.notify();
                        Ok(())
                    }
                } else {
                    Err(TerminalOpError::SessionNotFound)
                };
                if let Some(reply) = reply {
                    let _ = reply.send(res);
                }
            }
            UserTerminalCommand::Close {
                tab_id,
                session_id,
                allow,
                reply,
            } => {
                // Re-check authorization on the UI thread immediately before closing.
                let res = if !allow() {
                    Err(TerminalOpError::Cancelled(CancelReason::Revoked))
                } else if let Some(tab) = self
                    .tabs
                    .iter()
                    .find(|tab| tab.id == tab_id && tab.mcp_mirror.session_id == session_id)
                {
                    match tab.status {
                        TerminalStatus::Exited => {
                            self.close_tab(tab_id, window, cx);
                            Ok(true)
                        }
                        TerminalStatus::Online => {
                            self.close_tab(tab_id, window, cx);
                            Ok(false)
                        }
                        // Cannot confirm remote shell termination while disconnected
                        // or still connecting; do not falsely report `closed = true`.
                        TerminalStatus::Connecting
                        | TerminalStatus::Reconnecting
                        | TerminalStatus::Error => Err(TerminalOpError::CloseUnconfirmed),
                    }
                } else {
                    Err(TerminalOpError::SessionNotFound)
                };
                if let Some(reply) = reply {
                    let _ = reply.send(res);
                }
            }
        }
    }

    fn rotate_tab_mirror(&mut self, id: u64) {
        let shell_gen = uuid::Uuid::new_v4().simple();
        let host_id = self.host.host_id.clone();
        let cmd_tx = self.mcp_cmd_tx.clone();
        let mcp = Arc::clone(&self.mcp);
        let Some(tab) = self.tab_mut(id) else {
            return;
        };
        let old_session_id = tab.mcp_mirror.session_id.clone();
        let (cols, rows) = tab.emulator.size();
        let new_mirror = Arc::new(TerminalMirror::new(
            format!("tab:{host_id}:{id}:{shell_gen}"),
            host_id.clone(),
            crate::mcp::sessions::TerminalOwner::UserTab,
            cols,
            rows,
        ));
        let new_sink = Arc::new(UserTerminalSink {
            connection: Arc::clone(&tab.connection),
            mirror: Arc::clone(&new_mirror),
            cmd_tx,
            tab_id: id,
        });
        mcp.sessions
            .replace_user_terminal(&tab.mcp_mirror, Arc::clone(&new_mirror), new_sink);
        mcp.notify_terminal_closed(&host_id, &old_session_id);
        tab.mcp_mirror = new_mirror;
        tab.shell_initialized = false;
    }

    fn close_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        // Dropping the connection ends the remote shell.
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            window.remove_window();
            return;
        }
        if index < self.active_tab {
            self.active_tab -= 1;
            cx.notify();
        } else if index == self.active_tab {
            self.activate(index.min(self.tabs.len() - 1), cx);
        } else {
            cx.notify();
        }
    }

    fn handle_event(&mut self, id: u64, event: TerminalEvent, cx: &mut Context<Self>) {
        let Some(tab) = self.tab_mut(id) else {
            return;
        };
        if !tab.connection.is_current(event.generation) {
            return;
        }
        match event.event {
            TerminalClientEvent::Connecting => {
                if tab.lost_at.is_none() {
                    tab.status = TerminalStatus::Connecting;
                    tab.detail = TerminalDetail::Label(tr::terminal_connecting);
                    tab.mcp_mirror.set_status(
                        TerminalSessionStatus::Connecting,
                        event.generation,
                        None,
                        None,
                        None,
                    );
                }
            }
            TerminalClientEvent::Ready(welcome) => {
                if !welcome.resumed {
                    if tab.shell_initialized {
                        self.rotate_tab_mirror(id);
                    }
                    let Some(tab) = self.tab_mut(id) else {
                        return;
                    };
                    tab.emulator.reset();
                    tab.selection = None;
                    tab.last_output_seq = 0;
                    tab.shell_initialized = true;
                } else {
                    tab.shell_initialized = true;
                }
                let Some(tab) = self.tab_mut(id) else {
                    return;
                };
                let remote_sid = welcome.session_id.clone();
                tab.session_id = Some(welcome.session_id);
                tab.retention = Duration::from_millis(welcome.retention_ms);
                tab.lost_at = None;
                tab.attempts = 0;
                tab.status = TerminalStatus::Online;
                tab.detail = TerminalDetail::Label(if welcome.resumed {
                    tr::terminal_resumed
                } else {
                    tr::terminal_secure
                });
                // The window may have changed size during the handshake.
                let (cols, rows) = tab.emulator.size();
                if (cols, rows) != (welcome.cols, welcome.rows) {
                    tab.connection.resize(cols, rows);
                }
                tab.mcp_mirror.set_size(cols, rows);
                tab.mcp_mirror.set_status(
                    TerminalSessionStatus::Online,
                    event.generation,
                    Some(remote_sid),
                    None,
                    None,
                );
            }
            TerminalClientEvent::Output {
                seq,
                bytes,
                truncated,
            } => {
                if seq <= tab.last_output_seq {
                    return;
                }
                tab.last_output_seq = seq;
                let selected = tab.selected_text();
                if truncated {
                    tab.emulator.reset();
                    tab.detail = TerminalDetail::Label(tr::terminal_overflow);
                }
                let replies = tab.emulator.process(&bytes);
                if !replies.is_empty() {
                    let _ = tab.connection.send_input(&replies);
                }
                let (cols, rows) = tab.emulator.size();
                tab.mcp_mirror.record_output(
                    seq,
                    &bytes,
                    truncated,
                    tab.emulator.visible_text(),
                    cols,
                    rows,
                );
                // A selection names cells. Drop it once they show other text.
                if selected.is_some() && tab.selected_text() != selected {
                    tab.selection = None;
                }
                // Nothing of a background tab's screen is visible.
                if self.active_tab().is_some_and(|tab| tab.id != id) {
                    return;
                }
            }
            TerminalClientEvent::Exit(exit) => {
                let exit_code = exit.exit_code;
                tab.status = TerminalStatus::Exited;
                tab.detail = TerminalDetail::Exit(exit);
                tab.session_id = None;
                tab.lost_at = None;
                tab.mcp_mirror.set_status(
                    TerminalSessionStatus::Exited,
                    event.generation,
                    None,
                    exit_code,
                    None,
                );
            }
            TerminalClientEvent::Disconnected {
                reason,
                code,
                retryable,
            } => {
                let lost_at = *tab.lost_at.get_or_insert_with(Instant::now);
                let delay = Duration::from_secs(1 << tab.attempts.min(3)).min(MAX_RECONNECT_DELAY);
                let in_time = lost_at.elapsed() + delay < tab.retention;
                if retryable && tab.session_id.is_some() && in_time {
                    tab.attempts += 1;
                    tab.status = TerminalStatus::Reconnecting;
                    tab.detail = TerminalDetail::Retry(reason, delay.as_secs());
                    tab.mcp_mirror.set_status(
                        TerminalSessionStatus::Reconnecting,
                        event.generation,
                        None,
                        None,
                        code,
                    );
                    tab.reconnect = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(delay).await;
                        let _ = this.update(cx, |view, cx| {
                            if let Some(tab) = view.tab_mut(id) {
                                tab.detail = TerminalDetail::Label(tr::auth_again);
                                tab.connect();
                                cx.notify();
                            }
                        });
                    }));
                } else {
                    tab.status = TerminalStatus::Error;
                    if code.is_some_and(refusal_ends_shell) {
                        tab.session_id = None;
                    }
                    tab.detail = TerminalDetail::Failure(code, reason);
                    tab.mcp_mirror.set_status(
                        TerminalSessionStatus::Disconnected,
                        event.generation,
                        None,
                        None,
                        code,
                    );
                }
            }
        }
        cx.notify();
    }

    fn reconnect_active(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        let active_id = self
            .active_tab()
            .filter(|tab| tab.session_id.is_none() && tab.shell_initialized)
            .map(|tab| tab.id);
        if let Some(id) = active_id {
            self.rotate_tab_mirror(id);
        }
        if let Some(tab) = self.active_tab_mut() {
            tab.status = TerminalStatus::Connecting;
            tab.detail = TerminalDetail::Label(if tab.session_id.is_some() {
                tr::resuming
            } else {
                tr::starting_shell
            });
            // Counts as a new loss, so automatic recovery starts over.
            tab.lost_at = None;
            tab.attempts = 0;
            tab.connect();
        }
        cx.notify();
    }

    /// Called while laying out, so the first frame after a window change
    /// already has the new number of rows and columns.
    fn layout(&mut self, bounds: Bounds<Pixels>, window: &Window, cx: &mut Context<Self>) -> Frame {
        let font_size = px(self.font_size);
        let text = window.text_system();
        let font_id = text.resolve_font(&terminal_font());
        let cell = size(
            text.ch_advance(font_id, font_size)
                .unwrap_or(font_size * 0.6),
            (text.ascent(font_id, font_size) + text.descent(font_id, font_size).abs()).ceil(),
        );
        let grid = Grid { bounds, cell };
        self.grid = Some(grid);
        let focused = self.focus_handle.is_focused(window) && window.is_window_active();
        let marked = self.marked_text.clone();
        let mut frame = Frame {
            grid,
            font_size,
            rows: Vec::new(),
            selection: None,
            cursor: None,
            focused,
            marked: None,
        };
        let Some(tab) = self.tabs.get_mut(self.active_tab) else {
            return frame;
        };
        let (cols, rows) = grid.size();
        // Only apply window-layout resizes when the actual window grid size
        // changed, so repaints do not clobber a remote MCP resize.
        if tab.last_layout_size != Some((cols, rows)) {
            let initial_after_remote = tab.last_layout_size.is_none() && tab.remote_resized;
            tab.last_layout_size = Some((cols, rows));
            if !initial_after_remote && tab.emulator.size() != (cols, rows) {
                tab.remote_resized = false;
                tab.emulator.resize(cols, rows);
                tab.mcp_mirror.set_size(cols, rows);
                tab.selection = None;
                let id = tab.id;
                tab.resize = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(RESIZE_DEBOUNCE).await;
                    let _ = this.update(cx, |view, _| {
                        if let Some(tab) = view.tab_mut(id) {
                            let (cols, rows) = tab.emulator.size();
                            tab.mcp_mirror.set_size(cols, rows);
                            tab.connection.resize(cols, rows);
                        }
                    });
                }));
            }
        }
        let (_, emu_rows) = tab.emulator.size();
        frame.rows = (0..emu_rows).map(|row| tab.emulator.row_runs(row)).collect();
        frame.selection = tab.selected();
        frame.cursor = tab
            .emulator
            .cursor()
            .filter(|_| tab.status == TerminalStatus::Online);
        frame.marked = marked.map(|text| (tab.emulator.cursor_position(), text));
        frame
    }

    fn send(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if bytes.is_empty() {
            return;
        }
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let result = tab.connection.send_input(bytes);
        if result.is_ok() {
            tab.emulator.scroll_to_bottom();
            tab.selection = None;
        }
        self.notice = match result {
            Ok(()) => None,
            Err(InputRejected::NotConnected) => Some(tr::input_offline),
            Err(InputRejected::TooLarge) => Some(tr::input_large),
        };
        cx.notify();
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = NativeBridge::local_clipboard_read_string() else {
            self.notice = Some(tr::clipboard_empty);
            cx.notify();
            return;
        };
        let bracketed = self
            .active_tab()
            .is_some_and(|tab| tab.emulator.bracketed_paste());
        self.send(&encode_paste(&text, bracketed), cx);
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let text = self.active_tab().and_then(TerminalTab::selected_text);
        self.notice = Some(match text.filter(|text| !text.is_empty()) {
            Some(text) if NativeBridge::local_clipboard_write_string(&text) => tr::copied,
            Some(_) => tr::copy_failed,
            None => tr::select_first,
        });
        cx.notify();
    }

    fn set_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        self.font_size = size.clamp(9.0, 24.0);
        cx.notify();
    }

    /// Returns false for shortcuts that belong to the app or to macOS.
    fn handle_shortcut(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !super::chrome::is_terminal_shortcut(keystroke) {
            return false;
        }
        let count = self.tabs.len();
        match keystroke.key.as_str() {
            "t" => self.add_tab(cx),
            "w" => {
                if let Some(id) = self.active_tab().map(|tab| tab.id) {
                    self.close_tab(id, window, cx);
                }
            }
            "v" => self.paste(cx),
            "c" => self.copy(cx),
            "[" | "{" if keystroke.modifiers.shift || keystroke.key == "{" => {
                self.activate((self.active_tab + count - 1) % count, cx);
            }
            "]" | "}" if keystroke.modifiers.shift || keystroke.key == "}" => {
                self.activate((self.active_tab + 1) % count, cx);
            }
            "tab" if keystroke.modifiers.shift => {
                self.activate((self.active_tab + count - 1) % count, cx);
            }
            "tab" => self.activate((self.active_tab + 1) % count, cx),
            "+" | "=" => self.set_font_size(self.font_size + 1.0, cx),
            "-" => self.set_font_size(self.font_size - 1.0, cx),
            "0" => self.set_font_size(DEFAULT_FONT_SIZE, cx),
            key => match key.parse::<usize>() {
                Ok(number @ 1..=9) => self.activate(number - 1, cx),
                _ => return false,
            },
        }
        true
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if self.handle_shortcut(keystroke, window, cx) {
            cx.stop_propagation();
            return;
        }
        if keystroke.modifiers.platform {
            return;
        }
        // Enter, Escape and the arrows drive the input method's candidates.
        if self.marked_text.is_some() {
            return;
        }
        // AltGr characters arrive as text.
        if event.prefer_character_input {
            return;
        }
        let modifiers = TerminalModifiers {
            control: keystroke.modifiers.control,
            alt: keystroke.modifiers.alt,
            shift: keystroke.modifiers.shift,
            platform: false,
        };
        let application_cursor = self
            .active_tab()
            .is_some_and(|tab| tab.emulator.application_cursor());
        if let Some(bytes) = encode_terminal_key(&keystroke.key, modifiers, application_cursor) {
            self.send(&bytes, cx);
            cx.stop_propagation();
        }
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let Some(grid) = self.grid else {
            return;
        };
        self.scroll_remainder += event.delta.pixel_delta(grid.cell.height).y / grid.cell.height;
        let lines = self.scroll_remainder.trunc();
        self.scroll_remainder -= lines;
        let lines = lines as i32;
        let Some(tab) = self.active_tab_mut().filter(|_| lines != 0) else {
            return;
        };
        if tab.emulator.alternate_screen() {
            // Full-screen programs have no history here. Let them scroll.
            let key = if lines > 0 { "up" } else { "down" };
            let arrow = encode_terminal_key(
                key,
                TerminalModifiers::default(),
                tab.emulator.application_cursor(),
            )
            .unwrap_or_default();
            let _ = tab
                .connection
                .send_input(&arrow.repeat(lines.unsigned_abs().min(20) as usize));
        } else {
            tab.emulator.scroll(lines);
            tab.selection = None;
            cx.notify();
        }
    }

    fn render_tab(&self, index: usize, tab: &TerminalTab, cx: &Context<Self>) -> impl IntoElement {
        let active = index == self.active_tab;
        let id = tab.id;
        div()
            .id(("terminal-tab", id))
            .h_full()
            .flex_1()
            .min_w(px(92.0))
            .max_w(px(210.0))
            .px(px(11.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_pointer()
            .border_r_1()
            .border_color(rgb(0x27272A))
            .bg(rgb(if active { 0x18181B } else { 0x111113 }))
            .text_color(rgb(if active { 0xF4F4F5 } else { 0xA1A1AA }))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(index) = this.tabs.iter().position(|tab| tab.id == id) {
                    this.activate(index, cx);
                }
            }))
            .child(status_dot(tab.status.color()))
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.0))
                    .truncate()
                    .child(tr::terminal_tab(tab.id)),
            )
            .child(
                div()
                    .id(("terminal-tab-close", id))
                    .flex_none()
                    .size(px(18.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(14.0))
                    .hover(|style| style.bg(rgb(0x3F3F46)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_tab(id, window, cx);
                    }))
                    .child("×"),
            )
    }

    fn render_grid(&self, cx: &Context<Self>) -> impl IntoElement {
        let focus = self.focus_handle.clone();
        let layout_view = cx.entity();
        let input_view = layout_view.clone();
        div()
            .id("terminal-grid")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .px(px(PADDING_X))
            .py(px(PADDING_Y))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    let cell = this.grid.map(|grid| grid.cell_at(event.position));
                    this.selecting = cell.is_some();
                    if let Some(tab) = this.active_tab_mut() {
                        tab.selection = cell.map(|cell| (cell, None));
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if !this.selecting {
                    return;
                }
                if !event.dragging() {
                    // The button was released outside the window.
                    this.selecting = false;
                    return;
                }
                let cell = this.grid.map(|grid| grid.cell_at(event.position));
                if let Some(tab) = this.active_tab_mut()
                    && let Some((anchor, head)) = tab.selection.as_mut()
                    && let Some(cell) = cell
                    && (head.is_some() || *anchor != cell)
                    && *head != Some(cell)
                {
                    *head = Some(cell);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_scroll(
                cx.listener(|this, event: &ScrollEvent, _, cx| this.handle_scroll(event, cx)),
            )
            .child(
                canvas(
                    move |bounds, window, cx| {
                        layout_view.update(cx, |view, cx| view.layout(bounds, window, cx))
                    },
                    move |bounds, frame, window, cx| {
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, input_view),
                            cx,
                        );
                        frame.paint(window, cx);
                    },
                )
                .size_full(),
            )
    }
}

impl Frame {
    fn paint(self, window: &mut Window, cx: &mut App) {
        let grid = self.grid;
        for (row, runs) in (0u16..).zip(&self.rows) {
            for run in runs {
                if let Some(bg) = run.style.bg {
                    window.paint_quad(fill(grid.span((row, run.col), run.width), rgb(bg)));
                }
            }
        }
        if let Some((start, end)) = self.selection {
            let cols = grid.size().0;
            for row in start.0..=end.0 {
                let from = if row == start.0 { start.1 } else { 0 };
                let to = if row == end.0 { end.1 + 1 } else { cols };
                window.paint_quad(fill(
                    grid.span((row, from), to.saturating_sub(from)),
                    rgb(0x264F78),
                ));
            }
        }
        if let Some(cursor) = self.cursor {
            let bounds = grid.span(cursor, 1);
            window.paint_quad(if self.focused {
                fill(bounds, rgb(0x71717A))
            } else {
                outline(bounds, rgb(0x71717A), BorderStyle::Solid)
            });
        }
        for (row, runs) in (0u16..).zip(&self.rows) {
            for run in runs {
                let line = shape(run, self.font_size, grid.cell.width, window);
                let _ = line.paint(
                    grid.origin((row, run.col)),
                    grid.cell.height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        }
        if let Some(((row, col), text)) = self.marked {
            let run = TextRun {
                len: text.len(),
                font: terminal_font(),
                color: rgb(0xFDE68A).into(),
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.0),
                    ..Default::default()
                }),
                strikethrough: None,
            };
            let line = window
                .text_system()
                .shape_line(text.into(), self.font_size, &[run], None);
            let mut origin = grid.origin((row, col));
            // Keep the composition in view near the right edge.
            origin.x = origin
                .x
                .min(grid.bounds.right() - line.width)
                .max(grid.bounds.left());
            window.paint_quad(fill(
                Bounds {
                    origin,
                    size: size(line.width, grid.cell.height),
                },
                rgb(0x27272A),
            ));
            let _ = line.paint(origin, grid.cell.height, TextAlign::Left, None, window, cx);
        }
    }
}

fn shape(run: &CellRun, font_size: Pixels, cell_width: Pixels, window: &Window) -> ShapedLine {
    let mut font = terminal_font();
    if run.style.bold {
        font.weight = FontWeight::BOLD;
    }
    if run.style.italic {
        font.style = FontStyle::Italic;
    }
    let text_run = TextRun {
        len: run.text.len(),
        font,
        color: rgb(run.style.fg).into(),
        background_color: None,
        underline: run.style.underline.then(|| UnderlineStyle {
            thickness: px(1.0),
            ..Default::default()
        }),
        strikethrough: None,
    };
    // Other characters stand alone and may be two cells wide.
    let force_width = run.text.is_ascii().then_some(cell_width);
    window
        .text_system()
        .shape_line(run.text.clone().into(), font_size, &[text_run], force_width)
}

fn status_dot(color: u32) -> impl IntoElement {
    div()
        .flex_none()
        .size(px(6.0))
        .rounded(px(3.0))
        .bg(rgb(color))
}

fn toolbar_button(id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(5.0))
        .text_size(px(12.0))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x27272A)))
        .child(label)
}

impl Focusable for TerminalWorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for TerminalWorkspaceView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let text: Vec<u16> = self.marked_text.as_ref()?.encode_utf16().collect();
        let range = range.start.min(text.len())..range.end.min(text.len());
        let part = String::from_utf16_lossy(text.get(range.clone())?);
        *adjusted_range = Some(range);
        Some(part)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self
            .marked_text
            .as_ref()
            .map_or(0, |text| text.encode_utf16().count());
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let text = self.marked_text.as_ref()?;
        Some(0..text.encode_utf16().count())
    }

    /// Committed text arrives through `replace_text_in_range`, so this is a
    /// composition that was abandoned.
    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_text = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text = None;
        self.send(text.replace('\n', "\r").as_bytes(), cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Deleting the whole composition ends it.
        self.marked_text = (!new_text.is_empty()).then(|| new_text.to_string());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cursor = self.active_tab()?.emulator.cursor_position();
        Some(self.grid?.span(cursor, 1))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        true
    }
}

impl Render for TerminalWorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_window_title(&tr::terminal_window_title(&self.host.host_name));
        let (status, detail, resumable) = self
            .active_tab()
            .map(|tab| (tab.status, tab.detail.text(), tab.session_id.is_some()))
            .unwrap_or((TerminalStatus::Exited, String::new(), false));
        let action = match status {
            TerminalStatus::Connecting | TerminalStatus::Online => None,
            TerminalStatus::Reconnecting => Some(tr::reconnect_now()),
            TerminalStatus::Error if resumable => Some(tr::reconnect()),
            TerminalStatus::Error | TerminalStatus::Exited => Some(tr::new_shell()),
        };
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| self.render_tab(index, tab, cx))
            .collect();

        div()
            .track_focus(&self.focus_handle)
            .key_context(KEY_CONTEXT)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(DEFAULT_BG))
            .text_color(rgb(DEFAULT_FG))
            .on_key_down(cx.listener(Self::handle_key))
            .map(|root| {
                #[cfg(target_os = "macos")]
                let root = root
                    .on_action(cx.listener(|this, _: &component::input::Copy, _, cx| this.copy(cx)))
                    .on_action(cx.listener(|this, _: &component::input::Paste, _, cx| this.paste(cx)));
                root
            })
            .child(
                div()
                    .flex_none()
                    .h(px(TAB_BAR_HEIGHT))
                    .w_full()
                    .flex()
                    .items_stretch()
                    .bg(rgb(0x111113))
                    .border_b_1()
                    .border_color(rgb(0x27272A))
                    .child(
                        div()
                            .id("terminal-tabs")
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_x_scroll()
                            .children(tabs)
                            .child(
                                div()
                                    .id("terminal-new-tab")
                                    .flex_none()
                                    .w(px(42.0))
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(18.0))
                                    .hover(|style| style.bg(rgb(0x27272A)))
                                    .on_click(cx.listener(|this, _, _, cx| this.add_tab(cx)))
                                    .child("+"),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(14.0))
                            .flex()
                            .items_center()
                            .text_size(px(12.0))
                            .text_color(rgb(0xA1A1AA))
                            .child(self.host.host_name.clone()),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .h(px(TOOLBAR_HEIGHT))
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(rgb(0x1F1F23))
                    .child(
                        toolbar_button("terminal-copy", tr::copy())
                            .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
                    )
                    .child(
                        toolbar_button("terminal-paste", tr::paste())
                            .on_click(cx.listener(|this, _, _, cx| this.paste(cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(rgb(tokens::WARNING_BRIGHT))
                            .children(self.notice.map(|message| message())),
                    )
                    .when_some(action, |bar, label| {
                        bar.child(
                            toolbar_button("terminal-reconnect", label)
                                .bg(rgb(tokens::PRIMARY_HOVER))
                                .on_click(cx.listener(|this, _, _, cx| this.reconnect_active(cx))),
                        )
                    }),
            )
            .child(self.render_grid(cx))
            .child(
                div()
                    .flex_none()
                    .h(px(STATUS_HEIGHT))
                    .px(px(12.0))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .border_t_1()
                    .border_color(rgb(0x1F1F23))
                    .bg(rgb(0x111113))
                    .text_size(px(11.0))
                    .text_color(rgb(0xA1A1AA))
                    .child(div().flex().items_center().gap_2()
                        .child(status_dot(status.color()))
                        .child(div().min_w_0().truncate().child(format!("{} · {detail}", status.label()))))
                    // An error needs the room more.
                    .when(status == TerminalStatus::Online, |bar| {
                        bar.child(div().flex_none().child(super::chrome::terminal_keys()))
                    }),
            )
    }
}

#[cfg(test)]
mod mcp_ui_tests {
    use super::*;
    use crate::mcp::audit::AuditLogger;
    use crate::mcp::policy::{GrantScope, McpAction, McpPolicyEngine, McpPolicyStore};
    use crate::mcp::remote_app::UnavailableRemoteAppProvider;
    use crate::mcp::sessions::SessionRegistry;
    use crate::model::store::ClientStoreData;
    use crate::transport::{DeskPaneTransport, IrohTransport};
    use deskpane_host::config::{HostStore, PairedClient};
    use deskpane_host::desktop::mock::MockDesktopBackend;
    use deskpane_host::server::start_tls_server;
    use deskpane_host::session::HostRuntime;
    use serde_json::json;

    #[::core::prelude::v1::test]
    fn gpui_user_tab_confirms_resize_and_real_shell_close_via_mcp() {
        #[cfg(windows)]
        if deskpane_host::elevation::is_process_elevated().unwrap_or(false) {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        let tls = store.load_or_generate_tls("UiTestHost").unwrap();
        state.paired_clients = vec![PairedClient {
            kind: Default::default(),
            client_id: "mac-ui".into(),
            client_name: "MacUI".into(),
            auth_token: "ui-secret-token".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: true,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        }];
        store.save_state(&state).unwrap();
        let runtime = Arc::new(HostRuntime::new(
            store,
            state,
            Arc::new(MockDesktopBackend::default()),
            None,
        ));
        let host_server = crate::transport::client::shared_runtime()
            .block_on(start_tls_server("127.0.0.1:0", &tls, runtime.clone()))
            .unwrap();
        let transport: Arc<dyn HostTransport> = Arc::new(DeskPaneTransport(IrohTransport::new(
            dir.path().join("client.key"),
        )));
        let record = PairedHostRecord {
            host_id: "host-ui".into(),
            host_name: "UiTestHost".into(),
            address: "127.0.0.1".into(),
            port: host_server.local_addr.port(),
            cert_fingerprint: tls.fingerprint_sha256,
            auth_token: "ui-secret-token".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: Some("mac-ui".into()),
            wake_interfaces: Vec::new(),
            power_capable: None,
        };
        let store_data = ClientStoreData {
            client_id: "mac-ui".into(),
            client_name: "MacUI".into(),
            hosts: vec![record.clone()],
        };

        let policy = Arc::new(McpPolicyEngine::open(McpPolicyStore::new(
            dir.path().join("mcp_policy.json"),
        )));
        let audit = Arc::new(AuditLogger::open(dir.path().join("mcp_audit.jsonl")));
        let sessions = Arc::new(SessionRegistry::new(
            store_data.client_id.clone(),
            store_data.client_name.clone(),
            Some(transport.clone()),
        ));
        let _ = sessions.sync_paired_hosts(&store_data);
        let mcp = McpService::with_components(
            policy,
            audit,
            sessions,
            Arc::new(UnavailableRemoteAppProvider),
            dir.path().join("mcp.sock"),
        );
        #[cfg(unix)]
        mcp.set_enabled(true).unwrap();
        #[cfg(not(unix))]
        mcp.policy.set_enabled(true).unwrap();
        mcp.register_agent("ui-agent", "UI Agent").unwrap();

        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let mcp_for_view = Arc::clone(&mcp);
        let (view, cx) = app.add_window_view(move |window, cx| {
            TerminalWorkspaceView::new(
                record,
                "mac-ui".into(),
                "MacUI".into(),
                transport,
                mcp_for_view,
                window,
                cx,
            )
        });

        // Wait for the real GPUI tab to finish connecting to the real PTY Host.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            cx.run_until_parked();
            let list = mcp.sessions.list_all_terminal_sessions_for_ui();
            if list.first().is_some_and(|s| s.status == "online") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let session_id = mcp.sessions.list_all_terminal_sessions_for_ui()[0]
            .session_id
            .clone();
        assert_eq!(runtime.terminals.running_count(), 1);

        // Grant read, write & close on this exact UI tab session.
        mcp.grant(
            "ui-agent",
            "host-ui",
            McpAction::TerminalRead,
            GrantScope::Session {
                session_id: session_id.clone(),
            },
        )
        .unwrap();
        let write_grant_1 = mcp
            .grant(
                "ui-agent",
                "host-ui",
                McpAction::TerminalWrite,
                GrantScope::Session {
                    session_id: session_id.clone(),
                },
            )
            .unwrap();
        mcp.grant(
            "ui-agent",
            "host-ui",
            McpAction::TerminalClose,
            GrantScope::Session {
                session_id: session_id.clone(),
            },
        )
        .unwrap();

        // Trigger an initial GPUI paint/layout before MCP resize so repaint
        // preservation is verified against a real laid-out window.
        cx.refresh().unwrap();
        cx.run_until_parked();

        // 1. Remote resize via MCP must synchronize TerminalWorkspaceView's real
        //    emulator, mirror, AND real Host PTY, and survive GPUI repaints.
        let mcp_resize = Arc::clone(&mcp);
        let sid_resize = session_id.clone();
        let resize_handle = crate::transport::client::shared_runtime().spawn(async move {
            mcp_resize
                .dispatcher
                .call_tool(
                    Some("ui-agent"),
                    "terminal_write",
                    json!({
                        "host_id": "host-ui",
                        "session_id": sid_resize,
                        "resize": { "cols": 36, "rows": 14 }
                    }),
                )
                .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !resize_handle.is_finished() && Instant::now() < deadline {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        let resize_resp = crate::transport::client::shared_runtime()
            .block_on(resize_handle)
            .unwrap();
        assert_eq!(resize_resp["isError"], json!(false));
        cx.refresh().unwrap();
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.tabs[0].emulator.size(), (36, 14));
            assert_eq!(v.tabs[0].mcp_mirror.snapshot(None).cols, 36);
            assert_eq!(v.tabs[0].mcp_mirror.snapshot(None).rows, 14);
        });

        #[cfg(unix)]
        let assert_pty_size = |expected: &str, marker: &str, cx: &mut gpui::VisualTestContext| {
            let cmd = format!("printf '{marker}:'; stty size\r");
            view.update(cx, |v, cx| v.send(cmd.as_bytes(), cx));
            let expected_line = format!("{marker}:{expected}");
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut found = false;
            while Instant::now() < deadline {
                cx.run_until_parked();
                let snap = view.read_with(cx, |v, _| v.tabs[0].mcp_mirror.snapshot(None));
                if snap.recent_output.contains(&expected_line) || snap.visible_text.contains(&expected_line) {
                    found = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(found, "real PTY did not report expected size {expected_line}");
        };

        #[cfg(unix)]
        assert_pty_size("14 36", "SZ1", cx);

        // 2. Queued resize under grant G1 -> revoke G1 + re-grant G2 BEFORE UI
        //    pumps the command -> must NOT reach UI or real PTY, while user input works.
        let mcp_revoked = Arc::clone(&mcp);
        let sid_revoked = session_id.clone();
        let revoked_handle = crate::transport::client::shared_runtime().spawn(async move {
            mcp_revoked
                .dispatcher
                .call_tool(
                    Some("ui-agent"),
                    "terminal_write",
                    json!({
                        "host_id": "host-ui",
                        "session_id": sid_revoked,
                        "resize": { "cols": 60, "rows": 20 }
                    }),
                )
                .await
        });
        // Give the spawned task a moment to enqueue the UI command without pumping UI.
        std::thread::sleep(Duration::from_millis(40));
        mcp.revoke_grant(&write_grant_1.grant_id).unwrap();
        mcp.grant(
            "ui-agent",
            "host-ui",
            McpAction::TerminalWrite,
            GrantScope::Session {
                session_id: session_id.clone(),
            },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !revoked_handle.is_finished() && Instant::now() < deadline {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        let revoked_resp = crate::transport::client::shared_runtime()
            .block_on(revoked_handle)
            .unwrap();
        assert_eq!(revoked_resp["isError"], json!(true));
        view.read_with(cx, |v, _| {
            assert_eq!(v.tabs[0].emulator.size(), (36, 14));
            assert_eq!(v.tabs[0].mcp_mirror.snapshot(None).cols, 36);
            assert_eq!(v.tabs[0].mcp_mirror.snapshot(None).rows, 14);
        });
        #[cfg(unix)]
        assert_pty_size("14 36", "SZ2", cx);

        // 3. Queued resize under service epoch 1 -> Stop All + re-enable BEFORE UI
        //    pumps -> must NOT reach UI or real PTY, while user tab & input stay alive.
        let mcp_stopped = Arc::clone(&mcp);
        let sid_stopped = session_id.clone();
        let stopped_handle = crate::transport::client::shared_runtime().spawn(async move {
            mcp_stopped
                .dispatcher
                .call_tool(
                    Some("ui-agent"),
                    "terminal_write",
                    json!({
                        "host_id": "host-ui",
                        "session_id": sid_stopped,
                        "resize": { "cols": 72, "rows": 22 }
                    }),
                )
                .await
        });
        std::thread::sleep(Duration::from_millis(40));
        crate::transport::client::shared_runtime()
            .block_on(mcp.emergency_stop_all_async())
            .unwrap();
        #[cfg(unix)]
        mcp.set_enabled(true).unwrap();
        #[cfg(not(unix))]
        mcp.policy.set_enabled(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stopped_handle.is_finished() && Instant::now() < deadline {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        let stopped_resp = crate::transport::client::shared_runtime()
            .block_on(stopped_handle)
            .unwrap();
        assert_eq!(stopped_resp["isError"], json!(true));
        view.read_with(cx, |v, _| {
            assert_eq!(v.tabs.len(), 1, "Stop All must preserve user tab");
            assert_eq!(v.tabs[0].emulator.size(), (36, 14));
            assert_eq!(v.tabs[0].mcp_mirror.snapshot(None).cols, 36);
            assert_eq!(v.tabs[0].mcp_mirror.snapshot(None).rows, 14);
        });
        #[cfg(unix)]
        assert_pty_size("14 36", "SZ3", cx);

        // 4. Authorized terminal_close via MCP must wait for BOTH UI tab removal
        //    AND real Host PTY shell termination before returning `closed: true`.
        mcp.grant(
            "ui-agent",
            "host-ui",
            McpAction::TerminalClose,
            GrantScope::Session {
                session_id: session_id.clone(),
            },
        )
        .unwrap();
        let mcp_close = Arc::clone(&mcp);
        let sid_close = session_id.clone();
        let close_handle = crate::transport::client::shared_runtime().spawn(async move {
            mcp_close
                .dispatcher
                .call_tool(
                    Some("ui-agent"),
                    "terminal_close",
                    json!({ "host_id": "host-ui", "session_id": sid_close }),
                )
                .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !close_handle.is_finished() && Instant::now() < deadline {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        let close_resp = crate::transport::client::shared_runtime()
            .block_on(close_handle)
            .unwrap();
        assert_eq!(close_resp["isError"], json!(false));
        assert_eq!(close_resp["structuredContent"]["closed"], json!(true));
        view.read_with(cx, |v, _| {
            assert!(v.tabs.is_empty(), "UI tab must be removed before close returns");
        });
        assert_eq!(
            runtime.terminals.running_count(),
            0,
            "Host PTY shell must already be terminated when terminal_close returns closed=true"
        );
        mcp.shutdown();
    }

    #[::core::prelude::v1::test]
    fn dropped_close_or_resize_future_invalidates_unconsumed_ui_command() {
        let (guard, alive) = CancelCommandOnDrop::new();
        assert!(alive.load(std::sync::atomic::Ordering::SeqCst));
        drop(guard);
        assert!(
            !alive.load(std::sync::atomic::Ordering::SeqCst),
            "dropping an unconfirmed UI command future must cancel it before UI drains"
        );

        let (mut guard2, alive2) = CancelCommandOnDrop::new();
        guard2.disarm();
        drop(guard2);
        assert!(
            alive2.load(std::sync::atomic::Ordering::SeqCst),
            "disarming after UI confirmation must keep outbound wire frames allowed"
        );
    }
}
