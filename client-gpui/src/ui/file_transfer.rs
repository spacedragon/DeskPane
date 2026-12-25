//! Standalone bidirectional file transfer workspace window.
//!
//! Opens directly from the paired device card without entering the desktop, or from
//! an active desktop session. Supports remote directory browsing, Chinese/UTF-8 paths,
//! file & directory upload/download, real-time progress, cancellation, resume, SHA-256
//! integrity badges, and interactive no-auto-overwrite conflict resolution.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use async_channel::Receiver;
use deskpane_host::file_transfer::pacer::VideoQueuePressure;
use deskpane_host::file_transfer::path_safety::default_transfer_dir;
use deskpane_i18n as tr;
use deskpane_protocol::{
    ConflictDecision, ConflictPolicy, ErrorCode, FileEntryInfo, FileTransferDirection,
};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    Disableable as _, Icon,
    button::{Button, ButtonVariants as _},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

#[cfg(not(windows))]
use crate::bridge::NativeBridge;
use crate::model::store::PairedHostRecord;
use crate::transport::HostTransport;
use crate::transport::file_transfer::{
    FileTransferClientEvent, FileTransferCommand, FileTransferConnection, FileTransferEvent,
};
use crate::ui::controller::{AppController, LanguageChanged};
use crate::ui::theme::tokens;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pick {
    Files,
    Folder,
    Destination,
}

impl Pick {
    fn options(self) -> PathPromptOptions {
        PathPromptOptions {
            files: self == Self::Files,
            directories: self != Self::Files,
            multiple: self == Self::Files,
            prompt: Some(
                match self {
                    Self::Files => tr::ft_picker_select_files(),
                    Self::Folder => tr::ft_picker_select_folder(),
                    Self::Destination => tr::ft_picker_select_dest(),
                }
                .into(),
            ),
        }
    }

