use std::sync::{
    atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
    Arc,
};

use deskpane_protocol::{CaptureTarget, StreamCursorMode, VideoChroma, VideoCodec};

use crate::{ColorMatrix, EncodedVideoFrame, EncoderTier};

mod budget;
mod cadence;
mod pacing;
mod generation;
pub use generation::{CaptureGeneration, WindowCapture};
#[cfg(windows)]
mod capture_worker;
#[cfg(any(windows, target_os = "linux", test))]
pub mod scale;
pub mod quality;
pub use budget::Budget as EncodeBudget;
pub use cadence::{programmed_bps, rates, Cadence, Sampler, MAX_FPS, MIN_FPS};
pub use pacing::FramePacer;

/// Shared process-relative clock for capture, transport and log diagnostics.
pub fn monotonic_us() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u64
}

/// Largest random-access unit at 45 Mbps. An encoder spends more on a key when
/// its rate rises, and the faster path carries it in the same time.
pub const KEY_LIMIT: usize = 1_200_000;

/// Even at the highest rate this is below the frame limit of every client.
pub fn key_limit(target_bps: u32) -> usize {
    let target = u64::from(target_bps.min(crate::encode::MAX_BITRATE_BPS));
    (KEY_LIMIT as u64 * target / 45_000_000).max(KEY_LIMIT as u64) as usize
}

#[derive(Debug, Default)]
pub struct RecoveryControl {
    pub preview: crate::preview::Channel,
    pub pending: std::sync::Mutex<crate::encode::Recovery>,
    pub hold: AtomicBool,
    pub target_bps: AtomicU32,
    /// Samples per second the client asks for. Zero means the start value.
    pub target_fps: AtomicU32,
    pub backpressure: AtomicBool,
    pub media: AtomicBool,
    /// Largest game delta payload a sender could admit even at maximum RTT.
    /// Zero disables preflight for sinks without a compact recovery contract.
    pub game_delta_limit: AtomicU32,
    /// Foreground window in desktop pixels, for scene detection only.
    /// An empty rectangle means unknown.
    pub foreground: [AtomicI32; 4],
    /// True when the Host should run Office 4:4:4 HEVC (negotiated, enabled, non-game).
    pub want_chroma_444: AtomicBool,
}

impl RecoveryControl {
    #[cfg(any(windows, test))]
    fn immediate_compact(&self, cut: &mut bool) -> bool {
        std::mem::take(cut)
            && self.hold.load(Ordering::Acquire)
            && !self.media.load(Ordering::Acquire)
            && *self.pending.lock().unwrap() == crate::encode::Recovery::Compact
    }

    pub fn set_foreground(&self, window: Option<[i32; 4]>) {
        for (slot, v) in self.foreground.iter().zip(window.unwrap_or_default()) {
            slot.store(v, Ordering::Relaxed);
        }
    }

    pub fn foreground(&self) -> Option<[i32; 4]> {
        let w = self.foreground.each_ref().map(|v| v.load(Ordering::Relaxed));
        (w[2] > w[0] && w[3] > w[1]).then_some(w)
    }
}

