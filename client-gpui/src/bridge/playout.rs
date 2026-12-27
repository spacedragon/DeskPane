//! Network audio playback shared by the Windows and Linux adapters.
//!
//! Packets are decoded on the caller's thread into a small jitter buffer. A
//! render thread of the system's [`Backend`] resamples by at most 0.5% to hold
//! the buffer at its target, which absorbs clock drift, and reports when each
//! sample will be heard.

use deskpane_i18n as tr;
use std::{
    collections::VecDeque,
    marker::PhantomData,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use mousiki::{Channels, Decoder};
use parking_lot::Mutex;

use super::{AudioDeviceInfo, AudioSnapshot, AudioTelemetryInfo, NetworkAudioTelemetryInfo};
use crate::sync::{AudioClockObservation, BASE_AUDIO_TARGET_LATENCY_MS};

pub const RATE: u32 = 48_000;
const FRAMES_PER_MS: f64 = RATE as f64 / 1000.0;
const MAX_EXTRA_MS: f64 = 60.0;
const MAX_DRIFT: f64 = 0.005;
/// Longest packet Opus allows.
const MAX_PACKET_FRAMES: usize = 5760;
// Even an absent output can never retain more than 250 ms of audio.
const MAX_BUFFERED: usize = RATE as usize / 4;
/// Quiet to loud in 10 ms, so mute and volume changes never click.
const GAIN_STEP: f32 = 1.0 / 480.0;

/// Decoded stereo samples waiting to be played.
pub struct Jitter {
    frames: VecDeque<[f32; 2]>,
    /// Total frames taken from the front, to place timestamps.
    consumed: u64,
    phase: f64,
    primed: bool,
    target: f64,
    smoothed: f64,
    integral: f64,
    drift: f64,
    gain: f32,
    last: [f32; 2],
    /// End of the newest packet: absolute frame, Host time and generation.
    anchor: Option<(u64, u64, u64)>,
    input_peak: f32,
    output_peak: f32,
    written: u64,
    played: u64,
    underruns: u64,
    overruns: u64,
}

impl Jitter {
    fn new(extra_ms: f64) -> Self {
        Self {
            frames: VecDeque::new(),
            consumed: 0,
            phase: 0.0,
            primed: false,
            target: (BASE_AUDIO_TARGET_LATENCY_MS + extra_ms) * FRAMES_PER_MS,
            smoothed: 0.0,
            integral: 0.0,
            drift: 0.0,
            gain: 0.0,
            last: [0.0; 2],
            anchor: None,
            input_peak: 0.0,
            output_peak: 0.0,
            written: 0,
            played: 0,
            underruns: 0,
            overruns: 0,
        }
    }

    fn write(&mut self, pcm: &[f32]) {
        self.input_peak *= 0.95;
        for &[left, right] in pcm.as_chunks::<2>().0 {
            self.input_peak = self.input_peak.max(left.abs()).max(right.abs());
            if self.frames.len() == MAX_BUFFERED {
                self.frames.pop_front();
                self.consumed += 1;
                self.anchor = None;
            }
            self.frames.push_back([left, right]);
        }
        self.written += pcm.len() as u64 / 2;
    }

    #[cfg(target_os = "linux")]
    pub fn reconnect(&mut self) {
        let target = self.target;
        let written = self.written;
        *self = Self::new(0.0);
        self.target = target;
        self.written = written;
    }

    fn latency_ms(&self) -> f64 {
        self.frames.len() as f64 / FRAMES_PER_MS
    }

    /// Fills `out` and returns the Host time and generation of its first frame.
    pub fn read(&mut self, out: &mut [[f32; 2]], gain: f32) -> Option<(u64, u64)> {
        self.output_peak *= 0.88;
        self.played += out.len() as u64;
        if !self.primed {
            if (self.frames.len() as f64) < self.target {
                for frame in out.iter_mut() {
                    self.fade(gain);
                    *frame = [0.0; 2];
                }
                return None;
            }
            self.primed = true;
            self.settle();
        }
        // A burst after a stall would otherwise stay as permanent latency.
        let limit = self.target + (BASE_AUDIO_TARGET_LATENCY_MS * 2.0 * FRAMES_PER_MS).max(1024.0);
        let mut splice = 0.0;
        if self.frames.len() as f64 > limit {
            let skip = self.frames.len() - self.target as usize;
            self.frames.drain(..skip);
            self.consumed += skip as u64;
            self.overruns += 1;
            self.settle();
            splice = 1.0;
        } else {
            self.correct(out.len());
        }
        let start = self.consumed as f64 + self.phase;
        let mut silent = false;
        let from = self.last;
        for frame in out.iter_mut() {
            let gain = self.fade(gain);
            if self.frames.is_empty() {
                if !silent {
                    silent = true;
                    self.primed = false;
                    self.phase = 0.0;
                    self.underruns += 1;
                }
                // Fade out instead of stopping on a sample.
                self.last = self
                    .last
                    .map(|s| if s.abs() < 1e-4 { 0.0 } else { s * 0.97 });
                *frame = self.last;
                continue;
            }
            let a = self.frames[0];
            let b = self.frames.get(1).copied().unwrap_or(a);
            let t = self.phase as f32;
            let mut sample = [0, 1].map(|c| (a[c] + (b[c] - a[c]) * t) * gain);
            if splice > 0.0 {
                sample = [0, 1].map(|c| sample[c] + (from[c] - sample[c]) * splice);
                splice -= 1.0 / 64.0;
            }
            self.output_peak = self.output_peak.max(sample[0].abs()).max(sample[1].abs());
            self.last = sample;
            *frame = sample.map(|s| s.clamp(-1.0, 1.0));
            self.phase += 1.0 + self.drift;
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                if self.frames.pop_front().is_some() {
                    self.consumed += 1;
                }
            }
        }
        let (end, host_us, generation) = self.anchor?;
        let host = host_us as f64 - (end as f64 - start) / FRAMES_PER_MS * 1000.0;
        (host > 0.0).then_some((host as u64, generation))
    }

    fn fade(&mut self, gain: f32) -> f32 {
        self.gain += (gain - self.gain).clamp(-GAIN_STEP, GAIN_STEP);
        self.gain
    }

    fn settle(&mut self) {
        self.smoothed = self.frames.len() as f64;
        self.integral = 0.0;
        self.drift = 0.0;
    }

    /// Same controller gains as the macOS ring buffer.
    fn correct(&mut self, frames: usize) {
        let dt = frames as f64 / f64::from(RATE);
        self.smoothed += (dt / 0.1).min(1.0) * (self.frames.len() as f64 - self.smoothed);
        let error = self.smoothed - self.target;
        let (kp, ki) = (1.0 / f64::from(RATE), 0.25 / f64::from(RATE));
        let bound = MAX_DRIFT / ki;
        self.integral = (self.integral + error * dt).clamp(-bound, bound);
        self.drift = (kp * error + ki * self.integral).clamp(-MAX_DRIFT, MAX_DRIFT);
    }
}

