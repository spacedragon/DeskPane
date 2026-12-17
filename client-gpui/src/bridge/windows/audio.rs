//! Opus and PCM playback through shared-mode WASAPI.
//!
//! Packets are decoded on the caller's thread into a small jitter buffer. A
//! render thread resamples by at most 0.5% to hold the buffer at its target,
//! which absorbs clock drift, and reports when each sample will be heard.

use std::{
    collections::VecDeque,
    sync::{Arc, mpsc},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use mousiki::{Channels, Decoder};
use parking_lot::Mutex;
use windows::{
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Foundation::{CloseHandle, HANDLE},
        Media::{Audio::*, Multimedia::WAVE_FORMAT_IEEE_FLOAT},
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize, STGM_READ,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
    core::{HSTRING, Result},
};

use super::{
    AudioDeviceInfo, AudioSnapshot, AudioTelemetryInfo, NetworkAudioTelemetryInfo, now_ns,
};
use crate::sync::{AudioClockObservation, BASE_AUDIO_TARGET_LATENCY_MS};

const RATE: u32 = 48_000;
const FRAMES_PER_MS: f64 = RATE as f64 / 1000.0;
const MAX_EXTRA_MS: f64 = 60.0;
const MAX_DRIFT: f64 = 0.005;
/// Longest packet Opus allows.
const MAX_PACKET_FRAMES: usize = 5760;
/// Quiet to loud in 10 ms, so mute and volume changes never click.
const GAIN_STEP: f32 = 1.0 / 480.0;

/// Decoded stereo samples waiting to be played.
struct Jitter {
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
            self.frames.push_back([left, right]);
        }
        self.written += pcm.len() as u64 / 2;
    }

    fn latency_ms(&self) -> f64 {
        self.frames.len() as f64 / FRAMES_PER_MS
    }

    /// Fills `out` and returns the Host time and generation of its first frame.
    fn read(&mut self, out: &mut [[f32; 2]], gain: f32) -> Option<(u64, u64)> {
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
    output: Option<String>,
}