    fn selection(self, paths: Option<Vec<PathBuf>>) -> Option<Vec<PathBuf>> {
        paths.filter(|paths| !paths.is_empty() && (self == Self::Files || paths.len() == 1))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionStatus {
    Connecting,
    Connected,
    PermissionDenied,
    Unsupported,
    Disconnected(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TransferStatus {
    Running,
    Resuming,
    Completed { verified: bool },
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone)]
struct PendingConflict {
    transfer_id: String,
    entry_id: u32,
    relative_path: String,
}

#[derive(Debug, Clone)]
struct TransferRecord {
    id: String,
    direction: FileTransferDirection,
    label: String,
    bytes_transferred: u64,
    total_bytes: u64,
    current_file: String,
    started_at: Instant,
    status: TransferStatus,
    resumable: bool,
    resume_token: String,
    /// Saved parameters so an interrupted transfer can be resumed cleanly.
    local_sources: Vec<PathBuf>,
    remote_source_path: Option<String>,
    remote_dest_dir: String,
    local_dest_dir: PathBuf,
    conflict_policy: ConflictPolicy,
}

// Own one dialog result per view. A new picker, reconnect or directory change
// invalidates any outstanding choice, even if a native dialog is still closing.
#[derive(Default)]
struct PickerScope(u64);

impl PickerScope {
    fn advance(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1);
        self.0
    }

    fn take(&mut self, token: u64) -> bool {
        if token != self.0 {
            return false;
        }
        self.advance();
        true
    }
}

#[cfg(any(target_os = "linux", test))]
fn background_dialog(
    pick: impl FnOnce() -> Vec<PathBuf> + Send + 'static,
) -> std::io::Result<Receiver<Vec<PathBuf>>> {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new()
        .name("file-picker".into())
        .spawn(move || {
            let _ = tx.try_send(pick());
        })?;
    Ok(rx)
}

pub struct FileTransferWorkspaceView {
    picker: PickerScope,
    host: PairedHostRecord,
    connection: Arc<FileTransferConnection>,
    status: ConnectionStatus,
    current_remote_dir: String,
    parent_remote_dir: Option<String>,
    remote_entries: Vec<FileEntryInfo>,
    selected_entry_path: Option<String>,
    /// Local files dropped where no remote folder was named. Kept until the user picks one.
    dropped: Vec<PathBuf>,
    local_download_dir: PathBuf,
    conflict_policy: ConflictPolicy,
    apply_conflict_to_all: bool,
    pending_conflicts: Vec<PendingConflict>,
    transfers: Vec<TransferRecord>,
    error_banner: Option<String>,
    focus_handle: FocusHandle,
    _event_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl FileTransferWorkspaceView {
    pub fn new(
        host: PairedHostRecord,
        client_id: String,
        client_name: String,
        transport: Arc<dyn HostTransport>,
        video_pressure: VideoQueuePressure,
        controller: Entity<AppController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (conn, rx) = FileTransferConnection::new(
            host.clone(),
            client_id,
            client_name,
            transport,
            video_pressure,
        );
        conn.connect(None);
        let host_name = host.host_name.clone();
        let language_sub = cx.subscribe_in(
            &controller,
            window,
            move |_, _, _: &LanguageChanged, window, _| {
                window.set_window_title(&tr::file_transfer_window_title(&host_name));
            },
        );
        let mut view = Self::with_connection(host, conn, rx, cx);
        view._subscriptions.push(language_sub);
        view
    }

    /// Shows a connection that was already started.
    pub fn with_connection(
        host: PairedHostRecord,
        connection: FileTransferConnection,
        rx: Receiver<FileTransferEvent>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            picker: PickerScope::default(),
            host,
            connection: Arc::new(connection),
            status: ConnectionStatus::Connecting,
            current_remote_dir: String::new(),
            parent_remote_dir: None,
            remote_entries: Vec::new(),
            selected_entry_path: None,
            dropped: Vec::new(),
            local_download_dir: default_transfer_dir(),
            conflict_policy: ConflictPolicy::Ask,
            apply_conflict_to_all: false,
            pending_conflicts: Vec::new(),
            transfers: Vec::new(),
            error_banner: None,
            focus_handle: cx.focus_handle(),
            _event_task: Self::spawn_events(rx, cx),
            _subscriptions: Vec::new(),
        }
    }

    fn spawn_events(rx: Receiver<FileTransferEvent>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let alive = this
                    .update(cx, |view, cx| {
                        view.on_event(ev);
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
    }

    fn on_event(&mut self, ev: FileTransferEvent) {
        if !self.connection.is_current(ev.generation) {
            return;
        }
        match ev.event {
            FileTransferClientEvent::Connecting => {
                self.status = ConnectionStatus::Connecting;
                self.error_banner = None;
            }
            FileTransferClientEvent::Ready(welcome) => {
                self.picker.advance();
                self.status = ConnectionStatus::Connected;
                self.error_banner = None;
                self.current_remote_dir = welcome.default_dir.clone();
                self.request_list_dir(Some(welcome.default_dir));
            }
            FileTransferClientEvent::DirListing(listing) => {
                if let Some(err) = listing.error {
                    self.error_banner = Some(err);
                } else {
                    self.error_banner = None;
                    if self.current_remote_dir != listing.path {
                        self.picker.advance();
                    }
                    self.current_remote_dir = listing.path;
                    self.parent_remote_dir = listing.parent_path;
                    self.remote_entries = listing.entries;
                    self.selected_entry_path = None;
                }
            }
            FileTransferClientEvent::MkdirResult(res) => {
                if let Some(err) = res.error {
                    self.error_banner = Some(err);
                } else {
                    self.request_list_dir(Some(self.current_remote_dir.clone()));
                }
            }
            FileTransferClientEvent::TransferStarted {
                transfer_id,
                direction,
                label,
                total_bytes,
                resume_token,
                ..
            } => {
                if let Some(rec) = self.transfers.iter_mut().find(|t| t.id == transfer_id) {
                    rec.total_bytes = total_bytes;
                    rec.bytes_transferred = 0;
                    rec.status = TransferStatus::Running;
                    rec.started_at = Instant::now();
                } else {
                    self.transfers.insert(
                        0,
                        TransferRecord {
                            id: transfer_id,
                            direction,
                            label,
                            bytes_transferred: 0,
                            total_bytes,
                            current_file: String::new(),
                            started_at: Instant::now(),
                            status: TransferStatus::Running,
                            resumable: false,
                            resume_token,
                            local_sources: Vec::new(),
                            remote_source_path: None,
                            remote_dest_dir: self.current_remote_dir.clone(),
                            local_dest_dir: self.local_download_dir.clone(),
                            conflict_policy: self.conflict_policy,
                        },
                    );
                }
            }
            FileTransferClientEvent::TransferProgress {
                transfer_id,
                bytes_transferred,
                total_bytes,
                current_file,
                resumed,
            } => {
                if let Some(rec) = self.transfers.iter_mut().find(|t| t.id == transfer_id) {
                    rec.bytes_transferred = bytes_transferred;
                    if total_bytes > 0 {
                        rec.total_bytes = total_bytes;
                    }
                    rec.current_file = current_file;
                    if resumed {
                        rec.status = TransferStatus::Resuming;
                    } else if matches!(rec.status, TransferStatus::Resuming) {
                        rec.status = TransferStatus::Running;
                    }
                }
            }
            FileTransferClientEvent::ConflictRequired {
                transfer_id,
                entry_id,
                relative_path,
            } => {
                if !self
                    .pending_conflicts
                    .iter()
                    .any(|c| c.transfer_id == transfer_id && c.entry_id == entry_id)
                {
                    self.pending_conflicts.push(PendingConflict {
                        transfer_id,
                        entry_id,
                        relative_path,
                    });
                }
            }
            FileTransferClientEvent::TransferCompleted {
                transfer_id,
                success,
                total_bytes,
                error_message,
                resumable,
                ..
            } => {
                self.pending_conflicts
                    .retain(|c| c.transfer_id != transfer_id);
                if let Some(rec) = self.transfers.iter_mut().find(|t| t.id == transfer_id) {
                    if success {
                        rec.bytes_transferred = rec.total_bytes.max(total_bytes);
                        rec.status = TransferStatus::Completed { verified: true };
                        rec.resumable = false;
                        if rec.direction == FileTransferDirection::Upload {
                            self.request_list_dir(Some(self.current_remote_dir.clone()));
                        }
                    } else if error_message.as_deref() == Some(tr::ft_status_cancelled()) {
                        rec.status = TransferStatus::Cancelled;
                        rec.resumable = false;
                    } else {
                        rec.status = TransferStatus::Failed(
                            error_message.unwrap_or_else(|| "transfer failed".into()),
                        );
                        rec.resumable = resumable;
                    }
                }
            }
            FileTransferClientEvent::Disconnected { reason, code, .. } => {
                self.picker.advance();
                self.pending_conflicts.clear();
                self.interrupt();
                self.status = match code {
                    Some(ErrorCode::FileTransferPermissionDenied) => {
                        ConnectionStatus::PermissionDenied
                    }
                    Some(ErrorCode::Unsupported) => ConnectionStatus::Unsupported,
                    _ => ConnectionStatus::Disconnected(reason),
                };
            }
        }
    }

    /// Ends transfers that a lost or replaced connection can no longer report,
    /// including commands that it never read.
    fn interrupt(&mut self) {
        for rec in &mut self.transfers {
            if matches!(
                rec.status,
                TransferStatus::Running | TransferStatus::Resuming
            ) {
                rec.status = TransferStatus::Failed(tr::ft_disconnected().into());
                rec.resumable = true;
            }
        }
    }

    /// The connection refuses commands only once it has ended.
    fn start(&mut self, cmd: FileTransferCommand, cx: &mut Context<Self>) {
        if !self.connection.send(cmd) {
            self.interrupt();
        }
        cx.notify();
    }

    fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.picker.advance();
        self.pending_conflicts.clear();
        self.interrupt();
        self.status = ConnectionStatus::Connecting;
        self.error_banner = None;
        let hint = (!self.current_remote_dir.is_empty()).then(|| self.current_remote_dir.clone());
        self.connection.connect(hint);
        cx.notify();
    }

    fn request_list_dir(&self, path: Option<String>) {
        let _ = self.connection.send(FileTransferCommand::ListDir {
            request_id: Uuid::new_v4().to_string(),
            path,
        });
    }

    fn pick(&mut self, kind: Pick, cx: &mut Context<Self>) {
        let token = self.picker.advance();
        let options = kind.options();
        #[cfg(windows)]
        {
            // GPUI owns the native IFileOpenDialog and handles user cancellation.
            let prompt = cx.prompt_for_paths(options);
            cx.spawn(async move |this, cx| {
                let result = prompt.await;
                let _ = this.update(cx, |view, cx| {
                    if !view.picker.take(token) {
                        return;
                    }
                    match result {
                        Ok(Ok(paths)) => view.picked(kind, paths, cx),
                        Ok(Err(e)) => {
                            view.error_banner = Some(e.to_string());
                            cx.notify();
                        }
                        Err(_) => {}
                    }
                });
            })
            .detach();
        }
        #[cfg(target_os = "linux")]
        {
            let title = options.prompt.as_deref().unwrap_or_default().to_owned();
            let (directories, multiple) = (options.directories, options.multiple);
            let rx = match background_dialog(move || {
                NativeBridge::pick_local_paths(directories, multiple, &title)
            }) {
                Ok(rx) => rx,
                Err(error) => {
                    self.error_banner = Some(error.to_string());
                    cx.notify();
                    return;
                }
            };
            cx.spawn(async move |this, cx| {
                if let Ok(paths) = rx.recv().await {
                    // The weak entity cannot keep a closed window alive.
                    let _ = this.update(cx, |view, cx| {
                        if view.picker.take(token) {
                            view.picked(kind, Some(paths), cx);
                        }
                    });
                }
            })
            .detach();
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            // AppKit must present the picker on the main thread.
            let paths = NativeBridge::pick_local_paths(
                options.directories,
                options.multiple,
                options.prompt.as_deref().unwrap_or_default(),
            );
            if self.picker.take(token) {
                self.picked(kind, Some(paths), cx);
            }
        }
    }

    fn picked(&mut self, kind: Pick, paths: Option<Vec<PathBuf>>, cx: &mut Context<Self>) {
        let Some(mut paths) = kind.selection(paths) else {
            return;
        };
        if kind == Pick::Destination {
            self.local_download_dir = paths.remove(0);
            cx.notify();
        } else {
            self.start_upload(paths, cx);
        }
    }

    /// Holds dropped files until the user confirms a remote folder. Nothing about
    /// them, not even a name, leaves this computer before that.
    pub fn offer_dropped(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            if !self.dropped.contains(&path) {
                self.dropped.push(path);
            }
        }
        cx.notify();
    }

    /// Files dropped on a remote folder shown in the list.
    fn drop_into(&mut self, paths: Vec<PathBuf>, dir: String, cx: &mut Context<Self>) {
        if self.status == ConnectionStatus::Connected && !dir.is_empty() {
            self.start_upload_to(paths, dir, cx);
        } else {
            self.offer_dropped(paths, cx);
        }
    }

    fn send_dropped(&mut self, dir: String, cx: &mut Context<Self>) {
        if self.status == ConnectionStatus::Connected && !dir.is_empty() {
            // One upload cannot hold two items of the same name. A later one stays
            // pending, so that sending it next raises the usual conflict question.
            let mut names = std::collections::HashSet::new();
            let (paths, later) = std::mem::take(&mut self.dropped)
                .into_iter()
                .partition(|p| {
                    names.insert(p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
                });
            self.dropped = later;
            self.start_upload_to(paths, dir, cx);
        }
    }

    fn start_upload(&mut self, sources: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.start_upload_to(sources, self.current_remote_dir.clone(), cx);
    }

    fn start_upload_to(&mut self, sources: Vec<PathBuf>, dir: String, cx: &mut Context<Self>) {
        if sources.is_empty() || self.status != ConnectionStatus::Connected {
            return;
        }
        let transfer_id = Uuid::new_v4().to_string();
        let resume_token = transfer_id.clone();
        let label = sources
            .first()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| transfer_id.clone());
        let label = if sources.len() > 1 {
            format!("{label} (+{})", sources.len() - 1)
        } else {
            label
        };

        self.transfers.insert(
            0,
            TransferRecord {
                id: transfer_id.clone(),
                direction: FileTransferDirection::Upload,
                label,
                bytes_transferred: 0,
                total_bytes: 0,
                current_file: String::new(),
                started_at: Instant::now(),
                status: TransferStatus::Running,
                resumable: false,
                resume_token: resume_token.clone(),
                local_sources: sources.clone(),
                remote_source_path: None,
                remote_dest_dir: dir.clone(),
                local_dest_dir: self.local_download_dir.clone(),
                conflict_policy: self.conflict_policy,
            },
        );
        self.start(
            FileTransferCommand::Upload {
                transfer_id,
                local_sources: sources,
                remote_dest_dir: dir,
                conflict_policy: self.conflict_policy,
                resume_token: Some(resume_token),
            },
            cx,
        );
    }

    fn start_download(&mut self, remote_path: String, cx: &mut Context<Self>) {
        if self.status != ConnectionStatus::Connected {
            return;
        }
        let transfer_id = Uuid::new_v4().to_string();
        let resume_token = transfer_id.clone();
        let label = PathBuf::from(&remote_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| remote_path.clone());

        self.transfers.insert(
            0,
            TransferRecord {
                id: transfer_id.clone(),
                direction: FileTransferDirection::Download,
                label,
                bytes_transferred: 0,
                total_bytes: 0,
                current_file: String::new(),
                started_at: Instant::now(),
                status: TransferStatus::Running,
                resumable: false,
                resume_token: resume_token.clone(),
                local_sources: Vec::new(),
                remote_source_path: Some(remote_path.clone()),
                remote_dest_dir: self.current_remote_dir.clone(),
                local_dest_dir: self.local_download_dir.clone(),
                conflict_policy: self.conflict_policy,
            },
        );
        self.start(
            FileTransferCommand::Download {
                transfer_id,
                remote_source_path: remote_path,
                local_dest_dir: self.local_download_dir.clone(),
                conflict_policy: self.conflict_policy,
                resume_token: Some(resume_token),
            },
            cx,
        );
    }

    fn resume_transfer(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.status != ConnectionStatus::Connected {
            return;
        }
        let Some(rec) = self.transfers.get_mut(index) else {
            return;
        };
        let new_id = Uuid::new_v4().to_string();
        rec.id = new_id.clone();
        rec.status = TransferStatus::Resuming;
        rec.resumable = false;
        rec.started_at = Instant::now();
        let cmd = match rec.direction {
            FileTransferDirection::Upload => FileTransferCommand::Upload {
                transfer_id: new_id,
                local_sources: rec.local_sources.clone(),
                remote_dest_dir: rec.remote_dest_dir.clone(),
                conflict_policy: rec.conflict_policy,
                resume_token: Some(rec.resume_token.clone()),
            },
            FileTransferDirection::Download => {
                let Some(remote_source_path) = rec.remote_source_path.clone() else {
                    return;
                };
                FileTransferCommand::Download {
                    transfer_id: new_id,
                    remote_source_path,
                    local_dest_dir: rec.local_dest_dir.clone(),
                    conflict_policy: rec.conflict_policy,
                    resume_token: Some(rec.resume_token.clone()),
                }
            }
        };
        self.start(cmd, cx);
    }

    fn cancel_transfer(&mut self, transfer_id: String, cx: &mut Context<Self>) {
        self.connection.send(FileTransferCommand::Cancel {
            transfer_id,
            reason: "user_cancelled".into(),
        });
        cx.notify();
    }

    fn resolve_conflict(&mut self, decision: ConflictDecision, cx: &mut Context<Self>) {
        let Some(conflict) = self.pending_conflicts.first().cloned() else {
            return;
        };
        let apply_to_all = self.apply_conflict_to_all;
        if apply_to_all {
            self.pending_conflicts
                .retain(|c| c.transfer_id != conflict.transfer_id);
        } else {
            self.pending_conflicts.remove(0);
        }
        self.connection.send(FileTransferCommand::ResolveConflict {
            transfer_id: conflict.transfer_id,
            entry_id: conflict.entry_id,
            decision,
            apply_to_all,
        });
        cx.notify();
    }

    fn render_status_badge(&self) -> Div {
        let (color, label): (u32, String) = match &self.status {
            ConnectionStatus::Connecting => (tokens::WARNING, tr::ft_connecting().into()),
            ConnectionStatus::Connected => (tokens::SUCCESS, tr::ft_connected().into()),
            ConnectionStatus::PermissionDenied => (tokens::DANGER, tr::ft_disconnected().into()),
            ConnectionStatus::Unsupported => (tokens::MUTED_FG, tr::ft_disconnected().into()),
            ConnectionStatus::Disconnected(_) => (tokens::DANGER, tr::ft_disconnected().into()),
        };
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(4.0))
            .rounded(px(999.0))
            .bg(rgb(tokens::SIDEBAR))
            .text_size(px(12.0))
            .child(div().size(px(8.0)).rounded_full().bg(rgb(color)))
            .child(label)
    }

    fn render_drop_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let count = self.dropped.len();
        if count == 0 {
            return None;
        }
        let ready =
            self.status == ConnectionStatus::Connected && !self.current_remote_dir.is_empty();
        // Send to the folder that this banner names, even if another listing arrives.
        let dir = self.current_remote_dir.clone();
        let text = if ready {
            tr::ft_drop_choose(count, &dir)
        } else {
            tr::ft_drop_waiting(count)
        };
        Some(
            div()
                .mx(px(16.0))
                .mb(px(10.0))
                .p(px(12.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(rgb(tokens::PRIMARY))
                .bg(rgb(tokens::PRIMARY_SOFT_BG))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .text_size(px(13.0))
                .child(div().flex_1().min_w_0().child(text))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .gap(px(8.0))
                        .child(
                            Button::new("ft-drop-cancel")
                                .debug_selector(|| "ft-drop-cancel".into())
                                .label(tr::cancel())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dropped.clear();
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("ft-drop-send")
                                .debug_selector(|| "ft-drop-send".into())
                                .primary()
                                .label(tr::ft_drop_send())
                                .disabled(!ready)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send_dropped(dir.clone(), cx);
                                })),
                        ),
                ),
        )
    }

    fn render_conflict_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let conflict = self.pending_conflicts.first()?;
        let apply_all = self.apply_conflict_to_all;
        Some(
            div()
                .mx(px(16.0))
                .mb(px(10.0))
                .p(px(12.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(rgb(tokens::WARNING))
                .bg(rgb(tokens::SIDEBAR))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tr::ft_conflict_prompt(&conflict.relative_path)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    Button::new("conflict-keep-both")
                                        .label(tr::ft_policy_keep_both())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.resolve_conflict(ConflictDecision::KeepBoth, cx);
                                        })),
                                )
                                .child(
                                    Button::new("conflict-skip")
                                        .label(tr::ft_policy_skip())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.resolve_conflict(ConflictDecision::Skip, cx);
                                        })),
                                )
                                .child(
                                    Button::new("conflict-overwrite")
                                        .label(tr::ft_policy_overwrite())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.resolve_conflict(ConflictDecision::Overwrite, cx);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.0))
                                .child(tr::ft_apply_to_all())
                                .child(
                                    Switch::new("conflict-apply-all")
                                        .checked(apply_all)
                                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                            this.apply_conflict_to_all = *checked;
                                            cx.notify();
                                        })),
                                ),
                        ),
                ),
        )
    }
}