#[derive(Clone)]
pub struct Prefs {
    pub muted: bool,
    pub volume: f32,
    pub mute_when_inactive: bool,
    pub window_active: bool,
    pub output: Option<String>,
}

impl Prefs {
    fn silent(&self) -> bool {
        self.muted || (self.mute_when_inactive && !self.window_active)
    }
    pub fn gain(&self) -> f32 {
        if self.silent() { 0.0 } else { self.volume }
    }
}

struct Incoming {
    /// `None` while the Host sends PCM.
    decoder: Option<Decoder>,
    channels: usize,
    last_arrival: Option<Instant>,
    last_seq: Option<u16>,
    last_host_us: u64,
    window: (Instant, u64, u64),
    stats: NetworkAudioTelemetryInfo,
}

pub struct Shared {
    pub prefs: Mutex<Prefs>,
    incoming: Mutex<Option<Incoming>>,
    pub jitter: Mutex<Jitter>,
    pub output: Mutex<Output>,
}

#[derive(Default)]
pub struct Output {
    pub devices: Vec<AudioDeviceInfo>,
    pub default: Option<String>,
    pub active: Option<String>,
    pub error: Option<String>,
    pub generation: u64,
    /// Host time, local nanoseconds and generation of one audible sample.
    pub clock: Option<(u64, u64, u64)>,
    pub latency_ms: f64,
    pub buffer_frames: u32,
}

/// What a system adds to the shared player: its output devices and the thread
/// that plays.
pub trait Backend: 'static {
    /// The output devices and the identity of the default one. May block.
    fn devices() -> Result<(Vec<AudioDeviceInfo>, Option<String>), String>;
    /// Plays from `shared` until `stopped` disconnects, following changes of
    /// the selected device.
    fn render(shared: &Shared, stopped: &mpsc::Receiver<()>);
}

