//! Opus and PCM playback through PulseAudio's asynchronous API, which PipeWire
//! also serves. The jitter buffer and the player are shared with Windows in
//! `bridge::playout`.
//!
//! libpulse is opened at run time, like every desktop library of this
//! program, so a computer without it still starts and only has no sound.
//! Playback always goes to the system default output, which the desktop's
//! sound settings choose.

use std::{
    ffi::{c_char, c_int, c_void},
    sync::{OnceLock, mpsc},
    time::Duration,
};

use super::{AudioDeviceInfo, now_ns};
use crate::bridge::playout::{self, RATE, Shared};

pub type Player = playout::Player<Pulse>;

pub struct Pulse;

/// The one output that the asynchronous API can address.
const DEFAULT: &str = "default";
/// Frames written at a time: one 5 ms network packet.
const CHUNK: usize = 240;
/// Audio the server holds ahead of the speaker, as WASAPI's 20 ms buffer.
const BUFFER_MS: u32 = 20;

impl playout::Backend for Pulse {
    fn devices() -> Result<(Vec<AudioDeviceInfo>, Option<String>), String> {
        library()?;
        let device = AudioDeviceInfo {
            id: 1,
            uid: DEFAULT.into(),
            name: deskpane_i18n::system_default().into(),
            output_channels: 2,
            nominal_sample_rate: RATE.into(),
            ..Default::default()
        };
        Ok((vec![device], Some(DEFAULT.into())))
    }

    fn render(shared: &Shared, stopped: &mpsc::Receiver<()>) {
        let stopping = || stopped.try_recv() == Err(mpsc::TryRecvError::Disconnected);
        while !stopping() {
            let result = Stream::open().and_then(|stream| stream.run(shared, stopped));
            {
                let mut output = shared.output.lock();
                if stopping() {
                    break;
                }
                output.active = None;
                output.clock = None;
                if let Err(error) = &result {
                    tracing::warn!(%error, "audio output stopped");
                    output.error = Some(error.clone());
                }
            }
            if result.is_err() {
                let _ = stopped.recv_timeout(Duration::from_millis(500));
            }
        }
    }
}

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

const PA_SAMPLE_FLOAT32LE: c_int = 5;

/// `(uint32_t) -1`: the server's default for a buffer attribute.
const SERVER_DEFAULT: u32 = u32::MAX;

type Handle = *mut c_void;
type Status = unsafe extern "C" fn(Handle) -> c_int;
type Free = unsafe extern "C" fn(Handle);

// Keep the PulseAudio C prototypes next to the dynamically resolved symbols.
macro_rules! pulse {
    ($($name:ident: $ty:ty),+ $(,)?) => {
        struct Library { $($name: $ty),+ }
        impl Library {
            fn load() -> Option<Self> {
                // SAFETY: use libpulse's stable C ABI. The handle stays
                // loaded for the lifetime of all returned function pointers.
                unsafe {
                    let lib = libc::dlopen(c"libpulse.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                    if lib.is_null() { return None; }
                    Some(Self { $($name: {
                        let address = libc::dlsym(lib, concat!(stringify!($name), "\0").as_ptr().cast());
                        if address.is_null() { return None; }
                        std::mem::transmute::<Handle, $ty>(address)
                    }),+ })
                }
            }
        }
    }
}

pulse! {
    pa_mainloop_new: unsafe extern "C" fn() -> Handle,
    pa_mainloop_get_api: unsafe extern "C" fn(Handle) -> Handle,
    pa_mainloop_iterate: unsafe extern "C" fn(Handle, c_int, *mut c_int) -> c_int,
    pa_mainloop_free: Free,
    pa_context_new: unsafe extern "C" fn(Handle, *const c_char) -> Handle,
    pa_context_connect: unsafe extern "C" fn(Handle, *const c_char, u32, Handle) -> c_int,
    pa_context_get_state: Status,
    pa_context_disconnect: Free,
    pa_context_unref: Free,
    pa_stream_new: unsafe extern "C" fn(Handle, *const c_char, *const SampleSpec, Handle) -> Handle,
    pa_stream_connect_playback: unsafe extern "C" fn(Handle, *const c_char, *const BufferAttr, u32, Handle, Handle) -> c_int,
    pa_stream_get_state: Status,
    pa_stream_writable_size: unsafe extern "C" fn(Handle) -> usize,
    pa_stream_write: unsafe extern "C" fn(Handle, *const c_void, usize, Option<Free>, i64, c_int) -> c_int,
    pa_stream_get_latency: unsafe extern "C" fn(Handle, *mut u64, *mut c_int) -> c_int,
    pa_stream_disconnect: Status,
    pa_stream_unref: Free,
}

fn library() -> Result<&'static Library, String> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY
        .get_or_init(Library::load)
        .as_ref()
        .ok_or_else(|| "PulseAudio client library unavailable".into())
}

