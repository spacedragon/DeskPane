//! Optional KDE Wayland share. No desktop runtime is linked into the
//! headless Host. The portal's D-Bus connection and PipeWire FD stay in one child.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_media_win::{
    AudioCaptureConfig, AudioPipelineEvent, ColorMatrix, EncodedAudioFrame, EncodedVideoFrame,
    EncoderTier, StreamPipelineConfig, StreamPipelineEvent,
};
use deskpane_protocol::{
    AudioCaptureMode, AudioCodec, CaptureTarget, DisplayInfo, KeyCode, MouseButton, VideoCodec,
    VirtualPoint,
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{ChildStdout, Command};
use tokio::sync::{broadcast, mpsc, watch};

use crate::audio_stream::{AudioStreamProducerHandle, AudioStreamProvider};
use crate::desktop::DesktopBackend;
use crate::local::{SharingSetup, SystemSharing};
use crate::session::HostRuntime;
use crate::video_stream::{VideoSink, VideoStreamProducerHandle, VideoStreamProvider};

mod always;
mod encode_load;
pub mod clipboard;
pub(crate) mod image;
mod resume;
mod scale;
mod system;
#[cfg(all(target_pointer_width = "64", target_endian = "little"))]
pub(crate) mod vaapi;
pub(crate) use resume::OnDemand;
pub(crate) use system::Sharing;

const DISPLAY: &str = "portal-monitor";
const CLOSED: &str = "Linux portal share ended. A new local grant is required";

#[derive(Clone)]
pub(crate) struct Portal {
    client: String,
    input: bool,
    pub(crate) audio: bool,
    size: (u32, u32),
    logical: (u32, u32),
    commands: mpsc::Sender<String>,
    frame_cap: watch::Sender<(u32, Option<u16>)>,
    closed: watch::Sender<bool>,
    routes: Arc<Mutex<Routes>>,
    clipboard_granted: bool,
    idle_clipboard: broadcast::Sender<String>,
}

#[derive(Default)]
struct Routes {
    generation: u32,
    input_paused: bool,
    pending_video: Option<StreamPipelineEvent>,
    video_id: u16,
    layout_pending: bool,
    unmapped: bool,
    awaiting_display: Option<(u32, u32)>,
    software_size: Option<(u32, u32)>,
    native_size: Option<(u32, u32)>,
    coded_size: Option<(u32, u32)>,
    adaptive: bool,
    steps: bool,
    open_id: u32,
    scale: Option<scale::Scale>,
    requested_bps: u32,
    encode_load: encode_load::EncodeLoad,
    timing: Option<(u32, u32, u32)>,
    feedback: Option<mpsc::Sender<String>>,
    pending_audio: Option<AudioPipelineEvent>,
    video: Option<(u32, VideoSink)>,
    audio: Option<(u32, u16, mpsc::Sender<AudioPipelineEvent>)>,
    /// Whether the screen is unlocked. None until the desktop has answered.
    ordinary: Option<bool>,
    clipboard: Option<clipboard::Clipboard>,
    clipboard_failed: bool,
}

impl HostRuntime {
    /// Local UI/CLI only. Requires exclusive access before accepting connections.
    pub async fn share_linux_desktop(
        &mut self,
        client: &str,
        input: bool,
        audio: bool,
        clipboard: bool,
    ) -> Result<(), String> {
        self.check_share(client)?;
        let mut command = helper();
        if input {
            command.arg("input");
        }
        if audio {
            command.arg("audio");
        }
        let portal = Arc::new(
            Portal::start(command, client, input, audio)
                .await?
                .with_clipboard(clipboard),
        );
        self.install_share(portal);
        Ok(())
    }

    pub fn enable_on_demand(
        &mut self,
        client: &str,
        input: bool,
        audio: bool,
        clipboard: bool,
    ) -> Result<(), String> {
        self.check_share(client)?;
        let mut policy = OnDemand::new(&self.store, self.state.get_mut(), client, input, audio)?;
        policy.clipboard = clipboard;
        self.on_demand = Some(policy);
        Ok(())
    }

    /// For the application's own Host. Every paired device may use the desktop
    /// once the user has set it up. Where that is impossible, terminals and
    /// files still work and the status says why.
    pub fn enable_system_sharing(&mut self) {
        let unavailable = environment().err();
        if unavailable.is_none() {
            always::provide_identity();
        }
        let sharing = Arc::new(Sharing::new(unavailable));
        sharing.look();
        self.system_sharing = Some(sharing);
    }

    pub(crate) fn sharing_status(&self) -> Option<SystemSharing> {
        self.system_sharing.as_deref().map(Sharing::status)
    }

    /// Whether visitors get the desktop through the portal of this system.
    pub(crate) fn shares_through_portal(&self) -> bool {
        self.linux_share.is_some() || self.on_demand.is_some() || self.system_sharing.is_some()
    }

    /// The desktop that is open for a visitor right now.
    pub(crate) fn open_share(&self) -> Option<Arc<Portal>> {
        let on_demand = || self.on_demand.as_ref()?.current();
        let system = || self.system_sharing.as_ref()?.current();
        self.linux_share.clone().or_else(on_demand).or_else(system)
    }

    fn check_share(&mut self, client: &str) -> Result<(), String> {
        let state = self.state.get_mut();
        if !client.starts_with(deskpane_iroh::PREFIX)
            || !state.control_enabled
            || !state.paired_clients.iter().any(|p| p.client_id == client)
        {
            return Err(
                "select a device paired with a connection code and enable remote control first".into(),
            );
        }
        if self.on_demand.is_some()
            || self.desktop.simulated()
            || self.linux_share.is_some()
        {
            return Err("portal sharing requires a fresh, non-simulated ordinary-user Host".into());
        }
        environment().map_err(|reason| match reason {
            SharingSetup::Root => "portal sharing requires a fresh, non-simulated ordinary-user Host",
            _ => "sharing requires a KDE Wayland Desktop Mode session. Gaming Mode and headless sessions are unsupported",
        })?;
        always::provide_identity();
        Ok(())
    }

    fn install_share(&mut self, portal: Arc<Portal>) {
        self.desktop = portal.clone();
        self.video_stream_provider = Some(portal.clone());
        self.audio_stream_provider = portal
            .audio
            .then(|| portal.clone() as Arc<dyn AudioStreamProvider>);
        self.linux_share = Some(portal);
    }

    pub(crate) fn end_linux_share(&self, client: Option<&str>) {
        if let Some(policy) = &self.on_demand {
            policy.stop(client);
        }
        if let Some(sharing) = &self.system_sharing {
            sharing.stop(client);
        }
        if let Some(share) = &self.linux_share {
            if client.is_none_or(|id| id == share.client) {
                share.close();
            }
        }
    }
}

/// Whether this process runs where the portal backend is supported. The
/// session of a process never changes.
fn environment() -> Result<(), SharingSetup> {
    if unsafe { libc::geteuid() } == 0 {
        return Err(SharingSetup::Root);
    }
    let var = |name| std::env::var(name).unwrap_or_default();
    session_support(
        &var("XDG_CURRENT_DESKTOP"),
        &var("WAYLAND_DISPLAY"),
        &var("XDG_SESSION_TYPE"),
        std::env::var_os("GAMESCOPE_WAYLAND_DISPLAY").is_some(),
    )
}

fn session_support(
    desktop: &str,
    wayland: &str,
    session: &str,
    gamescope: bool,
) -> Result<(), SharingSetup> {
    if desktop_mode(desktop, wayland, session, gamescope) {
        Ok(())
    } else if gamescope
        || desktop.to_ascii_lowercase().contains("gamescope")
        || wayland.starts_with("gamescope")
    {
        Err(SharingSetup::GamingMode)
    } else if session == "x11" {
        Err(SharingSetup::X11)
    } else {
        Err(SharingSetup::OtherDesktop)
    }
}

fn desktop_mode(desktop: &str, wayland: &str, session: &str, gamescope: bool) -> bool {
    desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE"))
        && !desktop.to_ascii_lowercase().contains("gamescope")
        && session == "wayland"
        && wayland.starts_with("wayland-")
        && !gamescope
}

fn helper() -> Command {
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.env_remove("G_DBUS_DEBUG");
    cmd.args(["-I", "-c", include_str!("portal.py")]);
    // A unit-test binary does not dispatch the private encoder command.
    #[cfg(all(not(test), target_pointer_width = "64", target_endian = "little"))]
    cmd.arg("vaapi");
    cmd
}

async fn packet(reader: &mut ChildStdout) -> std::io::Result<(u8, u32, Vec<u8>)> {
    let kind = reader.read_u8().await?;
    let generation = reader.read_u32().await?;
    let len = reader.read_u32().await? as usize;
    if len == 0 || len > deskpane_protocol::MAX_UNI_VIDEO_FRAME_BYTES + 16 {
        return Err(std::io::Error::other("invalid media packet size"));
    }
    let mut data = vec![0; len];
    reader.read_exact(&mut data).await?;
    Ok((kind, generation, data))
}

// Startup is a small, separate protocol. Never interpolate untrusted bytes,
// geometry, JSON errors or portal responses into the user-visible error.
async fn handshake(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<(u32, u32, u32, u32, bool), &'static str> {
    let kind = reader.read_u8().await.map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => "portal_helper_no_packet",
        _ => "portal_helper_read_failed",
    })?;
    let mut header = [0; 8];
    reader
        .read_exact(&mut header)
        .await
        .map_err(|_| "portal_header_truncated")?;
    let len = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
    if !matches!(kind, b'H' | b'E') || header[..4] != [0; 4] || !(1..=256).contains(&len) {
        return Err("portal_header_invalid");
    }
    let mut payload = [0; 256];
    let data = &mut payload[..len];
    reader
        .read_exact(data)
        .await
        .map_err(|_| "portal_payload_truncated")?;
    if kind == b'E' {
        return Err(match &*data {
            b"cancelled" => "portal_cancelled",
            b"closed" => "portal_session_closed",
            b"ended" => "portal_request_ended",
            b"request" => "portal_request_failed",
            b"stream" => "portal_stream_invalid",
            b"missing_streams" => "portal_streams_missing",
            b"stream_count" => "portal_stream_count_invalid",
            b"source_type" => "portal_source_type_invalid",
            b"geometry" => "portal_geometry_invalid",
            b"preflight" => "portal_media_preflight_failed",
            _ => "portal_helper_failed",
        });
    }
    let (w, h, x, y, granted): (u32, u32, u32, u32, bool) =
        serde_json::from_slice(data).map_err(|_| "portal_payload_invalid")?;
    if !(16..=1280).contains(&w)
        || !(16..=800).contains(&h)
        || w & 1 != 0
        || h & 1 != 0
        || !(w..=16384).contains(&x)
        || !(h..=16384).contains(&y)
    {
        return Err("portal_geometry_invalid");
    }
    Ok((w, h, x, y, granted))
}

