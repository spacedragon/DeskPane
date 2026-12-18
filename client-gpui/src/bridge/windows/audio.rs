//! Opus and PCM playback through shared-mode WASAPI. The jitter buffer and
//! the player are shared with Linux in `bridge::playout`.

use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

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

use super::{AudioDeviceInfo, now_ns};
use crate::bridge::playout::{self, RATE, Shared};

pub type Player = playout::Player<Wasapi>;

pub struct Wasapi;

impl playout::Backend for Wasapi {
    fn devices() -> std::result::Result<(Vec<AudioDeviceInfo>, Option<String>), String> {
        Com::new()
            .and_then(|_com| list_devices())
            .map_err(|error| error.message())
    }

    fn render(shared: &Shared, stopped: &mpsc::Receiver<()>) {
        render(shared, stopped)
    }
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
    use crate::bridge::playout::RATE;
    use std::time::Instant;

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
        let mut encoder = OpusAudioEncoder::for_codec(config, codec).unwrap();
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
