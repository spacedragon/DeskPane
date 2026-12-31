//! Software H.264 decoding with OpenH264.
//!
//! One thread per stream owns the decoder. It accepts a short bounded queue,
//! applies the shared admission rules and turns each picture into the BGRA
//! image that GPUI draws. Hosts send full-range BT.601 to this client.

use deskpane_i18n as tr;
use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use deskpane_protocol::VideoCodec;
use gpui_kit::RenderImage;
use openh264::{decoder::Decoder, formats::YUVSource};
use parking_lot::{Condvar, Mutex};

use crate::bridge::{
    BridgeEvent, DecoderMetrics, IncomingFrame, NetworkNeedIdrEvent, SharedBridgeState, VideoSignalSnapshot,
    annexb::{Admission, Gate},
};

const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const MAX_QUEUE: usize = 6;

/// Codecs to offer a Host. HEVC and AV1 need a hardware or FFmpeg decoder.
pub fn supported() -> Vec<VideoCodec> {
    vec![VideoCodec::H264]
}

struct Unit {
    codec: VideoCodec,
    data: Vec<u8>,
    pts_us: u64,
    tag: u64,
    idr: bool,
    queued: Instant,
}

#[derive(Default)]
struct Queue {
    units: VecDeque<Unit>,
    /// Incremented to abandon queued and in-flight work.
    generation: u64,
    decoder_epoch: Option<u32>,
    floor: Option<u32>,
    stopped: bool,
    drops: u64,
    queue_full: u64,
    peak_us: u64,
}

impl Queue {
    // Match transport serial arithmetic. The high bits carry recovery flags.
    fn accepts(&self, tag: u64) -> bool {
        let epoch = (tag >> 16) as u32 & 0xff_ffff;
        self.floor.is_none_or(|minimum| {
            epoch != 0 && (epoch.wrapping_sub(minimum) & 0xff_ffff) < 0x80_0000
        })
    }

    fn discard(&mut self, keep: u32) {
        if keep != 0 && !self.accepts(u64::from(keep) << 16) {
            return;
        }
        self.floor = (keep != 0).then_some(keep);
        self.units
            .retain(|unit| keep != 0 && (unit.tag >> 16) as u32 & 0xff_ffff == keep);
        if keep == 0 || self.decoder_epoch != Some(keep) {
            self.generation += 1;
            self.decoder_epoch = None;
        }
    }

    fn publish(&self, generation: u64, tag: u64, insert: impl FnOnce()) {
        if !self.stopped && self.generation == generation && self.accepts(tag) {
            insert();
        }
    }
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
}

