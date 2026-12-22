use std::sync::{
    atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
    Arc,
};

use deskpane_protocol::{CaptureTarget, StreamCursorMode, VideoCodec};

use crate::{ColorMatrix, EncodedVideoFrame, EncoderTier};

mod budget;
mod cadence;
pub mod quality;
pub use budget::Budget as EncodeBudget;
pub use cadence::{programmed_bps, rates, Cadence, Sampler, MAX_FPS, MIN_FPS};

/// Shared process-relative clock for capture, transport and log diagnostics.
pub fn monotonic_us() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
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
    pub recovery: Option<Arc<RecoveryControl>>,
    pub stream_id: u16,
    pub target: CaptureTarget,
    pub codec_prefs: Vec<VideoCodec>,
    pub max_fps: u32,
    pub cursor_mode: StreamCursorMode,
    pub color_matrix: ColorMatrix,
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

#[derive(Debug)]
pub enum StreamPipelineEvent {
    Started {
        stream_id: u16,
        codec: VideoCodec,
        tier: EncoderTier,
        width: u32,
        height: u32,
        fps: u32,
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
    join: Option<std::thread::JoinHandle<()>>,
}

impl StreamPipelineHandle {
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
    let display_id = match &config.target {
        CaptureTarget::Display { display_id } => display_id.clone(),
        CaptureTarget::Window { .. } => {
            return Err("CaptureTarget::Window is reserved for M4 and unsupported in M1".into());
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let force_idr = Arc::new(AtomicBool::new(true));
    let stop_thread = stop.clone();
    let idr_thread = force_idr.clone();

    let join = std::thread::Builder::new()
        .name(format!("deskpane-capture-s{}", config.stream_id))
        .spawn(move || {
            run_windows_display_pipeline(
                config,
                display_id,
                stop_thread,
                idr_thread,
                &mut on_event,
            );
        })
        .map_err(|e| format!("failed to spawn capture thread: {e}"))?;

    Ok(StreamPipelineHandle {
        stop,
        force_idr,
        join: Some(join),
    })
}

#[cfg(windows)]
fn run_windows_display_pipeline<F>(
    config: StreamPipelineConfig,
    display_id: String,
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    on_event: &mut F,
) where
    F: FnMut(StreamPipelineEvent) -> bool,
{
    use std::time::Duration;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    use crate::{
        capture::dxgi::DxgiCaptureBackend, color::d3d11_nv12::D3d11Nv12Converter,
        encode::{create_encoder_at_rate, reopen_at_rate}, CaptureBackend,
    };

    // Dedicated windowless MTA thread for DXGI + D3D11 + Media Foundation / NVENC.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = com_hr.is_ok();

    let mut reported = false;
    let mut masked = false;
    let mut media_outage = false;
    while !stop.load(Ordering::Acquire) {
        // Scope all desktop-dependent state together. Even initial access
        // denial is retryable. Never retry Acquire on a poisoned duplication.
        let attempt = (|| -> Result<(), String> {
            let mut capture = DxgiCaptureBackend::new(config.stream_id, display_id.clone())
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
            let preferred = config.codec_prefs.first().copied().unwrap_or(VideoCodec::Hevc);
            let refresh = capture.refresh_hz();
            let opened = cadence::Cadence::new(requested(), preferred, width, height, refresh).fps();
            let mut converter = D3d11Nv12Converter::new(
                capture.device(),
                capture.context(),
                width,
                height,
                config.color_matrix,
            )
            .map_err(|e| e.to_string())?;
            let initial = |tier| config.recovery.as_ref().map_or(u32::MAX, |ctrl| {
                quality::initial_target(ctrl.target_bps.load(Ordering::Acquire),
                    tier, ctrl.media.load(Ordering::Acquire))
            });
            let mut encoder = create_encoder_at_rate(
                capture.device(),
                (width, height),
                opened,
                &config.codec_prefs,
                config.recovery.is_some(),
                config.color_matrix,
                initial,
            )
            .map_err(|e| e.to_string())?;
            let mut started = false;
            let mut key = KeyRecovery::default();
            let created = std::time::Instant::now();
            // The codec is known now, and can lower the rate further.
            let mut cadence =
                cadence::Cadence::new(requested(), encoder.codec(), width, height, refresh);
            cadence.set_game(
                config
                    .recovery
                    .as_ref()
                    .is_some_and(|c| !c.media.load(Ordering::Acquire)),
            );
            // `fps` divides the bitrate, `cadence.fps()` schedules samples.
            let mut fps = cadence.budget_fps();
            let mut sampler = cadence::Sampler::new(cadence.fps());
            let mut waiting = None;
            let mut local_cut = false;
            let mut picture = cadence::PictureMask::default();
            let (codec, tier) = (encoder.codec(), encoder.tier());
            let rates = |fps| cadence::rates(
                &crate::EncoderConfig::for_display(codec, width, height, fps, config.color_matrix), tier);
            let (mut native, mut ceiling) = rates(fps);
            let mut budget = budget::Budget::new(created, fps, ceiling);
            let mut quality = quality::Quality::new(
                cadence::programmed_bps(encoder.config().bitrate_bps, fps, encoder.config().fps),
                created,
            )
            .with_native(native);
            let mut restarted = false;
            let mut intel_change = quality::IntelRateChange::default();
            let mut refresh = false;
            let mut last_compact = None::<std::time::Instant>;
            let mut stalled_since = None;
            let mut media_only = false;
            let run = (|| -> Result<(), String> {
                while !stop.load(Ordering::Acquire) {
                    let before = std::time::Instant::now();
                    media_only = false;
                    capture.foreground = config.recovery.as_ref().and_then(|c| c.foreground());
                    cadence.set_game(
                        config
                            .recovery
                            .as_ref()
                            .is_some_and(|c| !c.media.load(Ordering::Acquire)),
                    );
                    cadence.request(requested());
                    sampler.set_fps(cadence.fps());
                    if cadence.budget_fps() != fps {
                        quality.set_fps(fps, cadence.budget_fps());
                        fps = cadence.budget_fps();
                        budget.set_fps(before, fps);
                        (native, ceiling) = rates(fps);
                        quality.set_native(native);
                        tracing::debug!(fps, target = cadence.fps(), "effective video frame rate");
                    }
                    // Poll DXGI once without waiting after an unsent local cut.
                    // Still check desktop identity, masking and resize before
                    // the normal forced-key path can reuse a converted image.
                    let immediate = config.recovery.as_ref()
                        .is_some_and(|ctrl| ctrl.immediate_compact(&mut local_cut));
                    if immediate {
                        quality.local_cut(before);
                    }
                    let timeout = if immediate {
                        0
                    } else {
                        sampler.wait(before).map_or(33, |w| w.as_micros().div_ceil(1000) as u32)
                            .min((1000 / cadence.fps()).clamp(4, 33))
                    };
                    tracing::trace!(target: "video_timing", stream_id = config.stream_id,
                        mono_us = monotonic_us(), "capture_start");
                    let mut fresh = capture.acquire_frame(timeout).map_err(|e| {
                        media_only = matches!(&e, crate::capture::CaptureError::AccessLost(s) if s == "DXGI_ERROR_ACCESS_LOST");
                        e.to_string()
                    })?;
                    if capture.sample.protected && !masked {
                        // Retire the converter and delayed encoder output, including
                        // any cached unmasked texture. Never bootstrap from it.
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
                        return Err("display resized".into());
                    }
                    // Surplus updates stop here, before any conversion. The
                    // texture always holds the newest image.
                    let mut acquire = capture.sample;
                    acquire.fps = cadence.fps();
                    let sampled = std::time::Instant::now();
                    if immediate {
                        fresh = sampler.repair(sampled, fresh, &mut waiting);
                    } else if let Some(frame) = fresh.take() {
                        if sampler.offer(sampled) || frame.force_idr {
                            waiting = None;
                            fresh = Some(frame);
                        } else {
                            acquire.surplus = true;
                            waiting = Some(frame);
                        }
                    } else if sampler.due(sampled) {
                        fresh = waiting.take();
                        acquire.waited = fresh.is_some();
                    }
                    let idle = fresh.is_none();
                    if !idle {
                        cadence.sampled(sampled);
                    }
                    media_only = true;
                    // Consume both sources even on the first frame.
                    let request = force_idr.swap(false, Ordering::AcqRel)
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
                    use crate::encode::Recovery;
                    let now = std::time::Instant::now();
                    let mut held = false;
                    let mut pressure = false;
                    let mut blocked = false;
                    let mut plan = Recovery::Normal;
                    if let Some(ctrl) = &config.recovery {
                        let target = ctrl.target_bps.load(Ordering::Acquire).clamp(2_000_000, ceiling);
                        let media = ctrl.media.load(Ordering::Acquire);
                        if budget.target != target {
                            budget.change(now, target);
                        }
                        let desired = quality.target(target, ceiling, tier, media, now);
                        if quality.request(desired, now) {
                            let result = encoder.reconfigure_bitrate(
                                cadence::programmed_bps(desired, encoder.config().fps, fps));
                            // A lost session cannot wait for a quiet frame or the reopen timer.
                            if let Err(crate::encode::EncodeError::SessionLost(reason)) = result {
                                return Err(reason);
                            }
                            quality.accepted(result.is_ok());
                        }
                        held = ctrl.hold.load(Ordering::Acquire);
                        pressure = ctrl.backpressure.load(Ordering::Acquire);
                        blocked = budget.blocked(now);
                        plan = std::mem::take(&mut *ctrl.pending.lock().unwrap());
                        if !idle && !held && !pressure && !blocked && plan == Recovery::Normal && !restarted {
                            let next = if encoder.intel_hevc() && quality.rejected() {
                                intel_change.poll(capture.device(), encoder.as_ref(), &mut quality, fps, media, now)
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
                                restarted = true;
                                acquire.encoder_restarted = true;
                                quality.reopened();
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
                    let force = restarted || (explicit && !ltr)
                        || key.next(
                            created.elapsed(),
                            !idle || converter.last_output_texture().is_some(),
                            request,
                        )?;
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
                    let sample = if let Some(frame) = fresh {
                        let overlay = (config.cursor_mode == StreamCursorMode::RemoteOnly)
                            .then(|| capture.plan1_cursor_overlay())
                            .flatten();
                        let tex = converter
                            .convert(&frame.texture, overlay.as_ref())
                            .map_err(|e| e.to_string())?;
                        picture.converted(masked);
                        Some((tex, frame.capture_ts_us))
                    } else if force || ltr || (refresh && !hold) {
                        converter
                            .last_output_texture()
                            .map(|tex| (tex.clone(), capture.now_qpc_us()))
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
                        acquire.budget_skip = !held && !pressure && blocked;
                        if acquire.budget_skip {
                            quality.budget_skip();
                        }
                    }
                    if !skip {
                        refresh =
                            compatibility || matches!(plan, Recovery::Compact | Recovery::Ltr(_));
                    } else {
                        refresh |= !idle;
                    }
                    if !skip && sample.is_some() {
                        picture.encoded();
                    }
                    acquire.ordinary = Some(capture.ordinary() && picture.clear(masked));
                    let encoded_sample = sample.is_some() && !skip;
                    let frames = match sample {
                        Some(_) if skip => encoder.drain_ready().map_err(|e| e.to_string())?,
                        Some((tex, ts)) => encoder
                            .encode_nv12(&tex, ts, force)
                            .map_err(|e| e.to_string())?,
                        None => encoder.drain_ready().map_err(|e| e.to_string())?,
                    };
                    let encode_us = encode.elapsed().as_micros() as u64;
                    if let Some(frame) = frames.first() {
                        tracing::trace!(target: "video_timing", stream_id = config.stream_id,
                            capture_ts_us = frame.capture_ts_us, mono_us = monotonic_us(),
                            encode_us, "encode_return");
                    }
                    // The software fallback takes the newest image when it is
                    // done and thereby already runs at the rate it can reach.
                    // Forced keys (startup, restarts, recovery) are naturally
                    // slower than steady-state deltas; include refresh encodes
                    // so budget pacing does not blind cadence recovery.
                    if encoded_sample
                        && !force
                        && tier != EncoderTier::MediaFoundationSw
                    {
                        cadence.observe(
                            std::time::Instant::now(),
                            Duration::from_micros(convert_us + encode_us),
                        );
                    }
                    if !skip && !idle && frames.is_empty() {
                        stalled_since.get_or_insert(before);
                    }
                    if !frames.is_empty() {
                        stalled_since = None;
                    }
                    if stalled_since.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
                        return Err("new desktop image produced no encoded output".into());
                    }
                    if !frames.is_empty() && !capture.still_current() {
                        media_only = false;
                        return Err("desktop changed during encode".into());
                    }
                    if !on_event(StreamPipelineEvent::Capture {
                        acquire,
                        polled_at: before,
                        desktop_id: capture.desktop_id(),
                        idle,
                        reused: idle && force,
                        wait_us,
                        convert_us,
                        encode_us,
                        target_bps: cadence::programmed_bps(
                            encoder.config().bitrate_bps, fps, encoder.config().fps),
                        rate: encoder.rate_control(),
                    }) {
                        return Ok(());
                    }
                    for encoded in frames {
                        // A replacement must independently seed the decoder.
                        if restarted && !encoded.is_idr {
                            continue;
                        }
                        restarted = false;
                        if encoded.is_idr {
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
                            local_cut |= matches!(event, StreamPipelineEvent::OversizeDelta { .. });
                            if !on_event(event) {
                                return Ok(());
                            }
                        }
                    }
                }
                Ok(())
            })();
            // Fence inputs before potentially slow GPU/codec teardown.
            if let Err(reason) = &run {
                let same = media_only && capture.still_current();
                if !reported || (media_outage && !same) {
                    media_outage = same;
                    tracing::warn!(%reason, "desktop invalidated");
                    let stream_id = config.stream_id;
                    let reason = reason.clone();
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
        std::thread::sleep(Duration::from_millis(180));
    }
    let _ = on_event(StreamPipelineEvent::Stopped {
        stream_id: config.stream_id,
    });

    if com_initialized {
        unsafe { CoUninitialize() };
    }
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct KeyRecovery {
    first_seen: bool,
    pending: bool,
    last: Option<std::time::Duration>,
    attempts: u8,
}

#[cfg(any(windows, test))]
impl KeyRecovery {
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