#[derive(Debug, Clone)]
pub struct StreamPipelineConfig {
    pub window_capture: Option<WindowCapture>,
    pub recovery: Option<Arc<RecoveryControl>>,
    pub stream_id: u16,
    pub target: CaptureTarget,
    pub codec_prefs: Vec<VideoCodec>,
    pub max_fps: u32,
    pub cursor_mode: StreamCursorMode,
    pub color_matrix: ColorMatrix,
    /// Initial Office 4:4:4 preference (default false). Runtime updates come via `RecoveryControl`.
    pub chroma_444: bool,
    /// Both peers can preserve native desktop geometry during a coding size change.
    pub adaptive_encoding: bool,
    pub adaptive_encoding_steps: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SnapshotResult {
    #[default]
    NotAttempted,
    Unavailable,
    Blank,
    OutputChanged,
    Copied,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AcquireSample {
    /// Desktop presents since the prior poll, before sampling. None for unmeasured sources.
    pub source_updates: Option<u32>,
    pub game_buffer: Option<u32>,
    pub hold_skip: bool,
    pub pressure_skip: bool,
    pub budget_skip: bool,
    pub encoder_restarted: bool,
    pub wait_timeout: bool,
    pub pointer_only: bool,
    /// The image arrived between two sampling slots and waits for the next.
    pub surplus: bool,
    /// A waiting image was sampled because nothing newer arrived.
    pub waited: bool,
    /// Effective samples per second, zero if the producer does not report it.
    pub fps: u32,
    pub missing_texture: bool,
    pub protected: bool,
    /// The ordinary desktop without masked content. None if unknown.
    pub ordinary: Option<bool>,
    pub snapshot: SnapshotResult,
    /// Changed pixels inside the foreground window and the window's pixels on
    /// this display. None when the image update cannot be attributed.
    pub foreground: Option<(u32, u32)>,
}

#[cfg(any(windows, test))]
impl AcquireSample {
    pub(crate) fn new_preview_image(&self) -> bool {
        !self.wait_timeout && !self.pointer_only && self.snapshot == SnapshotResult::NotAttempted
    }
}

#[derive(Debug)]
pub enum StreamPipelineEvent {
    CursorMode(StreamCursorMode),
    Started {
        stream_id: u16,
        codec: VideoCodec,
        tier: EncoderTier,
        width: u32,
        height: u32,
        fps: u32,
        /// Effective cursor mode actually applied by the capture backend.
        /// May fall back to `RemoteOnly` when `LocalSynced` suppression
        /// is rejected at runtime.
        cursor_mode: StreamCursorMode,
    },
    /// Authoritative chroma format and optional fallback diagnostic ID (`deskpane:chroma_*`).
    Chroma {
        stream_id: u16,
        chroma: VideoChroma,
        reason: Option<String>,
    },
    /// Optional sanitized encoder selection, fallback, and failure diagnostics.
    EncoderDiagnostics {
        stream_id: u16,
        diagnostics: deskpane_protocol::VideoEncoderDiagnostics,
    },
    Capture {
        acquire: AcquireSample,
        polled_at: std::time::Instant,
        desktop_id: u64,
        idle: bool,
        reused: bool,
        wait_us: u64,
        convert_us: u64,
        encode_us: u64,
        target_bps: u32,
        rate: (bool, Option<u32>),
    },
    Frame(EncodedVideoFrame),
    /// Windows output may be revoked independently of the Host media epoch.
    CapturedFrame(EncodedVideoFrame, CaptureGeneration),
    /// An unidentifiable output can still be displayed but cannot prove
    /// that its pixels include a cursor.
    CursorFrame(EncodedVideoFrame, CaptureGeneration, Option<StreamCursorMode>),
    /// An unsendable reference was discarded before any bytes were queued.
    OversizeDelta { bytes: usize, limit: usize, capture_ts_us: u64, marked_ltr: bool },
    MediaRestart {
        stream_id: u16,
        reason: String,
    },
    SecureDesktopProtected {
        stream_id: u16,
        reason: String,
    },
    /// Updated effective virtual-desktop capture bounds for a single-window stream
    /// (covering the main window plus any composited owned menus/dialogs).
    CompositeRect {
        stream_id: u16,
        rect: deskpane_protocol::RemoteWindowRect,
    },
    /// Bound single window is temporarily minimized, protected, or uncapturable.
    /// Picture and input must pause; never falls back to full desktop.
    WindowUnavailable {
        stream_id: u16,
        reason: String,
    },
    /// Bound single window closed or its handle was recycled.
    WindowClosed {
        stream_id: u16,
        reason: String,
    },
    Error {
        stream_id: u16,
        message: String,
    },
    Stopped {
        stream_id: u16,
    },
}

/// Thread-safe handle controlling a running capture + encode pipeline thread.
pub struct StreamPipelineHandle {
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    draw_cursor: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl StreamPipelineHandle {
    pub fn set_cursor_mode(&self, mode: StreamCursorMode) {
        self.draw_cursor.store(mode.draws_host_cursor(), Ordering::Release);
    }

    pub fn request_idr(&self) {
        self.force_idr.store(true, Ordering::Release);
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StreamPipelineHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawns a dedicated windowless `COINIT_MULTITHREADED` background thread that runs:
/// DXGI Desktop Duplication -> D3D11 BGRA-to-NV12 (`420f`, Plan 1 cursor composite) -> NVENC/MFT.
///
/// Strictly avoids creating any Win32 window or installing any hook on the capture thread so
/// `SetThreadDesktop` can seamlessly follow Lock Screen / UAC secure desktop transitions.
#[cfg(windows)]
pub fn spawn_display_stream_pipeline<F>(
    config: StreamPipelineConfig,
    mut on_event: F,
) -> Result<StreamPipelineHandle, String>
where
    F: FnMut(StreamPipelineEvent) -> bool + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let force_idr = Arc::new(AtomicBool::new(true));
    let stop_thread = stop.clone();
    let idr_thread = force_idr.clone();

    let draw_cursor = Arc::new(AtomicBool::new(config.cursor_mode.draws_host_cursor()));
    let cursor_thread = draw_cursor.clone();
    let target = config.target.clone();
    let join = std::thread::Builder::new()
        .name(format!("deskpane-encode-s{}", config.stream_id))
        .spawn(move || match target {
            CaptureTarget::Display { display_id } => {
                run_windows_display_pipeline(
                    config,
                    display_id,
                    &cursor_thread,
                    stop_thread,
                    idr_thread,
                    &mut on_event,
                );
            }
            CaptureTarget::Window {
                hwnd,
                pid,
                include_popups,
            } => {
                run_windows_window_pipeline(
                    config,
                    (hwnd, pid, include_popups),
                    &cursor_thread,
                    stop_thread,
                    idr_thread,
                    &mut on_event,
                );
            }
        })
        .map_err(|e| format!("failed to spawn capture thread: {e}"))?;

    Ok(StreamPipelineHandle {
        stop,
        force_idr,
        draw_cursor,
        join: Some(join),
    })
}

// A conversion failure belongs to this display pipeline, not the NVENC driver.
// Keep the cooldown across desktop rebinds, never the previous desktop texture.
#[cfg(any(windows, test))]
#[derive(Default)]
struct ConverterRecovery {
    awaiting_nv12_key: bool,
    retry_at: Option<std::time::Instant>,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ChromaRequest {
    Nv12,
    Ayuv,
    ConverterFallback,
}

#[cfg(any(windows, test))]
impl ConverterRecovery {
    fn request(&self, want_444: bool, now: std::time::Instant) -> ChromaRequest {
        if !want_444 {
            ChromaRequest::Nv12
        } else if self.awaiting_nv12_key || self.retry_at.is_some_and(|at| now < at) {
            ChromaRequest::ConverterFallback
        } else {
            ChromaRequest::Ayuv
        }
    }

    // Do not retry AYUV until the fallback session has actually seeded the decoder.
    fn accept_output(&mut self, chroma: VideoChroma, is_idr: bool) -> bool {
        if self.awaiting_nv12_key {
            if chroma != VideoChroma::Yuv420 || !is_idr {
                return false;
            }
            self.awaiting_nv12_key = false;
        }
        true
    }

    // A failed AYUV attempt leaves the current BGRA image available for the
    // replacement encoder, even if the next acquire sees a static desktop.
    fn convert<T, U>(
        &mut self,
        chroma: VideoChroma,
        fresh: Option<T>,
        cached: &mut Option<T>,
        convert: impl FnOnce(&T) -> Result<U, String>,
    ) -> Result<Option<U>, String> {
        if fresh.is_some() {
            *cached = fresh;
        }
        let Some(input) = cached.as_ref() else { return Ok(None) };
        match convert(input) {
            Err(error) if chroma == VideoChroma::Yuv444 => {
                tracing::warn!("AYUV conversion failed, switching to NV12: {error}");
                self.awaiting_nv12_key = true;
                self.retry_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
                Ok(None)
            }
            result => result.map(Some),
        }
    }
}

#[cfg(windows)]
fn run_windows_display_pipeline<F>(
    config: StreamPipelineConfig,
    display_id: String,
    draw_cursor: &AtomicBool,
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    on_event: &mut F,
) where
    F: FnMut(StreamPipelineEvent) -> bool,
{
    use std::time::Duration;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    use crate::{
        pipeline::capture_worker::Capture,
        color::{
            d3d11_ayuv::D3d11AyuvConverter,
            d3d11_nv12::{D3d11Nv12Converter, Plan1CursorOverlay},
        },
        encode::{
            create_encoder_with_diagnostics, policy, reopen_at_rate, EncodeError,
        },
        HardwareVideoEncoder,
    };

    enum SurfaceConverter {
        Nv12(D3d11Nv12Converter),
        Ayuv(D3d11AyuvConverter),
    }

    impl SurfaceConverter {
        fn last_output_texture(&self) -> Option<&windows::Win32::Graphics::Direct3D11::ID3D11Texture2D> {
            match self {
                Self::Nv12(c) => c.last_output_texture(),
                Self::Ayuv(c) => c.last_output_texture(),
            }
        }

        fn convert(
            &mut self,
            bgra_src: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
            cursor_overlay: Option<&Plan1CursorOverlay>,
        ) -> Result<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, String> {
            match self {
                Self::Nv12(c) => c.convert(bgra_src, cursor_overlay),
                Self::Ayuv(c) => c.convert(bgra_src, cursor_overlay),
            }
        }
    }

    // Prepare a complete pair before retiring the old encoder. A failed
    // allocation or an unsupported driver size leaves live output intact.
    fn resize(
        capture: &Capture,
        current: &dyn HardwareVideoEncoder,
        size: (u32, u32),
        half: bool,
        bps: u32,
        fps: u32,
    ) -> Result<(SurfaceConverter, Box<dyn HardwareVideoEncoder>), String> {
        let mut cfg = current.config().clone();
        let (w, h) = if half { (size.0 / 2, size.1 / 2) } else { size };
        cfg.width = w;
        cfg.height = h;
        let device = capture.device();
        let context = capture.context();
        let converter = match cfg.chroma {
            VideoChroma::Yuv420 => {
                let mut nv12 = D3d11Nv12Converter::new(device, context, w, h, cfg.color_matrix)?;
                if half {
                    nv12.enable_half_size()?;
                }
                SurfaceConverter::Nv12(nv12)
            }
            VideoChroma::Yuv444 => {
                let mut ayuv = D3d11AyuvConverter::new(device, context, w, h, cfg.color_matrix)?;
                ayuv.half_size = half;
                SurfaceConverter::Ayuv(ayuv)
            }
        };
        let limit = crate::EncoderConfig::for_display(cfg.codec, w, h, fps, cfg.color_matrix)
            .max_bitrate_bps(current.tier());
        cfg.bitrate_bps = cadence::programmed_bps(bps.min(limit), cfg.fps, fps);
        let next = crate::encode::reopen_with_config(device, current.tier(), cfg)
            .map_err(|e| e.to_string())?;
        Ok((converter, next))
    }

    let hevc_allowed = config.codec_prefs.is_empty()
        || config.codec_prefs.contains(&VideoCodec::Hevc);

    type ChromaPipeline = (
        SurfaceConverter,
        Box<dyn HardwareVideoEncoder>,
        VideoChroma,
        Option<String>,
        policy::EncoderDiagnostics,
    );
    type ChromaOpenError = (String, Option<Box<policy::EncoderDiagnostics>>);
    let open_chroma_pipeline =
        |capture: &Capture,
         width: u32,
         height: u32,
         opened_fps: u32,
         request: ChromaRequest,
         previous: Option<policy::EncoderAttempt>,
         initial: &dyn Fn(EncoderTier) -> u32|
         -> Result<ChromaPipeline, ChromaOpenError> {
            let mut rejected: Option<Box<policy::EncoderDiagnostics>> = None;
            let mut fallback_reason: Option<String> = None;
            if request == ChromaRequest::ConverterFallback {
                fallback_reason = Some("deskpane:chroma_converter_unsupported".into());
            } else if request == ChromaRequest::Ayuv {
                if !hevc_allowed {
                    fallback_reason = Some("deskpane:chroma_encoder_unsupported".into());
                } else {
                    match D3d11AyuvConverter::new(
                        capture.device(),
                        capture.context(),
                        width,
                        height,
                        config.color_matrix,
                    ) {
                        Ok(ayuv) => match create_encoder_with_diagnostics(
                            capture.device(),
                            (width, height),
                            opened_fps,
                            &[VideoCodec::Hevc],
                            false,
                            config.color_matrix,
                            policy::PixelFormat::Ayuv,
                            previous.clone(),
                            initial,
                        ) {
                            Ok((enc, diag)) => {
                                return Ok((
                                    SurfaceConverter::Ayuv(ayuv),
                                    enc,
                                    VideoChroma::Yuv444,
                                    None,
                                    diag,
                                ));
                            }
                            Err((err, diag)) => {
                                rejected = Some(diag);
                                tracing::info!(
                                    error = %err,
                                    "NVENC HEVC 4:4:4 unavailable on active display; falling back to 4:2:0"
                                );
                                fallback_reason = Some(match err {
                                    EncodeError::Unavailable(_)
                                    | EncodeError::UnsupportedCodec(_) => {
                                        "deskpane:chroma_encoder_unsupported".into()
                                    }
                                    _ => "deskpane:chroma_init_failed".into(),
                                });
                            }
                        },
                        Err(err) => {
                            tracing::info!(
                                error = %err,
                                "D3D11 AYUV 4:4:4 converter unavailable; falling back to 4:2:0"
                            );
                            fallback_reason = Some("deskpane:chroma_converter_unsupported".into());
                        }
                    }
                }
            }

            let nv12 = D3d11Nv12Converter::new(
                capture.device(),
                capture.context(),
                width,
                height,
                config.color_matrix,
            )
            .map_err(|e| (e.to_string(), rejected.clone()))?;
            let (enc, mut diag) = create_encoder_with_diagnostics(
                capture.device(),
                (width, height),
                opened_fps,
                &config.codec_prefs,
                config.recovery.is_some(),
                config.color_matrix,
                policy::PixelFormat::Nv12,
                previous,
                initial,
            )
            .map_err(|(err, diag)| (err.to_string(), Some(diag)))?;
            diag.fallback_used |= request != ChromaRequest::Nv12;
            if let Some(failed) = rejected {
                diag.last_failure = diag.last_failure.or(failed.last_failure);
                for attempt in failed.attempts {
                    diag.push_attempt(attempt);
                }
            }
            Ok((
                SurfaceConverter::Nv12(nv12),
                enc,
                VideoChroma::Yuv420,
                fallback_reason,
                diag,
            ))
        };

    // Encoder MTA. The DXGI worker binds its own input desktop.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = com_hr.is_ok();

    let mut reported = false;
    let mut masked = false;
    let mut media_outage = false;
    let mut repair_input = RepairInput::default();
    let mut conversion = ConverterRecovery::default();
    let mut consecutive_encoder_failures: u32 = 0;
    let mut last_runtime_failure: Option<policy::EncoderAttempt> = None;
    let mut last_sent_diag: Option<deskpane_protocol::VideoEncoderDiagnostics> = None;
    while !stop.load(Ordering::Acquire) {
        let mut encoder_failed = false;
        let mut active_format = policy::PixelFormat::Nv12;
        let mut runtime_failure: Option<policy::EncoderAttempt> = None;
        // Scope all desktop-dependent state together. Even initial access
        // denial is retryable. Never retry Acquire on a poisoned duplication.
        let attempt = (|| -> Result<(), String> {
            let mut capture = Capture::new(&config, display_id.clone(), masked)
                .inspect_err(|_| {
                    // Escalate an earlier codec-only warning on failed desktop access.
                    if media_outage {
                        reported = false;
                        media_outage = false;
                    }
                })?;
            let (width, height) = capture.dimensions();
            let requested = || {
                config.recovery.as_ref().map(|c| c.target_fps.load(Ordering::Acquire))
                    .filter(|fps| *fps != 0).unwrap_or(config.max_fps)
            };
            let mut cadence = cadence::Cadence::new(requested());
            let opened = cadence.fps();
            let mut resolution = scale::Resolution::new(config.adaptive_encoding, width, height);
            let mut format_rate = crate::encode::FormatRate::new(opened);
            let desired_444 = || {
                config.recovery.as_ref().map_or(config.chroma_444, |ctrl| {
                    ctrl.want_chroma_444.load(Ordering::Acquire)
                })
            };
            let initial = |tier| config.recovery.as_ref().map_or(u32::MAX, |ctrl| {
                quality::initial_target(ctrl.target_bps.load(Ordering::Acquire), tier)
            });
            let initial_request = conversion.request(desired_444(), std::time::Instant::now());
            let (mut converter, mut encoder, mut active_chroma, chroma_reason, diag) =
                match open_chroma_pipeline(
                    &capture, width, height, opened, initial_request, last_runtime_failure.take(), &initial,
                ) {
                Ok(ok) => ok,
                Err((err, None)) => return Err(err),
                Err((err, Some(diag))) => {
                    encoder_failed = true;
                    consecutive_encoder_failures = consecutive_encoder_failures.saturating_add(1);
                    let wire = diag.to_wire();
                    if last_sent_diag.as_ref() != Some(&wire) {
                        last_sent_diag = Some(wire.clone());
                        if !on_event(StreamPipelineEvent::EncoderDiagnostics {
                            stream_id: config.stream_id,
                            diagnostics: wire,
                        }) {
                            return Ok(());
                        }
                    }
                    tracing::warn!("encoder initialization failed: {}", policy::sanitize_diagnostic(&err));
                    return Err(diag.last_failure.as_ref().map_or("deskpane:encoder_backend_failed",
                        |failure| failure.reason.diagnostic_id()).to_string());
                }
            };
            let mut failed_444 = initial_request == ChromaRequest::Ayuv && active_chroma != VideoChroma::Yuv444;
            active_format = diag.pixel_format;
            let open_diag = diag.to_wire();
            last_sent_diag = Some(open_diag.clone());
            if !on_event(StreamPipelineEvent::EncoderDiagnostics {
                stream_id: config.stream_id,
                diagnostics: open_diag,
            }) {
                return Ok(());
            }
            if !on_event(StreamPipelineEvent::Chroma {
                stream_id: config.stream_id,
                chroma: active_chroma,
                reason: chroma_reason,
            }) {
                return Ok(());
            }
            let mut healthy_recorded = false;
            let mut opened_at = std::time::Instant::now();
            let mut started = false;
            let mut key = KeyRecovery::default();
            let created = std::time::Instant::now();
            // `fps` divides the bitrate, `cadence.fps()` schedules samples.
            let mut fps = cadence.budget_fps();
            let mut pacer = pacing::FramePacer::new(cadence.fps());
            let due_timer = pacing::DueTimer::new();
            let mut local_cut = false;
            let mut picture = cadence::PictureMask::default();
            let (mut codec, mut tier) = (encoder.codec(), encoder.tier());
            let rates_for = |codec, tier, fps| {
                cadence::rates(
                    &crate::EncoderConfig::for_display(codec, width, height, fps, config.color_matrix),
                    tier,
                )
            };
            let (mut native, mut ceiling) = rates_for(codec, tier, fps);
            let mut budget = budget::Budget::new(created, fps, ceiling);
            let mut quality = quality::Quality::for_session(encoder.config(), fps, created);
            let mut pending_format = None;
            let mut intel_change = quality::IntelRateChange::default();
            let mut refresh = false;
            let mut still = cadence::StillRefresh::default();
            let mut last_compact = None::<std::time::Instant>;
            let mut stalled_since = None;
            let mut media_only = false;
            let mut duplication_lost = false;
            let mut cursor_mode = config.cursor_mode;
            let mut last_bgra: Option<capture_worker::Image> = None;
            let mut output = OutputFence::default();
            let run = (|| -> Result<(), String> {
                while !stop.load(Ordering::Acquire) {
                    let before = std::time::Instant::now();
                    // A driver can return deltas forever despite a forced key.
                    // Re-enter normal backend fallback on a missed deadline.
                    if let Err(msg) = key.check(created.elapsed()) {
                        media_only = true;
                        let err = crate::EncodeError::Backend(msg.into());
                        runtime_failure = Some(policy::classify_runtime_error(tier, codec, &err));
                        return Err(err.to_string());
                    }
                    let restarted = key.replacement.is_some();
                    media_only = false;

                    cadence.request(requested());
                    pacer.set_fps(cadence.fps());
                    if cadence.budget_fps() != fps {
                        resolution.set_fps(cadence.budget_fps());
                        quality.set_fps(fps, cadence.budget_fps());
                        fps = cadence.budget_fps();
                        budget.set_fps(before, fps);
                        (native, ceiling) = rates_for(codec, tier, fps);
                        tracing::debug!(fps, target = cadence.fps(), "effective video frame rate");
                    }
                    // Live Office 4:4:4 <-> 4:2:0 switching (e.g. Game mode transition or user toggle).
                    let chroma_request = conversion.request(desired_444(), before);
                    let want_444 = chroma_request == ChromaRequest::Ayuv;
                    if !want_444 {
                        failed_444 = false;
                    }
                    let need_chroma_switch = (want_444
                        && !failed_444
                        && active_chroma != VideoChroma::Yuv444)
                        || (!want_444 && active_chroma == VideoChroma::Yuv444);
                    // Cold opens and live cap changes use the same driver and
                    // codec fallback order. Never retire a working format on
                    // a failed rate-only replacement or interrupt a repair.
                    let change_rate = started && key.replacement.is_none()
                        && !config.recovery.as_ref().is_some_and(|ctrl| ctrl.hold.load(Ordering::Acquire))
                        && format_rate.change(cadence.fps(), before);
                    if need_chroma_switch || change_rate {
                        match open_chroma_pipeline(
                            &capture,
                            width,
                            height,
                            cadence.fps(),
                            chroma_request,
                            None,
                            &initial,
                        ) {
                            Ok((next_conv, next_enc, next_chroma, next_reason, next_diag)) => {
                                failed_444 = want_444 && next_chroma != VideoChroma::Yuv444;
                                if change_rate || next_chroma != active_chroma || next_enc.tier() != tier || next_enc.codec() != codec {
                                    active_chroma = next_chroma;
                                    resolution = scale::Resolution::new(config.adaptive_encoding, width, height);
                                    converter = next_conv;
                                    encoder = next_enc;
                                    output.pending.clear();
                                    codec = encoder.codec();
                                    tier = encoder.tier();
                                    (native, ceiling) = rates_for(codec, tier, fps);
                                    quality = quality::Quality::for_session(
                                        encoder.config(), fps, before,
                                    );
                                    intel_change = quality::IntelRateChange::default();
                                    pending_format = Some(cadence.fps());
                                    key.replacing(created.elapsed());
                                    started = false;
                                    opened_at = before;
                                    healthy_recorded = false;
                                }
                                active_format = next_diag.pixel_format;
                                let wire = next_diag.to_wire();
                                last_sent_diag = Some(wire.clone());
                                if !on_event(StreamPipelineEvent::EncoderDiagnostics {
                                    stream_id: config.stream_id,
                                    diagnostics: wire,
                                }) {
                                    return Ok(());
                                }
                                if !on_event(StreamPipelineEvent::Chroma {
                                    stream_id: config.stream_id,
                                    chroma: active_chroma,
                                    reason: next_reason,
                                }) {
                                    return Ok(());
                                }
                            }
                            Err((err, _)) if !need_chroma_switch => {
                                tracing::warn!("retaining live encoder after frame rate change: {}", policy::sanitize_diagnostic(&err));
                            }
                            Err((err, failure)) => {
                                if !want_444 {
                                    // Release the old session before retrying 4:2:0.
                                    media_only = true;
                                    tracing::warn!("4:2:0 restart: {}", policy::sanitize_diagnostic(&err));
                                    let id = failure.as_ref().and_then(|diag| diag.last_failure.as_ref())
                                        .map_or("deskpane:encoder_backend_failed", |attempt| attempt.reason.diagnostic_id());
                                    return Err(id.into());
                                }
                                failed_444 = true;
                                if !on_event(StreamPipelineEvent::Chroma {
                                    stream_id: config.stream_id,
                                    chroma: active_chroma,
                                    reason: Some("deskpane:chroma_init_failed".into()),
                                }) {
                                    return Ok(());
                                }
                            }
                        }
                    }
                    // Poll DXGI once without waiting after an unsent local cut.
                    // Still check desktop identity, masking and resize before
                    // the normal forced-key path can reuse a converted image.
                    let immediate = config.recovery.as_ref()
                        .is_some_and(|ctrl| ctrl.immediate_compact(&mut local_cut));
                    if immediate {
                        quality.local_cut(before);
                    } else if pacer.has_waiting() && due_timer.is_high_resolution() {
                        due_timer.sleep_until_due(
                            || pacer.wait_until_due(std::time::Instant::now()),
                            || stop.load(Ordering::Acquire),
                        );
                        if stop.load(Ordering::Acquire) {
                            return Ok(());
                        }
                    }
                    let blocked = || config.recovery.as_ref().is_some_and(|ctrl|
                        ctrl.backpressure.load(Ordering::Acquire) || ctrl.hold.load(Ordering::Acquire));
                    let resume = pacer.release_pressure(blocked());
                    let timeout = pacer.next_acquire_timeout_ms(
                        std::time::Instant::now(),
                        immediate || resume,
                        cadence.fps(),
                        due_timer.is_high_resolution(),
                    );

                    tracing::trace!(target: "video_timing", stream_id = config.stream_id,
                        mono_us = monotonic_us(), "capture_start");
                    let fresh = capture.acquire_frame(timeout).map_err(|e| {
                        duplication_lost = capture_worker::duplication_lost(&e);
                        media_only = duplication_lost;
                        e.to_string()
                    })?;
                    if capture.sample.protected && !masked {
                        // Retire the converter and delayed encoder output, including
                        // any cached unmasked texture. Never bootstrap from it.
                        pacer.clear_waiting();
                        last_bgra = None;
                        masked = true;
                        reported = false;
                        return Err("protected content masked".into());
                    }
                    if !capture.sample.wait_timeout {
                        masked = capture.sample.protected;
                    }
                    let wait_us = before.elapsed().as_micros() as u64;
                    if fresh
                        .as_ref()
                        .is_some_and(|f| (f.width, f.height) != (width, height))
                    {
                        pacer.clear_waiting();
                        return Err("display resized".into());
                    }
                    // Surplus updates stop here, before any conversion. The
                    // texture always holds the newest image.
                    let mut acquire = capture.sample;
                    acquire.fps = cadence.fps();
                    if acquire.missing_texture {
                        // A new present superseded both the parked sample and
                        // the last converted picture, but supplied no pixels.
                        pacer.clear_waiting();
                        last_bgra = None;
                        still.invalidate();
                        refresh = false;
                        output.missing();
                        stalled_since = None;
                        picture = Default::default();
                        key.missing_surface();
                    }
                    use crate::encode::Recovery;
                    let sampled = std::time::Instant::now();
                    let valid = fresh.is_some() || pacer.has_waiting() || still.can_reuse(false) || last_bgra.is_some();
                    let (requested_key, plan) = repair_input.take(
                        sampled, valid, acquire.missing_texture, &force_idr, config.recovery.as_deref(),
                    ).inspect_err(|_| media_only = true)?;
                    let present_at = fresh.as_ref().and_then(|f| f.present_at);
                    let resume = !acquire.missing_texture && (resume || pacer.release_pressure(blocked()));
                    let resolved = pacer.resolve(
                        sampled,
                        resume || immediate || requested_key || plan != Recovery::Normal || restarted
                            || conversion.awaiting_nv12_key || key.pending && pacer.has_waiting(),
                        fresh,
                        present_at,
                        |f| f.force_idr,
                    );
                    acquire.surplus = resolved.surplus;
                    acquire.waited = resolved.waited;
                    let fresh = resolved.frame;
                    let idle = fresh.is_none();
                    if output.waiting() && !idle {
                        // Do not force a repair from a stale converter while
                        // the first new picture is still in the pacing slot.
                        key.replacing(created.elapsed());
                    }
                    if !idle {
                        cadence.sampled(sampled);
                    }
                    media_only = true;
                    // Consume both sources even on the first frame.
                    let request = requested_key
                        | fresh.as_ref().is_some_and(|f| f.force_idr);
                    // Idle is not an invalid duplication. Report the absence
                    // once, keep polling, and let actual errors trigger rebind.
                    if key.first_timeout(created.elapsed(), !idle) && !reported {
                        if !on_event(StreamPipelineEvent::MediaRestart {
                            stream_id: config.stream_id,
                            reason: "no first image after desktop bind".into(),
                        }) {
                            return Ok(());
                        }
                        reported = true;
                        media_outage = true;
                    }
                    let now = std::time::Instant::now();
                    let mut held = false;
                    let mut pressure = false;
                    let mut blocked = false;
                    let reuse_latest = idle && still.can_reuse(pacer.has_waiting());
                    let mut improve = false;
                    let mut restored = false;
                    if let Some(ctrl) = &config.recovery {
                        let target = ctrl.target_bps.load(Ordering::Acquire).clamp(2_000_000, ceiling);
                        let media = ctrl.media.load(Ordering::Acquire);
                        if budget.target != target {
                            budget.change(now, target);
                        }
                        held = ctrl.hold.load(Ordering::Acquire);
                        pressure = ctrl.backpressure.load(Ordering::Acquire);
                        blocked = budget.blocked(now);
                        let coded_ceiling = if resolution.half() {
                            crate::EncoderConfig::for_display(codec, width / 2, height / 2, fps, config.color_matrix)
                                .max_bitrate_bps(tier)
                        } else {
                            ceiling
                        };
                        let mut desired = quality.target(target, coded_ceiling, tier, now);
                        let normal = started && !restarted && !request && !masked && capture.ordinary()
                            && !held && plan == Recovery::Normal && !conversion.awaiting_nv12_key;
                        let resize_blocked = resolution.constrained(&budget, now, pressure);
                        if !normal || acquire.missing_texture {
                            resolution.interrupt();
                        } else if resolution.observe(now, target, native, quality.exhausted(desired),
                            (!idle && !acquire.pointer_only).then_some(resize_blocked))
                            && !pressure && !resize_blocked && (!idle || reuse_latest && last_bgra.is_some())
                        {
                            let half = !resolution.half();
                            let initial = if half {
                                desired
                            } else if idle && target >= native {
                                native
                            } else {
                                quality::initial_target(target, tier)
                            };
                            match resize(&capture, encoder.as_ref(), (width, height), half, initial, fps) {
                                Ok((next_converter, next_encoder)) => {
                                    converter = next_converter;
                                    encoder = next_encoder;
                                    output.pending.clear();
                                    resolution.applied(now, target);
                                    restored = !half;
                                    intel_change = quality::IntelRateChange::default();
                                    quality = quality::Quality::for_session(encoder.config(), fps, now);
                                    key.replacing(created.elapsed());
                                    opened_at = now;
                                    healthy_recorded = false;
                                    // The new IDR seeds the same desktop. Keep the
                                    // transport estimate and input epoch unchanged.
                                    tracing::info!(half, target, width = encoder.config().width, height = encoder.config().height,
                                        open_ms = now.elapsed().as_millis() as u64, "changed coded picture size");
                                }
                                Err(error) => {
                                    resolution.failed(now);
                                    tracing::warn!(%error, "retaining current coded picture size");
                                }
                            }
                        }
                        desired = quality.for_overrun(desired, target, resolution.overrun_bps());
                        // Wait out a slow path. On a still picture the entire
                        // native sample budget is available without a burst.
                        improve = !resolution.half() && reuse_latest && started && key.replacement.is_none() && !masked && capture.ordinary()
                            && !held && !pressure && !blocked && plan == Recovery::Normal
                            && !budget.under_pressure(now) && target >= native && still.ready(now, native / fps);
                        if improve {
                            desired = desired.max(native);
                        }
                        if key.replacement.is_none() && quality.request(desired, now) {
                            let result = encoder.reconfigure_bitrate(cadence::programmed_bps(
                                desired,
                                encoder.config().fps,
                                fps,
                            ));
                            // A lost session cannot wait for a quiet frame or the reopen timer.
                            if let Err(error @ crate::encode::EncodeError::SessionLost(_)) = &result
                            {
                                runtime_failure =
                                    Some(policy::classify_runtime_error(tier, codec, error));
                                return Err(error.to_string());
                            }
                            quality.accepted(result.is_ok());
                        }
                        if !idle && !held && budget.under_pressure(now) {
                            quality.budget_pressure();
                            if blocked && !pressure { quality.budget_skip(); }
                        }
                        if !idle && !held && !pressure && !blocked && plan == Recovery::Normal && key.replacement.is_none() {
                            let next = if encoder.intel_hevc() {
                                intel_change.poll(capture.device(), encoder.as_ref(), &mut quality, fps, now)
                                    .map(|next| {
                                        budget.charge_next_key();
                                        Box::new(next) as Box<dyn crate::HardwareVideoEncoder>
                                    })
                            } else if quality.should_reopen(now) {
                                reopen_at_rate(capture.device(), encoder.as_ref(),
                                    cadence::programmed_bps(desired, encoder.config().fps, fps))
                                    .map_err(|error| tracing::warn!(%error, "rate restart unavailable, preserving existing encoder"))
                                    .ok()
                            } else {
                                None
                            };
                            if let Some(next) = next {
                                encoder = next;
                                output.pending.clear();
                                key.replacing(created.elapsed());
                            }
                        }
                        acquire.game_buffer = encoder.game_buffer(!media);
                    }
                    let hold = held || pressure || blocked;
                    let ltr = matches!(plan, Recovery::Ltr(_)) && encoder.prepare(plan);
                    let explicit = plan != Recovery::Normal;
                    if explicit && !ltr && plan != Recovery::Full {
                        encoder.prepare(Recovery::Compact);
                    }
                    let force = key.replacement.is_some() || conversion.awaiting_nv12_key || (explicit && !ltr)
                        || key.next(
                            created.elapsed(),
                            !idle || reuse_latest,
                            request,
                        ).map_err(|msg| {
                            let err = crate::EncodeError::Backend(msg);
                            runtime_failure = Some(policy::classify_runtime_error(tier, codec, &err));
                            err.to_string()
                        })?;
                    // Old clients cannot confirm LTR. A forced HEVC IDR is
                    // still independently decodable at reduced quality. Let
                    // subsequent retries within the same second use full quality.
                    let compatibility = started
                        && force
                        && !explicit
                        && config.recovery.is_none()
                        && encoder.codec() == VideoCodec::Hevc
                        && last_compact.is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
                    if compatibility {
                        encoder.prepare(Recovery::Compact);
                        last_compact = Some(std::time::Instant::now());
                    }
                    let convert = std::time::Instant::now();
                    let sample_bits = encoder.config().bitrate_bps / encoder.config().fps.max(1);
                    let refine = improve && !force && !ltr && !refresh && still.ready(now, sample_bits);
                    // The cached NV12/AYUV surface already has the previous
                    // pointer baked in. Reconvert BGRA even on a static desktop.
                    let desired = requested_cursor(draw_cursor);
                    let redraw = desired != cursor_mode && last_bgra.is_some();
                    let reuse = valid && (!output.waiting() || last_bgra.is_some())
                        && (redraw || force || ltr || refine || (reuse_latest && refresh && !hold));
                    let sample = if fresh.is_none() && !reuse {
                        None
                    } else if !redraw && fresh.is_none() && !output.waiting() && converter.last_output_texture().is_some() {
                        converter.last_output_texture().cloned().map(|tex| (tex, crate::capture::dxgi::qpc_us()))
                    } else if fresh.is_some() || last_bgra.is_some() {
                        let ts = fresh.as_ref().map_or_else(crate::capture::dxgi::qpc_us, |f| f.capture_ts_us);
                        let Some(tex) = conversion.convert(
                            active_chroma, fresh, &mut last_bgra,
                            |image| converter.convert(&image.texture, if desired.draws_host_cursor() {
                                image.overlay.as_ref()
                            } else {
                                None
                            }),
                        )? else {
                            // Re-enter the normal switch path. It checks desktop protection
                            // before using the cached BGRA image and forces a new key.
                            continue;
                        };
                        if desired != cursor_mode {
                            cursor_mode = desired;
                            refresh = true;
                        }
                        still.converted();
                        picture.converted(masked);
                        Some((tex, ts))
                    } else {
                        None
                    };
                    let convert_us = convert.elapsed().as_micros() as u64;
                    let encode = std::time::Instant::now();
                    // While a repair is outstanding keep just the newest GPU
                    // image and continue checking desktop identity, not a FIFO
                    // of dependent frames. Refresh even a now-static desktop.
                    let skip = hold && !explicit && !force;
                    if skip && !idle {
                        acquire.hold_skip = held;
                        acquire.pressure_skip = !held && pressure;
                        if acquire.pressure_skip {
                            pacer.pressure_skip();
                        }
                        acquire.budget_skip = !held && !pressure && blocked;
                    }
                    if skip {
                        refresh |= !idle;
                    } else if let Some((_, ts)) = &sample {
                        if refine {
                            still.refining(*ts);
                        } else if !idle || restored || (refresh && reuse_latest) {
                            still.submitted(now, sample_bits, native / fps);
                        }
                        refresh = compatibility || matches!(plan, Recovery::Compact | Recovery::Ltr(_));
                        picture.encoded();
                    }
                    acquire.ordinary = Some(capture.ordinary() && picture.clear(masked));
                    let frames = match sample {
                        Some(_) if skip => encoder.drain_ready().map_err(|e| {
                            runtime_failure = Some(policy::classify_runtime_error(tier, codec, &e));
                            e.to_string()
                        })?,
                        Some((tex, ts)) => encoder
                            .encode_nv12(&tex, output.submit(
                                crate::capture::dxgi::qpc_us(), ts, capture.generation(), cursor_mode,
                            )?, force)
                            .map_err(|e| {
                                runtime_failure = Some(policy::classify_runtime_error(tier, codec, &e));
                                e.to_string()
                            })?,
                        None => encoder.drain_ready().map_err(|e| {
                            runtime_failure = Some(policy::classify_runtime_error(tier, codec, &e));
                            e.to_string()
                        })?,
                    };
                    let encode_us = encode.elapsed().as_micros() as u64;
                    // Restore delivery time only for an exact match. Never
                    // let an old IDR confirm the replacement or clear stalls.
                    let frames: Vec<_> = frames.into_iter().filter_map(|mut frame| {
                        let (ts, mode) = output.restore(frame.capture_ts_us, frame.is_idr)?;
                        frame.capture_ts_us = ts;
                        Some((frame, mode))
                    }).collect();
                    if let Some((frame, _)) = frames.first() {
                        tracing::trace!(target: "video_timing", stream_id = config.stream_id,
                            capture_ts_us = frame.capture_ts_us, mono_us = monotonic_us(),
                            encode_us, "encode_return");
                    }
                    if !frames.is_empty() && !healthy_recorded && opened_at.elapsed() >= Duration::from_secs(30) {
                        policy::record_backend_healthy(active_format, tier, codec);
                        consecutive_encoder_failures = 0;
                        healthy_recorded = true;
                    }
                    if !skip && !idle && frames.is_empty() {
                        stalled_since.get_or_insert(before);
                    }
                    if !frames.is_empty() {
                        stalled_since = None;
                    }
                    if stalled_since.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
                        let err = crate::EncodeError::Backend(
                            "new desktop image produced no encoded output".into(),
                        );
                        runtime_failure = Some(policy::classify_runtime_error(tier, codec, &err));
                        return Err(err.to_string());
                    }
                    if !frames.is_empty() && !capture.still_current() {
                        media_only = capture.lost_duplication();
                        return Err("capture invalidated during encode".into());
                    }
                    acquire.encoder_restarted = key.replacement.is_some() && frames.iter().any(|(f, _)| f.is_idr);
                    if !on_event(StreamPipelineEvent::Capture {
                        acquire,
                        polled_at: before,
                        desktop_id: capture.desktop_id(),
                        idle,
                        reused: idle && (force || refine),
                        wait_us,
                        convert_us,
                        encode_us,
                        target_bps: cadence::programmed_bps(
                            encoder.config().bitrate_bps, fps, encoder.config().fps),
                        rate: encoder.rate_control(),
                    }) {
                        return Ok(());
                    }
                    // Save the request before confirm() clears pending on delayed output.
                    let requested_idr = force || key.pending || explicit;
                    for (encoded, frame_mode) in frames {
                        if !capture.generation().current() {
                            break;
                        }
                        // A replacement must independently seed the decoder.
                        if !conversion.accept_output(active_chroma, encoded.is_idr)
                            || !key.accept_output(encoded.is_idr)
                        {
                            continue;
                        }
                        if encoded.is_idr {
                            if let Some(opened) = pending_format.take() {
                                format_rate.confirm(opened);
                            } else if acquire.encoder_restarted {
                                quality.reopened();
                            }
                            key.confirm();
                            if !started {
                                started = true;
                                reported = false;
                                media_outage = false;
                                if !on_event(StreamPipelineEvent::Started {
                                    stream_id: config.stream_id,
                                    codec: encoder.codec(),
                                    tier: encoder.tier(),
                                    width,
                                    height,
                                    fps: cadence.fps(),
                                    cursor_mode: frame_mode,
                                }) {
                                    return Ok(());
                                }
                            }
                        }
                        if started {
                            let event = match &config.recovery {
                                Some(ctrl) => budget.stream_event(now, encoded, ctrl, &mut quality),
                                None => StreamPipelineEvent::Frame(encoded),
                            };
                            if let StreamPipelineEvent::Frame(frame) = &event {
                                resolution.output(frame, fps, requested_idr);
                                still.output(frame.capture_ts_us);
                            }
                            local_cut |= matches!(event, StreamPipelineEvent::OversizeDelta { .. });
                            // Started and Capture callbacks can yield to a
                            // concurrent invalidation, as can any earlier
                            // output in the same hardware codec batch.
                            if !capture.generation().current() {
                                break;
                            }
                            let event = match event {
                                StreamPipelineEvent::Frame(frame) =>
                                    StreamPipelineEvent::CursorFrame(frame, capture.generation().clone(), Some(frame_mode)),
                                other => other,
                            };
                            if !on_event(event) {
                                return Ok(());
                            }
                        }
                    }
                }
                Ok(())
            })();
            // Fence inputs before potentially slow GPU/codec teardown.
            capture.generation().retire();
            if let Err(reason) = &run {
                let same = media_only && capture.can_restart_media();
                if !reported || (media_outage && !same) {
                    media_outage = same;
                    // A parallel capture can fail during encoding. The outer
                    // error alone then no longer identifies a lost duplication.
                    tracing::warn!(%reason, tier = tier.name(), codec = codec.label(),
                        pipeline_run_ms = created.elapsed().as_millis() as u64,
                        duplication_lost = duplication_lost || capture.lost_duplication(),
                        encoder_failure = runtime_failure.is_some(), input_preserved = same,
                        "desktop invalidated");
                    let stream_id = config.stream_id;
                    let reason = runtime_failure.as_ref().map_or_else(
                        || reason.clone(), |failure| failure.reason.diagnostic_id().to_string(),
                    );
                    if !on_event(if same {
                        StreamPipelineEvent::MediaRestart { stream_id, reason }
                    } else {
                        StreamPipelineEvent::SecureDesktopProtected { stream_id, reason }
                    }) {
                        return Ok(());
                    }
                    reported = true;
                }
            }
            run
        })();
        let Err(reason) = attempt else { break };
        if let Some(failed) = runtime_failure.take() {
            policy::record_runtime_failure(active_format, &failed);
            last_runtime_failure = Some(failed);
            encoder_failed = true;
            consecutive_encoder_failures = consecutive_encoder_failures.saturating_add(1);
        }
        if !reported {
            tracing::warn!(%reason, "capture unavailable; rebuilding desktop and encoder");
            if !on_event(StreamPipelineEvent::SecureDesktopProtected {
                stream_id: config.stream_id,
                reason,
            }) {
                break;
            }
            reported = true;
        }
        force_idr.store(true, Ordering::Release);
        let delay = if encoder_failed {
            policy::pipeline_retry_delay(consecutive_encoder_failures)
        } else {
            Duration::from_millis(180)
        };
        std::thread::sleep(delay);
    }
    let _ = on_event(StreamPipelineEvent::Stopped {
        stream_id: config.stream_id,
    });

    if com_initialized {
        unsafe { CoUninitialize() };
    }
}

/// Strictly monotonic timestamp wrapper over the capture backend's QPC time base
/// so moving captured frames and static-screen IDR keyframes share one clock origin
/// and never jump backward.
#[cfg(any(windows, test))]
#[derive(Debug, Default)]
struct MonotonicCaptureClock {
    last_ts_us: u64,
}

#[cfg(any(windows, test))]
impl MonotonicCaptureClock {
    fn next(&mut self, sample_us: u64) -> u64 {
        let ts = if self.last_ts_us == 0 {
            sample_us
        } else {
            sample_us.max(self.last_ts_us.saturating_add(1))
        };
        self.last_ts_us = ts;
        ts
    }
}

/// WGC can time out after a session change, and an encoder can drain an
/// earlier surface on the next submission. Associate cursor changes with
/// fresh capture timestamps, never the time at which output becomes ready.
#[cfg(any(windows, test))]
struct WindowCursor {
    pending: std::collections::VecDeque<(u64, StreamCursorMode)>,
    surface: StreamCursorMode,
    // The capture clock is strictly increasing across pool switches, even
    // when the cursor mode switches back before old outputs are drained.
    fresh_since: Option<u64>,
    deferred_start: Option<StreamPipelineEvent>,
}

#[cfg(any(windows, test))]
impl WindowCursor {
    fn new(mode: StreamCursorMode) -> Self {
        Self {
            pending: Default::default(),
            surface: mode,
            fresh_since: None,
            deferred_start: None,
        }
    }

    fn refresh(&mut self) {
        // Keep the old timestamps and cursor tags for delayed output.
        self.fresh_since = None;
    }

    fn captured(&mut self, ts: u64, mode: StreamCursorMode) {
        self.surface = mode;
        self.fresh_since.get_or_insert(ts);
        self.submit_surface(ts);
    }

    // An idle IDR re-encodes the last converted surface, even if WGC has
    // already accepted another mode and has not supplied its first frame.
    fn submit_surface(&mut self, ts: u64) {
        if ts == 0 {
            return;
        }
        if self.pending.len() == 256 {
            self.pending.pop_front();
        }
        self.pending.push_back((ts, self.surface));
    }

    fn output(&mut self, ts: u64) -> Option<StreamCursorMode> {
        // MFT returns zero for missing or negative times. Never infer a
        // cursor from the initial mode, a neighbouring sample or a replay.
        let index = self.pending.iter().position(|&(stamp, _)| stamp == ts)?;
        self.pending.remove(index).map(|(_, mode)| mode)
    }

    fn publish(
        &mut self,
        frames: Vec<EncodedVideoFrame>,
        generation: &CaptureGeneration,
        recovery: &mut WindowRecovery,
        on_event: &mut impl FnMut(StreamPipelineEvent) -> bool,
    ) -> bool {
        for encoded in frames {
            if !generation.current() {
                break;
            }
            let ts = encoded.capture_ts_us;
            let mode = self.output(ts);
            // Both encode and idle drain can return only an earlier surface.
            // Require an exact, unconsumed submission from the current pool.
            let fresh = mode.is_some() && self.fresh_since.is_some_and(|first| ts >= first);
            if self.deferred_start.is_some() && !(fresh && encoded.is_idr) {
                // The Gate cannot start a new generation with a delta, even
                // when the preceding unidentifiable key was a valid picture.
                continue;
            }
            if let Some(start) = self.deferred_start.take() {
                if !on_event(start) {
                    return false;
                }
                if !generation.current() {
                    break;
                }
            }
            if !on_event(StreamPipelineEvent::CursorFrame(encoded, generation.clone(), mode)) {
                return false;
            }
            if fresh && generation.current() {
                recovery.note_usable_frame();
            }
        }
        true
    }
}

#[cfg(test)]
#[test]
fn window_cursor_waits_for_a_fresh_surface_and_its_encoded_output() {
    use StreamCursorMode::{LocalSynced, RemoteOnly};
    let mut cursor = WindowCursor::new(LocalSynced);
    cursor.captured(10, LocalSynced);
    cursor.submit_surface(20);
    cursor.captured(30, RemoteOnly);
    assert_eq!(cursor.output(10), Some(LocalSynced));
    assert_eq!(cursor.output(20), Some(LocalSynced));
    cursor.captured(40, LocalSynced);
    assert_eq!(cursor.output(30), Some(RemoteOnly));
    assert_eq!(cursor.output(40), Some(LocalSynced));
    cursor.captured(50, RemoteOnly);
    cursor.submit_surface(60);
    assert_eq!(cursor.output(60), Some(RemoteOnly));
    assert_eq!(cursor.output(50), Some(RemoteOnly));
}

#[cfg(test)]
#[test]
fn static_window_idrs_keep_the_previous_mode_until_the_replacement_pool_delivers() {
    use StreamCursorMode::{LocalSynced, RemoteOnly};
    for (old, new) in [(LocalSynced, RemoteOnly), (RemoteOnly, LocalSynced)] {
        let mut cursor = WindowCursor::new(old);
        cursor.captured(1, old);
        // An IDR requested during the switch still uses the cached NV12 image.
        cursor.submit_surface(2);
        cursor.captured(3, new);
        cursor.submit_surface(4);
        assert_eq!(cursor.output(3), Some(new));
        assert_eq!(cursor.output(2), Some(old));
        assert_eq!(cursor.output(1), Some(old));
        assert_eq!(cursor.output(4), Some(new));
    }
}

#[cfg(test)]
#[test]
fn missing_unknown_or_replayed_window_cursor_timestamps_never_confirm_a_pointer() {
    use StreamCursorMode::{LocalSynced, RemoteOnly};
    for (first, next) in [(RemoteOnly, LocalSynced), (LocalSynced, RemoteOnly)] {
        let mut cursor = WindowCursor::new(first);
        cursor.captured(100, first);
        cursor.captured(200, next);
        cursor.captured(201, next);
        assert_eq!(cursor.output(0), None);
        assert_eq!(cursor.output(199), None);
        assert_eq!(cursor.output(200), Some(next));
        assert_eq!(cursor.output(0), None);
        assert_eq!(cursor.output(200), None);
        assert_eq!(cursor.output(201), Some(next));
        for stamp in 300..556 {
            cursor.submit_surface(stamp);
        }
        assert_eq!(cursor.output(100), None);
        assert_eq!(cursor.output(555), Some(next));
    }
}

/// Idle-tick helper for single-window pipelines: drains delayed encoder outputs
/// on static screens and services an explicit `force_idr` request from the last
/// converted surface when available.
#[cfg(any(windows, test))]
fn drain_window_idle_step<C: ?Sized, S, F, E>(
    ctx: &mut C,
    force_idr: &AtomicBool,
    last_surface: Option<&S>,
    encode_idr: impl FnOnce(&mut C, &S) -> Result<Vec<F>, E>,
    drain_ready: impl FnOnce(&mut C) -> Result<Vec<F>, E>,
) -> Result<Vec<F>, E> {
    if force_idr.load(Ordering::Acquire) {
        if let Some(surface) = last_surface {
            force_idr.store(false, Ordering::Release);
            return encode_idr(ctx, surface);
        }
    }
    drain_ready(ctx)
}

#[cfg(any(windows, test))]
const WINDOW_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(180);
#[cfg(any(windows, test))]
const WINDOW_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(2);

/// Sleeps up to `delay`, waking promptly when `stop` is set.
/// Returns `true` if the full delay elapsed, `false` if cancelled by `stop`.
#[cfg(any(windows, test))]
fn sleep_cancellable(delay: std::time::Duration, stop: &AtomicBool) -> bool {
    const SLICE: std::time::Duration = std::time::Duration::from_millis(10);
    let deadline = std::time::Instant::now() + delay;
    while !stop.load(Ordering::Acquire) {
        let now = std::time::Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(SLICE));
    }
    false
}

/// Tracks single-window capture recovery across reopens until a fresh usable
/// encoded frame is produced: applies capped exponential backoff, suppresses
/// duplicate `WindowUnavailable` notices, and keeps the first-frame timeout
/// armed on every fault-driven or refresh-pending reopen until valid output.
#[cfg(any(windows, test))]
#[derive(Default)]
struct WindowRecovery {
    consecutive_failures: u32,
    last_unavailable_reason: Option<String>,
    needs_first_frame_deadline: bool,
}

#[cfg(any(windows, test))]
impl WindowRecovery {
    fn note_refresh_pending(&mut self) {
        self.needs_first_frame_deadline = true;
    }

    fn record_failure(&mut self, reason: &str) -> (Option<String>, std::time::Duration) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.needs_first_frame_deadline = true;
        let shift = self.consecutive_failures.saturating_sub(1).min(4);
        let delay = WINDOW_RETRY_BASE
            .saturating_mul(1u32 << shift)
            .min(WINDOW_RETRY_MAX);
        let notify = if self.last_unavailable_reason.as_deref() != Some(reason) {
            self.last_unavailable_reason = Some(reason.to_owned());
            Some(reason.to_owned())
        } else {
            None
        };
        (notify, delay)
    }

    fn on_failure<F>(
        &mut self,
        stream_id: u16,
        reason: &str,
        stop: &AtomicBool,
        sleep: impl FnOnce(std::time::Duration, &AtomicBool) -> bool,
        on_event: &mut F,
    ) -> bool
    where
        F: FnMut(StreamPipelineEvent) -> bool,
    {
        let (notify, delay) = self.record_failure(reason);
        if let Some(reason) = notify {
            if !on_event(StreamPipelineEvent::WindowUnavailable { stream_id, reason }) {
                return false;
            }
        }
        sleep(delay, stop)
    }

    fn note_usable_frame(&mut self) {
        self.consecutive_failures = 0;
        self.last_unavailable_reason = None;
        self.needs_first_frame_deadline = false;
    }

    fn arm_first_frame_on_open(&self) -> bool {
        self.needs_first_frame_deadline
    }
}

#[cfg(any(windows, test))]
struct WindowPipelineFrame<T> {
    texture: T,
    width: u32,
    height: u32,
    capture_ts_us: u64,
    force_idr: bool,
}

#[cfg(any(windows, test))]
trait WindowBackendOps {
    type Texture;

    fn dimensions(&self) -> (u32, u32);
    fn arm_first_frame_deadline(&mut self);
    fn set_cursor_mode(&mut self, mode: StreamCursorMode) -> Option<StreamCursorMode>;
    fn acquire_frame(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<WindowPipelineFrame<Self::Texture>>, crate::capture::CaptureError>;
    fn composite_rect(&self) -> deskpane_protocol::RemoteWindowRect;
    fn now_capture_ts_us(&self) -> u64;
}

#[cfg(any(windows, test))]
trait WindowEncodeOps<T> {
    type Surface;

    fn codec(&self) -> VideoCodec;
    fn tier(&self) -> EncoderTier;
    fn last_surface(&self) -> Option<Self::Surface>;
    fn convert(&mut self, texture: &T) -> Result<Self::Surface, String>;
    fn encode(
        &mut self,
        surface: &Self::Surface,
        capture_ts_us: u64,
        force_idr: bool,
    ) -> Result<Vec<EncodedVideoFrame>, String>;
    fn drain_ready(&mut self) -> Result<Vec<EncodedVideoFrame>, String>;
}

#[cfg(any(windows, test))]
trait WindowPipelineOps {
    type Backend: WindowBackendOps;
    type Encode: WindowEncodeOps<<Self::Backend as WindowBackendOps>::Texture>;

    fn open_backend(
        &mut self,
        mode: StreamCursorMode,
    ) -> Result<Self::Backend, crate::capture::CaptureError>;
    fn open_encode(
        &mut self,
        backend: &Self::Backend,
        width: u32,
        height: u32,
    ) -> Result<(Self::Encode, deskpane_protocol::VideoEncoderDiagnostics), String>;
    fn log_error(&mut self, stage: &str, err: &dyn std::fmt::Display);
    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
    fn sleep_retry(&mut self, delay: std::time::Duration, stop: &AtomicBool) -> bool {
        sleep_cancellable(delay, stop)
    }
    fn sleep_pacing(&mut self, delay: std::time::Duration) {
        std::thread::sleep(delay);
    }
}

#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn run_window_pipeline_loop<O, F>(
    ops: &mut O,
    capture: &WindowCapture,
    stream_id: u16,
    fps: u32,
    initial_cursor_mode: StreamCursorMode,
    draw_cursor: &AtomicBool,
    stop: &AtomicBool,
    force_idr: &AtomicBool,
    on_event: &mut F,
) where
    O: WindowPipelineOps,
    F: FnMut(StreamPipelineEvent) -> bool,
{
    use crate::capture::CaptureError;
    use std::time::Duration;

    let frame_interval = Duration::from_micros(1_000_000 / u64::from(fps));
    let mut recovery = WindowRecovery::default();
    let mut requested = initial_cursor_mode;
    let mut cursor_mode = requested;

    while !stop.load(Ordering::Acquire) {
        // Bind before creating the frame pool. On retirement drop the pool,
        // converter, cached surface and codec together, including delayed output.
        let Some(generation) = capture.snapshot() else {
            ops.sleep_pacing(Duration::from_millis(16));
            continue;
        };
        let desired = requested_cursor(draw_cursor);
        if desired != requested {
            requested = desired;
            cursor_mode = requested;
        }
        let mut backend = match open_window_capture(&mut cursor_mode, |mode| ops.open_backend(mode)) {
            Ok(mut b) => {
                if recovery.arm_first_frame_on_open() {
                    b.arm_first_frame_deadline();
                }
                b
            }
            Err(CaptureError::WindowClosed(_)) => {
                let _ = on_event(StreamPipelineEvent::WindowClosed {
                    stream_id,
                    reason: "deskpane:app_window_closed".into(),
                });
                break;
            }
            Err(err) => {
                ops.log_error("backend_create", &err);
                let reason = window_unavailable_reason(&err);
                if !recovery.on_failure(
                    stream_id,
                    reason,
                    stop,
                    |delay, stop| ops.sleep_retry(delay, stop),
                    on_event,
                ) {
                    break;
                }
                continue;
            }
        };

        let (mut cur_w, mut cur_h) = backend.dimensions();
        let (mut encode_pipe, diag) = match ops.open_encode(&backend, cur_w, cur_h) {
            Ok(ok) => ok,
            Err(err) => {
                // `open_encode` already logged the precise stage and raw error.
                let _ = &err;
                if !recovery.on_failure(
                    stream_id,
                    "deskpane:app_capture_failed",
                    stop,
                    |delay, stop| ops.sleep_retry(delay, stop),
                    on_event,
                ) {
                    break;
                }
                continue;
            }
        };

        if !on_event(StreamPipelineEvent::EncoderDiagnostics {
            stream_id,
            diagnostics: diag,
        }) {
            break;
        }
        let mut start_prepared = false;
        let mut recovering = recovery.arm_first_frame_on_open();
        let mut output_deadline = None;
        let mut last_rect = None;
        let mut next_due = ops.now();
        let mut capture_clock = MonotonicCaptureClock::default();
        let mut window_cursor = WindowCursor::new(cursor_mode);
        let mut closed = false;
        while generation.current() && !stop.load(Ordering::Acquire) {
            let now = ops.now();
            if now < next_due {
                ops.sleep_pacing((next_due - now).min(Duration::from_millis(4)));
                continue;
            }
            next_due = now + frame_interval;

            // WGC's pool timeout ends on capture. Both a live cursor switch
            // and a recovery reopen still need output from the new pool.
            if !recovery.needs_first_frame_deadline {
                recovering = false;
                output_deadline = None;
            } else if output_deadline.is_some_and(|deadline| now >= deadline) {
                ops.log_error("refresh_output", &"timed out waiting for fresh WGC output");
                if !recovery.on_failure(
                    stream_id,
                    "deskpane:app_capture_failed",
                    stop,
                    |delay, stop| ops.sleep_retry(delay, stop),
                    on_event,
                ) {
                    closed = true;
                }
                break;
            }

            let desired = requested_cursor(draw_cursor);
            if desired != requested {
                requested = desired;
                let Some(effective) = backend.set_cursor_mode(desired) else {
                    // Retry the requested mode through open_window_capture,
                    // which also handles unsupported cursor suppression.
                    cursor_mode = desired;
                    if !recovery.on_failure(
                        stream_id,
                        "deskpane:app_capture_failed",
                        stop,
                        |delay, stop| ops.sleep_retry(delay, stop),
                        on_event,
                    ) {
                        closed = true;
                    }
                    break;
                };
                if effective != cursor_mode {
                    window_cursor.refresh();
                    recovery.note_refresh_pending();
                }
                cursor_mode = effective;
            }
            let frame = match backend.acquire_frame(16) {
                Ok(Some(f)) => f,
                Ok(None) => {
                    // Drain any delayed encoder output even on a static screen,
                    // and fulfill an explicit IDR request from the last converted surface
                    // using the same QPC capture time base as moving frames.
                    let last_nv12 = encode_pipe.last_surface();
                    let static_ts_us = backend.now_capture_ts_us();
                    let pending = drain_window_idle_step(
                        &mut encode_pipe,
                        force_idr,
                        last_nv12.as_ref(),
                        |enc, surface| {
                            let ts = capture_clock.next(static_ts_us);
                            window_cursor.submit_surface(ts);
                            enc.encode(surface, ts, true)
                        },
                        |enc| enc.drain_ready(),
                    );
                    match pending {
                        Ok(frames) => {
                            if !window_cursor.publish(frames, &generation, &mut recovery, on_event) {
                                closed = true;
                                break;
                            }
                        }
                        Err(err) => {
                            ops.log_error("idle_drain", &err);
                            if !recovery.on_failure(
                                stream_id,
                                "deskpane:app_capture_failed",
                                stop,
                                |delay, stop| ops.sleep_retry(delay, stop),
                                on_event,
                            ) {
                                closed = true;
                            }
                            break;
                        }
                    }
                    continue;
                }
                Err(CaptureError::WindowClosed(_)) => {
                    let _ = on_event(StreamPipelineEvent::WindowClosed {
                        stream_id,
                        reason: "deskpane:app_window_closed".into(),
                    });
                    closed = true;
                    break;
                }
                Err(err) => {
                    ops.log_error("acquire_frame", &err);
                    let reason = window_unavailable_reason(&err);
                    if !recovery.on_failure(
                        stream_id,
                        reason,
                        stop,
                        |delay, stop| ops.sleep_retry(delay, stop),
                        on_event,
                    ) {
                        closed = true;
                    }
                    break;
                }
            };

            if !generation.current() {
                break;
            }
            let rect = backend.composite_rect();
            if Some(rect) != last_rect {
                last_rect = Some(rect);
                if !on_event(StreamPipelineEvent::CompositeRect { stream_id, rect }) {
                    closed = true;
                    break;
                }
            }

            if (frame.width, frame.height) != (cur_w, cur_h) {
                cur_w = frame.width;
                cur_h = frame.height;
                match ops.open_encode(&backend, cur_w, cur_h) {
                    Ok((next_pipe, next_diag)) => {
                        encode_pipe = next_pipe;
                        force_idr.store(true, Ordering::Release);
                        let _ = on_event(StreamPipelineEvent::EncoderDiagnostics {
                            stream_id,
                            diagnostics: next_diag,
                        });
                        start_prepared = false;
                    }
                    Err(err) => {
                        // `open_encode` already logged the precise stage and raw error.
                        let _ = &err;
                        if !recovery.on_failure(
                            stream_id,
                            "deskpane:app_capture_failed",
                            stop,
                            |delay, stop| ops.sleep_retry(delay, stop),
                            on_event,
                        ) {
                            closed = true;
                        }
                        break;
                    }
                }
            }

            // Start once per pending refresh. Further submissions and encoder
            // resizes cannot extend the wait for a usable sample.
            if recovery.needs_first_frame_deadline {
                output_deadline.get_or_insert_with(|| {
                    ops.now() + crate::capture::wgc::CURSOR_REFRESH_FIRST_FRAME_TIMEOUT
                });
            }

            // Prepare the actual canvas once the first frame is known.
            // A resize can retire this run, even for identical coded dimensions.
            if !start_prepared {
                window_cursor = WindowCursor::new(cursor_mode);
                let start = StreamPipelineEvent::Started {
                    stream_id,
                    codec: encode_pipe.codec(),
                    tier: encode_pipe.tier(),
                    width: cur_w,
                    height: cur_h,
                    fps,
                    cursor_mode,
                };
                // During recovery a repeated Started retires the Gate's capture
                // generation and replaces Error with Starting. Wait for actual
                // encoder output (including an idle drain) before announcing
                // a retry. Live resizes still fence the old canvas immediately.
                if recovering {
                    window_cursor.deferred_start = Some(start);
                } else if !on_event(start) {
                    closed = true;
                    break;
                }
                if !generation.current() {
                    break;
                }
                start_prepared = true;
            }
            let nv12 = match encode_pipe.convert(&frame.texture) {
                Ok(tex) => tex,
                Err(err) => {
                    ops.log_error("nv12_convert", &err);
                    if !recovery.on_failure(
                        stream_id,
                        "deskpane:app_capture_failed",
                        stop,
                        |delay, stop| ops.sleep_retry(delay, stop),
                        on_event,
                    ) {
                        closed = true;
                    }
                    break;
                }
            };
            // If the pool changed while the retry's first key was buffered,
            // the first surface from the replacement must seed the decoder.
            let need_idr = frame.force_idr
                || force_idr.swap(false, Ordering::AcqRel)
                || (window_cursor.deferred_start.is_some() && window_cursor.fresh_since.is_none());
            let frame_ts_us = capture_clock.next(frame.capture_ts_us);
            window_cursor.captured(frame_ts_us, cursor_mode);
            match encode_pipe.encode(&nv12, frame_ts_us, need_idr) {
                Ok(frames) => {
                    if !window_cursor.publish(frames, &generation, &mut recovery, on_event) {
                        closed = true;
                        break;
                    }
                }
                Err(err) => {
                    ops.log_error("encode", &err);
                    if !recovery.on_failure(
                        stream_id,
                        "deskpane:app_capture_failed",
                        stop,
                        |delay, stop| ops.sleep_retry(delay, stop),
                        on_event,
                    ) {
                        closed = true;
                    }
                    break;
                }
            }
        }
        if closed {
            break;
        }
    }

    let _ = on_event(StreamPipelineEvent::Stopped { stream_id });
}

/// Wire reason for a single-window capture failure. Only genuinely distinct,
/// client-visible states get their own reason; every other failure keeps the
/// generic capture-failed reason, but callers must log the raw error first
/// (see `log_window_pipeline_error`) so the underlying stage and HRESULT are
/// never masked by this mapping.
#[cfg(any(windows, test))]
fn window_unavailable_reason(err: &crate::capture::CaptureError) -> &'static str {
    match err {
        crate::capture::CaptureError::WindowMinimized(_) => "deskpane:app_window_minimized",
        crate::capture::CaptureError::WindowProtected(_) => "deskpane:app_window_protected",
        _ => "deskpane:app_capture_failed",
    }
}

/// Preserve the exact capture/encode stage and raw error (including the
/// HRESULT embedded in `CaptureError`/`windows` error text) in host logs.
/// The wire reason stays a sanitized diagnostic id; no private window
/// titles or paths are included, and no fallback capture is attempted.
/// Whether a repeated (stage, error) warning should be emitted again.
/// The first occurrence and every change are logged; identical repeats
/// are suppressed within the cooldown so a failing pipeline cannot flood
/// host logs while still surfacing new failures immediately.
#[cfg(any(windows, test))]
fn should_log_window_error(
    last: &mut std::collections::HashMap<(String, String), std::time::Instant>,
    stage: &str,
    error: &str,
    now: std::time::Instant,
    cooldown: std::time::Duration,
) -> bool {
    let key = (stage.to_string(), error.to_string());
    match last.get(&key) {
        Some(seen) if now.duration_since(*seen) < cooldown => false,
        _ => {
            // Bound the history: a flood of distinct errors must not grow
            // the map without limit. Dropping stale entries on overflow
            // only costs one extra log for an old error.
            if last.len() >= 512 {
                last.retain(|_, seen| now.duration_since(*seen) < cooldown);
                if last.len() >= 512 {
                    last.clear();
                }
            }
            last.insert(key, now);
            true
        }
    }
}

#[cfg(windows)]
fn log_window_pipeline_error(stream_id: u16, hwnd: u64, pid: u32, stage: &str, err: &dyn std::fmt::Display) {
    static LAST: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<(String, String), std::time::Instant>>> =
        std::sync::OnceLock::new();
    let error = err.to_string();
    if should_log_window_error(
        &mut LAST
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
            .lock()
            .unwrap(),
        stage,
        &error,
        std::time::Instant::now(),
        std::time::Duration::from_secs(5),
    ) {
        tracing::warn!(stream_id, hwnd, pid, stage, %error, "single-window pipeline error");
    }
}

#[cfg(windows)]
impl WindowBackendOps for crate::capture::wgc::WgcCaptureBackend {
    type Texture = windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