pub struct Player<B: Backend> {
    devices: bool,
    shared: Arc<Shared>,
    #[cfg(windows)]
    thread: Mutex<Option<(mpsc::Sender<()>, std::thread::JoinHandle<()>)>>,
    #[cfg(target_os = "linux")]
    worker: Mutex<Option<async_channel::Sender<mpsc::Receiver<()>>>>,
    #[cfg(target_os = "linux")]
    stop_signal: Mutex<Option<mpsc::Sender<()>>>,
    backend: PhantomData<fn() -> B>,
}

impl<B: Backend> Default for Player<B> {
    fn default() -> Self {
        Self::with_devices(true)
    }
}

impl<B: Backend> Player<B> {
    pub fn with_devices(devices: bool) -> Self {
        let player = Self {
            devices,
            shared: Arc::new(Shared {
                prefs: Mutex::new(Prefs {
                    muted: false,
                    volume: 1.0,
                    mute_when_inactive: false,
                    window_active: true,
                    output: None,
                }),
                incoming: Mutex::new(None),
                jitter: Mutex::new(Jitter::new(0.0)),
                output: Mutex::default(),
            }),
            #[cfg(windows)]
            thread: Mutex::new(None),
            #[cfg(target_os = "linux")]
            worker: Mutex::new(None),
            #[cfg(target_os = "linux")]
            stop_signal: Mutex::new(None),
            backend: PhantomData,
        };
        player.refresh_devices();
        player
    }

    pub fn prefs(&self, change: impl FnOnce(&mut Prefs)) {
        change(&mut self.shared.prefs.lock());
    }

    #[cfg(windows)]
    pub fn set_output(&self, id: Option<String>) {
        self.shared.prefs.lock().output = id;
    }

    pub fn start(
        &self,
        pcm: bool,
        stream_id: u16,
        sample_rate: u32,
        channels: u8,
        frame_ms: u16,
    ) -> std::result::Result<(), i32> {
        self.stop();
        // Every supported Host sends 48 kHz. Opus itself always decodes to it.
        let layout = match channels {
            1 => Channels::Mono,
            2 => Channels::Stereo,
            _ => return Err(-1),
        };
        if pcm && (sample_rate, channels, frame_ms) != (RATE, 2, 5) {
            return Err(-1);
        }
        let decoder = if pcm {
            None
        } else {
            Some(Decoder::new(RATE, layout).map_err(|_| -1)?)
        };
        *self.shared.incoming.lock() = Some(Incoming {
            decoder,
            channels: channels.into(),
            last_arrival: None,
            last_seq: None,
            last_host_us: 0,
            window: (Instant::now(), 0, 0),
            stats: NetworkAudioTelemetryInfo {
                stream_id,
                sample_rate: sample_rate.into(),
                channels: channels.into(),
                frame_duration_ms: frame_ms.into(),
                ..Default::default()
            },
        });
        *self.shared.jitter.lock() = Jitter::new(0.0);
        if !self.devices {
            return Ok(());
        }
        let shared = self.shared.clone();
        let (stop, stopped) = mpsc::channel();
        #[cfg(target_os = "linux")]
        {
            // One reusable worker, one pending start. Stopping never joins
            // the driver on the UI thread, even if the driver is wedged.
            let mut worker = self.worker.lock();
            if worker.as_ref().is_none_or(|tx| tx.is_closed()) {
                let (tx, rx) = async_channel::bounded(1);
                std::thread::Builder::new()
                    .name("deskpane-audio".into())
                    .spawn(move || {
                        while let Ok(cancel) = rx.recv_blocking() {
                            B::render(&shared, &cancel);
                        }
                    })
                    .map_err(|_| -2)?;
                *worker = Some(tx);
            }
            worker
                .as_ref()
                .unwrap()
                .force_send(stopped)
                .map_err(|_| -2)?;
            *self.stop_signal.lock() = Some(stop);
        }
        #[cfg(windows)]
        {
            let thread = std::thread::Builder::new()
                .name("deskpane-audio".into())
                .spawn(move || B::render(&shared, &stopped))
                .map_err(|_| -2)?;
            *self.thread.lock() = Some((stop, thread));
        }
        Ok(())
    }