enum Consent<'a> {
    Once,
    System { probe: bool },
    Remember(Option<&'a str>),
}

// Frame caps supersede each other. Keep them out of the bounded command
// queue, where losing even one input release must revoke the entire share.
async fn write_commands(
    writer: &mut (impl AsyncWrite + Unpin),
    mut commands: mpsc::Receiver<String>,
    mut caps: watch::Receiver<(u32, Option<u16>)>,
) {
    let mut next = tokio::time::Instant::now();
    loop {
        let line = tokio::select! {
            biased;
            // Drain the start command before a cap for the new generation.
            line = commands.recv() => match line {
                Some(line) => line,
                None => return,
            },
            changed = async {
                tokio::time::sleep_until(next).await;
                caps.changed().await
            } => {
                if changed.is_err() {
                    return;
                }
                let (id, fps) = *caps.borrow_and_update();
                next = tokio::time::Instant::now() + Duration::from_millis(40);
                format!("{}\n", json!(["fps", id, fps]))
            }
        };
        if writer.write_all(line.as_bytes()).await.is_err() {
            return;
        }
    }
}

impl Portal {
    async fn start(cmd: Command, client: &str, input: bool, audio: bool) -> Result<Self, String> {
        Ok(Self::launch(cmd, client, input, audio, Consent::Once)
            .await?
            .0)
    }