impl Prefs {
    fn silent(&self) -> bool {
        self.muted || (self.mute_when_inactive && !self.window_active)
    }
    fn gain(&self) -> f32 {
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

struct Shared {
    prefs: Mutex<Prefs>,
    incoming: Mutex<Option<Incoming>>,
    jitter: Mutex<Jitter>,
    output: Mutex<Output>,
}

#[derive(Default)]
struct Output {
    devices: Vec<AudioDeviceInfo>,
    default: Option<String>,
    active: Option<String>,
    error: Option<String>,
    generation: u64,
    /// Host time, local nanoseconds and generation of one audible sample.
    clock: Option<(u64, u64, u64)>,
    latency_ms: f64,
    buffer_frames: u32,
}

pub struct Player {
    shared: Arc<Shared>,
    thread: Mutex<Option<(mpsc::Sender<()>, JoinHandle<()>)>>,
}

impl Default for Player {
    fn default() -> Self {
        let player = Self {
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
            thread: Mutex::new(None),
        };
        player.refresh_devices();
        player
    }
}

impl Player {
    pub fn prefs(&self, change: impl FnOnce(&mut Prefs)) {
        change(&mut self.shared.prefs.lock());
    }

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
        let shared = self.shared.clone();
        let (stop, stopped) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("deskpane-audio".into())
            .spawn(move || render(&shared, &stopped))
            .map_err(|_| -2)?;
        *self.thread.lock() = Some((stop, thread));
        Ok(())
    }

    pub fn stop(&self) {
        let thread = self.thread.lock().take();
        *self.shared.incoming.lock() = None;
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
            None => super::super::unpack_s16le(data, &mut pcm),
        };
        match decoded {
            Some(frames) => {
                incoming.stats.decoded_packets += 1;
                let generation = self.shared.output.lock().generation;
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
            (_, _, true) => ("running", "正在播放".into()),
            (Some(error), ..) => ("error", error.clone()),
            _ => ("waiting_output", "等待输出设备".into()),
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
            input_device_name: active.then(|| "网络音频 48kHz".into()),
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
        let shared = Arc::downgrade(&self.shared);
        let _ = std::thread::Builder::new()
            .name("deskpane-audio-devices".into())
            .spawn(move || {
                if let Ok((devices, default)) = Com::new().and_then(|_com| list_devices())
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

struct Com;
impl Com {
    fn new() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0.cast()));
        Ok(text)
    }
}

fn default_id() -> Option<String> {
    let device = unsafe {
        enumerator()
            .ok()?
            .GetDefaultAudioEndpoint(eRender, eConsole)
    };
    device_id(&device.ok()?).ok()
}

fn list_devices() -> Result<(Vec<AudioDeviceInfo>, Option<String>)> {
    unsafe {
        let list = enumerator()?.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut devices = Vec::new();
        for index in 0..list.GetCount()? {
            let device = list.Item(index)?;
            let name = device
                .OpenPropertyStore(STGM_READ)
                .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
                .map(|value| value.to_string())
                .unwrap_or_default();
            devices.push(AudioDeviceInfo {
                id: index + 1,
                uid: device_id(&device)?,
                name,
                output_channels: 2,
                nominal_sample_rate: RATE.into(),
                ..Default::default()
            });
        }
        Ok((devices, default_id()))
    }
}

/// Keeps a device open until told to stop, following changes of selection.
fn render(shared: &Shared, stopped: &mpsc::Receiver<()>) {
    let Ok(_com) = Com::new() else { return };
    let stopping = || stopped.try_recv() == Err(mpsc::TryRecvError::Disconnected);
    while !stopping() {
        let selected = shared.prefs.lock().output.clone();
        // A chosen device that is unplugged falls back to the default, as on macOS.
        let result = Stream::open(selected.as_deref())
            .or_else(|error| match selected {
                Some(_) => Stream::open(None),
                None => Err(error),
            })
            .and_then(|stream| {
                {
                    let mut output = shared.output.lock();
                    output.active = Some(stream.id.clone());
                    output.buffer_frames = stream.buffer_frames;
                    output.error = None;
                    output.generation += 1;
                }
                stream.run(shared, &selected, &stopping)
            });
        {
            let mut output = shared.output.lock();
            output.active = None;
            output.clock = None;
            if let Err(error) = &result {
                tracing::warn!(%error, "audio output stopped");
                output.error = Some(error.message());
            }
        }
        if result.is_err() {
            let _ = stopped.recv_timeout(Duration::from_millis(500));
        }
    }
}

struct Stream {
    id: String,
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    clock_rate: f64,
    buffer_frames: u32,
    ready: HANDLE,
}

impl Stream {
    fn open(id: Option<&str>) -> Result<Self> {
        unsafe {
            let enumerator = enumerator()?;
            let device = match id {
                Some(id) => enumerator.GetDevice(&HSTRING::from(id))?,
                None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
            };
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
                nChannels: 2,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000,
                0,
                &format,
                None,
            )?;
            let render = client.GetService()?;
            let clock: IAudioClock = client.GetService()?;
            let stream = Self {
                id: device_id(&device)?,
                clock_rate: clock.GetFrequency()? as f64,
                buffer_frames: client.GetBufferSize()?,
                ready: CreateEventW(None, false, false, None)?,
                client,
                render,
                clock,
            };
            stream.client.SetEventHandle(stream.ready)?;
            Ok(stream)
        }
    }

    /// Ends normally when the output must change or playback stops.
    fn run(
        &self,
        shared: &Shared,
        selected: &Option<String>,
        stopping: &dyn Fn() -> bool,
    ) -> Result<()> {
        let mut submitted = 0u64;
        let mut checked = Instant::now();
        unsafe { self.client.Start()? };
        while !stopping() {
            unsafe {
                WaitForSingleObject(self.ready, 100);
                let free = self.buffer_frames - self.client.GetCurrentPadding()?;
                if free > 0 {
                    let buffer = self.render.GetBuffer(free)?;
                    let frames =
                        std::slice::from_raw_parts_mut(buffer.cast::<[f32; 2]>(), free as usize);
                    let gain = shared.prefs.lock().gain();
                    let stamp = shared.jitter.lock().read(frames, gain);
                    self.render.ReleaseBuffer(free, 0)?;
                    let heard = self.heard_at(submitted)?;
                    submitted += u64::from(free);
                    let mut output = shared.output.lock();
                    output.latency_ms = heard.saturating_sub(now_ns()) as f64 / 1e6;
                    output.clock = stamp.map(|(host, generation)| (host, heard, generation));
                }
            }
            if checked.elapsed() >= Duration::from_secs(1) {
                checked = Instant::now();
                let current = shared.prefs.lock().output.clone();
                if current != *selected
                    || (selected.is_none() && default_id().is_some_and(|id| id != self.id))
                {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// When the device plays the given frame, on the `now_ns` clock.
    fn heard_at(&self, frame: u64) -> Result<u64> {
        let (mut position, mut measured) = (0, 0);
        unsafe { self.clock.GetPosition(&mut position, Some(&mut measured))? };
        let ahead = frame as f64 / f64::from(RATE) - position as f64 / self.clock_rate;
        // The position is measured in units of 100 ns of the performance counter.
        Ok((measured as f64 * 100.0 + ahead * 1e9) as u64)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.ready);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Plays encoded silence, also muted, so it is never heard.
    #[test]
    #[ignore = "needs a real output device"]
    fn silence_on_the_default_device_advances_the_clock() {
        plays_silence(deskpane_protocol::AudioCodec::Opus);
        plays_silence(deskpane_protocol::AudioCodec::PcmS16le);
    }

    fn plays_silence(codec: deskpane_protocol::AudioCodec) {
        use deskpane_media_win::{OpusAudioEncoder, OpusEncoderConfig};
        let is_pcm = codec == deskpane_protocol::AudioCodec::PcmS16le;
        let player = Player::default();
        player.prefs(|p| p.muted = true);
        player.start(is_pcm, 1, RATE, 2, 5).unwrap();
        let config = OpusEncoderConfig {
            stream_id: 1,
            sample_rate: RATE,
            channels: 2,
            frame_duration_ms: 5,
            bitrate_bps: 128_000,
        };
        let mut encoder = OpusAudioEncoder::for_codec(config, codec)
        .unwrap();
        let pcm = [0.0; 480];
        let (begin, mut seq, mut frames) = (Instant::now(), 0u16, Vec::new());
        let mut clocks = Vec::new();
        while begin.elapsed().as_millis() < 3000 {
            // Real time, caught up after every coarse sleep.
            while begin.elapsed().as_millis() >= u128::from(seq) * 5 {
                let host_us = u64::from(seq) * 5000 + 1_000_000;
                encoder
                    .push_interleaved_pcm(&pcm, host_us, &mut frames)
                    .unwrap();
                for frame in frames.drain(..) {
                    player
                        .push(is_pcm, 1, seq, frame.capture_ts_us, &frame.payload)
                        .unwrap();
                }
                seq += 1;
            }
            let clock = player.clock();
            if clock.valid {
                clocks.push(clock);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let snapshot = player.snapshot();
        player.stop();
        assert_eq!(snapshot.state_kind, "running", "{snapshot:?}");
        assert!(snapshot.effective_muted);
        let network = snapshot.network_audio.unwrap();
        assert_eq!((network.decode_errors, network.lost_packets), (0, 0));
        // The second half is past the start-up of the device.
        let (a, b) = (&clocks[clocks.len() / 2], clocks.last().unwrap());
        let host = (b.host_ts_us - a.host_ts_us) as f64 / 1e3;
        let local = (b.mac_host_time_ns - a.mac_host_time_ns) as f64 / 1e6;
        println!(
            "host {host:.1} ms, device {local:.1} ms, device latency {:.1} ms, buffer {:.1} ms, underruns {}, overruns {}",
            b.hw_output_latency_ms, b.ring_latency_ms, b.underrun_count, b.overrun_count
        );
        assert!(host > 1000.0 && (host - local).abs() < 30.0);
        assert!(!b.has_active_signal && b.hw_output_latency_ms > 0.0);
        assert!(!player.snapshot().is_running);
    }
}
