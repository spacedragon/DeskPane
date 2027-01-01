use thiserror::Error;

use crate::{AudioCodec, VideoCodec};

/// Fixed 16-byte binary media header shared by QUIC Datagrams and per-frame Uni-Streams.
///
/// Layout (big-endian / network byte order):
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |  Kind (8b)    |  Flags (8b)   |       FrameSeq (16b)          |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                       CaptureTsUs (32b, wrap ~71 min)         |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |   ShardIdx    |   DataShards  |  ParityShards |  Codec/Mode   |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                   PayloadLen (16b)            | StreamId (16b)|
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
pub const MEDIA_HEADER_LEN: usize = 16;

/// Default stream ID for full-display capture (M1 always uses `0`).
pub const DEFAULT_DISPLAY_STREAM_ID: u16 = 0;

/// Reserved broadcast / system-wide audio stream ID.
pub const BROADCAST_STREAM_ID: u16 = u16::MAX;

/// Maximum video frame payload accepted over a single QUIC Uni-Stream (8 MiB safety bound).
pub const MAX_UNI_VIDEO_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Maximum audio payload carried inside a single QUIC Datagram (well below ~1200B QUIC MTU).
pub const MAX_AUDIO_DATAGRAM_PAYLOAD_BYTES: usize = 1024;

pub const MEDIA_FLAG_IS_IDR: u8 = 1 << 0;
pub const MEDIA_FLAG_IS_FEC_PARITY: u8 = 1 << 1;
pub const MEDIA_FLAG_END_OF_FRAME: u8 = 1 << 2;
pub const MEDIA_FLAG_HAS_REDUNDANT_PREV_AUDIO: u8 = 1 << 3;
/// Bit 3 is kind-specific. Window video uses it for embedded cursor capture.
const MEDIA_FLAG_WINDOW_CURSOR: u8 = 1 << 3;
/// Hint that the video stream was converted using BT.601 Full-Range (`420f`) for GPUI Metal surface.
pub const MEDIA_FLAG_BT601_FULL_RANGE: u8 = 1 << 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MediaKind {
    MouseMove = 0x01,
    OpusAudio = 0x02,
    VideoFrameShard = 0x03,
    TransientPopupBitmap = 0x04,
    PcmAudio = 0x05,
}