    fn dimensions(&self) -> (u32, u32) {
        crate::capture::wgc::WgcCaptureBackend::dimensions(self)
    }

    fn arm_first_frame_deadline(&mut self) {
        crate::capture::wgc::WgcCaptureBackend::arm_first_frame_deadline(self);
    }

    fn set_cursor_mode(&mut self, mode: StreamCursorMode) -> Option<StreamCursorMode> {
        crate::capture::wgc::WgcCaptureBackend::set_cursor_mode(self, mode)
    }

    fn acquire_frame(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<WindowPipelineFrame<Self::Texture>>, crate::capture::CaptureError> {
        use crate::capture::CaptureBackend;
        CaptureBackend::acquire_frame(self, timeout_ms).map(|opt| {
            opt.map(|frame| WindowPipelineFrame {
                texture: frame.texture,
                width: frame.width,
                height: frame.height,
                capture_ts_us: frame.capture_ts_us,
                force_idr: frame.force_idr,
            })
        })
    }

    fn composite_rect(&self) -> deskpane_protocol::RemoteWindowRect {
        crate::capture::wgc::WgcCaptureBackend::composite_rect(self)
    }

    fn now_capture_ts_us(&self) -> u64 {
        crate::capture::wgc::WgcCaptureBackend::now_capture_ts_us(self)
    }
}

#[cfg(windows)]
struct WindowsWindowEncode {
    converter: crate::color::d3d11_nv12::D3d11Nv12Converter,
    encoder: Box<dyn crate::encode::HardwareVideoEncoder>,
}

#[cfg(windows)]
impl WindowEncodeOps<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D> for WindowsWindowEncode {
    type Surface = windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