    async fn launch(
        mut cmd: Command,
        client: &str,
        input: bool,
        audio: bool,
        consent: Consent<'_>,
    ) -> Result<(Self, Option<String>), String> {
        use std::process::Stdio;
        // Do not leave a pending consent dialog behind if the Host terminates.
        let parent = std::process::id();
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                Ok(())
            });
        }
        if matches!(consent, Consent::Remember(_)) {
            cmd.arg("resume");
        }
        let mut child = cmd
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| "portal_helper_spawn_failed")?;
        let mut reader = child.stdout.take().unwrap();
        let mut writer = child.stdin.take().unwrap();
        let startup = async {
            if let Consent::Remember(token) = consent {
                writer
                    .write_all(format!("{}\n", json!(token)).as_bytes())
                    .await
                    .map_err(|_| "portal_pipe_failed")?;
            }
            let geometry = if let Consent::System { probe } = consent {
                // A slow portal must not use up PipeWire's first-frame budget.
                let limit = Duration::from_secs(12);
                let start = Instant::now();
                let geometry = tokio::time::timeout(limit, handshake(&mut reader))
                    .await.map_err(|_| "portal_handshake_timeout")??;
                tracing::debug!(elapsed = ?start.elapsed(), "portal handshake completed");
                if probe && geometry.4 {
                    let start = Instant::now();
                    let frame = async {
                        writer.write_all(b"[\"video\",1,15,\"bt709\"]\n").await
                            .map_err(|_| "portal_no_frame")?;
                        loop {
                            let (kind, generation, bytes) = packet(&mut reader).await
                                .map_err(|_| "portal_no_frame")?;
                            if matches!(kind, b'I' | b'K' | b'O') && generation == 1 && !bytes.is_empty() {
                                return Ok::<(), &'static str>(());
                            }
                        }
                    };
                    tokio::time::timeout(limit, frame).await.map_err(|_| "portal_no_frame")??;
                    tracing::debug!(elapsed = ?start.elapsed(), "first desktop frame received");
                }
                geometry
            } else {
                handshake(&mut reader).await?
            };
            let token = if matches!(consent, Consent::Remember(_)) {
                let (b'R', 0, bytes) = packet(&mut reader)
                    .await
                    .map_err(|_| "portal_pipe_failed")?
                else {
                    return Err("portal_pipe_failed");
                };
                serde_json::from_slice::<Option<String>>(&bytes)
                    .map_err(|_| "portal_pipe_failed")?
            } else {
                None
            };
            Ok((geometry, token))
        };
        let ((w, h, x, y, granted), replacement) =
            tokio::time::timeout(Duration::from_secs(90), startup)
                .await
                .map_err(|_| "portal_handshake_timeout")
                .and_then(|result| result)
                .inspect_err(|category| {
                    if std::env::var("DESKPANE_PORTAL_DIAGNOSTICS").as_deref() == Ok("1") {
                        eprintln!("deskpane-portal handshake {category}");
                    }
                })?;
        let (commands, rx) = mpsc::channel::<String>(128);
        let (frame_cap, caps) = watch::channel((0, None));
        let (closed, mut stop) = watch::channel(false);
        let routes = Arc::new(Mutex::new(Routes {
            feedback: Some(commands.clone()),
            ..Default::default()
        }));
        let share = Self {
            client: client.into(),
            input: input && granted,
            audio,
            size: (w, h),
            logical: (x, y),
            commands,
            frame_cap,
            closed: closed.clone(),
            routes: routes.clone(),
            clipboard_granted: false,
            idle_clipboard: broadcast::channel(1).0,
        };
        tokio::spawn(async move {
            let started = Instant::now();
            let receive = async {
                while let Ok((kind, generation, bytes)) = packet(&mut reader).await {
                    let ts = started.elapsed().as_micros() as u64;
                    routes
                        .lock()
                        .unwrap()
                        .deliver(kind, generation, bytes, (w, h), ts);
                }
            };
            let send = write_commands(&mut writer, rx, caps);
            tokio::select! {
                biased;
                _ = stop.changed() => (),
                _ = receive => (),
                _ = send => (),
            }
            closed.send_replace(true);
            routes.lock().unwrap().clipboard = None;
            let _ = child.kill().await;
        });
        Ok((share, replacement))
    }

    pub(crate) fn live(&self) -> bool {
        !*self.closed.borrow()
    }
    pub(crate) fn active_streams(&self) -> (bool, bool) {
        let routes = self.routes.lock().unwrap();
        (
            routes.video.is_some() && routes.pending_video.is_none(),
            routes.audio.is_some() && routes.pending_audio.is_none(),
        )
    }

    pub(crate) fn allows(&self, id: &str) -> bool {
        self.client == id && self.live()
    }
    fn close(&self) {
        self.closed.send_replace(true);
        self.routes.lock().unwrap().clipboard = None;
    }

    fn with_clipboard(mut self, requested: bool) -> Self {
        self.clipboard_granted = requested && self.input && clipboard::Clipboard::supported();
        self
    }

    pub(crate) fn update_clipboard(
        &self,
        allowed: bool,
        rx: &mut broadcast::Receiver<String>,
        initial: Option<&mut clipboard::InitialImages>,
    ) -> bool {
        let mut routes = self.routes.lock().unwrap();
        let active = allowed
            && self.clipboard_supported()
            && routes.ordinary == Some(true)
            && routes.video.is_some()
            && routes.pending_video.is_none();
        routes.update_reader(active, rx, &self.idle_clipboard, || {
            clipboard::Clipboard::portal(self.closed.subscribe(), initial)
        })
    }

    pub(crate) fn image_route(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        let routes = self.routes.lock().unwrap();
        routes
            .clipboard
            .as_ref()
            .filter(|c| self.live() && c.live())
            .map(|c| c.live.clone())
    }

    pub(crate) fn image_selection(&self) -> Option<clipboard::Selection> {
        let routes = self.routes.lock().unwrap();
        if !self.live() {
            return None;
        }
        routes
            .clipboard
            .as_ref()?
            .selection(self.closed.subscribe())
    }

    pub(crate) fn clipboard_current(&self, rx: &broadcast::Receiver<String>) -> bool {
        self.live()
            && self
                .routes
                .lock()
                .unwrap()
                .clipboard
                .as_ref()
                .is_some_and(|c| c.live() && rx.same_channel(&c.subscribe()))
    }

    fn send(&self, command: serde_json::Value) -> Result<(), String> {
        if !self.live() {
            return Err(CLOSED.into());
        }
        // A lost button-up or stop command is not recoverable. Revoke the whole share.
        self.commands.try_send(format!("{command}\n")).map_err(|_| {
            // send() may be called while holding the routes lock.
            self.closed.send_replace(true);
            CLOSED.into()
        })
    }

    fn input(&self, event: serde_json::Value) -> Result<(), String> {
        let mut routes = self.routes.lock().unwrap();
        if !self.input || routes.layout_pending || routes.unmapped || routes.input_paused
            || routes.video.is_none() || routes.pending_video.is_some()
        {
            return Err("input requires a local device grant and active video".into());
        }
        if let Some((layout, open_id)) = routes.awaiting_display {
            let (id, sink) = routes.video.as_ref().unwrap();
            if !sink.portal_presented() {
                return Err("waiting for resized display".into());
            }
            self.send(json!(["presented", id, layout, open_id]))?;
            routes.awaiting_display = None;
        }
        self.send(event)
    }
}