pub struct NetworkVideo {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl NetworkVideo {
    pub fn open(
        stream_id: u16,
        codec: VideoCodec,
        label: String,
        bridge: &Arc<SharedBridgeState>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            wake: Condvar::new(),
        });
        let (bridge, worker_shared) = (Arc::downgrade(bridge), shared.clone());
        let thread = std::thread::Builder::new()
            .name(format!("deskpane-video-{stream_id}"))
            .spawn(move || {
                Worker {
                    stream_id,
                    label,
                    bridge,
                    shared: worker_shared,
                    gate: Gate::new(codec),
                    decoder: None,
                    last_request: None,
                    size: (0, 0),
                }
                .run()
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Returns false when the decoder has fallen too far behind.
    pub fn push(&self, codec: VideoCodec, data: &[u8], pts_us: u64, tag: u64, idr: bool) -> bool {
        let mut queue = self.shared.queue.lock();
        if queue.stopped || !queue.accepts(tag) {
            return false;
        }
        if queue.units.len() >= MAX_QUEUE {
            queue.queue_full += 1;
            queue.drops += 1;
            return false;
        }
        queue.units.push_back(Unit {
            codec,
            data: data.to_vec(),
            pts_us,
            tag,
            idr,
            queued: Instant::now(),
        });
        self.shared.wake.notify_one();
        true
    }

    /// Drops all work except that of `keep`, which may already have arrived.
    pub fn discard(&self, keep: u32) {
        self.shared.queue.lock().discard(keep);
    }

    pub fn take_metrics(&self) -> DecoderMetrics {
        let mut queue = self.shared.queue.lock();
        DecoderMetrics {
            drops: queue.drops,
            queue_full: queue.queue_full,
            peak_us: std::mem::take(&mut queue.peak_us),
        }
    }
}

impl Drop for NetworkVideo {
    fn drop(&mut self) {
        {
            let mut queue = self.shared.queue.lock();
            queue.stopped = true;
            queue.units.clear();
        }
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Worker {
    stream_id: u16,
    label: String,
    bridge: Weak<SharedBridgeState>,
    shared: Arc<Shared>,
    gate: Gate,
    decoder: Option<Decoder>,
    last_request: Option<Instant>,
    size: (u32, u32),
}

impl Worker {
    fn run(mut self) {
        self.signal("searching", None);
        let mut generation = 0;
        loop {
            let unit = {
                let mut queue = self.shared.queue.lock();
                while queue.units.is_empty() && !queue.stopped && queue.generation == generation {
                    self.shared
                        .wake
                        .wait_for(&mut queue, Duration::from_millis(250));
                }
                if queue.stopped {
                    break;
                }
                if queue.generation != generation {
                    generation = queue.generation;
                    self.gate.discard();
                    self.decoder = None;
                }
                let unit = queue.units.pop_front();
                if let Some(unit) = &unit {
                    queue.decoder_epoch = Some((unit.tag >> 16) as u32 & 0xff_ffff);
                }
                unit
            };
            if let Some(unit) = unit {
                self.decode(unit, generation);
            }
        }
    }

    fn decode(&mut self, unit: Unit, generation: u64) {
        // The stream opens before its codec is known. Hosts honour the offer,
        // so anything else is a Host that ignored it.
        if unit.codec != VideoCodec::H264 {
            self.shared.queue.lock().drops += 1;
            if self.size != (0, 0) || self.last_request.is_none() {
                self.size = (0, 0);
                self.last_request = Some(Instant::now());
                self.signal("error", Some(tr::cannot_decode(&unit.codec)));
            }
            return;
        }
        match self.gate.admit(unit.codec, unit.tag, unit.idr, &unit.data) {
            Admission::Drop(reason) => {
                self.shared.queue.lock().drops += 1;
                self.need_key(reason);
                return;
            }
            Admission::Restart => self.decoder = None,
            Admission::Decode => (),
        }
        let result = (|| {
            if self.decoder.is_none() {
                self.decoder = Some(Decoder::new()?);
            }
            let picture = self.decoder.as_mut().unwrap().decode(&unit.data)?;
            Ok::<_, openh264::Error>(picture.map(|yuv| to_image(&yuv)))
        })();
        let image = match result {
            Ok(image) => image,
            Err(error) => {
                tracing::warn!(%error, "video decode failed");
                self.decoder = None;
                self.gate.fail();
                self.shared.queue.lock().drops += 1;
                self.need_key("decode_error");
                return;
            }
        };
        self.gate.decoded(unit.tag);
        {
            let mut queue = self.shared.queue.lock();
            if queue.generation != generation || queue.stopped {
                return;
            }
            let took = unit.queued.elapsed().as_micros() as u64;
            queue.peak_us = queue.peak_us.max(took);
        }
        // Parameter sets alone produce no picture.
        let Some((image, width, height)) = image else {
            return;
        };
        if self.size != (width, height) {
            self.size = (width, height);
            self.signal("active", None);
        }
        if let Some(bridge) = self.bridge.upgrade() {
            // Serialize the final generation check and slot insertion with discard.
            self.shared.queue.lock().publish(generation, unit.tag, || {
                bridge.push_frame(IncomingFrame {
                    stream_id: self.stream_id,
                    width,
                    height,
                    pixel_format: BGRA,
                    has_iosurface: false,
                    pixel_buffer: super::SendablePixelBuffer(image),
                    sequence: unit.tag,
                    capture_host_time_ns: super::now_ns(),
                    pts_us: unit.pts_us,
                    received_at: Instant::now(),
                })
            });
        }
    }

    fn need_key(&mut self, reason: &str) {
        if self
            .last_request
            .is_some_and(|at| at.elapsed() < Duration::from_millis(250))
        {
            return;
        }
        self.last_request = Some(Instant::now());
        if let Some(bridge) = self.bridge.upgrade() {
            let _ = bridge
                .event_tx
                .try_send(BridgeEvent::NetworkNeedIdr(NetworkNeedIdrEvent {
                    stream_id: self.stream_id,
                    reason: reason.into(),
                }));
        }
    }

    fn signal(&self, kind: &str, reason: Option<String>) {
        let Some(bridge) = self.bridge.upgrade() else {
            return;
        };
        let active = kind == "active";
        let _ = bridge
            .event_tx
            .try_send(BridgeEvent::VideoSignal(VideoSignalSnapshot {
                stream_id: self.stream_id,
                kind: kind.into(),
                device_id: Some(format!("network-stream-{}", self.stream_id)),
                device_name: Some(self.label.clone()),
                width: active.then_some(self.size.0),
                height: active.then_some(self.size.1),
                fps: active.then_some(60.),
                pixel_format: active.then(|| "BGRA".into()),
                reason,
                description: String::new(),
            }));
    }
}

fn to_image(yuv: &impl YUVSource) -> (Arc<RenderImage>, u32, u32) {
    let (width, height) = yuv.dimensions();
    let (y_stride, u_stride, v_stride) = yuv.strides();
    let mut bgra = vec![0; width * height * 4];
    convert_bt601_full(
        Planes {
            y: (yuv.y(), y_stride),
            u: (yuv.u(), u_stride),
            v: (yuv.v(), v_stride),
        },
        width,
        &mut bgra,
    );
    let (w, h) = (width as u32, height as u32);
    let buffer = image::RgbaImage::from_raw(w, h, bgra).expect("buffer matches its size");
    (
        Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])),
        w,
        h,
    )
}

/// Three 8-bit 4:2:0 planes with their strides.
struct Planes<'a> {
    y: (&'a [u8], usize),
    u: (&'a [u8], usize),
    v: (&'a [u8], usize),
}

/// Full-range BT.601 to BGRA, the inverse of what the Hosts encode for GPUI.
/// Rows are converted on a few threads: 1080p at 60 Hz is too much for one.
fn convert_bt601_full(planes: Planes, width: usize, out: &mut [u8]) {
    let rows = out.len() / (width * 4);
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 4);
    // Whole chroma rows per chunk.
    let per = rows.div_ceil(threads).next_multiple_of(2).max(2);
    std::thread::scope(|scope| {
        for (index, chunk) in out.chunks_mut(per * width * 4).enumerate() {
            let planes = &planes;
            scope.spawn(move || {
                for (offset, line) in chunk.chunks_exact_mut(width * 4).enumerate() {
                    let row = index * per + offset;
                    let y = &planes.y.0[row * planes.y.1..][..width];
                    let u = &planes.u.0[row / 2 * planes.u.1..][..width.div_ceil(2)];
                    let v = &planes.v.0[row / 2 * planes.v.1..][..width.div_ceil(2)];
                    convert_row(y, u, v, line);
                }
            });
        }
    });
}

fn convert_row(y: &[u8], u: &[u8], v: &[u8], out: &mut [u8]) {
    // 16.16 fixed point.
    const RV: i32 = 91_881; // 1.402
    const GU: i32 = 22_554; // 0.344136
    const GV: i32 = 46_802; // 0.714136
    const BU: i32 = 116_130; // 1.772
    for (x, pixel) in out.chunks_exact_mut(4).enumerate() {
        let luma = i32::from(y[x]) << 16;
        let cb = i32::from(u[x / 2]) - 128;
        let cr = i32::from(v[x / 2]) - 128;
        let clamp = |value: i32| ((value + (1 << 15)) >> 16).clamp(0, 255) as u8;
        pixel[0] = clamp(luma + BU * cb);
        pixel[1] = clamp(luma - GU * cb - GV * cr);
        pixel[2] = clamp(luma + RV * cr);
        pixel[3] = 255;
    }
}

/// Encodes one H.264 keyframe of a moving test picture, for end-to-end tests.
pub fn encode_synthetic(codec: VideoCodec, width: u32, height: u32) -> Result<Vec<u8>, i32> {
    use openh264::{encoder::Encoder, formats::YUVBuffer};
    if codec != VideoCodec::H264 {
        return Err(-1);
    }
    let (w, h) = (width as usize, height as usize);
    let mut rgb = vec![0u8; w * h * 3];
    for (i, pixel) in rgb.chunks_exact_mut(3).enumerate() {
        let (x, y) = (i % w, i / w);
        pixel.copy_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, 128]);
    }
    let source = openh264::formats::RgbSliceU8::new(&rgb, (w, h));
    let yuv = YUVBuffer::from_rgb8_source(source);
    let mut encoder = Encoder::new().map_err(|_| -2)?;
    let stream = encoder.encode(&yuv).map_err(|_| -3)?;
    Ok(stream.to_vec())
}