impl MediaKind {
    pub fn from_u8(value: u8) -> Result<Self, MediaHeaderError> {
        match value {
            0x01 => Ok(Self::MouseMove),
            0x02 => Ok(Self::OpusAudio),
            0x03 => Ok(Self::VideoFrameShard),
            0x04 => Ok(Self::TransientPopupBitmap),
            5 => Ok(Self::PcmAudio),
            other => Err(MediaHeaderError::UnknownKind(other)),
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MediaHeaderError {
    #[error("media header truncated: expected at least {MEDIA_HEADER_LEN} bytes, got {0}")]
    TooShort(usize),
    #[error("unknown media packet kind: 0x{0:02x}")]
    UnknownKind(u8),
    #[error("payload length mismatch: header declared {declared} bytes, actual {actual} bytes")]
    PayloadLengthMismatch { declared: usize, actual: usize },
    #[error("payload exceeds maximum size {max} bytes (got {actual})")]
    PayloadTooLarge { max: usize, actual: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaDatagramHeader {
    pub kind: MediaKind,
    pub flags: u8,
    pub frame_seq: u16,
    pub capture_ts_us: u32,
    pub shard_idx: u8,
    pub data_shards: u8,
    pub parity_shards: u8,
    pub codec_mode: u8,
    /// Exact payload length for datagrams and frames `<= 65535` bytes.
    /// For QUIC Uni-Stream frames larger than `u16::MAX`, set to `0` (stream FIN delimits frame).
    pub payload_len: u16,
    /// `0` = full display (M1); `1..=65534` = per-window streams (M4+); `65535` = broadcast/audio.
    pub stream_id: u16,
}

impl MediaDatagramHeader {
    /// Builds a header for a whole-frame M1 QUIC Uni-Stream video packet.
    pub fn video_uni_frame(
        stream_id: u16,
        frame_seq: u16,
        capture_ts_us: u32,
        codec: VideoCodec,
        payload_bytes: usize,
        is_idr: bool,
        bt601_full_range: bool,
    ) -> Self {
        let mut flags = MEDIA_FLAG_END_OF_FRAME;
        if is_idr {
            flags |= MEDIA_FLAG_IS_IDR;
        }
        if bt601_full_range {
            flags |= MEDIA_FLAG_BT601_FULL_RANGE;
        }
        let payload_len = u16::try_from(payload_bytes).unwrap_or(0);
        Self {
            kind: MediaKind::VideoFrameShard,
            flags,
            frame_seq,
            capture_ts_us,
            shard_idx: 0,
            data_shards: 1,
            parity_shards: 0,
            codec_mode: codec.to_wire_byte(),
            payload_len,
            stream_id,
        }
    }

    /// Builds a header for a single low-latency Opus audio frame carried over a QUIC Datagram.
    pub fn audio_opus_datagram(
        stream_id: u16,
        frame_seq: u16,
        capture_ts_us: u32,
        payload_bytes: usize,
    ) -> Self {
        let payload_len = u16::try_from(payload_bytes).unwrap_or(0);
        Self {
            kind: MediaKind::OpusAudio,
            flags: MEDIA_FLAG_END_OF_FRAME,
            frame_seq,
            capture_ts_us,
            shard_idx: 0,
            data_shards: 1,
            parity_shards: 0,
            codec_mode: AudioCodec::Opus.to_wire_byte(),
            payload_len,
            stream_id,
        }
    }

    pub fn audio_datagram(codec: AudioCodec, stream: u16, seq: u16, ts: u32, bytes: usize) -> Self {
        let mut h = Self::audio_opus_datagram(stream, seq, ts, bytes);
        if codec == AudioCodec::PcmS16le {
            h.kind = MediaKind::PcmAudio;
            h.codec_mode = codec.to_wire_byte();
        }
        h
    }

    pub fn valid_audio(&self, len: usize) -> bool {
        self.flags == MEDIA_FLAG_END_OF_FRAME
            && self.shard_idx == 0
            && self.data_shards == 1
            && self.parity_shards == 0
            && self.payload_len as usize == len
            && match (self.kind, self.audio_codec()) {
                (MediaKind::PcmAudio, Some(AudioCodec::PcmS16le)) => len == 960,
                (MediaKind::OpusAudio, Some(AudioCodec::Opus)) => {
                    (1..=MAX_AUDIO_DATAGRAM_PAYLOAD_BYTES).contains(&len)
                }
                _ => false,
            }
    }

    /// Whole-frame streams have no FEC. Negotiated flag 5 assigns their
    /// three unused shard octets to a non-zero generation, big endian.
    pub fn set_video_epoch(&mut self, epoch: u32) {
        assert!((1..=0xff_ffff).contains(&epoch));
        self.flags |= 1 << 5;
        [_, self.shard_idx, self.data_shards, self.parity_shards] = epoch.to_be_bytes();
    }

    pub fn video_epoch(&self) -> Option<u32> {
        (self.flags & (1 << 5) != 0 && self.kind == MediaKind::VideoFrameShard)
            .then(|| u32::from_be_bytes([0, self.shard_idx, self.data_shards, self.parity_shards]))
    }

    // Negotiated whole HEVC frames only. A repair is a P slice, never
    // advertise it to a cold decoder as a random access point.
    pub fn marks_ltr(&self) -> bool {
        self.flags & 64 != 0
    }
    pub fn uses_ltr(&self) -> bool {
        self.flags & 128 != 0
    }
    pub fn set_ltr(&mut self, mark: bool, repair: bool) {
        self.flags = (self.flags & 63) | ((mark as u8) << 6) | ((repair as u8) << 7);
    }

    pub fn is_idr(&self) -> bool {
        (self.flags & MEDIA_FLAG_IS_IDR) != 0
    }

    pub fn is_fec_parity(&self) -> bool {
        (self.flags & MEDIA_FLAG_IS_FEC_PARITY) != 0
    }

    pub fn is_end_of_frame(&self) -> bool {
        (self.flags & MEDIA_FLAG_END_OF_FRAME) != 0
    }

    pub fn has_redundant_prev_audio(&self) -> bool {
        matches!(self.kind, MediaKind::OpusAudio | MediaKind::PcmAudio)
            && (self.flags & MEDIA_FLAG_HAS_REDUNDANT_PREV_AUDIO) != 0
    }

    pub fn set_window_cursor(&mut self) {
        debug_assert!(self.kind == MediaKind::VideoFrameShard && (1..u16::MAX).contains(&self.stream_id));
        self.flags |= MEDIA_FLAG_WINDOW_CURSOR;
    }

    pub fn has_window_cursor(&self) -> bool {
        self.kind == MediaKind::VideoFrameShard && (1..u16::MAX).contains(&self.stream_id)
            && self.flags & MEDIA_FLAG_WINDOW_CURSOR != 0
    }

    pub fn is_bt601_full_range(&self) -> bool {
        (self.flags & MEDIA_FLAG_BT601_FULL_RANGE) != 0
    }

    pub fn video_codec(&self) -> Option<VideoCodec> {
        VideoCodec::from_wire_byte(self.codec_mode)
    }

    pub fn audio_codec(&self) -> Option<AudioCodec> {
        AudioCodec::from_wire_byte(self.codec_mode)
    }

    pub fn encode(&self) -> [u8; MEDIA_HEADER_LEN] {
        let mut buf = [0u8; MEDIA_HEADER_LEN];
        buf[0] = self.kind as u8;
        buf[1] = self.flags;
        buf[2..4].copy_from_slice(&self.frame_seq.to_be_bytes());
        buf[4..8].copy_from_slice(&self.capture_ts_us.to_be_bytes());
        buf[8] = self.shard_idx;
        buf[9] = self.data_shards;
        buf[10] = self.parity_shards;
        buf[11] = self.codec_mode;
        buf[12..14].copy_from_slice(&self.payload_len.to_be_bytes());
        buf[14..16].copy_from_slice(&self.stream_id.to_be_bytes());
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, MediaHeaderError> {
        if bytes.len() < MEDIA_HEADER_LEN {
            return Err(MediaHeaderError::TooShort(bytes.len()));
        }
        let kind = MediaKind::from_u8(bytes[0])?;
        Ok(Self {
            kind,
            flags: bytes[1],
            frame_seq: u16::from_be_bytes([bytes[2], bytes[3]]),
            capture_ts_us: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            shard_idx: bytes[8],
            data_shards: bytes[9],
            parity_shards: bytes[10],
            codec_mode: bytes[11],
            payload_len: u16::from_be_bytes([bytes[12], bytes[13]]),
            stream_id: u16::from_be_bytes([bytes[14], bytes[15]]),
        })
    }

    /// Encodes header + payload into a single contiguous buffer.
    pub fn encode_packet(&self, payload: &[u8]) -> Result<Vec<u8>, MediaHeaderError> {
        if payload.len() > MAX_UNI_VIDEO_FRAME_BYTES {
            return Err(MediaHeaderError::PayloadTooLarge {
                max: MAX_UNI_VIDEO_FRAME_BYTES,
                actual: payload.len(),
            });
        }
        if self.payload_len != 0 && self.payload_len as usize != payload.len() {
            return Err(MediaHeaderError::PayloadLengthMismatch {
                declared: self.payload_len as usize,
                actual: payload.len(),
            });
        }
        let mut out = Vec::with_capacity(MEDIA_HEADER_LEN + payload.len());
        out.extend_from_slice(&self.encode());
        out.extend_from_slice(payload);
        Ok(out)
    }

    /// Decodes a complete packet (header + payload slice), verifying `payload_len` when non-zero.
    pub fn decode_packet(bytes: &[u8]) -> Result<(Self, &[u8]), MediaHeaderError> {
        let header = Self::decode(bytes)?;
        let payload = &bytes[MEDIA_HEADER_LEN..];
        if payload.len() > MAX_UNI_VIDEO_FRAME_BYTES {
            return Err(MediaHeaderError::PayloadTooLarge {
                max: MAX_UNI_VIDEO_FRAME_BYTES,
                actual: payload.len(),
            });
        }
        if header.payload_len != 0 && header.payload_len as usize != payload.len() {
            return Err(MediaHeaderError::PayloadLengthMismatch {
                declared: header.payload_len as usize,
                actual: payload.len(),
            });
        }
        Ok((header, payload))
    }
}