impl Routes {
    fn update_reader(
        &mut self,
        active: bool,
        rx: &mut broadcast::Receiver<String>,
        idle: &broadcast::Sender<String>,
        open: impl FnOnce() -> Option<clipboard::Clipboard>,
    ) -> bool {
        if active {
            if let Some(clipboard) = &self.clipboard {
                if clipboard.live() {
                    return true;
                }
                self.clipboard = None;
            }
            if !self.clipboard_failed {
                self.clipboard = open();
                if let Some(clipboard) = &mut self.clipboard {
                    *rx = clipboard.take_initial_changes();
                } else {
                    self.clipboard_failed = true;
                    *rx = idle.subscribe();
                }
            }
        } else {
            self.clipboard_failed = false;
            if self.clipboard.take().is_some() || rx.is_closed() {
                *rx = idle.subscribe();
            }
        }
        false
    }

    fn deliver(&mut self, kind: u8, generation: u32, bytes: Vec<u8>, size: (u32, u32), ts: u64) {
        // Replaced producers can still have packets buffered in the pipe.
        match kind {
            b'L' => {
                self.ordinary = match bytes.as_slice() {
                    b"0" => Some(true),
                    b"1" => Some(false),
                    _ => None,
                };
                if self.ordinary != Some(true) {
                    self.clipboard = None;
                }
            }
            b'S' if bytes.len() == 8 => {
                if let Some((id, sink)) = &self.video {
                    if *id == generation {
                        let updates = u32::from_be_bytes(bytes[..4].try_into().unwrap());
                        let fps = u32::from_be_bytes(bytes[4..].try_into().unwrap());
                        if updates != 0 {
                            self.encode_load.arrival(Instant::now());
                        }
                        let path = sink.portal_updates(updates, fps);
                        let now = Instant::now();
                        let (bps, resize) = self.scale.as_mut().map_or((path, None), |controller|
                            controller.poll(now, path, fps, updates != 0));
                        if self.native_size.is_some() && self.requested_bps != bps {
                            let line = format!("{}\n", json!(["bps", generation, bps]));
                            if self.feedback.as_ref().is_some_and(|tx| tx.try_send(line).is_ok()) {
                                self.requested_bps = bps;
                            }
                        }
                        if let Some((w, h)) = resize {
                            let line = format!("{}\n", json!(["scale", generation, self.open_id, w, h]));
                            if !self.feedback.as_ref().is_some_and(|tx| tx.try_send(line).is_ok()) {
                                if let Some(controller) = self.scale.as_mut() {
                                    controller.failed(now);
                                }
                            }
                        }
                    }
                }
            }
            b'F' if bytes.len() == 4 => {
                if self.video.as_ref().is_some_and(|(id, _)| *id == generation)
                    && self.open_id == u32::from_be_bytes(bytes[..].try_into().unwrap())
                {
                    if let Some(controller) = self.scale.as_mut() {
                        controller.failed(Instant::now());
                    }
                }
            }
            b'T' if bytes.len() == 12 => {
                if self.video.as_ref().is_some_and(|(id, _)| *id == generation) {
                    let fps = u32::from_be_bytes(bytes[..4].try_into().unwrap());
                    let us = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
                    let convert = u32::from_be_bytes(bytes[8..].try_into().unwrap());
                    self.timing = Some((fps, us, convert));
                }
            }
            b'X' if bytes.len() == 5 => {
                if let Some((id, sink)) = &self.video {
                    if *id == generation {
                        self.layout_pending = true;
                        self.unmapped = bytes[4] == 0;
                        self.awaiting_display = None;
                        sink.portal_boundary();
                    }
                }
            }
            b'B' if bytes.len() == 22 => {
                if let Some((id, sink)) = &self.video {
                    if *id == generation {
                        let [fps, width, height, layout, open_id] = std::array::from_fn(|i| {
                            u32::from_be_bytes(bytes.as_chunks::<4>().0[i])
                        });
                        // The previous route may have consumed (or discarded) X.
                        // Every open carries the complete current layout.
                        self.layout_pending = false;
                        self.unmapped = bytes[20] == 0;
                        self.awaiting_display = (bytes[21] != 0).then_some((layout, open_id));
                        self.open_id = open_id;
                        self.native_size = None;
                        self.coded_size = None;
                        self.scale = None;
                        self.software_size = Some((width, height));
                        // Fence outstanding writes after the old worker joined.
                        sink.portal_boundary();
                        self.pending_video = Some(StreamPipelineEvent::Started {
                            stream_id: self.video_id, codec: VideoCodec::H264,
                            tier: EncoderTier::X264, width, height, fps,
                            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
                        });
                    }
                }
            }
            b'I' | b'V' | b'K' | b'O' | b'Z' => {
                let Some((id, sink)) = &self.video else {
                    return;
                };
                if *id != generation {
                    return;
                }
                let mut bytes = bytes;
                if kind == b'Z' {
                    let Some((header, payload)) = bytes.split_at_checked(16) else { return };
                    let width = u32::from_be_bytes(header[..4].try_into().unwrap());
                    let height = u32::from_be_bytes(header[4..8].try_into().unwrap());
                    let size = (width, height);
                    if payload.is_empty() || !self.scale.as_mut().is_some_and(|controller|
                        controller.applied(Instant::now(), size)) {
                        return;
                    }
                    bytes.drain(..16);
                    self.coded_size = Some(size);
                    sink.portal_coding_boundary();
                } else if matches!(kind, b'K' | b'O') {
                    // A new helper session always starts with an independently
                    // decodable packet. Never advertise an untested format.
                    let Some((header, payload)) = bytes.split_at_checked(16) else {
                        return;
                    };
                    let [width, height, fps, bps] = std::array::from_fn(|i| {
                        u32::from_be_bytes(header.as_chunks::<4>().0[i])
                    });
                    if payload.is_empty() || !(16..=4096).contains(&width)
                        || !(16..=4096).contains(&height) || !(1..=480).contains(&fps)
                    {
                        return;
                    }
                    bytes.drain(..16);
                    if self.native_size.is_some() {
                        sink.portal_boundary();
                    }
                    self.native_size = Some((width, height));
                    self.coded_size = None;
                    let tier = if kind == b'O' { EncoderTier::OpenH264 } else { EncoderTier::Vaapi };
                    self.scale = scale::Scale::new(self.adaptive, self.steps, tier,
                        (width, height), fps, bps, Instant::now());
                    self.requested_bps = bps;
                    self.pending_video = Some(StreamPipelineEvent::Started {
                        stream_id: self.video_id, codec: VideoCodec::H264,
                        tier,
                        width, height, fps,
                        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
                    });
                }
                let size = self.coded_size.or(self.native_size).or(self.software_size).unwrap_or(size);
                if let Some(started) = self.pending_video.take() {
                    sink.push(started);
                }
                let (fps, us, convert) = self.timing.take().unwrap_or_default();
                let encode_us = u64::from(us);
                let convert_us = u64::from(convert);
                let now = Instant::now();
                let slow = self.encode_load.record(now, fps, encode_us, convert_us, kind != b'V');
                if let Some(controller) = self.scale.as_mut() {
                    controller.output(now, bytes.len(), kind != b'V', slow, self.encode_load.sample);
                }
                if slow {
                    tracing::trace!(fps, encode_us, "sustained portal encoder overload");
                }
                sink.push(StreamPipelineEvent::Capture {
                    acquire: deskpane_media_win::pipeline::AcquireSample {
                        ordinary: self.ordinary,
                        ..Default::default()
                    },
                    polled_at: Instant::now(),
                    desktop_id: 1,
                    idle: false,
                    reused: false,
                    wait_us: 0,
                    convert_us,
                    encode_us,
                    target_bps: self.native_size.map_or(3_500_000, |_| self.requested_bps),
                    rate: (false, None),
                });
                sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                    recovery: Default::default(),
                    codec: VideoCodec::H264,
                    is_idr: kind != b'V',
                    capture_ts_us: ts,
                    width: size.0,
                    height: size.1,
                    annex_b: bytes,
                }));
            }
            b'A' => {
                let Some((id, stream_id, tx)) = &self.audio else {
                    return;
                };
                if *id != generation {
                    return;
                }
                if let Some(started) = self.pending_audio.take() {
                    let _ = tx.try_send(started);
                }
                let _ = tx.try_send(AudioPipelineEvent::Frame(EncodedAudioFrame {
                    stream_id: *stream_id,
                    codec: AudioCodec::Opus,
                    capture_ts_us: ts,
                    sample_rate: 48000,
                    channels: 2,
                    frame_samples_per_channel: 240,
                    payload: bytes,
                    input_peak_linear: 0.0,
                }));
            }
            _ => (),
        }
    }
}