#[cfg(test)]
mod tests {
    #[test]
    fn queue_pressure_excludes_stale_and_stopped_work() {
        let video = NetworkVideo {
            shared: Arc::new(Shared {
                queue: Mutex::default(),
                wake: Condvar::new(),
            }),
            thread: None,
        };
        let push = |epoch: u64| video.push(VideoCodec::H264, &[1], 0, epoch << 16, true);
        for epoch in 2..=4 {
            video.discard(epoch as u32);
            for _ in 0..MAX_QUEUE {
                assert!(push(epoch));
            }
            assert!(!push(epoch - 1));
            for _ in 0..5 {
                assert!(!push(epoch));
            }
            let metrics = video.take_metrics();
            assert_eq!(metrics.queue_full, 5 * (epoch - 1));
            assert_eq!(metrics.drops, metrics.queue_full);
        }
        video.shared.queue.lock().stopped = true;
        assert!(!push(4));
        assert_eq!(video.take_metrics().queue_full, 15);
    }

    #[test]
    fn delayed_keyframe_cannot_block_a_new_still_picture() {
        for (old, new) in [(30u64, 31u64), (0xff_ffff, 1)] {
            let video = NetworkVideo {
                shared: Arc::new(Shared {
                    queue: Mutex::default(),
                    wake: Condvar::new(),
                }),
                thread: None,
            };
            video.discard(new as u32);
            video.discard(old as u32);
            assert!(!video.push(VideoCodec::H264, &[1], 1, old << 16, true));
            assert!(video.push(VideoCodec::H264, &[2], 2, new << 16, true));
            let queue = video.shared.queue.lock();
            assert_eq!(queue.units.len(), 1);
            assert_eq!(queue.units.front().unwrap().tag, new << 16);
            queue.publish(queue.generation, old << 16, || panic!("late old picture"));
        }
    }