    pub fn stop(&self) {
        #[cfg(target_os = "linux")]
        self.stop_signal.lock().take();
        #[cfg(windows)]
        let thread = self.thread.lock().take();
        *self.shared.incoming.lock() = None;
        #[cfg(windows)]
        if let Some((stop, thread)) = thread {
            drop(stop);
            let _ = thread.join();
        }
        let mut output = self.shared.output.lock();
        output.clock = None;
        output.active = None;
        output.error = None;
        output.generation += 1;
    }

    pub fn set_extra_ms(&self, extra: f64) {
        let extra = if extra.is_finite() {
            extra.clamp(0.0, MAX_EXTRA_MS)
        } else {
            0.0
        };
        self.shared.jitter.lock().target = (BASE_AUDIO_TARGET_LATENCY_MS + extra) * FRAMES_PER_MS;
    }

    /// Returns the frames decoded, or zero for a packet that is not wanted.
    pub fn push(
        &self,
        is_pcm: bool,
        stream_id: u16,
        seq: u16,
        host_us: u64,
        data: &[u8],
    ) -> std::result::Result<i32, i32> {
        let mut guard = self.shared.incoming.lock();
        let incoming = guard.as_mut().ok_or(-2)?;
        if is_pcm != incoming.decoder.is_none() {
            return Err(-2);
        }
        if incoming.stats.stream_id != stream_id {
            return Ok(0);
        }
        incoming.stats.rx_packets += 1;
        incoming.window.1 += 1;
        incoming.window.2 += data.len() as u64;
        let elapsed = incoming.window.0.elapsed().as_secs_f64();
        if elapsed >= 0.5 {
            incoming.stats.rx_packets_per_sec = incoming.window.1 as f64 / elapsed;
            incoming.stats.rx_bitrate_kbps = incoming.window.2 as f64 * 8.0 / elapsed / 1000.0;
            incoming.window = (Instant::now(), 0, 0);
        }
        let packet_frames = (usize::from(incoming.stats.frame_duration_ms as u16) * 48)
            .clamp(120, MAX_PACKET_FRAMES);
        let now = Instant::now();
        if incoming
            .last_arrival
            .replace(now)
            .is_some_and(|last| now.duration_since(last) > Duration::from_secs(1))
        {
            // Sequence numbers may have wrapped meanwhile. Start over instead of
            // treating the first packets after a long pause as late.
            incoming.last_seq = None;
            incoming.last_host_us = 0;
            self.shared.output.lock().generation += 1;
        }
        if let Some(last) = incoming.last_seq {
            let ahead = seq.wrapping_sub(last);
            if ahead == 0 || ahead >= 0x8000 {
                incoming.stats.out_of_order_packets += 1;
                return Ok(0);
            }
            let missing = ahead - 1;
            incoming.stats.lost_packets += u64::from(missing);
            for _ in 0..missing.min(5) {
                self.conceal(incoming, packet_frames);
            }
        }
        incoming.last_seq = Some(seq);
        if host_us > 0
            && incoming.last_host_us > 0
            && host_us.abs_diff(incoming.last_host_us) > 150_000
        {
            // The Host rebuilt its device or stalled. Old offsets do not apply.
            self.shared.output.lock().generation += 1;
        }
        let mut pcm = vec![0.0; MAX_PACKET_FRAMES * incoming.channels];
        let decoded = match incoming.decoder.as_mut() {
            Some(decoder) => decoder.decode_float(data, &mut pcm, false).ok(),
            None => super::unpack_s16le(data, &mut pcm),
        };
        match decoded {
            Some(frames) => {
                incoming.stats.decoded_packets += 1;
                let output = self.shared.output.lock();
                let generation = output.generation;
                let mut jitter = self.shared.jitter.lock();
                jitter.write(&stereo(
                    &pcm[..frames * incoming.channels],
                    incoming.channels,
                ));
                if host_us > 0 {
                    let end = jitter.consumed + jitter.frames.len() as u64;
                    jitter.anchor = Some((end, host_us, generation));
                    incoming.last_host_us = host_us;
                }
                Ok(frames as i32)
            }
            None => {
                incoming.stats.decode_errors += 1;
                self.conceal(incoming, packet_frames);
                Err(-3)
            }
        }
    }

    fn conceal(&self, incoming: &mut Incoming, frames: usize) {
        let mut pcm = vec![0.0; frames * incoming.channels];
        // Nothing can be predicted from raw samples, so a lost PCM packet is silence.
        let concealed = match incoming.decoder.as_mut() {
            Some(decoder) => decoder.conceal_float(&mut pcm).ok(),
            None => Some(frames),
        };
        if let Some(frames) = concealed {
            let pcm = stereo(&pcm[..frames * incoming.channels], incoming.channels);
            self.shared.jitter.lock().write(&pcm);
        }
    }