struct Producer(Portal, u32);
impl VideoStreamProducerHandle for Producer {
    fn set_fps(&self, fps: Option<u16>) {
        self.0.frame_cap.send_replace((self.1, fps));
    }
    fn request_idr(&self) {
        let _ = self.0.send(json!(["idr"]));
    }
    fn stop(&self) {
        let mut routes = self.0.routes.lock().unwrap();
        if routes.video.as_ref().is_some_and(|v| v.0 == self.1) {
            routes.clipboard = None;
            routes.video = None;
            routes.pending_video = None;
            let _ = self.0.send(json!(["stop_video"]));
        }
    }
}
impl AudioStreamProducerHandle for Producer {
    fn stop(&self) {
        let mut routes = self.0.routes.lock().unwrap();
        if routes.audio.as_ref().is_some_and(|v| v.0 == self.1) {
            routes.audio = None;
            routes.pending_audio = None;
            let _ = self.0.send(json!(["stop_audio"]));
        }
    }
}

impl VideoStreamProvider for Portal {
    fn supports_local_synced_cursor(&self) -> bool {
        // The portal child is started before any StartStream arrives and
        // always requests the same cursor mode, so suppression cannot be
        // selected per stream. Never advertise LocalSynced support.
        false
    }

    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        mut sink: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        if !matches!(&config.target, CaptureTarget::Display {display_id} if display_id == DISPLAY)
            || (!config.codec_prefs.is_empty() && !config.codec_prefs.contains(&VideoCodec::H264))
        {
            return Err("Linux portal supports H.264 on the selected monitor only".into());
        }
        let fps = sink.portal_fps(config.max_fps);
        let matrix = match config.color_matrix {
            ColorMatrix::Bt601FullRange => "smpte170m",
            ColorMatrix::Bt709FullRange => "bt709",
        };
        let mut routes = self.routes.lock().unwrap();
        routes.generation = routes.generation.wrapping_add(1);
        let id = routes.generation;
        // Return capture credit as frames leave the send queue. At most two
        // are outstanding, so this cannot fill the command channel by itself.
        let (commands, closed) = (self.commands.clone(), self.closed.clone());
        let sent = format!("{}\n", json!(["sent", id]));
        sink.on_release(move || {
            if commands.try_send(sent.clone()).is_err() {
                closed.send_replace(true);
            }
        });
        let bps = sink.portal_start_bps(self.logical, fps);
        self.send(json!(["video", id, fps, matrix, config.max_fps, bps]))?;
        routes.video_id = config.stream_id;
        routes.adaptive = config.adaptive_encoding;
        routes.steps = config.adaptive_encoding_steps;
        routes.scale = None;
        routes.coded_size = None;
        routes.native_size = None;
        routes.layout_pending = false;
        let size = routes.software_size.unwrap_or(self.size);
        // Only report Running once the encoder delivers a packet.
        routes.clipboard = None;
        routes.pending_video = Some(StreamPipelineEvent::Started {
            stream_id: config.stream_id,
            codec: VideoCodec::H264,
            tier: EncoderTier::X264,
            width: size.0,
            height: size.1,
            fps,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        });
        routes.video = Some((id, sink));
        Ok(Box::new(Producer(self.clone(), id)))
    }
}