    fn codec(&self) -> VideoCodec {
        self.encoder.codec()
    }

    fn tier(&self) -> EncoderTier {
        self.encoder.tier()
    }

    fn last_surface(&self) -> Option<Self::Surface> {
        self.converter.last_output_texture().cloned()
    }

    fn convert(
        &mut self,
        texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    ) -> Result<Self::Surface, String> {
        self.converter.convert(texture, None)
    }

    fn encode(
        &mut self,
        surface: &Self::Surface,
        capture_ts_us: u64,
        force_idr: bool,
    ) -> Result<Vec<EncodedVideoFrame>, String> {
        self.encoder
            .encode_nv12(surface, capture_ts_us, force_idr)
            .map_err(|err| err.to_string())
    }

    fn drain_ready(&mut self) -> Result<Vec<EncodedVideoFrame>, String> {
        self.encoder.drain_ready().map_err(|err| err.to_string())
    }
}

#[cfg(windows)]
struct WindowsWindowOps<'a> {
    config: &'a StreamPipelineConfig,
    hwnd: u64,
    pid: u32,
    include_popups: bool,
    fps: u32,
}

#[cfg(windows)]
impl WindowPipelineOps for WindowsWindowOps<'_> {
    type Backend = crate::capture::wgc::WgcCaptureBackend;
    type Encode = WindowsWindowEncode;

