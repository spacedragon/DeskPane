use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use deskpane_protocol::AudioCodec;

use super::EncodedAudioFrame;

#[derive(Debug)]
pub enum AudioPipelineEvent {
    Started {
        stream_id: u16,
        codec: AudioCodec,
        sample_rate: u32,
        channels: u8,
        frame_duration_ms: u16,
        bitrate_bps: u32,
        device_name: String,
        /// Registration generation; zero for providers without one.
        generation: u64,
    },
    Frame(EncodedAudioFrame),
    Error {
        stream_id: u16,
        message: String,
        /// Registration generation; zero for providers without one.
        generation: u64,
    },
    Stopped {
        stream_id: u16,
    },
}

/// Thread-safe handle controlling a running Windows WASAPI + Opus capture/encode thread.
pub struct AudioPipelineHandle {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl AudioPipelineHandle {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioPipelineHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Cheap snapshot, checked before and after capture. None suspends audio only.
pub type EndpointSource = Box<dyn FnMut() -> Option<Arc<str>> + Send>;

#[cfg(windows)]
pub fn spawn_audio_stream_pipeline<F>(
    config: super::AudioCaptureConfig,
    mut current: EndpointSource,
    mut on_event: F,
) -> Result<AudioPipelineHandle, String>
where
    F: FnMut(AudioPipelineEvent) -> bool + Send + 'static,
{
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    let process_pid = match config.capture_mode {
        deskpane_protocol::AudioCaptureMode::SystemAll => None,
        deskpane_protocol::AudioCaptureMode::ProcessLoopback { pid } => {
            super::process_loopback::validate_process_loopback_pid(pid)
                .map_err(|e| e.to_string())?;
            Some(pid)
        }
        ref other => {
            return Err(format!("unsupported audio capture mode: {other:?}"));
        }
    };
    let stream_id = config.stream_id;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let join = std::thread::Builder::new()
        .name(format!("deskpane-audio-s{stream_id}"))
        .spawn(move || {
            let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .map_err(|e| e.to_string())
                .and_then(|()| {
                    let result = if let Some(pid) = process_pid {
                        // Isolated Process Loopback: never falls back to SystemAll.
                        let mut fixed_pid = move || Some(Arc::<str>::from(pid.to_string()));
                        follow_endpoint(
                            &config,
                            &stop_thread,
                            &mut fixed_pid,
                            move |_| super::process_loopback::WasapiProcessLoopbackBackend::open(pid),
                            &mut on_event,
                        )
                    } else {
                        follow_endpoint(
                            &config,
                            &stop_thread,
                            &mut current,
                            super::wasapi::WasapiSystemLoopbackBackend::open,
                            &mut on_event,
                        )
                    };
                    unsafe { CoUninitialize() };
                    result.map_err(|e| e.to_string())
                });
            if let Err(message) = result {
                on_event(AudioPipelineEvent::Error { stream_id, message, generation: 0 });
            }
            on_event(AudioPipelineEvent::Stopped { stream_id });
        })
        .map_err(|e| format!("failed to spawn audio capture thread: {e}"))?;
    Ok(AudioPipelineHandle {
        stop,
        join: Some(join),
    })
}

#[cfg(any(windows, test))]
fn follow_endpoint<B: super::AudioCaptureBackend>(
    config: &super::AudioCaptureConfig,
    stop: &AtomicBool,
    current: &mut dyn FnMut() -> Option<Arc<str>>,
    mut open: impl FnMut(&str) -> Result<B, super::AudioCaptureError>,
    on_event: &mut dyn FnMut(AudioPipelineEvent) -> bool,
) -> Result<(), super::AudioCaptureError> {
    use super::{OpusAudioEncoder, OpusEncoderConfig};
    use std::time::{Duration, Instant};

    let codec = OpusEncoderConfig {
        stream_id: config.stream_id,
        sample_rate: config.sample_rate,
        channels: config.channels,
        frame_duration_ms: config.frame_duration_ms,
        bitrate_bps: config.bitrate_bps,
    };
    let mut encoder = OpusAudioEncoder::for_codec(codec,config.codec)?;
    let silence = vec![0.0; encoder.frame_samples_per_channel() * usize::from(config.channels)];
    let interval = Duration::from_millis(u64::from(config.frame_duration_ms));
    let mut batch = Vec::with_capacity(8);
    let mut retry = Duration::from_millis(100);
    let mut previous_error = None;
    while !stop.load(Ordering::Acquire) {
        let Some(id) = current() else {
            std::thread::sleep(Duration::from_millis(25));
            continue;
        };
        // A backend owns both clients. Drop both and discard codec history
        // before opening the new route, including after a same-ID restart.
        let mut backend = match open(&id) {
            Ok(b) => b,
            Err(error) => {
                let message = error.to_string();
                if previous_error.as_ref() != Some(&message) {
                    tracing::warn!(%message, "audio endpoint unavailable, retrying");
                    previous_error = Some(message);
                }
                let start = Instant::now();
                while !stop.load(Ordering::Acquire)
                    && start.elapsed() < retry
                    && current().as_ref() == Some(&id)
                {
                    std::thread::sleep(Duration::from_millis(25));
                }
                retry = (retry * 2).min(Duration::from_secs(2));
                continue;
            }
        };
        if current().as_ref() != Some(&id) || stop.load(Ordering::Acquire) {
            continue;
        }
        retry = Duration::from_millis(100);
        previous_error = None;
        if !on_event(AudioPipelineEvent::Started {
            stream_id: config.stream_id,
            codec: config.codec,
            sample_rate: backend.sample_rate(),
            channels: backend.channels(),
            frame_duration_ms: config.frame_duration_ms,
            bitrate_bps: config.bitrate_bps,
            device_name: backend.device_name().to_owned(),
            generation: 0,
        }) {
            return Ok(());
        }

        let mut last_packet = Instant::now();
        let mut format_check = last_packet;
        let mut last_silence = last_packet;
        while !stop.load(Ordering::Acquire) && current().as_ref() == Some(&id) {
            if format_check.elapsed() >= Duration::from_secs(1) {
                if backend.format_changed().unwrap_or(true) {
                    break;
                }
                format_check = Instant::now();
            }
            let chunk = backend.capture_chunk(2);
            if stop.load(Ordering::Acquire) || current().as_ref() != Some(&id) {
                break;
            }
            batch.clear();
            match chunk {
                Ok(Some(chunk)) => {
                    last_packet = Instant::now();
                    encoder.push_interleaved_pcm(
                        &chunk.samples_interleaved,
                        chunk.capture_ts_us,
                        &mut batch,
                    )?;
                }
                // Some virtual devices suspend delivery during silence.
                Ok(None)
                    if last_packet.elapsed() >= interval * 4
                        && last_silence.elapsed() >= interval =>
                {
                    last_silence = Instant::now();
                    encoder.push_interleaved_pcm(&silence, backend.now_qpc_us(), &mut batch)?;
                }
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%error, "audio capture interrupted, reopening endpoint");
                    std::thread::sleep(Duration::from_millis(100));
                    break;
                }
            }
            for frame in batch.drain(..) {
                if !on_event(AudioPipelineEvent::Frame(frame)) {
                    return Ok(());
                }
            }
        }
        drop(backend);
        encoder = OpusAudioEncoder::for_codec(codec,config.codec)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "follow_tests.rs"]
mod follow_tests;