impl AudioStreamProvider for Portal {
    fn start_stream(
        &self,
        config: AudioCaptureConfig,
        tx: mpsc::Sender<AudioPipelineEvent>,
    ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
        if !self.audio
            || config.capture_mode != AudioCaptureMode::SystemAll
            || (
                config.sample_rate,
                config.channels,
                config.frame_duration_ms,
            ) != (48000, 2, 5)
        {
            return Err("requires local system audio consent and 48 kHz stereo, 5 ms Opus".into());
        }
        let mut routes = self.routes.lock().unwrap();
        routes.generation = routes.generation.wrapping_add(1);
        let id = routes.generation;
        self.send(json!(["audio", id, config.bitrate_bps]))?;
        routes.pending_audio = Some(AudioPipelineEvent::Started {
            stream_id: config.stream_id,
            codec: AudioCodec::Opus,
            sample_rate: 48000,
            channels: 2,
            frame_duration_ms: 5,
            bitrate_bps: config.bitrate_bps,
            device_name: "Authorized output monitor".into(),
                    generation: 0,
        });
        routes.audio = Some((id, config.stream_id, tx));
        Ok(Box::new(Producer(self.clone(), id)))
    }
}

impl DesktopBackend for Portal {
    fn desktop_control_supported(&self) -> bool {
        self.input && self.live()
    }
    fn clipboard_supported(&self) -> bool {
        self.clipboard_granted && self.desktop_control_supported()
    }
    fn clipboard_image_supported(&self) -> bool {
        self.clipboard_supported()
    }
    fn subscribe_clipboard_image_changes(&self) -> Option<broadcast::Receiver<()>> {
        let routes = self.routes.lock().unwrap();
        let clipboard = routes.clipboard.as_ref()?;
        (self.live() && clipboard.live()).then(|| clipboard.subscribe_images())
    }

