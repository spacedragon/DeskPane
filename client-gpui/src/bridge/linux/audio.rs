//! Opus and PCM playback through PulseAudio's simple API, which PipeWire
//! also serves. The jitter buffer and the player are shared with Windows in
//! `bridge::playout`.
//!
//! libpulse-simple is opened at run time, like every desktop library of this
//! program, so a computer without it still starts and only has no sound.
//! Playback always goes to the system default output, which the desktop's
//! sound settings choose.

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    sync::{OnceLock, mpsc},
    time::Duration,
};

use super::{AudioDeviceInfo, now_ns};
use crate::bridge::playout::{self, RATE, Shared};

pub type Player = playout::Player<Pulse>;

pub struct Pulse;

/// The one output that the simple API can address.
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
            name: "System default output".into(),
            output_channels: 2,
            nominal_sample_rate: RATE.into(),
            ..Default::default()
        };
        Ok((vec![device], Some(DEFAULT.into())))
    }

    fn render(shared: &Shared, stopped: &mpsc::Receiver<()>) {
        let stopping = || stopped.try_recv() == Err(mpsc::TryRecvError::Disconnected);
        while !stopping() {
            let result = Stream::open().and_then(|stream| {
                {
                    let mut output = shared.output.lock();
                    output.active = Some(DEFAULT.into());
                    output.buffer_frames = RATE / 1000 * BUFFER_MS;
                    output.error = None;
                    output.generation += 1;
                }
                stream.run(shared, &stopping)
            });
            {
                let mut output = shared.output.lock();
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
const PA_STREAM_PLAYBACK: c_int = 1;
/// `(uint32_t) -1`: the server's default for a buffer attribute.
const SERVER_DEFAULT: u32 = u32::MAX;

/// The functions of libpulse-simple.h, and `pa_strerror` from libpulse.
struct Library {
    new: unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        c_int,
        *const c_char,
        *const c_char,
        *const SampleSpec,
        *const c_void,
        *const BufferAttr,
        *mut c_int,
    ) -> *mut c_void,
    write: unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int,
    latency: unsafe extern "C" fn(*mut c_void, *mut c_int) -> u64,
    free: unsafe extern "C" fn(*mut c_void),
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

fn library() -> Result<&'static Library, String> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            // SAFETY: a valid C string. The library stays loaded.
            let handle = unsafe {
                libc::dlopen(
                    c"libpulse-simple.so.0".as_ptr(),
                    libc::RTLD_NOW | libc::RTLD_LOCAL,
                )
            };
            if handle.is_null() {
                return None;
            }
            let symbol = |name: &CStr| {
                // SAFETY: a handle from dlopen. Dependencies such as libpulse are searched too.
                let address = unsafe { libc::dlsym(handle, name.as_ptr()) };
                (!address.is_null()).then_some(address)
            };
            // SAFETY: each type is the prototype of the named function.
            unsafe {
                Some(Library {
                    new: std::mem::transmute(symbol(c"pa_simple_new")?),
                    write: std::mem::transmute(symbol(c"pa_simple_write")?),
                    latency: std::mem::transmute(symbol(c"pa_simple_get_latency")?),
                    free: std::mem::transmute(symbol(c"pa_simple_free")?),
                    strerror: std::mem::transmute(symbol(c"pa_strerror")?),
                })
            }
        })
        .as_ref()
        .ok_or_else(|| "PulseAudio or PipeWire client library unavailable".into())
}

fn describe(library: &Library, error: c_int) -> String {
    // SAFETY: pa_strerror returns a static string or NULL.
    let text = unsafe { (library.strerror)(error) };
    if text.is_null() {
        format!("Audio server error {error}")
    } else {
        // SAFETY: a NUL-terminated static string.
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    }
}

struct Stream {
    library: &'static Library,
    handle: *mut c_void,
}

impl Stream {
    fn open() -> Result<Self, String> {
        let library = library()?;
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
        let mut error = 0;
        // SAFETY: valid strings and structures that outlive the call. NULL
        // server, device and channel map select the defaults.
        let handle = unsafe {
            (library.new)(
                std::ptr::null(),
                c"DeskPane".as_ptr(),
                PA_STREAM_PLAYBACK,
                std::ptr::null(),
                c"Remote audio".as_ptr(),
                &spec,
                std::ptr::null(),
                &attr,
                &mut error,
            )
        };
        if handle.is_null() {
            return Err(describe(library, error));
        }
        Ok(Self { library, handle })
    }

    /// Ends normally when playback stops.
    fn run(&self, shared: &Shared, stopping: &dyn Fn() -> bool) -> Result<(), String> {
        let mut frames = [[0f32; 2]; CHUNK];
        while !stopping() {
            let mut error = 0;
            // The time until a sample written now is heard.
            // SAFETY: a stream from pa_simple_new.
            let latency_us = unsafe { (self.library.latency)(self.handle, &mut error) };
            if latency_us == u64::MAX {
                return Err(describe(self.library, error));
            }
            let heard = now_ns() + latency_us * 1000;
            let gain = shared.prefs.lock().gain();
            let stamp = shared.jitter.lock().read(&mut frames, gain);
            // Blocks while the server's buffer is full, which paces this loop.
            // SAFETY: the buffer outlives the call and has the stated size.
            let written = unsafe {
                (self.library.write)(
                    self.handle,
                    frames.as_ptr().cast(),
                    std::mem::size_of_val(&frames),
                    &mut error,
                )
            };
            if written < 0 {
                return Err(describe(self.library, error));
            }
            let mut output = shared.output.lock();
            output.latency_ms = latency_us as f64 / 1000.0;
            output.clock = stamp.map(|(host, generation)| (host, heard, generation));
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: a stream from pa_simple_new, freed once.
        unsafe { (self.library.free)(self.handle) };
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