    pub fn clock(&self) -> AudioClockObservation {
        let muted = self.shared.prefs.lock().silent();
        let incoming = self.shared.incoming.lock();
        let Some(stats) = incoming.as_ref().map(|i| &i.stats) else {
            return AudioClockObservation {
                is_muted: muted,
                ..Default::default()
            };
        };
        let output = self.shared.output.lock();
        let jitter = self.shared.jitter.lock();
        let (host_ts_us, mac_host_time_ns, generation) =
            output.clock.unwrap_or((0, 0, output.generation));
        AudioClockObservation {
            valid: output.clock.is_some(),
            is_active: true,
            is_muted: muted,
            has_active_signal: jitter.input_peak > 0.001,
            generation,
            host_ts_us,
            mac_host_time_ns,
            ring_latency_ms: jitter.latency_ms(),
            hw_output_latency_ms: output.latency_ms,
            drift_ppm: jitter.drift * 1e6,
            input_peak_dbfs: dbfs(jitter.input_peak),
            underrun_count: jitter.underruns,
            overrun_count: jitter.overruns,
            rx_packets: stats.rx_packets,
            lost_packets: stats.lost_packets,
        }
    }

    pub fn snapshot(&self) -> AudioSnapshot {
        let prefs = self.shared.prefs.lock().clone();
        let network = self
            .shared
            .incoming
            .lock()
            .as_ref()
            .map(|i| (i.stats.clone(), i.decoder.is_none()));
        let pcm = network.as_ref().is_some_and(|(_, pcm)| *pcm);
        let output = self.shared.output.lock();
        let jitter = self.shared.jitter.lock();
        let active = network.is_some();
        let running = active && output.active.is_some();
        let name = output
            .active
            .as_ref()
            .and_then(|id| output.devices.iter().find(|d| &d.uid == id))
            .map(|d| d.name.clone());
        let (state, status) = match (&output.error, active, running) {
            (_, false, _) => ("idle", String::new()),
            (_, _, true) => ("running", tr::playing().into()),
            (Some(error), ..) => ("error", error.clone()),
            _ => ("waiting_output", tr::waiting_output_device().into()),
        };
        AudioSnapshot {
            source_kind: match (active, pcm) {
                (false, _) => "",
                (true, true) => "network_pcm",
                (true, false) => "network_opus",
            }
            .into(),
            state_kind: state.into(),
            status_description: status,
            is_running: running,
            effective_muted: prefs.silent(),
            input_device_name: active.then(|| tr::network_audio_48k().into()),
            output_device_name: name,
            is_muted_pref: prefs.muted,
            volume: prefs.volume,
            mute_when_window_inactive: prefs.mute_when_inactive,
            input_selection_mode: "off".into(),
            output_selection_mode: if prefs.output.is_some() {
                "device"
            } else {
                "system_default"
            }
            .into(),
            output_selection_uid: prefs.output,
            default_output_device_id: output
                .devices
                .iter()
                .find(|d| Some(&d.uid) == output.default.as_ref())
                .map(|d| d.id),
            outputs: output.devices.clone(),
            telemetry: running.then(|| AudioTelemetryInfo {
                input_sample_rate: RATE.into(),
                output_sample_rate: RATE.into(),
                output_buffer_frames: output.buffer_frames,
                estimated_total_latency_ms: jitter.latency_ms() + output.latency_ms,
                input_peak_dbfs: dbfs(jitter.input_peak),
                output_peak_dbfs: dbfs(jitter.output_peak),
                has_active_input_signal: jitter.input_peak > 0.001,
                input_frames_written: jitter.written,
                output_frames_read: jitter.played,
                underrun_count: jitter.underruns,
                overrun_count: jitter.overruns,
                drift_correction_ppm: jitter.drift * 1e6,
                ..Default::default()
            }),
            network_audio: network.map(|(stats, _)| stats),
            ..Default::default()
        }
    }

    /// Listing devices can block on drivers, so it never runs on the UI thread.
    pub fn refresh_devices(&self) {
        if !self.devices {
            return;
        }
        let shared = Arc::downgrade(&self.shared);
        let _ = std::thread::Builder::new()
            .name("deskpane-audio-devices".into())
            .spawn(move || {
                if let Ok((devices, default)) = B::devices()
                    && let Some(shared) = shared.upgrade()
                {
                    let mut output = shared.output.lock();
                    output.devices = devices;
                    output.default = default;
                }
            });
    }
}