    fn open_backend(
        &mut self,
        mode: StreamCursorMode,
    ) -> Result<Self::Backend, crate::capture::CaptureError> {
        crate::capture::wgc::WgcCaptureBackend::new(
            self.config.stream_id,
            self.hwnd,
            self.pid,
            self.include_popups,
            mode,
        )
    }

    fn open_encode(
        &mut self,
        backend: &Self::Backend,
        width: u32,
        height: u32,
    ) -> Result<(Self::Encode, deskpane_protocol::VideoEncoderDiagnostics), String> {
        use crate::{
            color::d3d11_nv12::D3d11Nv12Converter,
            encode::{create_encoder_with_diagnostics, policy},
        };
        let initial_bps = |tier: EncoderTier| {
            self.config.recovery.as_ref().map_or(u32::MAX, |ctrl| {
                quality::initial_target(ctrl.target_bps.load(Ordering::Acquire), tier)
            })
        };
        let converter = match D3d11Nv12Converter::new(
            backend.device(),
            backend.context(),
            width,
            height,
            self.config.color_matrix,
        ) {
            Ok(conv) => conv,
            Err(err) => {
                self.log_error("nv12_converter_open", &err);
                return Err(err);
            }
        };
        let (encoder, diag) = match create_encoder_with_diagnostics(
            backend.device(),
            (width, height),
            self.fps,
            &self.config.codec_prefs,
            self.config.recovery.is_some(),
            self.config.color_matrix,
            policy::PixelFormat::Nv12,
            None,
            initial_bps,
        ) {
            Ok(ok) => ok,
            Err((err, _)) => {
                // Keep the encoder diagnostics detail out of the wire
                // reason; the raw error (with HRESULT) goes to host logs.
                self.log_error("encoder_open", &err);
                return Err(err.to_string());
            }
        };
        Ok((WindowsWindowEncode { converter, encoder }, diag.to_wire()))
    }

    fn log_error(&mut self, stage: &str, err: &dyn std::fmt::Display) {
        log_window_pipeline_error(self.config.stream_id, self.hwnd, self.pid, stage, err);
    }
}

/// Isolated single-window WGC capture -> D3D11 NV12 -> hardware/MFT encoder pipeline.
/// Never falls back to full-desktop DXGI capture on any error, minimize, or protection state.
#[cfg(windows)]
fn run_windows_window_pipeline<F>(
    config: StreamPipelineConfig,
    (hwnd, pid, include_popups): (u64, u32, bool),
    draw_cursor: &AtomicBool,
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    on_event: &mut F,
) where
    F: FnMut(StreamPipelineEvent) -> bool,
{
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    let Some(capture) = config.window_capture.as_ref() else {
        let _ = on_event(StreamPipelineEvent::Error {
            stream_id: config.stream_id,
            message: "missing window capture permit".into(),
        });
        return;
    };
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = com_hr.is_ok();
    let stream_id = config.stream_id;
    let fps = config.max_fps.clamp(15, 120);
    let mut ops = WindowsWindowOps {
        config: &config,
        hwnd,
        pid,
        include_popups,
        fps,
    };
    run_window_pipeline_loop(
        &mut ops,
        capture,
        stream_id,
        fps,
        config.cursor_mode,
        draw_cursor,
        &stop,
        &force_idr,
        on_event,
    );
    if com_initialized {
        unsafe { CoUninitialize() };
    }
}

// Use the codec's sample-time field as a unique submission ID, in real
// microseconds to preserve codec timing. Capture times need not be ordered
// or unique and are restored before any output leaves the codec boundary.
#[cfg(any(windows, test))]
#[derive(Default)]
struct OutputFence {
    last_id: u64,
    pending: std::collections::VecDeque<(u64, u64, CaptureGeneration, StreamCursorMode)>,
    missing: bool,
    needs_idr: bool,
}

#[cfg(any(windows, test))]
impl OutputFence {
    fn missing(&mut self) {
        self.pending.clear();
        self.missing = true;
        self.needs_idr = true;
    }

    fn waiting(&self) -> bool {
        self.missing
    }

    fn submit(&mut self, now_us: u64, captured: u64, generation: &CaptureGeneration, mode: StreamCursorMode) -> Result<u64, String> {
        // Keep about a half-second of delayed samples at the maximum
        // frame rate. A wedged codec must not grow the ledger indefinitely.
        if self.pending.len() >= 256 {
            return Err("unmatched video encoder submissions".into());
        }
        self.last_id = now_us.max(self.last_id + 1);
        self.pending.push_back((self.last_id, captured, generation.clone(), mode));
        self.missing = false;
        Ok(self.last_id)
    }

    fn restore(&mut self, id: u64, idr: bool) -> Option<(u64, StreamCursorMode)> {
        let index = self.pending.iter().position(|entry| entry.0 == id)?;
        let (_, captured, generation, mode) = self.pending.remove(index)?;
        if !generation.current() || (self.needs_idr && !idr) {
            return None;
        }
        if self.needs_idr {
            // An earlier submission cannot depend on this new key.
            self.pending.retain(|entry| entry.0 > id);
        }
        self.needs_idr = false;
        Some((captured, mode))
    }
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct RepairInput {
    missing_since: Option<std::time::Instant>,
    rebinds: u8,
}

#[cfg(any(windows, test))]
impl RepairInput {
    // Consume a repair only after we have a valid input. The converter may
    // still own an old output texture after DXGI reported a missing image.
    fn take(
        &mut self,
        now: std::time::Instant,
        valid: bool,
        missing: bool,
        force: &AtomicBool,
        ctrl: Option<&RecoveryControl>,
    ) -> Result<(bool, crate::encode::Recovery), String> {
        use crate::encode::Recovery;
        if !valid {
            if missing {
                self.missing_since.get_or_insert(now);
            }
            if self.rebinds < 2 && self.missing_since.is_some_and(|start| now.duration_since(start).as_millis() >= 500) {
                self.rebinds += 1;
                self.missing_since = None;
                return Err("desktop update did not supply usable pixels".into());
            }
            return Ok((false, Recovery::Normal));
        }
        *self = Self::default();
        Ok((
            force.swap(false, Ordering::AcqRel),
            ctrl.map_or(Recovery::Normal, |c| std::mem::take(&mut *c.pending.lock().unwrap())),
        ))
    }
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct KeyRecovery {
    replacement: Option<std::time::Duration>,
    first_seen: bool,
    pending: bool,
    last: Option<std::time::Duration>,
    attempts: u8,
}

#[cfg(any(windows, test))]
impl KeyRecovery {
    fn missing_surface(&mut self) {
        // This is still the same duplication. Its first-picture deadline
        // must not turn a single late gap into a stream restart.
        *self = Self {
            first_seen: self.first_seen,
            ..Self::default()
        };
    }

    fn replacing(&mut self, now: std::time::Duration) {
        self.replacement = Some(now);
    }

    fn check(&self, now: std::time::Duration) -> Result<(), &'static str> {
        if self.replacement.is_some_and(|start| now.saturating_sub(start).as_millis() >= 500) {
            return Err("replacement encoder did not produce a key frame");
        }
        Ok(())
    }

    fn accept_output(&mut self, idr: bool) -> bool {
        if idr {
            self.replacement = None;
        }
        self.replacement.is_none()
    }

    fn first_timeout(&mut self, now: std::time::Duration, received: bool) -> bool {
        self.first_seen |= received;
        !self.first_seen && now.as_secs() >= 2
    }

    fn next(
        &mut self,
        now: std::time::Duration,
        has_image: bool,
        request: bool,
    ) -> Result<bool, String> {
        self.pending |= request;
        if !has_image
            || !self.pending
            || self
                .last
                .is_some_and(|last| now.saturating_sub(last).as_millis() < 250)
        {
            return Ok(false);
        }
        if self.attempts >= 4 {
            return Err("encoder did not produce requested keyframe".into());
        }
        self.attempts += 1;
        self.last = Some(now);
        Ok(true)
    }

