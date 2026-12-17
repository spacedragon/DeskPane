use deskpane_protocol::{
    AudioCodec, AUDIO_CHANNELS, AUDIO_DEFAULT_BITRATE_BPS, AUDIO_FRAME_DURATION_MS,
    AUDIO_SAMPLE_RATE_HZ, BROADCAST_STREAM_ID, MAX_AUDIO_DATAGRAM_PAYLOAD_BYTES,
};
use mousiki::{Application, Bandwidth, Bitrate, Channels, Encoder, FrameDuration};

use super::{AudioCaptureError, EncodedAudioFrame};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusEncoderConfig {
    pub stream_id: u16,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_duration_ms: u16,
    pub bitrate_bps: u32,
}

impl Default for OpusEncoderConfig {
    fn default() -> Self {
        Self {
            stream_id: BROADCAST_STREAM_ID,
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_duration_ms: AUDIO_FRAME_DURATION_MS,
            bitrate_bps: AUDIO_DEFAULT_BITRATE_BPS,
        }
    }
}

/// Pure-Rust low-latency Opus encoder (`mousiki`, RFC 6716 / `OPUS_APPLICATION_RESTRICTED_LOWDELAY`)
/// accumulating arbitrary WASAPI PCM chunks into exact 5 ms (240 samples/ch @ 48 kHz) stereo frames.
///
/// Zero external C/C++ build dependencies and zero runtime DLLs across `x86_64-pc-windows-msvc`,
/// `aarch64-pc-windows-msvc`, and macOS test hosts.
pub struct OpusAudioEncoder {
    encoder: Option<Encoder>,
    config: OpusEncoderConfig,
    frame_samples_per_ch: usize,
    frame_duration_us: u64,
    fifo: Vec<f32>,
    packet_scratch: Vec<u8>,
}

impl OpusAudioEncoder {
    pub fn new(config: OpusEncoderConfig) -> Result<Self, AudioCaptureError> {
        Self::for_codec(config, AudioCodec::Opus)
    }

    pub fn for_codec(
        config: OpusEncoderConfig,
        codec: AudioCodec,
    ) -> Result<Self, AudioCaptureError> {
        if codec == AudioCodec::PcmS16le && (config.channels != 2 || config.frame_duration_ms != 5)
        {
            return Err(AudioCaptureError::InitFailed("invalid PCM format".into()));
        }
        if config.sample_rate != 48_000 {
            return Err(AudioCaptureError::InitFailed(format!(
                "unsupported Opus sample rate {} Hz (expected 48000 Hz)",
                config.sample_rate
            )));
        }
        let channels = match config.channels {
            1 => Channels::Mono,
            2 => Channels::Stereo,
            other => {
                return Err(AudioCaptureError::InitFailed(format!(
                    "unsupported Opus channel count {other} (expected 1 or 2)"
                )));
            }
        };
        let (frame_duration, frame_samples_per_ch) = match config.frame_duration_ms {
            5 => (FrameDuration::Ms5, 240usize),
            10 => (FrameDuration::Ms10, 480usize),
            20 => (FrameDuration::Ms20, 960usize),
            other => {
                return Err(AudioCaptureError::InitFailed(format!(
                    "unsupported Opus frame duration {other} ms (expected 5, 10, or 20)"
                )));
            }
        };

        let bitrate = config.bitrate_bps.clamp(32_000, 320_000) as i32;
        let encoder = if codec == AudioCodec::PcmS16le {
            None
        } else {
            Some(
                Encoder::builder(config.sample_rate, channels, Application::LowDelay)
                    .bitrate(Bitrate::Bits(bitrate))
                    .max_bandwidth(Bandwidth::Fullband)
                    .frame_duration(frame_duration)
                    .vbr(true)
                    .vbr_constraint(true)
                    .inband_fec(false)
                    // Keep DTX disabled so steady 5 ms packets keep macOS SPSC PI drift loop locked
                    // during silence and resume with 0 underruns.
                    .dtx(false)
                    .complexity(5)
                    .build()
                    .map_err(|e| {
                        AudioCaptureError::InitFailed(format!("mousiki encoder init: {e:?}"))
                    })?,
            )
        };

        Ok(Self {
            encoder,
            config,
            frame_samples_per_ch,
            frame_duration_us: u64::from(config.frame_duration_ms) * 1_000,
            fifo: Vec::with_capacity(frame_samples_per_ch * usize::from(config.channels) * 8),
            packet_scratch: vec![0u8; MAX_AUDIO_DATAGRAM_PAYLOAD_BYTES],
        })
    }