impl Focusable for FileTransferWorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FileTransferWorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connected = self.status == ConnectionStatus::Connected;
        let selected_entry = self
            .selected_entry_path
            .as_deref()
            .and_then(|p| self.remote_entries.iter().find(|e| e.path == p))
            .cloned();
        let shown_dir = self.current_remote_dir.clone();
        let can_download = connected && selected_entry.as_ref().is_some_and(|e| !e.is_symlink);

        let policy_pill = |id: &'static str, label: &'static str, policy: ConflictPolicy| {
            let active = self.conflict_policy == policy;
            div()
                .id(id)
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .text_size(px(12.0))
                .cursor_pointer()
                .when(active, |el| {
                    el.bg(rgb(tokens::PRIMARY_SOFT_BG))
                        .text_color(rgb(tokens::PRIMARY))
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |el| el.text_color(rgb(tokens::SECONDARY_FG)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.conflict_policy = policy;
                    cx.notify();
                }))
                .child(label)
        };

        let notice_banner: Option<String> = match &self.status {
            ConnectionStatus::PermissionDenied => Some(tr::ft_permission_denied().into()),
            ConnectionStatus::Unsupported => Some(tr::ft_host_unsupported().into()),
            ConnectionStatus::Disconnected(reason) => Some(reason.clone()),
            _ => self.error_banner.clone(),
        };

        div()
            .size_full()
            .bg(rgb(tokens::BG))
            .text_color(rgb(tokens::FG))
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            // Outside the list no remote folder is named, so ask for one.
            .on_drop(cx.listener(|this, files: &ExternalPaths, _, cx| {
                this.offer_dropped(files.paths().to_vec(), cx);
            }))
            // Top bar
            .child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_b_1()
                    .border_color(rgb(tokens::BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.host.host_name.clone()),
                            )
                            .child(self.render_status_badge()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(tokens::SECONDARY_FG))
                                    .child(tr::ft_conflict_policy()),
                            )
                            .child(policy_pill(
                                "policy-ask",
                                tr::ft_policy_ask(),
                                ConflictPolicy::Ask,
                            ))
                            .child(policy_pill(
                                "policy-keep-both",
                                tr::ft_policy_keep_both(),
                                ConflictPolicy::KeepBoth,
                            ))
                            .child(policy_pill(
                                "policy-skip",
                                tr::ft_policy_skip(),
                                ConflictPolicy::Skip,
                            ))
                            .child(
                                Button::new("ft-reconnect")
                                    .label(tr::ft_reconnect())
                                    .on_click(cx.listener(|this, _, _, cx| this.reconnect(cx))),
                            ),
                    ),
            )
            // Notice banner
            .when_some(notice_banner, |el, msg| {
                el.child(
                    div()
                        .mx(px(16.0))
                        .mt(px(10.0))
                        .p(px(10.0))
                        .rounded(px(8.0))
                        .bg(rgb(tokens::SIDEBAR))
                        .border_1()
                        .border_color(rgb(tokens::BORDER))
                        .text_size(px(13.0))
                        .child(msg),
                )
            })
            // Action bar
            .child(
                div()
                    .px(px(16.0))
                    .py(px(10.0))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("ft-up")
                                    .label(tr::ft_parent_dir())
                                    .disabled(!connected || self.parent_remote_dir.is_none())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(parent) = this.parent_remote_dir.clone() {
                                            this.request_list_dir(Some(parent));
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new("ft-refresh")
                                    .label(tr::ft_refresh())
                                    .disabled(!connected)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.request_list_dir(Some(
                                            this.current_remote_dir.clone(),
                                        ));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(tokens::SIDEBAR))
                                    .text_size(px(12.0))
                                    .text_color(rgb(tokens::SECONDARY_FG))
                                    .child(if self.current_remote_dir.is_empty() {
                                        "—".to_string()
                                    } else {
                                        self.current_remote_dir.clone()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("ft-send-files")
                                    .label(tr::ft_send_files())
                                    .disabled(!connected)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick(Pick::Files, cx);
                                    })),
                            )
                            .child(
                                Button::new("ft-send-folder")
                                    .label(tr::ft_send_folder())
                                    .disabled(!connected)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick(Pick::Folder, cx);
                                    })),
                            )
                            .child(
                                Button::new("ft-download")
                                    .label(tr::ft_download_selected())
                                    .disabled(!can_download)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(path) = this.selected_entry_path.clone() {
                                            this.start_download(path, cx);
                                        }
                                    })),
                            ),
                    ),
            )
            // Local download dir strip
            .child(
                div()
                    .px(px(16.0))
                    .pb(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(12.0))
                    .text_color(rgb(tokens::SECONDARY_FG))
                    .child(tr::ft_local_save_dir(
                        self.local_download_dir.to_string_lossy(),
                    ))
                    .child(
                        Button::new("ft-choose-local")
                            .label(tr::ft_choose_local_dir())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick(Pick::Destination, cx);
                            })),
                    ),
            )
            .when_some(self.render_drop_banner(cx), |el, banner| el.child(banner))
            // Conflict resolution prompt
            .when_some(self.render_conflict_banner(cx), |el, banner| {
                el.child(banner)
            })
            // Main split: Remote files + Transfer queue
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px(px(16.0))
                    .pb(px(16.0))
                    .flex()
                    .gap(px(12.0))
                    // Remote file browser
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(tokens::BORDER))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .px(px(12.0))
                                    .py(px(8.0))
                                    .border_b_1()
                                    .border_color(rgb(tokens::BORDER_SUBTLE))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .flex()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(tr::ft_remote_files())
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_weight(FontWeight::NORMAL)
                                            .text_size(px(12.0))
                                            .text_color(rgb(tokens::MUTED_FG))
                                            .child(tr::ft_drop_list_hint()),
                                    ),
                            )
                            .child(
                                div()
                                    .id("ft-remote-list")
                                    .drag_over::<ExternalPaths>(|s, _, _, _| {
                                        s.bg(rgb(tokens::PRIMARY_SOFT_BG))
                                    })
                                    .on_drop(cx.listener(
                                        move |this, files: &ExternalPaths, _, cx| {
                                            this.drop_into(
                                                files.paths().to_vec(),
                                                shown_dir.clone(),
                                                cx,
                                            );
                                        },
                                    ))
                                    .flex_1()
                                    .overflow_y_scroll()
                                    .p(px(6.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .when(self.remote_entries.is_empty(), |list| {
                                        list.child(
                                            div()
                                                .p(px(16.0))
                                                .text_size(px(13.0))
                                                .text_color(rgb(tokens::MUTED_FG))
                                                .child(tr::ft_empty_dir()),
                                        )
                                    })
                                    .children(self.remote_entries.iter().enumerate().map(
                                        |(idx, entry)| {
                                            let selected = self.selected_entry_path.as_deref()
                                                == Some(entry.path.as_str());
                                            let path_click = entry.path.clone();
                                            let path_open = entry.path.clone();
                                            let path_drop = entry.path.clone();
                                            let is_dir = entry.is_dir;
                                            let is_symlink = entry.is_symlink;
                                            let icon = if is_dir {
                                                LucideIcon::Folder
                                            } else {
                                                LucideIcon::File
                                            };
                                            div()
                                                .id(("ft-entry", idx))
                                                .px(px(10.0))
                                                .py(px(6.0))
                                                .rounded(px(6.0))
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(8.0))
                                                .cursor_pointer()
                                                .when(selected, |el| {
                                                    el.bg(rgb(tokens::PRIMARY_SOFT_BG))
                                                })
                                                .hover(|s| s.bg(rgb(tokens::SIDEBAR)))
                                                .when(is_dir && !is_symlink, |row| {
                                                    row.drag_over::<ExternalPaths>(|s, _, _, _| {
                                                        s.bg(rgb(tokens::BORDER))
                                                    })
                                                    .on_drop(cx.listener(
                                                        move |this, files: &ExternalPaths, _, cx| {
                                                            this.drop_into(
                                                                files.paths().to_vec(),
                                                                path_drop.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                })
                                                .on_click(cx.listener(
                                                    move |this, ev: &ClickEvent, _, cx| {
                                                        if ev.click_count() >= 2
                                                            && is_dir
                                                            && !is_symlink
                                                        {
                                                            this.request_list_dir(Some(
                                                                path_open.clone(),
                                                            ));
                                                        } else {
                                                            this.selected_entry_path =
                                                                Some(path_click.clone());
                                                        }
                                                        cx.notify();
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(8.0))
                                                        .child(
                                                            Icon::new(icon)
                                                                .size(px(15.0))
                                                                .text_color(rgb(
                                                                    tokens::SECONDARY_FG,
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_size(px(13.0))
                                                                .child(entry.name.clone()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_size(px(12.0))
                                                        .text_color(rgb(tokens::MUTED_FG))
                                                        .child(if is_symlink {
                                                            tr::ft_symlink_badge().to_string()
                                                        } else if is_dir {
                                                            "—".to_string()
                                                        } else {
                                                            format_bytes(entry.size_bytes)
                                                        }),
                                                )
                                        },
                                    )),
                            ),
                    )
                    // Transfer queue
                    .child(
                        div()
                            .w(px(360.0))
                            .h_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(tokens::BORDER))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .px(px(12.0))
                                    .py(px(8.0))
                                    .border_b_1()
                                    .border_color(rgb(tokens::BORDER_SUBTLE))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr::ft_transfers()),
                            )
                            .child(
                                div()
                                    .id("ft-transfer-list")
                                    .flex_1()
                                    .overflow_y_scroll()
                                    .p(px(8.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.0))
                                    .when(self.transfers.is_empty(), |list| {
                                        list.child(
                                            div()
                                                .p(px(12.0))
                                                .text_size(px(12.0))
                                                .text_color(rgb(tokens::MUTED_FG))
                                                .child(tr::ft_no_transfers()),
                                        )
                                    })
                                    .children(self.transfers.iter().enumerate().map(
                                        |(idx, rec)| {
                                            let dir_label = match rec.direction {
                                                FileTransferDirection::Upload => {
                                                    tr::ft_direction_upload()
                                                }
                                                FileTransferDirection::Download => {
                                                    tr::ft_direction_download()
                                                }
                                            };
                                            let pct = if rec.total_bytes > 0 {
                                                ((rec.bytes_transferred as f64
                                                    / rec.total_bytes as f64)
                                                    * 100.0)
                                                    .clamp(0.0, 100.0)
                                            } else if matches!(
                                                rec.status,
                                                TransferStatus::Completed { .. }
                                            ) {
                                                100.0
                                            } else {
                                                0.0
                                            };
                                            let status_text = match &rec.status {
                                                TransferStatus::Running => format!(
                                                    "{} / {} ({:.0}%)",
                                                    format_bytes(rec.bytes_transferred),
                                                    format_bytes(rec.total_bytes),
                                                    pct
                                                ),
                                                TransferStatus::Resuming => format!(
                                                    "{} {} / {}",
                                                    tr::ft_status_resuming(),
                                                    format_bytes(rec.bytes_transferred),
                                                    format_bytes(rec.total_bytes),
                                                ),
                                                TransferStatus::Completed { verified: true } => {
                                                    format!(
                                                        "{} · {}",
                                                        format_bytes(rec.total_bytes),
                                                        tr::ft_status_verifying()
                                                    )
                                                }
                                                TransferStatus::Completed { verified: false } => {
                                                    format_bytes(rec.total_bytes)
                                                }
                                                TransferStatus::Cancelled => {
                                                    tr::ft_status_cancelled().into()
                                                }
                                                TransferStatus::Failed(reason) => {
                                                    tr::ft_status_failed(reason)
                                                }
                                            };
                                            let active = matches!(
                                                rec.status,
                                                TransferStatus::Running | TransferStatus::Resuming
                                            );
                                            let cancel_id = rec.id.clone();
                                            let resumable = rec.resumable && connected;

                                            div()
                                                .p(px(10.0))
                                                .rounded(px(8.0))
                                                .bg(rgb(tokens::SIDEBAR))
                                                .flex()
                                                .flex_col()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap(px(6.0))
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(13.0))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .child(format!(
                                                                    "[{dir_label}] {}",
                                                                    rec.label
                                                                )),
                                                        )
                                                        .when(active, |el| {
                                                            el.child(
                                                                Button::new(("ft-cancel", idx))
                                                                    .label(tr::cancel())
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.cancel_transfer(
                                                                                cancel_id.clone(),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            )
                                                        })
                                                        .when(resumable, |el| {
                                                            el.child(
                                                                Button::new(("ft-resume", idx))
                                                                    .label(tr::ft_resume_transfer())
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.resume_transfer(
                                                                                idx, cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .h(px(4.0))
                                                        .w_full()
                                                        .rounded_full()
                                                        .bg(rgb(tokens::BORDER))
                                                        .child(
                                                            div()
                                                                .h_full()
                                                                .rounded_full()
                                                                .bg(rgb(tokens::PRIMARY))
                                                                .w(relative((pct / 100.0) as f32)),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(rgb(tokens::SECONDARY_FG))
                                                        .child(status_text),
                                                )
                                        },
                                    )),
                            ),
                    ),
            )
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod drop_tests;

#[cfg(test)]
mod picker_tests {
    use super::{Pick, PickerScope, background_dialog};

    #[test]
    fn background_selection_is_scoped_to_one_view_and_one_session() {
        let caller = std::thread::current().id();
        let mut picker = PickerScope::default();
        let old = picker.advance();
        let rx = background_dialog(move || {
            assert_ne!(caller, std::thread::current().id());
            vec![PathBuf::from("selected")]
        })
        .unwrap();
        picker.advance(); // reconnect or navigate while the dialog is open
        assert_eq!(rx.recv_blocking().unwrap(), [PathBuf::from("selected")]);
        assert!(!picker.take(old));
        let new = picker.advance();
        assert!(picker.take(new));
        assert!(!picker.take(new));
        let cancelled = background_dialog(Vec::new).unwrap();
        assert!(
            Pick::Files
                .selection(Some(cancelled.recv_blocking().unwrap()))
                .is_none()
        );
    }

    use std::path::PathBuf;

    #[test]
    fn transfer_picker_modes_and_cancellation() {
        let files = vec![PathBuf::from("a"), PathBuf::from("b")];
        let opts = Pick::Files.options();
        assert!(opts.files && opts.multiple && !opts.directories);
        assert_eq!(
            Pick::Files.selection(Some(files.clone())),
            Some(files.clone())
        );
        for mode in [Pick::Folder, Pick::Destination] {
            let opts = mode.options();
            assert!(opts.directories && !opts.files && !opts.multiple);
            assert!(mode.selection(Some(files.clone())).is_none());
            let dir = vec![PathBuf::from("folder")];
            assert_eq!(mode.selection(Some(dir.clone())), Some(dir));
        }
        for mode in [Pick::Files, Pick::Folder, Pick::Destination] {
            assert!(mode.selection(None).is_none());
            assert!(mode.selection(Some(Vec::new())).is_none());
        }
    }
}