    // Reads and writes require the selection captured by SessionImages.
    // The context-free DesktopBackend defaults intentionally deny both.
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        if !self.live() {
            return Ok(Vec::new());
        }
        Ok(vec![DisplayInfo {
            id: DISPLAY.into(),
            name: "Shared monitor".into(),
            x: 0,
            y: 0,
            width: self.logical.0,
            height: self.logical.1,
            dpi_scale: 1.0,
            is_primary: true,
        }])
    }
    fn inject_key(&self, key: KeyCode, pressed: bool, _repeat: bool) -> Result<(), String> {
        self.input(json!(["key", key, u8::from(pressed)]))
    }
    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String> {
        let x = point.desktop_x.clamp(0, self.logical.0 as i32 - 1);
        let y = point.desktop_y.clamp(0, self.logical.1 as i32 - 1);
        self.input(json!(["move", x, y]))
    }
    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
        let code = match button {
            MouseButton::Left => 272,
            MouseButton::Right => 273,
            MouseButton::Middle => 274,
            MouseButton::X1 => 275,
            MouseButton::X2 => 276,
        };
        self.input(json!(["button", code, u8::from(pressed)]))
    }
    fn inject_mouse_wheel(&self, dx: i32, dy: i32) -> Result<(), String> {
        self.input(json!(["wheel", dx as f64 / 12., -(dy as f64) / 12.]))
    }
    fn set_clipboard_text(&self, text: &str) -> Result<(), String> {
        let pending = self
            .routes
            .lock()
            .unwrap()
            .clipboard
            .as_ref()
            .filter(|_| self.live())
            .and_then(|c| c.queue_write(text));
        if pending.is_some_and(|finish| finish()) {
            Ok(())
        } else {
            Err("Linux clipboard unavailable".into())
        }
    }
    fn get_clipboard_text(&self) -> Result<Option<String>, String> {
        self.routes
            .lock()
            .unwrap()
            .clipboard
            .as_ref()
            .filter(|c| self.live() && c.live())
            .map(clipboard::Clipboard::read)
            .ok_or_else(|| "Linux clipboard unavailable".into())
    }
    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String> {
        self.routes.lock().unwrap().clipboard.as_ref().map_or_else(
            || self.idle_clipboard.subscribe(),
            clipboard::Clipboard::subscribe,
        )
    }
}

#[cfg(test)]
mod tests;