    fn confirm(&mut self) {
        self.pending = false;
        self.attempts = 0;
    }
}

#[cfg(any(windows, test))]
fn requested_cursor(draw_cursor: &AtomicBool) -> StreamCursorMode {
    if draw_cursor.load(Ordering::Acquire) {
        StreamCursorMode::RemoteOnly
    } else {
        StreamCursorMode::LocalSynced
    }
}

/// A fresh WGC session defaults to embedding the cursor. If suppression
/// fails, reopen once with that default and retain it across pool rebuilds.
#[cfg(any(windows, test))]
fn open_window_capture<T>(
    mode: &mut StreamCursorMode,
    mut open: impl FnMut(StreamCursorMode) -> Result<T, crate::capture::CaptureError>,
) -> Result<T, crate::capture::CaptureError> {
    match open(*mode) {
        Err(crate::capture::CaptureError::CursorSuppressionUnsupported(_))
            if *mode == StreamCursorMode::LocalSynced =>
        {
            *mode = StreamCursorMode::RemoteOnly;
            open(*mode)
        }
        result => result,
    }
}

#[cfg(test)]
#[test]
fn live_cursor_uses_the_latest_request_without_touching_encoder_control() {
    let handle = StreamPipelineHandle {
        stop: Arc::new(AtomicBool::new(false)),
        force_idr: Arc::new(AtomicBool::new(false)),
        draw_cursor: Arc::new(AtomicBool::new(true)),
        join: None,
    };
    for mode in [StreamCursorMode::LocalSynced, StreamCursorMode::RemoteOnly] {
        handle.set_cursor_mode(mode);
        assert_eq!(requested_cursor(&handle.draw_cursor), mode);
        assert!(!handle.stop.load(Ordering::Acquire));
        assert!(!handle.force_idr.load(Ordering::Acquire));
    }
}

#[cfg(test)]
#[test]
fn window_cursor_suppression_rejection_reopens_once_and_keeps_the_fallback() {
    use crate::capture::CaptureError;
    use StreamCursorMode::{LocalSynced, RemoteOnly};
    let mut mode = LocalSynced;
    let mut attempts = Vec::new();
    for _ in 0..2 {
        open_window_capture(&mut mode, |requested| {
            attempts.push(requested);
            match requested {
                LocalSynced => Err(CaptureError::CursorSuppressionUnsupported("rejected".into())),
                RemoteOnly => Ok(()),
            }
        }).unwrap();
        assert_eq!(mode, RemoteOnly);
    }
    assert_eq!(attempts, [LocalSynced, RemoteOnly, RemoteOnly]);
    let mut mode = LocalSynced;
    assert!(open_window_capture::<()>(&mut mode, |_| {
        Err(CaptureError::WindowClosed("closed".into()))
    }).is_err());
    assert_eq!(mode, LocalSynced);
}

#[cfg(test)]
#[test]
fn repeated_window_read_failures_back_off_deduplicate_cancel_and_reset_on_recovery() {
    use crate::capture::{wgc::try_get_next_frame_is_empty, CaptureError};
    use std::time::{Duration, Instant};

    const RO_E_CLOSED: i32 = 0x8000_0013_u32 as i32;
    assert!(!try_get_next_frame_is_empty(RO_E_CLOSED));

    let mut recovery = WindowRecovery::default();
    let mut notices = Vec::new();
    let mut delays = Vec::new();
    let mut mode = StreamCursorMode::LocalSynced;

    // Repeated successful reopens whose first frame read fails with RO_E_CLOSED:
    // failure count survives successful opens, backoff grows to the 2s cap, and
    // duplicate WindowUnavailable notifications are suppressed until recovery.
    for _ in 0..6 {
        open_window_capture(&mut mode, |_| Ok(())).unwrap();
        let err = CaptureError::Backend(format!("WGC TryGetNextFrame: {RO_E_CLOSED:#x}"));
        let reason = window_unavailable_reason(&err);
        let (notify, delay) = recovery.record_failure(reason);
        if let Some(msg) = notify {
            notices.push(msg);
        }
        delays.push(delay);
    }
    assert_eq!(notices, ["deskpane:app_capture_failed"]);
    assert_eq!(
        delays,
        [
            Duration::from_millis(180),
            Duration::from_millis(360),
            Duration::from_millis(720),
            Duration::from_millis(1440),
            WINDOW_RETRY_MAX,
            WINDOW_RETRY_MAX,
        ]
    );

    // Backoff sleep must cancel promptly when stop is requested.
    let stop = Arc::new(AtomicBool::new(false));
    let cancel = stop.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(25));
        cancel.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let mut events = Vec::new();
    let keep_going = recovery.on_failure(
        7,
        "deskpane:app_capture_failed",
        &stop,
        sleep_cancellable,
        &mut |ev| {
            events.push(ev);
            true
        },
    );
    stopper.join().unwrap();
    assert!(!keep_going);
    assert!(events.is_empty(), "duplicate notice must stay suppressed");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "backoff sleep must cancel promptly on stop"
    );

    // Only a usable frame resets backoff and notification deduplication.
    recovery.note_usable_frame();
    assert!(!recovery.arm_first_frame_on_open());
    let (notify, delay) = recovery.record_failure("deskpane:app_capture_failed");
    assert_eq!(notify.as_deref(), Some("deskpane:app_capture_failed"));
    assert_eq!(delay, WINDOW_RETRY_BASE);

    // A WindowClosed error terminates recovery immediately without WindowUnavailable.
    let closed = open_window_capture::<()>(&mut mode, |_| {
        Err(CaptureError::WindowClosed("closed".into()))
    });
    assert!(matches!(closed, Err(CaptureError::WindowClosed(_))));
}

#[cfg(test)]
#[test]
fn cursor_refresh_timeout_rearms_first_frame_deadline_across_empty_reopens_until_valid_frame() {
    use crate::capture::wgc::{
        try_get_next_frame_is_empty, CursorRefreshWatch, CURSOR_REFRESH_FIRST_FRAME_TIMEOUT,
    };
    use std::time::{Duration, Instant};
    use StreamCursorMode::{LocalSynced, RemoteOnly};

    assert!(try_get_next_frame_is_empty(0)); // S_OK / Error::empty()

    let mut recovery = WindowRecovery::default();
    let mut watch = CursorRefreshWatch::default();
    let mut cursor = WindowCursor::new(LocalSynced);
    let mut mode = LocalSynced;
    let t0 = Instant::now();

    // Initial healthy frame in LocalSynced.
    cursor.captured(1, mode);
    recovery.note_usable_frame();
    assert!(!watch.is_armed() && !recovery.arm_first_frame_on_open());

    // Switch cursor mode to RemoteOnly: pool swaps, deadline arms, and any
    // idle IDR before the first replacement frame keeps the previous tag.
    mode = RemoteOnly;
    watch.arm(t0);
    recovery.note_refresh_pending();
    assert_eq!(mode, RemoteOnly);
    let force_idr = Arc::new(AtomicBool::new(true));
    let idr_ts = drain_window_idle_step(
        &mut cursor,
        &force_idr,
        Some(&()),
        |cur, _| {
            cur.submit_surface(2);
            Ok::<_, ()>(vec![2u64])
        },
        |_| Ok(Vec::new()),
    )
    .unwrap();
    assert_eq!(idr_ts, [2]);
    assert_eq!(cursor.output(2), Some(LocalSynced));
    assert!(!force_idr.load(Ordering::Acquire));

    // Rapid reversal before the first frame resets the deadline for the latest mode.
    let t_rev = t0 + Duration::from_secs(1);
    mode = LocalSynced;
    watch.arm(t_rev);
    recovery.note_refresh_pending();
    assert_eq!(mode, LocalSynced);
    assert!(!watch.timed_out(t0 + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT));
    mode = RemoteOnly;
    let t_sw = t_rev + Duration::from_millis(500);
    watch.arm(t_sw);
    recovery.note_refresh_pending();

    // Empty pool #1 times out at its deadline -> arms recovery first-frame tracking.
    let t_to1 = t_sw + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT;
    assert!(watch.timed_out(t_to1));
    let (notify1, delay1) = recovery.record_failure("deskpane:app_capture_failed");
    assert_eq!(notify1.as_deref(), Some("deskpane:app_capture_failed"));
    assert_eq!(delay1, WINDOW_RETRY_BASE);
    assert!(recovery.arm_first_frame_on_open());

    // Reopen #1 with UNCHANGED mode (RemoteOnly): must receive a fresh deadline
    // even though set_cursor_mode is not called again.
    open_window_capture(&mut mode, |_| Ok(())).unwrap();
    assert_eq!(mode, RemoteOnly);
    let mut watch = CursorRefreshWatch::default();
    let t_open1 = t_to1 + delay1;
    if recovery.arm_first_frame_on_open() {
        watch.arm(t_open1);
    }
    assert!(watch.is_armed());
    assert!(!watch.timed_out(t_open1 + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT - Duration::from_millis(1)));

    // Empty pool #2 also stays empty past its fresh deadline -> times out again
    // instead of hanging blank forever, suppresses duplicate notice, backs off.
    let t_to2 = t_open1 + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT;
    assert!(watch.timed_out(t_to2));
    let (notify2, delay2) = recovery.record_failure("deskpane:app_capture_failed");
    assert_eq!(notify2, None);
    assert_eq!(delay2, WINDOW_RETRY_BASE * 2);
    assert!(recovery.arm_first_frame_on_open());

    // Reopen #2 receives a fresh deadline and finally produces a valid RemoteOnly frame.
    open_window_capture(&mut mode, |_| Ok(())).unwrap();
    let mut watch = CursorRefreshWatch::default();
    let t_open2 = t_to2 + delay2;
    if recovery.arm_first_frame_on_open() {
        watch.arm(t_open2);
    }
    assert!(watch.is_armed());
    watch.clear();
    cursor.captured(3, mode);
    assert_eq!(cursor.output(3), Some(RemoteOnly));
    recovery.note_usable_frame();
    assert!(!watch.is_armed() && !recovery.arm_first_frame_on_open());

    // Subsequent long static idle never triggers a false timeout or rebuild.
    assert!(!watch.timed_out(t_open2 + Duration::from_secs(300)));
}

#[cfg(test)]
mod window_pipeline_loop_tests {
    use super::*;
    use crate::capture::{wgc::CursorRefreshWatch, CaptureError};
    use deskpane_protocol::{RemoteWindowRect, VideoEncoderDiagnostics};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FirstFrameFault {
        Convert,
        ResizeOpenEncode,
        Encode,
    }

    struct SimClock {
        now: Instant,
    }

    impl SimClock {
        fn new() -> Rc<RefCell<Self>> {
            Rc::new(RefCell::new(Self {
                now: Instant::now(),
            }))
        }

        fn now(&self) -> Instant {
            self.now
        }

        fn advance(&mut self, dt: Duration) {
            self.now += dt;
        }
    }

    enum FakeAcquire {
        Empty,
        Frame { width: u32, height: u32, id: u32 },
        Err(CaptureError),
    }

    struct FakeBackend {
        clock: Rc<RefCell<SimClock>>,
        mode: StreamCursorMode,
        watch: CursorRefreshWatch,
        armed_on_open: Rc<RefCell<Vec<bool>>>,
        open_idx: usize,
        acquires: VecDeque<FakeAcquire>,
        ts_us: u64,
        empty_ticks: u32,
        static_idle_stop: Option<(u32, Arc<AtomicBool>)>,
    }

    impl WindowBackendOps for FakeBackend {
        type Texture = u32;

        fn dimensions(&self) -> (u32, u32) {
            (640, 480)
        }

        fn arm_first_frame_deadline(&mut self) {
            self.watch.arm(self.clock.borrow().now());
            self.armed_on_open.borrow_mut()[self.open_idx] = true;
        }

        fn set_cursor_mode(&mut self, mode: StreamCursorMode) -> Option<StreamCursorMode> {
            if mode == self.mode {
                return Some(mode);
            }
            self.mode = mode;
            self.watch.arm(self.clock.borrow().now());
            Some(mode)
        }

        fn acquire_frame(
            &mut self,
            timeout_ms: u32,
        ) -> Result<Option<WindowPipelineFrame<Self::Texture>>, CaptureError> {
            let next = self.acquires.pop_front().unwrap_or(FakeAcquire::Empty);
            match next {
                FakeAcquire::Frame { width, height, id } => {
                    // Matches WgcCaptureBackend::acquire_frame clearing cursor_refresh
                    // right before returning Ok(Some(CapturedGpuFrame)).
                    self.watch.clear();
                    self.ts_us += 16_667;
                    Ok(Some(WindowPipelineFrame {
                        texture: id,
                        width,
                        height,
                        capture_ts_us: self.ts_us,
                        force_idr: false,
                    }))
                }
                FakeAcquire::Empty => {
                    self.clock
                        .borrow_mut()
                        .advance(Duration::from_millis(u64::from(timeout_ms)));
                    if self.watch.timed_out(self.clock.borrow().now()) {
                        return Err(CaptureError::Backend(
                            "WGC cursor mode refresh timed out waiting for first frame".into(),
                        ));
                    }
                    self.empty_ticks += 1;
                    if let Some((limit, stop)) = &self.static_idle_stop {
                        if self.empty_ticks >= *limit {
                            stop.store(true, Ordering::Release);
                        }
                    }
                    Ok(None)
                }
                FakeAcquire::Err(err) => Err(err),
            }
        }

        fn composite_rect(&self) -> RemoteWindowRect {
            RemoteWindowRect {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
            }
        }