fn stereo(pcm: &[f32], channels: usize) -> Vec<f32> {
    if channels == 1 {
        pcm.iter().flat_map(|s| [*s, *s]).collect()
    } else {
        pcm.to_vec()
    }
}

fn dbfs(peak: f32) -> f64 {
    (20.0 * f64::from(peak).max(1e-6).log10()).max(-96.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn absent_consumer_is_bounded_and_reconnect_needs_new_samples() {
        let mut jitter = Jitter::new(0.0);
        let packet = tone(240);
        for _ in 0..2000 {
            jitter.write(&packet);
        }
        assert_eq!(jitter.frames.len(), MAX_BUFFERED);
        jitter.anchor = Some((480000, 10000000, 1));
        jitter.reconnect();
        assert_eq!(jitter.read(&mut [[0.; 2]; 240], 1.), None);
        assert!(jitter.anchor.is_none());
        jitter.write(&tone(1152));
        jitter.anchor = Some((1152, 100000, 2));
        assert_eq!(jitter.read(&mut [[0.; 2]; 240], 1.), Some((76000, 2)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stalled_output_cannot_block_stop_or_spawn_multiple_workers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        struct Stalled;
        impl Backend for Stalled {
            fn devices() -> Result<(Vec<AudioDeviceInfo>, Option<String>), String> {
                Ok((vec![], None))
            }
            fn render(_: &Shared, _: &mpsc::Receiver<()>) {
                RUNS.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        let p = Player::<Stalled>::default();
        p.start(true, 1, RATE, 2, 5).unwrap();
        let start = Instant::now();
        while RUNS.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(1) {
            std::thread::yield_now();
        }
        for pcm in [false, true, false, true] {
            p.stop();
            p.start(pcm, 1, RATE, 2, 5).unwrap();
        }
        p.stop();
        assert_eq!(RUNS.load(Ordering::SeqCst), 1);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    fn tone(frames: usize) -> Vec<f32> {
        (0..frames).flat_map(|_| [0.5, -0.5]).collect()
    }

    #[test]
    fn waits_for_its_target_then_plays_with_exact_timestamps() {
        let mut jitter = Jitter::new(0.0);
        let mut out = [[1.0; 2]; 480];
        jitter.write(&tone(1000));
        assert_eq!(jitter.read(&mut out, 1.0), None);
        assert!(out.iter().all(|f| *f == [0.0; 2]), "silence while priming");
        jitter.write(&tone(152));
        // 1152 frames end at Host time 100 ms, so the first began 24 ms before.
        jitter.anchor = Some((1152, 100_000, 7));
        assert_eq!(jitter.read(&mut out, 1.0), Some((76_000, 7)));
        assert!((out[400][0] - 0.5).abs() < 1e-3 && (out[400][1] + 0.5).abs() < 1e-3);
        jitter.write(&tone(480));
        let (next, _) = jitter.read(&mut out, 1.0).unwrap();
        assert!(next.abs_diff(86_000) < 100, "{next}");
    }

    #[test]
    fn underrun_fades_and_a_burst_is_trimmed() {
        let mut jitter = Jitter::new(0.0);
        let mut out = [[0.0; 2]; 1400];
        jitter.write(&tone(1200));
        jitter.read(&mut out, 1.0);
        assert_eq!(jitter.underruns, 1);
        let step = out
            .windows(2)
            .map(|w| (w[0][0] - w[1][0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.05, "no click, largest step {step}");
        jitter.write(&tone(20_000));
        jitter.read(&mut out[..480], 1.0);
        assert_eq!(jitter.overruns, 1);
        assert!(jitter.latency_ms() < 25.0);
    }

    #[test]
    fn drift_pulls_the_buffer_to_its_target_within_bounds() {
        let mut jitter = Jitter::new(0.0);
        let mut out = [[0.0; 2]; 480];
        jitter.write(&tone(2400));
        for _ in 0..3000 {
            jitter.read(&mut out, 1.0);
            jitter.write(&tone(480));
            assert!(jitter.drift.abs() <= MAX_DRIFT);
        }
        assert!(
            (jitter.smoothed - jitter.target).abs() < 60.0,
            "{}",
            jitter.smoothed
        );
        assert_eq!((jitter.underruns, jitter.overruns), (0, 0));
    }
}