    pub fn config(&self) -> OpusEncoderConfig {
        self.config
    }

    pub fn frame_samples_per_channel(&self) -> usize {
        self.frame_samples_per_ch
    }

    pub fn queued_frames(&self) -> usize {
        self.fifo.len() / usize::from(self.config.channels)
    }

    /// Appends interleaved Float32 PCM samples and emits zero or more exact-sized Opus frames.
    pub fn push_interleaved_pcm(
        &mut self,
        samples: &[f32],
        chunk_end_ts_us: u64,
        out: &mut Vec<EncodedAudioFrame>,
    ) -> Result<(), AudioCaptureError> {
        let ch = usize::from(self.config.channels);
        if samples.is_empty() || !samples.len().is_multiple_of(ch) {
            return Ok(());
        }

        // Sanitize non-finite values before feeding into Opus.
        self.fifo.reserve(samples.len());
        for &s in samples {
            let clean = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.fifo.push(clean);
        }

        let frame_floats = self.frame_samples_per_ch * ch;
        let frames_ready = self.fifo.len() / frame_floats;
        if frames_ready == 0 {
            return Ok(());
        }

        let mut consumed = 0usize;
        for frame_idx in 0..frames_ready {
            let slice = &self.fifo[consumed..consumed + frame_floats];
            let mut peak = 0.0f32;
            for &s in slice {
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }

            let (codec, encoded_len) = if let Some(encoder) = self.encoder.as_mut() {
                (
                    AudioCodec::Opus,
                    encoder
                        .encode_float(slice, &mut self.packet_scratch)
                        .map_err(|e| {
                            AudioCaptureError::EncodeFailed(format!("mousiki encode_float: {e:?}"))
                        })?,
                )
            } else {
                for (dst, sample) in self.packet_scratch.as_chunks_mut::<2>().0.iter_mut().zip(slice) {
                    dst.copy_from_slice(&((*sample * 32768.0).round() as i16).to_le_bytes());
                }
                (AudioCodec::PcmS16le, slice.len() * 2)
            };

            if encoded_len > 0 {
                let remaining_after = (frames_ready - 1 - frame_idx) as u64;
                let tail_us = (self.fifo.len() % frame_floats / ch) as u64 * 1_000_000
                    / self.config.sample_rate as u64;
                let frame_ts_us = chunk_end_ts_us
                    .saturating_sub(remaining_after * self.frame_duration_us + tail_us);
                out.push(EncodedAudioFrame {
                    stream_id: self.config.stream_id,
                    codec,
                    capture_ts_us: frame_ts_us,
                    sample_rate: self.config.sample_rate,
                    channels: self.config.channels,
                    frame_samples_per_channel: self.frame_samples_per_ch as u16,
                    payload: self.packet_scratch[..encoded_len].to_vec(),
                    input_peak_linear: peak,
                });
            }
            consumed += frame_floats;
        }

        if consumed > 0 {
            self.fifo.drain(..consumed);
        }
        Ok(())
    }