        fn now_capture_ts_us(&self) -> u64 {
            self.ts_us + 1000
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum DelayedIdr {
        Encode,
        Drain,
        EncodeThenFresh,
        Empty,
    }

    // MFT can return a valid keyframe with no usable sample time.
    const MISSING_KEY_PTS: u32 = u32::MAX;

    struct FakeEncode {
        width: u32,
        height: u32,
        last_surface: Option<u32>,
        fail_convert_id: Option<u32>,
        fail_encode_id: Option<u32>,
        buffer_first_encode: bool,
        delayed_idr: Option<DelayedIdr>,
        buffered: Vec<EncodedVideoFrame>,
    }

    impl FakeEncode {
        fn make_frame(&self, ts_us: u64, is_idr: bool) -> EncodedVideoFrame {
            EncodedVideoFrame {
                recovery: crate::encode::Recovery::Normal,
                codec: VideoCodec::H264,
                is_idr,
                capture_ts_us: ts_us,
                width: self.width,
                height: self.height,
                annex_b: vec![0, 0, 0, 1, 0x65],
            }
        }
    }

    impl WindowEncodeOps<u32> for FakeEncode {
        type Surface = u32;

        fn codec(&self) -> VideoCodec {
            VideoCodec::H264
        }

        fn tier(&self) -> EncoderTier {
            EncoderTier::MediaFoundationSw
        }

        fn last_surface(&self) -> Option<Self::Surface> {
            self.last_surface
        }

        fn convert(&mut self, texture: &u32) -> Result<Self::Surface, String> {
            if self.fail_convert_id == Some(*texture) {
                self.fail_convert_id = None;
                return Err("injected nv12_convert failure".into());
            }
            self.last_surface = Some(*texture);
            Ok(*texture)
        }

        fn encode(
            &mut self,
            surface: &Self::Surface,
            capture_ts_us: u64,
            force_idr: bool,
        ) -> Result<Vec<EncodedVideoFrame>, String> {
            if self.fail_encode_id == Some(*surface) {
                self.fail_encode_id = None;
                return Err("injected encode failure".into());
            }
            let ts = if *surface == MISSING_KEY_PTS && force_idr { 0 } else { capture_ts_us };
            let frame = self.make_frame(ts, force_idr);
            if let Some(delivery) = self.delayed_idr {
                if force_idr {
                    self.buffered.push(frame);
                    return Ok(Vec::new());
                }
                if !self.buffered.is_empty() {
                    // Accept the replacement input after buffering the old idle IDR.
                    return match delivery {
                        DelayedIdr::Encode => self.drain_ready(),
                        DelayedIdr::Drain => Ok(Vec::new()),
                        DelayedIdr::EncodeThenFresh => {
                            let old = self.drain_ready()?;
                            self.buffered.push(frame);
                            Ok(old)
                        }
                        DelayedIdr::Empty => {
                            self.buffered.clear();
                            Ok(Vec::new())
                        }
                    };
                }
            }
            if self.buffer_first_encode {
                self.buffer_first_encode = false;
                self.buffered.push(frame);
                return Ok(Vec::new());
            }
            Ok(vec![frame])
        }

        fn drain_ready(&mut self) -> Result<Vec<EncodedVideoFrame>, String> {
            Ok(std::mem::take(&mut self.buffered))
        }
    }

    type FakeOpenSpec = Result<(VecDeque<FakeAcquire>, Option<(u32, Arc<AtomicBool>)>), CaptureError>;

    struct FakeOps {
        clock: Rc<RefCell<SimClock>>,
        opens: VecDeque<FakeOpenSpec>,
        open_modes: Vec<StreamCursorMode>,
        armed_on_open: Rc<RefCell<Vec<bool>>>,
        retry_delays: Vec<Duration>,
        fail_convert_id: Option<u32>,
        fail_resize_open_encode_on_open: Option<usize>,
        fail_encode_id: Option<u32>,
        buffer_first_encode_on_open: Option<usize>,
        delayed_idr: Option<DelayedIdr>,
        next_open_idx: usize,
        encode_call_in_open: usize,
    }

    impl FakeOps {
        fn fake_diag() -> VideoEncoderDiagnostics {
            VideoEncoderDiagnostics {
                backend: Some("fake".into()),
                preference: "auto".into(),
                pixel_format: "nv12".into(),
                fallback_used: false,
                recovery_retry_used: false,
                last_failure: None,
                attempts: Vec::new(),
            }
        }
    }

    impl WindowPipelineOps for FakeOps {
        type Backend = FakeBackend;
        type Encode = FakeEncode;

        fn open_backend(&mut self, mode: StreamCursorMode) -> Result<Self::Backend, CaptureError> {
            let open_idx = self.next_open_idx;
            self.next_open_idx += 1;
            self.encode_call_in_open = 0;
            self.open_modes.push(mode);
            self.armed_on_open.borrow_mut().push(false);
            let (acquires, static_idle_stop) = self
                .opens
                .pop_front()
                .expect("unexpected extra open_backend")?;
            Ok(FakeBackend {
                clock: self.clock.clone(),
                mode,
                watch: CursorRefreshWatch::default(),
                armed_on_open: self.armed_on_open.clone(),
                open_idx,
                acquires,
                ts_us: (open_idx as u64 + 1) * 1_000_000,
                empty_ticks: 0,
                static_idle_stop,
            })
        }

        fn open_encode(
            &mut self,
            backend: &Self::Backend,
            width: u32,
            height: u32,
        ) -> Result<(Self::Encode, VideoEncoderDiagnostics), String> {
            let call = self.encode_call_in_open;
            self.encode_call_in_open += 1;
            if call > 0 && self.fail_resize_open_encode_on_open == Some(backend.open_idx) {
                return Err("injected resize open_encode failure".into());
            }
            Ok((
                FakeEncode {
                    width,
                    height,
                    last_surface: None,
                    fail_convert_id: self.fail_convert_id,
                    fail_encode_id: self.fail_encode_id,
                    delayed_idr: self.delayed_idr.filter(|_| backend.open_idx == 0),
                    buffer_first_encode: self.buffer_first_encode_on_open == Some(backend.open_idx),
                    buffered: Vec::new(),
                },
                Self::fake_diag(),
            ))
        }

        fn log_error(&mut self, _stage: &str, _err: &dyn std::fmt::Display) {}

        fn now(&self) -> Instant {
            self.clock.borrow().now()
        }

        fn sleep_retry(&mut self, delay: Duration, stop: &AtomicBool) -> bool {
            self.retry_delays.push(delay);
            self.clock.borrow_mut().advance(delay);
            !stop.load(Ordering::Acquire)
        }

        fn sleep_pacing(&mut self, delay: Duration) {
            self.clock.borrow_mut().advance(delay);
        }
    }

    #[test]
    fn window_pipeline_loop_rearms_deadline_after_first_frame_convert_resize_and_encode_failures() {
        use StreamCursorMode::{LocalSynced, RemoteOnly};

        for fault in [
            FirstFrameFault::Convert,
            FirstFrameFault::ResizeOpenEncode,
            FirstFrameFault::Encode,
        ] {
            let clock = SimClock::new();
            let capture = WindowCapture::default();
            let draw_cursor = Arc::new(AtomicBool::new(false)); // LocalSynced
            let stop = Arc::new(AtomicBool::new(false));
            let force_idr = Arc::new(AtomicBool::new(false));

            // Open #0 (no prior failures):
            //   1. Healthy LocalSynced frame (640x480, id=1).
            //   2. Switch cursor mode to RemoteOnly + request IDR on empty pool ->
            //      old-texture IDR must keep LocalSynced tag and NOT count as recovery.
            //   3. First post-switch GPU frame (id=2) arrives (clearing backend CursorRefreshWatch!)
            //      and then fails in convert / resize open_encode / encode.
            // Open #1 (same mode RemoteOnly): completely empty pool -> must arm deadline & time out!
            // Open #2 (same mode RemoteOnly): second empty pool -> must arm deadline & time out!
            // Open #3 (same mode RemoteOnly): delivers valid RemoteOnly frame (id=3), then sits
            //   static for 4000 empty ticks (~64s virtual time) with zero false timeouts/reopens.
            let post_switch_dims = if fault == FirstFrameFault::ResizeOpenEncode {
                (800, 600)
            } else {
                (640, 480)
            };
            let open0 = VecDeque::from([
                FakeAcquire::Frame {
                    width: 640,
                    height: 480,
                    id: 1,
                },
                FakeAcquire::Empty, // idle IDR on old surface while replacement pool is empty
                FakeAcquire::Frame {
                    width: post_switch_dims.0,
                    height: post_switch_dims.1,
                    id: 2,
                },
            ]);
            let open3 = VecDeque::from([FakeAcquire::Frame {
                width: 640,
                height: 480,
                id: 3,
            }]);

            let mut ops = FakeOps {
                clock,
                opens: VecDeque::from([
                    Ok((open0, None)),
                    Ok((VecDeque::new(), Some((4_000, stop.clone())))),
                    Ok((VecDeque::new(), Some((4_000, stop.clone())))),
                    Ok((open3, Some((4_000, stop.clone())))),
                ]),
                open_modes: Vec::new(),
                armed_on_open: Rc::new(RefCell::new(Vec::new())),
                retry_delays: Vec::new(),
                fail_convert_id: (fault == FirstFrameFault::Convert).then_some(2),
                fail_resize_open_encode_on_open: (fault == FirstFrameFault::ResizeOpenEncode)
                    .then_some(0),
                fail_encode_id: (fault == FirstFrameFault::Encode).then_some(2),
                delayed_idr: None,
                buffer_first_encode_on_open: None,
                next_open_idx: 0,
                encode_call_in_open: 0,
            };

            let mut cursor_frames: Vec<(bool, Option<StreamCursorMode>)> = Vec::new();
            let mut unavailable_reasons: Vec<String> = Vec::new();
            let mut stopped = false;

            run_window_pipeline_loop(
                &mut ops,
                &capture,
                1,
                60,
                LocalSynced,
                &draw_cursor,
                &stop,
                &force_idr,
                &mut |event| {
                    match event {
                        StreamPipelineEvent::CursorFrame(frame, _, mode) => {
                            cursor_frames.push((frame.is_idr, mode));
                            if cursor_frames.len() == 1 {
                                // Switch cursor mode and request an idle IDR before the first
                                // replacement frame arrives.
                                draw_cursor.store(true, Ordering::Release); // RemoteOnly
                                force_idr.store(true, Ordering::Release);
                            }
                        }
                        StreamPipelineEvent::WindowUnavailable { reason, .. } => {
                            unavailable_reasons.push(reason);
                        }
                        StreamPipelineEvent::Stopped { .. } => {
                            stopped = true;
                        }
                        _ => {}
                    }
                    true
                },
            );

            assert!(stopped);
            // Frame 1: initial LocalSynced.
            // Frame 2: old-texture idle IDR while awaiting replacement pool -> stays LocalSynced!
            // Frame 3: first fresh usable output after recovery -> RemoteOnly!
            assert_eq!(
                cursor_frames,
                [(false, Some(LocalSynced)), (true, Some(LocalSynced)), (true, Some(RemoteOnly))]
            );
            // Same-mode reopens #1, #2, #3 must each have armed their first-frame deadline,
            // while initial clean open #0 did not.
            assert_eq!(ops.open_modes, [LocalSynced, RemoteOnly, RemoteOnly, RemoteOnly]);
            assert_eq!(*ops.armed_on_open.borrow(), [false, true, true, true]);
            // Duplicate WindowUnavailable notices must stay suppressed across all 3 failures.
            assert_eq!(unavailable_reasons, ["deskpane:app_capture_failed"]);
            assert_eq!(
                ops.retry_delays,
                [
                    Duration::from_millis(180),
                    Duration::from_millis(360),
                    Duration::from_millis(720),
                ]
            );
            // Remaining opens queue must be empty (no false reopen during the 64s static idle).
            assert!(ops.opens.is_empty());
        }
    }

    #[test]
    fn only_current_unconsumed_samples_can_finish_a_round_trip_refresh() {
        use StreamCursorMode::{LocalSynced, RemoteOnly};

        let mut cursor = WindowCursor::new(LocalSynced);
        let mut recovery = WindowRecovery::default();
        let generation = CaptureGeneration::default();
        let frame = |capture_ts_us| EncodedVideoFrame {
            recovery: Default::default(),
            codec: VideoCodec::H264,
            is_idr: true,
            capture_ts_us,
            width: 640,
            height: 480,
            annex_b: vec![1],
        };
        cursor.captured(10, LocalSynced);
        cursor.refresh();
        cursor.captured(20, RemoteOnly);
        cursor.refresh();
        recovery.note_refresh_pending();
        cursor.submit_surface(25);
        cursor.captured(30, LocalSynced);
        for ts in [0, 10, 20, 25, 31] {
            assert!(cursor.publish(vec![frame(ts)], &generation, &mut recovery, &mut |_| true));
            assert!(recovery.arm_first_frame_on_open());
        }
        assert!(cursor.publish(vec![frame(30)], &generation, &mut recovery, &mut |_| true));
        assert!(!recovery.arm_first_frame_on_open());

        recovery.note_refresh_pending();
        assert!(cursor.publish(vec![frame(30)], &generation, &mut recovery, &mut |_| true));
        assert!(recovery.arm_first_frame_on_open());
        cursor.submit_surface(40);
        assert!(cursor.publish(vec![frame(40)], &generation, &mut recovery, &mut |_| {
            generation.retire();
            true
        }));
        assert!(recovery.arm_first_frame_on_open());
    }

    #[test]
    fn delayed_old_idr_from_encode_keeps_the_reopen_deadline() {
        check_pool_refresh(Some(DelayedIdr::Encode), true);
    }

    #[test]
    fn delayed_old_idr_from_drain_keeps_the_reopen_deadline() {
        check_pool_refresh(Some(DelayedIdr::Drain), true);
    }

    #[test]
    fn live_refresh_retries_when_only_the_old_idr_arrives() {
        check_pool_refresh(Some(DelayedIdr::Encode), false);
        check_pool_refresh(Some(DelayedIdr::Drain), false);
    }

    #[test]
    fn live_refresh_retries_when_encode_and_drain_stay_empty() {
        check_pool_refresh(Some(DelayedIdr::Empty), false);
    }

    #[test]
    fn live_refresh_stays_static_after_immediate_or_drained_fresh_output() {
        check_pool_refresh(None, false);
        check_pool_refresh(Some(DelayedIdr::EncodeThenFresh), false);
    }

    fn check_pool_refresh(delivery: Option<DelayedIdr>, resize: bool) {
        use StreamCursorMode::{LocalSynced, RemoteOnly};

        let stop = Arc::new(AtomicBool::new(false));
        let capture = WindowCapture::default();
        let draw_cursor = AtomicBool::new(false);
        let force_idr = AtomicBool::new(false);
        let frame = |id| FakeAcquire::Frame { width: 640, height: 480, id };
        let mut first = VecDeque::from([frame(1), FakeAcquire::Empty, frame(2)]);
        if delivery == Some(DelayedIdr::Drain) {
            first.push_back(FakeAcquire::Empty);
        }
        if resize {
            first.push_back(FakeAcquire::Frame { width: 800, height: 600, id: 3 });
        }
        let limit = || Some((4_000, stop.clone()));
        let mut opens = VecDeque::from([Ok((first, limit()))]);
        if resize {
            opens.push_back(Ok((VecDeque::new(), limit())));
        }
        let stalls = !matches!(delivery, None | Some(DelayedIdr::EncodeThenFresh));
        if stalls {
            opens.push_back(Ok((VecDeque::from([frame(4)]), limit())));
        }
        let mut ops = FakeOps {
            clock: SimClock::new(),
            opens,
            open_modes: Vec::new(),
            armed_on_open: Rc::new(RefCell::new(Vec::new())),
            retry_delays: Vec::new(),
            fail_convert_id: None,
            fail_resize_open_encode_on_open: None,
            fail_encode_id: None,
            delayed_idr: delivery,
            buffer_first_encode_on_open: None,
            next_open_idx: 0,
            encode_call_in_open: 0,
        };
        let mut outputs = Vec::new();
        run_window_pipeline_loop(
            &mut ops,
            &capture,
            1,
            60,
            LocalSynced,
            &draw_cursor,
            &stop,
            &force_idr,
            &mut |event| {
                match event {
                    StreamPipelineEvent::CursorFrame(frame, _, mode) => {
                        outputs.push((frame.is_idr, mode));
                        if outputs.len() == 1 {
                            draw_cursor.store(true, Ordering::Release);
                            force_idr.store(true, Ordering::Release);
                        }
                    }
                    // A live resize retires the generation without a failure callback.
                    StreamPipelineEvent::Started { width: 800, .. } => capture.reset(true),
                    _ => {}
                }
                true
            },
        );
        if resize {
            assert_eq!(*ops.armed_on_open.borrow(), [false, true, true]);
        } else if stalls {
            assert_eq!(*ops.armed_on_open.borrow(), [false, true]);
        } else {
            assert_eq!(*ops.armed_on_open.borrow(), [false]);
        }
        assert_eq!(ops.retry_delays, if stalls { vec![WINDOW_RETRY_BASE] } else { vec![] });
        let mut expected = vec![(false, Some(LocalSynced))];
        if delivery != Some(DelayedIdr::Empty) {
            expected.push((true, Some(LocalSynced)));
        }
        expected.push((stalls, Some(RemoteOnly)));
        assert_eq!(outputs, expected);
    }

    #[test]
    fn missing_recovery_key_timestamp_on_a_static_window_retries_until_a_matched_key() {
        check_missing_key_pts(1, false, false);
    }

    #[test]
    fn matched_deltas_after_missing_keys_cannot_clear_backoff_or_start_the_gate() {
        check_missing_key_pts(6, true, false);
    }

    #[test]
    fn stop_while_waiting_for_a_matched_key_does_not_reopen() {
        check_missing_key_pts(1, false, true);
    }

    fn check_missing_key_pts(attempts: usize, follow_with_delta: bool, cancel: bool) {
        let stop = Arc::new(AtomicBool::new(false));
        let frame = |id| FakeAcquire::Frame { width: 640, height: 480, id };
        let mut opens = VecDeque::from([Ok((VecDeque::from([frame(1)]), None))]);
        for _ in 0..attempts {
            let mut frames = VecDeque::from([frame(MISSING_KEY_PTS)]);
            if follow_with_delta {
                frames.push_back(frame(2));
            }
            opens.push_back(Ok((frames, Some((if cancel { 5 } else { 4_000 }, stop.clone())))));
        }
        if !cancel {
            opens.push_back(Ok((VecDeque::from([frame(3)]), Some((4_000, stop.clone())))));
        }
        let mut ops = FakeOps {
            clock: SimClock::new(),
            opens,
            open_modes: Vec::new(),
            armed_on_open: Rc::new(RefCell::new(Vec::new())),
            retry_delays: Vec::new(),
            fail_convert_id: Some(1),
            fail_resize_open_encode_on_open: None,
            fail_encode_id: None,
            delayed_idr: None,
            buffer_first_encode_on_open: None,
            next_open_idx: 0,
            encode_call_in_open: 0,
        };
        let mut events = Vec::new();
        run_window_pipeline_loop(
            &mut ops,
            &WindowCapture::default(),
            1,
            60,
            StreamCursorMode::LocalSynced,
            &AtomicBool::new(false),
            &stop,
            &AtomicBool::new(false),
            &mut |event| {
                match event {
                    StreamPipelineEvent::Started { .. } => events.push("start"),
                    StreamPipelineEvent::WindowUnavailable { .. } => events.push("error"),
                    StreamPipelineEvent::CursorFrame(frame, _, mode) => {
                        assert!(frame.is_idr && frame.capture_ts_us > 0);
                        assert_eq!(mode, Some(StreamCursorMode::LocalSynced));
                        events.push("key");
                    }
                    StreamPipelineEvent::Stopped { .. } => events.push("stop"),
                    _ => {}
                }
                true
            },
        );
        if cancel {
            assert_eq!(events, ["start", "error", "stop"]);
            assert_eq!(ops.retry_delays, [WINDOW_RETRY_BASE]);
        } else {
            assert_eq!(events, ["start", "error", "start", "key", "stop"]);
            let delays = [180, 360, 720, 1440, 2000, 2000, 2000].map(Duration::from_millis);
            assert_eq!(ops.retry_delays, delays[..=attempts]);
        }
        assert!(ops.opens.is_empty());
    }

    #[test]
    fn window_pipeline_keeps_error_until_recovery_output_after_three_failed_starts() {
        use StreamCursorMode::LocalSynced;

        for fault in [FirstFrameFault::Convert, FirstFrameFault::Encode] {
            for buffered in [false, true] {
                let stop = Arc::new(AtomicBool::new(false));
                let force_idr = AtomicBool::new(false);
                let mut ops = FakeOps {
                    clock: SimClock::new(),
                    opens: [1, 1, 1, 2]
                        .into_iter()
                        .map(|id| {
                            let frame = FakeAcquire::Frame { width: 640, height: 480, id };
                            Ok((VecDeque::from([frame]), Some((4_000, stop.clone()))))
                        })
                        .collect(),
                    open_modes: Vec::new(),
                    armed_on_open: Rc::new(RefCell::new(Vec::new())),
                    retry_delays: Vec::new(),
                    fail_convert_id: (fault == FirstFrameFault::Convert).then_some(1),
                    fail_resize_open_encode_on_open: None,
                    fail_encode_id: (fault == FirstFrameFault::Encode).then_some(1),
                    delayed_idr: None,
                    buffer_first_encode_on_open: buffered.then_some(3),
                    next_open_idx: 0,
                    encode_call_in_open: 0,
                };
                let mut events = Vec::new();
                run_window_pipeline_loop(
                    &mut ops,
                    &WindowCapture::default(),
                    1,
                    60,
                    LocalSynced,
                    &AtomicBool::new(false),
                    &stop,
                    &force_idr,
                    &mut |event| {
                        match event {
                            StreamPipelineEvent::Started { .. } => events.push("start"),
                            StreamPipelineEvent::WindowUnavailable { reason, .. } => {
                                assert_eq!(reason, "deskpane:app_capture_failed");
                                events.push("error");
                            }
                            StreamPipelineEvent::CursorFrame(frame, _, mode) => {
                                assert!(frame.is_idr);
                                assert_eq!(mode, Some(LocalSynced));
                                events.push("key");
                            }
                            _ => {}
                        }
                        true
                    },
                );

                // A second start without output makes the Host retire the run.
                assert_eq!(events, ["start", "error", "start", "key"]);
                assert_eq!(ops.next_open_idx, 4);
                assert_eq!(ops.retry_delays, [180, 360, 720].map(Duration::from_millis));
                assert_eq!(*ops.armed_on_open.borrow(), [false, true, true, true]);
            }
        }
    }

    #[test]
    fn window_pipeline_loop_backs_off_repeated_read_failures_buffered_recovery_and_window_close() {
        use StreamCursorMode::LocalSynced;

        let clock = SimClock::new();
        let capture = WindowCapture::default();
        let draw_cursor = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let force_idr = Arc::new(AtomicBool::new(false));

        let mut opens = VecDeque::new();
        // 6 repeated successful opens whose first frame read fails with RO_E_CLOSED.
        for _ in 0..6 {
            opens.push_back(Ok((
                VecDeque::from([FakeAcquire::Err(CaptureError::Backend(
                    "WGC TryGetNextFrame: 0x80000013".into(),
                ))]),
                None,
            )));
        }
        // Open #6: frame arrives, encoder buffers it (returns empty), then idle_drain emits it
        // on the next empty tick -> recovery resets ONLY after idle_drain emits output.
        // Next tick fails with RO_E_CLOSED again -> must start fresh at 180ms + new notice!
        opens.push_back(Ok((
            VecDeque::from([
                FakeAcquire::Frame {
                    width: 640,
                    height: 480,
                    id: 10,
                },
                FakeAcquire::Empty,
                FakeAcquire::Err(CaptureError::Backend(
                    "WGC TryGetNextFrame: 0x80000013".into(),
                )),
            ]),
            None,
        )));
        // Open #7: window closes immediately -> WindowClosed + Stopped with zero backoff!
        opens.push_back(Ok((
            VecDeque::from([FakeAcquire::Err(CaptureError::WindowClosed(
                "WGC item closed by Windows".into(),
            ))]),
            None,
        )));

        let mut ops = FakeOps {
            clock,
            opens,
            open_modes: Vec::new(),
            armed_on_open: Rc::new(RefCell::new(Vec::new())),
            retry_delays: Vec::new(),
            fail_convert_id: None,
            fail_resize_open_encode_on_open: None,
            fail_encode_id: None,
            delayed_idr: None,
            buffer_first_encode_on_open: Some(6),
            next_open_idx: 0,
            encode_call_in_open: 0,
        };

        let mut unavailable = Vec::new();
        let mut frames = 0usize;
        let mut window_closed = false;
        let mut stopped = false;

        run_window_pipeline_loop(
            &mut ops,
            &capture,
            2,
            60,
            LocalSynced,
            &draw_cursor,
            &stop,
            &force_idr,
            &mut |event| {
                match event {
                    StreamPipelineEvent::CursorFrame(..) => frames += 1,
                    StreamPipelineEvent::WindowUnavailable { reason, .. } => {
                        unavailable.push(reason);
                    }
                    StreamPipelineEvent::WindowClosed { .. } => window_closed = true,
                    StreamPipelineEvent::Stopped { .. } => stopped = true,
                    _ => {}
                }
                true
            },
        );

        assert_eq!(frames, 1);
        assert!(window_closed);
        assert!(stopped);
        // One deduplicated notice across the 6 consecutive failures, then one fresh notice
        // after buffered recovery succeeded; WindowClosed emits no WindowUnavailable.
        assert_eq!(
            unavailable,
            ["deskpane:app_capture_failed", "deskpane:app_capture_failed"]
        );
        // 6 escalating delays capped at 2s, then reset back to 180ms after recovery;
        // WindowClosed adds no delay.
        assert_eq!(
            ops.retry_delays,
            [
                Duration::from_millis(180),
                Duration::from_millis(360),
                Duration::from_millis(720),
                Duration::from_millis(1440),
                WINDOW_RETRY_MAX,
                WINDOW_RETRY_MAX,
                Duration::from_millis(180),
            ]
        );
        assert!(ops.opens.is_empty());
    }
}

#[cfg(test)]
#[test]
fn window_unavailable_reason_preserves_distinct_states_without_masking_backend_errors() {
    use crate::capture::CaptureError;
    // Minimized / protected keep their distinct client-visible reasons.
    assert_eq!(
        window_unavailable_reason(&CaptureError::WindowMinimized("0x1F60AD0".into())),
        "deskpane:app_window_minimized"
    );
    assert_eq!(
        window_unavailable_reason(&CaptureError::WindowProtected("WGC CreateCaptureSession: 0x8000FFFF".into())),
        "deskpane:app_window_protected"
    );
    // Backend / unavailable / secure-desktop failures collapse to the generic
    // wire reason only; the raw stage + HRESULT must be logged by callers.
    assert_eq!(
        window_unavailable_reason(&CaptureError::Backend("WGC CreateCaptureSession: 0x88980BC0".into())),
        "deskpane:app_capture_failed"
    );
    assert_eq!(
        window_unavailable_reason(&CaptureError::WindowUnavailable("empty composite rect".into())),
        "deskpane:app_capture_failed"
    );
    assert_eq!(
        window_unavailable_reason(&CaptureError::SecureDesktopProtected("lock screen".into())),
        "deskpane:app_capture_failed"
    );
}

#[cfg(test)]
#[test]
fn repeated_window_errors_are_rate_limited_but_changes_log() {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    let mut last: HashMap<(String, String), Instant> = HashMap::new();
    let t0 = Instant::now();
    let cooldown = Duration::from_secs(5);
    assert!(should_log_window_error(&mut last, "encode", "0x8000FFFF", t0, cooldown));
    assert!(!should_log_window_error(&mut last, "encode", "0x8000FFFF", t0 + Duration::from_secs(1), cooldown));
    // A different error at the same stage, and the same error at a
    // different stage, are changes and must log immediately.
    assert!(should_log_window_error(&mut last, "encode", "0x88980BC0", t0 + Duration::from_secs(1), cooldown));
    assert!(should_log_window_error(&mut last, "acquire_frame", "0x8000FFFF", t0 + Duration::from_secs(1), cooldown));
    // The original error logs again once the cooldown expires.
    assert!(should_log_window_error(&mut last, "encode", "0x8000FFFF", t0 + cooldown, cooldown));
}

#[cfg(test)]
#[test]
fn sustained_distinct_window_errors_bound_the_warning_history() {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    let mut last: HashMap<(String, String), Instant> = HashMap::new();
    let t0 = Instant::now();
    let cooldown = Duration::from_secs(5);
    // A sustained burst of distinct failures must log (changes) but the
    // history must stay bounded.
    for i in 0..2000 {
        assert!(should_log_window_error(
            &mut last,
            "encode",
            &format!("0x{i:08X}"),
            t0,
            cooldown
        ));
    }
    assert!(last.len() <= 512, "history grew unbounded: {}", last.len());
}

#[cfg(test)]
#[test]
fn only_a_pending_local_game_cut_can_skip_one_capture_wait() {
    use crate::encode::Recovery;
    let ctrl = RecoveryControl::default();
    ctrl.hold.store(true, Ordering::Release);
    *ctrl.pending.lock().unwrap() = Recovery::Compact;
    let mut cut = false;
    assert!(!ctrl.immediate_compact(&mut cut));
    cut = true;
    assert!(ctrl.immediate_compact(&mut cut));
    assert!(!ctrl.immediate_compact(&mut cut));
    assert!(ctrl.hold.load(Ordering::Acquire));
    assert_eq!(*ctrl.pending.lock().unwrap(), Recovery::Compact);
    for (hold, media, plan) in [
        (false, false, Recovery::Compact),
        (true, true, Recovery::Compact),
        (true, false, Recovery::Normal),
        (true, false, Recovery::Ltr(1)),
    ] {
        ctrl.hold.store(hold, Ordering::Release);
        ctrl.media.store(media, Ordering::Release);
        *ctrl.pending.lock().unwrap() = plan;
        cut = true;
        assert!(!ctrl.immediate_compact(&mut cut));
        assert!(!cut);
    }
}

#[cfg(test)]
#[test]
fn static_desktop_only_reuses_valid_same_generation_on_request() {
    use std::time::Duration as D;
    let mut key = KeyRecovery::default();
    assert!(!key.next(D::ZERO, false, true).unwrap());
    assert!(key.next(D::ZERO, true, true).unwrap());
    assert!(!key.next(D::from_millis(20), true, true).unwrap());
    key.confirm();
    for second in 1..600 {
        assert!(!key.next(D::from_secs(second), true, false).unwrap());
    }
    assert!(key.next(D::from_secs(600), true, true).unwrap());
    let mut rebound = KeyRecovery::default();
    assert!(!rebound.next(D::ZERO, false, true).unwrap());
    assert!(!rebound.first_timeout(D::from_millis(1999), false));
    for second in 2..120 {
        assert!(rebound.first_timeout(D::from_secs(second), false));
        assert!(!rebound.next(D::from_secs(second), false, true).unwrap());
    }
    assert!(!rebound.first_timeout(D::from_secs(120), true));
    assert!(rebound.next(D::from_secs(120), true, false).unwrap());
    rebound.confirm();
    assert!(!rebound.first_timeout(D::from_secs(600), false));
}

#[cfg(test)]
#[test]
fn runtime_ayuv_failure_keeps_fresh_and_cached_input_for_nv12_repair() {
    use std::time::{Duration, Instant};
    for fresh in [Some(42), None] {
        let mut conversion = ConverterRecovery::default();
        let mut cache = Some(17);
        assert_eq!(conversion.request(true, Instant::now()), ChromaRequest::Ayuv);
        let failed = conversion.convert(VideoChroma::Yuv444, fresh, &mut cache, |_| {
            Err::<u32, _>("injected conversion failure".into())
        }).unwrap();
        assert_eq!(failed, None);
        let now = Instant::now();
        assert_eq!(conversion.request(true, now), ChromaRequest::ConverterFallback);
        assert_eq!(conversion.request(false, now), ChromaRequest::Nv12);
        let repaired = conversion.convert(VideoChroma::Yuv420, None, &mut cache, |bgra| Ok(*bgra)).unwrap();
        assert_eq!(repaired, Some(fresh.unwrap_or(17)));
        assert!(conversion.awaiting_nv12_key);
        assert!(!conversion.accept_output(VideoChroma::Yuv444, true));
        assert!(!conversion.accept_output(VideoChroma::Yuv420, false));
        assert_eq!(conversion.request(true, now + Duration::from_secs(31)), ChromaRequest::ConverterFallback);
        assert!(conversion.accept_output(VideoChroma::Yuv420, true));
        assert!(!conversion.awaiting_nv12_key);
        assert_eq!(conversion.request(true, now + Duration::from_secs(31)), ChromaRequest::Ayuv);
        assert!(conversion.convert(VideoChroma::Yuv420, None, &mut cache, |_| {
            Err::<u32, _>("NV12 failed".into())
        }).is_err());
    }
}

#[test]
fn replacement_needs_an_idr_by_its_deadline_even_with_continuous_deltas() {
    use std::time::Duration;
    let mut key = KeyRecovery::default();
    key.replacing(Duration::ZERO);
    for tick in 1..50 {
        assert!(!key.accept_output(false));
        assert!(key.check(Duration::from_millis(tick * 10)).is_ok());
    }
    assert!(key.check(Duration::from_millis(500)).is_err());
    key.replacing(Duration::from_secs(2));
    assert!(key.accept_output(true));
    assert!(key.check(Duration::from_secs(5)).is_ok());
    assert!(key.accept_output(false));
}

#[test]
fn missing_surface_fences_delayed_outputs_until_the_new_input() {
    use StreamCursorMode::{LocalSynced, RemoteOnly};
    let mut key = KeyRecovery::default();
    assert!(!key.first_timeout(std::time::Duration::ZERO, true));
    key.missing_surface();
    assert!(!key.first_timeout(std::time::Duration::from_secs(30), false));
    let mut output = OutputFence::default();
    let old = CaptureGeneration::default();
    let current = CaptureGeneration::default();
    let early = output.submit(1, 900, &old, LocalSynced).unwrap();
    let late = output.submit(2, 900, &old, LocalSynced).unwrap();
    old.retire();
    assert_eq!(output.restore(early, true), None);
    output.missing();
    assert!(output.waiting());
    let delta = output.submit(2, 900, &current, LocalSynced).unwrap();
    let pre_key = output.submit(2, 950, &current, LocalSynced).unwrap();
    let key = output.submit(2, 30, &current, LocalSynced).unwrap();
    let next = output.submit(2, 12, &current, RemoteOnly).unwrap();
    assert_ne!(delta, late);
    assert_eq!(output.restore(late, true), None);
    assert_eq!(output.restore(delta, false), None);
    assert_eq!(output.restore(key, true), Some((30, LocalSynced)));
    assert_eq!(output.restore(pre_key, false), None);
    assert_eq!(output.restore(key, true), None);
    assert_eq!(output.restore(next, false), Some((12, RemoteOnly)));
    let delayed = output.submit(4, 50, &current, LocalSynced).unwrap();
    let newer = output.submit(5, 20, &current, RemoteOnly).unwrap();
    assert_eq!(output.restore(newer, false), Some((20, RemoteOnly)));
    assert_eq!(output.restore(delayed, true), Some((50, LocalSynced)));
    output.missing();
    assert_eq!(output.restore(newer, true), None);
}

#[test]
fn repairs_keep_their_request_until_current_pixels_exist() {
    use crate::encode::Recovery;
    let start = std::time::Instant::now();
    let ctrl = RecoveryControl::default();
    *ctrl.pending.lock().unwrap() = Recovery::Compact;
    let force = AtomicBool::new(true);
    let mut input = RepairInput::default();
    for tick in 0..4 {
        let t = start + std::time::Duration::from_millis(tick * 100);
        assert_eq!(input.take(t, false, true, &force, Some(&ctrl)).unwrap(), (false, Recovery::Normal));
        assert!(force.load(Ordering::Acquire));
        assert_eq!(*ctrl.pending.lock().unwrap(), Recovery::Compact);
    }
    let now = start + std::time::Duration::from_millis(500);
    assert!(input.take(now, false, true, &force, Some(&ctrl)).is_err());
    for second in 1..6 {
        let at = now + std::time::Duration::from_secs(second);
        assert_eq!(input.take(at, false, true, &force, Some(&ctrl)).is_err(), second == 2);
    }
    assert_eq!(input.take(now, true, false, &force, Some(&ctrl)).unwrap(), (true, Recovery::Compact));
    assert!(!force.load(Ordering::Acquire));
    let mut pacer = FramePacer::new(30);
    assert_eq!(pacer.resolve(start,false,Some(1),None,|_|false).frame, Some(1));
    assert!(pacer.resolve(start + std::time::Duration::from_millis(8),false,Some(2),None,|_|false).frame.is_none());
    force.store(true,Ordering::Release);
    let (force, _) = input.take(now, pacer.has_waiting(), false, &force, None).unwrap();
    let frame = pacer.resolve(start + std::time::Duration::from_millis(9), force, None,None,|_|false);
    assert_eq!(frame.frame, Some(2));
    assert!(!pacer.has_waiting());
}

#[test]
fn window_idle_step_drains_delayed_final_frame_and_services_static_idr() {
    let force_idr = AtomicBool::new(false);
    let mut delayed_queue = vec![42u32];

    // Static screen (`acquire_frame` returned `Ok(None)`): delayed encoder frame must still drain.
    let drained = drain_window_idle_step(
        &mut delayed_queue,
        &force_idr,
        Some(&"last_nv12"),
        |_, _| -> Result<Vec<u32>, &'static str> { panic!("unexpected IDR encode") },
        |q| Ok(std::mem::take(q)),
    )
    .unwrap();
    assert_eq!(drained, vec![42]);
    assert!(delayed_queue.is_empty());

    // Explicit `force_idr` on a static screen re-encodes from the last surface and clears flag.
    force_idr.store(true, Ordering::Release);
    let idr_frames = drain_window_idle_step(
        &mut delayed_queue,
        &force_idr,
        Some(&"last_nv12"),
        |_, surface| {
            assert_eq!(*surface, "last_nv12");
            Ok::<_, &'static str>(vec![99u32])
        },
        |_| Ok(Vec::new()),
    )
    .unwrap();
    assert_eq!(idr_frames, vec![99]);
    assert!(!force_idr.load(Ordering::Acquire));

    // When no previous surface exists yet, `force_idr` stays armed while draining ready output.
    force_idr.store(true, Ordering::Release);
    let no_surface = drain_window_idle_step::<Vec<u32>, &str, u32, &'static str>(
        &mut delayed_queue,
        &force_idr,
        None,
        |_, _| panic!("cannot re-encode without surface"),
        |_| Ok(vec![7]),
    )
    .unwrap();
    assert_eq!(no_surface, vec![7]);
    assert!(force_idr.load(Ordering::Acquire));

    // Verify QPC-origin timestamps remain strictly monotonic across moving -> static IDR -> moving frames.
    let mut clock = MonotonicCaptureClock::default();
    let t1 = clock.next(500_000_000_000);
    let t2 = clock.next(500_000_016_667);
    let mut static_ts = 0u64;
    force_idr.store(true, Ordering::Release);
    let _ = drain_window_idle_step(
        &mut delayed_queue,
        &force_idr,
        Some(&"last_nv12"),
        |_, _| {
            static_ts = clock.next(500_000_016_667); // same QPC tick on idle still strictly advances
            Ok::<_, &'static str>(vec![1u32])
        },
        |_| Ok(Vec::new()),
    )
    .unwrap();
    let t3 = clock.next(500_000_033_334);
    assert!(t1 < t2 && t2 < static_ts && static_ts < t3);
}