struct Stream {
    api: &'static Library,
    mainloop: Handle,
    context: Handle,
    stream: Handle,
}

impl Stream {
    fn open() -> Result<Self, String> {
        let api = library()?;
        // SAFETY: all handles are owned by one worker and checked before
        // use. No callbacks are registered. Drop frees partial construction.
        unsafe {
            let mainloop = (api.pa_mainloop_new)();
            if mainloop.is_null() {
                return Err("Cannot allocate PulseAudio main loop".into());
            }
            let context =
                (api.pa_context_new)((api.pa_mainloop_get_api)(mainloop), c"DeskPane".as_ptr());
            let output = Self {
                api,
                mainloop,
                context,
                stream: std::ptr::null_mut(),
            };
            // PA_CONTEXT_NOAUTOSPAWN: use an existing server only.
            if context.is_null()
                || (api.pa_context_connect)(context, std::ptr::null(), 1, std::ptr::null_mut()) < 0
            {
                return Err("Cannot connect to PulseAudio".into());
            }
            Ok(output)
        }
    }

    fn connect_stream(&mut self) -> Result<(), String> {
        let spec = SampleSpec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: RATE,
            channels: 2,
        };
        let attr = BufferAttr {
            maxlength: SERVER_DEFAULT,
            tlength: RATE / 1000 * BUFFER_MS * 8,
            prebuf: SERVER_DEFAULT,
            minreq: SERVER_DEFAULT,
            fragsize: SERVER_DEFAULT,
        };
        // PA_STREAM_INTERPOLATE_TIMING | PA_STREAM_AUTO_TIMING_UPDATE
        const TIMING: u32 = 0x0002 | 0x0008;
        // SAFETY: called once on a ready context. The server copies the
        // sample spec and attributes. Null pointers select the defaults.
        unsafe {
            self.stream = (self.api.pa_stream_new)(
                self.context,
                c"Remote audio".as_ptr(),
                &spec,
                std::ptr::null_mut(),
            );
            if self.stream.is_null()
                || (self.api.pa_stream_connect_playback)(
                    self.stream,
                    std::ptr::null(),
                    &attr,
                    TIMING,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ) < 0
            {
                return Err("Cannot open PulseAudio playback".into());
            }
        }
        Ok(())
    }

    fn run(mut self, shared: &Shared, stopped: &mpsc::Receiver<()>) -> Result<(), String> {
        let mut started = false;
        let mut progress = std::time::Instant::now();
        let mut frames = [[0f32; 2]; CHUNK];
        let bytes = std::mem::size_of_val(&frames);
        let api = self.api;
        let stopping = || stopped.try_recv() == Err(mpsc::TryRecvError::Disconnected);
        while !stopping() {
            if progress.elapsed() >= Duration::from_secs(3) {
                return Err("PulseAudio output timed out".into());
            }
            // SAFETY: nonblocking iteration on the owning thread. Context
            // states 4/5 are READY/FAILED, stream states 2/3 READY/FAILED.
            let writable = unsafe {
                if (api.pa_mainloop_iterate)(self.mainloop, 0, std::ptr::null_mut()) < 0 {
                    return Err("PulseAudio main loop stopped".into());
                }
                match (api.pa_context_get_state)(self.context) {
                    4 if self.stream.is_null() => self.connect_stream()?,
                    5.. => return Err("PulseAudio disconnected".into()),
                    _ => {}
                }
                if self.stream.is_null() {
                    0
                } else {
                    match (api.pa_stream_get_state)(self.stream) {
                        2 => (api.pa_stream_writable_size)(self.stream),
                        3.. => return Err("PulseAudio playback disconnected".into()),
                        _ => 0,
                    }
                }
            };
            if writable == usize::MAX {
                return Err("PulseAudio write failed".into());
            }
            if writable < bytes {
                let _ = stopped.recv_timeout(Duration::from_millis(1));
                continue;
            }
            if !started {
                let mut output = shared.output.lock();
                if stopping() {
                    break;
                }
                shared.jitter.lock().reconnect();
                output.active = Some(DEFAULT.into());
                output.buffer_frames = RATE / 1000 * BUFFER_MS;
                output.clock = None;
                output.error = None;
                output.generation += 1;
                started = true;
            }
            let mut latency = 0;
            let mut negative = 0;
            // SAFETY: the timing query reads cached data and both out
            // parameters are writable. No receipt until timing is available.
            let timed = unsafe {
                (api.pa_stream_get_latency)(self.stream, &mut latency, &mut negative) == 0
                    && negative == 0
            };
            let heard = now_ns().saturating_add(latency.saturating_mul(1000));
            let gain = shared.prefs.lock().gain();
            let stamp = {
                let mut jitter = shared.jitter.lock();
                if stopping() {
                    break;
                }
                jitter.read(&mut frames, gain)
            };
            // SAFETY: enough writable space was observed above. A null
            // free callback asks PulseAudio to copy the samples immediately.
            if unsafe {
                (api.pa_stream_write)(self.stream, frames.as_ptr().cast(), bytes, None, 0, 0)
            } < 0
            {
                return Err("PulseAudio write failed".into());
            }
            progress = std::time::Instant::now();
            let mut output = shared.output.lock();
            if stopping() {
                break;
            }
            output.latency_ms = latency as f64 / 1000.0;
            output.clock = stamp
                .filter(|(_, generation)| timed && *generation == output.generation)
                .map(|(host, generation)| (host, heard, generation));
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: release every initialized object in reverse order.
        unsafe {
            if !self.stream.is_null() {
                (self.api.pa_stream_disconnect)(self.stream);
                (self.api.pa_stream_unref)(self.stream);
            }
            if !self.context.is_null() {
                (self.api.pa_context_disconnect)(self.context);
                (self.api.pa_context_unref)(self.context);
            }
            (self.api.pa_mainloop_free)(self.mainloop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::playout::Backend;
    use std::time::Instant;

    /// Plays encoded silence, also muted, so it is never heard.
    #[test]
    #[ignore = "needs a PulseAudio or PipeWire server"]
    fn silence_on_the_default_output_advances_the_clock() {
        for codec in [
            deskpane_protocol::AudioCodec::Opus,
            deskpane_protocol::AudioCodec::PcmS16le,
        ] {
            play(codec);
        }
    }

    fn play(codec: deskpane_protocol::AudioCodec) {
        let is_pcm = codec == deskpane_protocol::AudioCodec::PcmS16le;
        use deskpane_media_win::{OpusAudioEncoder, OpusEncoderConfig};
        assert!(Pulse::devices().is_ok());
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
        let (begin, mut seq, mut frames, mut clocks) =
            (Instant::now(), 0u16, Vec::new(), Vec::new());
        while begin.elapsed().as_millis() < 3000 {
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
            std::thread::sleep(Duration::from_millis(5));
        }
        let snapshot = player.snapshot();
        player.stop();
        assert_eq!(snapshot.state_kind, "running", "{snapshot:?}");
        assert!(!clocks.is_empty(), "{snapshot:?}");
        let (a, b) = (&clocks[clocks.len() / 2], clocks.last().unwrap());
        let host = (b.host_ts_us - a.host_ts_us) as f64 / 1e3;
        let local = (b.mac_host_time_ns - a.mac_host_time_ns) as f64 / 1e6;
        println!(
            "host {host:.1} ms, device {local:.1} ms, device latency {:.1} ms, buffer {:.1} ms, underruns {}",
            b.hw_output_latency_ms, b.ring_latency_ms, b.underrun_count
        );
        assert!(host > 1000.0 && (host - local).abs() < 30.0);
    }
}