    pub fn clear_pending(&mut self) {
        self.fifo.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mousiki::Decoder;

    #[test]
    fn pcm_exact_including_fifo_tail() {
        let mut enc =
            OpusAudioEncoder::for_codec(OpusEncoderConfig::default(), AudioCodec::PcmS16le)
                .unwrap();
        let samples: Vec<i16> = (i16::MIN..=i16::MAX)
            .chain(std::iter::repeat_n(0, 320))
            .collect();
        let mut out = vec![];
        let floats: Vec<_> = samples.iter().map(|&v| v as f32 / 32768.).collect();
        enc.push_interleaved_pcm(&floats[..240], 2500, &mut out)
            .unwrap();
        enc.push_interleaved_pcm(&floats[240..], 686000, &mut out)
            .unwrap();
        for (n, pkt) in out.iter().enumerate() {
            assert_eq!(pkt.capture_ts_us, 5000 * (n as u64 + 1));
            assert_eq!(pkt.payload.len(), 960);
            let h = deskpane_protocol::MediaDatagramHeader::audio_datagram(
                pkt.codec,
                1,
                n as u16,
                pkt.capture_ts_us as u32,
                960,
            );
            let buf = h.encode_packet(&pkt.payload).unwrap();
            let (rx, data) = deskpane_protocol::MediaDatagramHeader::decode_packet(&buf).unwrap();
            assert!(rx.valid_audio(data.len()));
            assert!(!rx.valid_audio(959));
            for (v, raw) in samples[n * 480..].iter().zip(data.as_chunks::<2>().0.iter()) {
                assert_eq!(*v, i16::from_le_bytes([raw[0], raw[1]]));
            }
        }
        assert_eq!(out.len(), 137);
    }

    #[test]
    fn encodes_5ms_48khz_stereo_sine_and_decodes_cleanly() {
        let mut enc = OpusAudioEncoder::new(OpusEncoderConfig::default()).unwrap();
        let mut dec = Decoder::new(48_000, Channels::Stereo).unwrap();

        // Generate 100 ms (4800 stereo frames = 20 x 5ms packets) of 440 Hz stereo sine wave at -6 dBFS.
        let total_frames = 4_800usize;
        let amp = 0.5f32;
        let mut pcm = Vec::with_capacity(total_frames * 2);
        for i in 0..total_frames {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0;
            let sample = amp * phase.sin();
            pcm.push(sample);
            pcm.push(sample);
        }

        // Feed in irregular chunks (e.g. 480 frames = 10ms WASAPI periods, plus odd split) to test FIFO slicing.
        let mut packets = Vec::new();
        let mut offset = 0usize;
        let chunk_sizes = [320usize, 160, 480, 480, 960, 480, 480, 480, 480, 480];
        let mut ts = 10_000u64;
        for &n in &chunk_sizes {
            let floats = n * 2;
            enc.push_interleaved_pcm(&pcm[offset..offset + floats], ts, &mut packets)
                .unwrap();
            offset += floats;
            ts += (n as u64 * 1_000_000) / 48_000;
        }
        assert_eq!(offset, pcm.len());
        assert_eq!(enc.queued_frames(), 0);
        assert_eq!(packets.len(), 20);

        let mut decoded_all = Vec::new();
        let mut dec_buf = vec![0.0f32; 240 * 2];
        for pkt in &packets {
            assert_eq!(pkt.frame_samples_per_channel, 240);
            assert!(
                !pkt.payload.is_empty() && pkt.payload.len() <= 240,
                "5ms 128kbps Opus packet should be compact, got {} bytes",
                pkt.payload.len()
            );
            assert!(pkt.input_peak_linear > 0.45);
            let out_frames = dec.decode_float(&pkt.payload, &mut dec_buf, false).unwrap();
            assert_eq!(out_frames, 240);
            decoded_all.extend_from_slice(&dec_buf[..out_frames * 2]);
        }

        // After encoder/decoder lookahead warmup (first 20ms), decoded peak should match ~0.5 amplitude.
        let steady = &decoded_all[960 * 2..];
        let peak = steady.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(
            peak > 0.35 && peak < 0.70,
            "decoded 440Hz sine peak out of expected range: {peak}"
        );
    }

    #[test]
    fn high_quality_opus_stays_within_the_datagram_budget() {
        let mut encoder = OpusAudioEncoder::new(OpusEncoderConfig {
            bitrate_bps: 256_000,
            ..Default::default()
        })
        .unwrap();
        let mut frames = Vec::new();
        let samples: Vec<_> = (0..4800).map(|n| (n as f32 * 0.14).sin()).collect();
        encoder
            .push_interleaved_pcm(&samples, 50_000, &mut frames)
            .unwrap();
        assert_eq!(frames.len(), 10);
        for pkt in frames {
            assert_eq!(pkt.codec, AudioCodec::Opus);
            assert!((1..=MAX_AUDIO_DATAGRAM_PAYLOAD_BYTES).contains(&pkt.payload.len()));
        }
    }

    #[test]
    fn encodes_silence_without_dtx_dropout() {
        let mut enc = OpusAudioEncoder::new(OpusEncoderConfig::default()).unwrap();
        let silence = vec![0.0f32; 240 * 2 * 10];
        let mut packets = Vec::new();
        enc.push_interleaved_pcm(&silence, 50_000, &mut packets)
            .unwrap();
        assert_eq!(packets.len(), 10);
        for pkt in &packets {
            assert!(!pkt.payload.is_empty());
            assert_eq!(pkt.input_peak_linear, 0.0);
        }
    }
}