    #[test]
    fn mixed_epochs_and_reset_before_publication() {
        let mut queue = Queue {
            decoder_epoch: Some(1),
            ..Default::default()
        };
        for epoch in [1u64, 2, 1, 2] {
            queue.units.push_back(Unit {
                codec: VideoCodec::H264,
                data: vec![],
                pts_us: 0,
                tag: epoch << 16,
                idr: true,
                queued: Instant::now(),
            });
        }
        let old = queue.generation;
        queue.discard(2);
        assert_eq!(queue.units.len(), 2);
        assert!(queue.units.iter().all(|u| u.tag >> 16 == 2));
        queue.publish(old, 2 << 16, || panic!("stale frame inserted"));
        queue.decoder_epoch = Some(2);
        let current = queue.generation;
        queue.discard(2);
        let mut inserted = false;
        queue.publish(current, 2 << 16, || inserted = true);
        assert!(inserted);
    }

    use super::*;

    #[test]
    fn grey_white_black_and_primaries_convert_exactly() {
        // (Y, Cb, Cr) to (B, G, R) for full-range BT.601.
        let cases = [
            ((128, 128, 128), [128, 128, 128]),
            ((255, 128, 128), [255, 255, 255]),
            ((0, 128, 128), [0, 0, 0]),
            ((76, 85, 255), [0, 0, 254]),
            ((150, 44, 21), [0, 255, 0]),
            ((29, 255, 107), [255, 0, 0]),
        ];
        for ((y, u, v), bgr) in cases {
            let mut out = [0; 8];
            convert_row(&[y, y], &[u], &[v], &mut out);
            for c in 0..3 {
                assert!(out[c].abs_diff(bgr[c]) <= 1, "{y},{u},{v}: {out:?}");
            }
            assert_eq!(out[3], 255);
        }
    }

    #[test]
    fn odd_sizes_and_strides_fill_every_row() {
        let (w, h) = (5usize, 7usize);
        let y = vec![255; 8 * h];
        let uv = vec![128; 4 * h.div_ceil(2)];
        let mut out = vec![0; w * h * 4];
        convert_bt601_full(
            Planes {
                y: (&y, 8),
                u: (&uv, 4),
                v: (&uv, 4),
            },
            w,
            &mut out,
        );
        assert!(out.iter().all(|&b| b == 255));
    }

    #[test]
    fn a_synthetic_keyframe_decodes_to_its_size() {
        let data = encode_synthetic(VideoCodec::H264, 320, 180).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let yuv = decoder.decode(&data).unwrap().expect("a picture");
        let (image, w, h) = to_image(&yuv);
        assert_eq!((w, h), (320, 180));
        assert_eq!(image.as_bytes(0).unwrap().len(), 320 * 180 * 4);
    }
}
