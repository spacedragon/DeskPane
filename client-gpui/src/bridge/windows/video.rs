//! Media Foundation H.264/HEVC decoding on GPUI's Direct3D device.
//!
//! One thread owns the decoder transform. It accepts a short bounded queue,
//! applies the shared admission rules and hands NV12 frames to the renderer:
//! on the GPU when the device supports decoding, otherwise from memory.

use deskpane_i18n as tr;
use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    sync::{Arc, Weak},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use deskpane_protocol::VideoCodec;
use gpui_d3d11::video::{Encoding, Pixels, VideoFrame, device};
use parking_lot::{Condvar, Mutex};
use windows::{
    Win32::{
        Graphics::{Direct3D11::*, Dxgi::Common::*},
        Media::MediaFoundation::*,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
    },
    core::{GUID, Interface, Result},
};

use crate::bridge::{
    BridgeEvent, DecoderMetrics, IncomingFrame, NetworkNeedIdrEvent, SharedBridgeState, VideoSignalSnapshot,
    annexb::{Admission, Gate},
};

/// `420f`, the full-range format name the shared UI already uses.
const NV12_FULL: u32 = u32::from_be_bytes(*b"420f");
const NV12_LIMITED: u32 = u32::from_be_bytes(*b"420v");
const MAX_QUEUE: usize = 6;
const H264_DECODER: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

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
    queued_epoch: Option<u32>,
    stopped: bool,
    drops: u64,
    queue_full: u64,
    peak_us: u64,
}

impl Queue {
    // The transport epoch is a wrapping 24-bit serial number.
    fn stale(&self, epoch: u32) -> bool {
        self.queued_epoch.is_some_and(|last| {
            last != 0 && (epoch == 0 || (epoch.wrapping_sub(last) & 0xff_ffff) >= 0x80_0000)
        })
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
                // The decoder belongs to this thread, so it is built here.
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
        let epoch = (tag >> 16) as u32 & 0xff_ffff;
        if queue.stopped || queue.stale(epoch) {
            return false;
        }
        if queue.units.len() >= MAX_QUEUE {
            queue.queue_full += 1;
            queue.drops += 1;
            return false;
        }
        queue.queued_epoch = Some(epoch);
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
        let mut queue = self.shared.queue.lock();
        if keep != 0 && (queue.queued_epoch == Some(keep) || queue.stale(keep)) {
            return;
        }
        queue.units.clear();
        queue.generation += 1;
        queue.queued_epoch = (keep != 0).then_some(keep);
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
        let _runtime = match Runtime::new() {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!(%error, "Media Foundation is unavailable");
                self.signal("error", Some(tr::video_decoding_unavailable(&error)));
                return;
            }
        };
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
                queue.units.pop_front()
            };
            if let Some(unit) = unit {
                self.decode(unit, generation);
            }
        }
        // Release Direct3D and Media Foundation objects before the runtime.
        self.decoder = None;
    }

    fn decode(&mut self, unit: Unit, generation: u64) {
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
            if self.decoder.as_ref().is_none_or(Decoder::outdated) {
                self.decoder = Some(Decoder::new(self.gate.codec())?);
            }
            self.decoder
                .as_mut()
                .unwrap()
                .decode(&unit.data, unit.pts_us, unit.tag)
        })();
        let frames = match result {
            Ok(frames) => frames,
            Err(error) => {
                tracing::warn!(%error, codec = ?unit.codec, "video decode failed");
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
        // The newest output may have been drained before this input was
        // accepted. Its identity belongs to that output sample.
        let Some((frame, stamp)) = frames.into_iter().last() else {
            return;
        };
        let size = (frame.width, frame.height);
        if self.size != size {
            self.size = size;
            self.signal("active", None);
        }
        if let Some(bridge) = self.bridge.upgrade() {
            bridge.push_frame(IncomingFrame {
                stream_id: self.stream_id,
                width: frame.width,
                height: frame.height,
                pixel_format: if frame.encoding.limited {
                    NV12_LIMITED
                } else {
                    NV12_FULL
                },
                has_iosurface: matches!(frame.pixels, Pixels::Texture(_)),
                pixel_buffer: super::SendablePixelBuffer(frame),
                sequence: stamp.tag,
                capture_host_time_ns: super::now_ns(),
                pts_us: stamp.pts_us,
                received_at: Instant::now(),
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
                pixel_format: active.then(|| "420f".into()),
                reason,
                description: String::new(),
            }));
    }
}

pub struct Runtime;
impl Runtime {
    pub fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                CoUninitialize();
                return Err(error);
            }
        }
        Ok(Self)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

pub fn subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

fn create_transform(codec: VideoCodec) -> Result<IMFTransform> {
    if codec == VideoCodec::H264
        && let Ok(transform) =
            unsafe { CoCreateInstance(&H264_DECODER, None, CLSCTX_INPROC_SERVER) }
    {
        return Ok(transform);
    }
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    unsafe {
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0;
        // Synchronous decoders use DXVA through the device manager.
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut list,
            &mut count,
        )?;
        let mut found = None;
        if !list.is_null() {
            for entry in std::slice::from_raw_parts_mut(list, count as usize) {
                if let Some(activate) = entry.take()
                    && found.is_none()
                {
                    found = activate.ActivateObject::<IMFTransform>().ok();
                }
            }
            CoTaskMemFree(Some(list.cast()));
        }
        found.ok_or_else(|| MF_E_TOPO_CODEC_NOT_FOUND.into())
    }
}

/// Codecs this computer can decode, best first. HEVC is an optional component.
pub fn supported() -> Vec<VideoCodec> {
    std::thread::spawn(|| {
        let Ok(_runtime) = Runtime::new() else {
            return Vec::new();
        };
        [VideoCodec::Hevc, VideoCodec::H264]
            .into_iter()
            .filter(|codec| create_transform(*codec).is_ok())
            .collect()
    })
    .join()
    .unwrap_or_default()
}

struct Output {
    encoding: Encoding,
    /// Visible rectangle inside the coded picture.
    left: u32,
    top: u32,
    width: u32,
    height: u32,
    coded_height: u32,
    stride: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    pts_us: u64,
    tag: u64,
}

/// A transform may return no output, or drain several earlier inputs.
/// Keep original transport metadata separate from MF's 100 ns sample times.
#[derive(Default)]
struct SampleTags {
    last_time: i64,
    newest_output: i64,
    pending: VecDeque<(i64, Stamp)>,
}

impl SampleTags {
    fn next_time(&self, pts_us: u64) -> i64 {
        // Missing and repeated transport timestamps still need unique IDs.
        let time = i64::try_from(pts_us).ok().and_then(|t| t.checked_mul(10)).unwrap_or(0);
        time.max(self.last_time.saturating_add(1))
    }

    fn accepted(&mut self, time: i64, stamp: Stamp) {
        self.last_time = time;
        if self.pending.len() == 256 {
            self.pending.pop_front();
        }
        self.pending.push_back((time, stamp));
    }

    fn output(&mut self, time: Option<i64>) -> Option<Stamp> {
        // A newer output can skip an input. Keep skipped samples available
        // for exact, out-of-order matches, never for the in-order fallback.
        let exact = self.pending.iter().position(|&(id, _)| Some(id) == time);
        let index = exact.or_else(|| {
            self.pending.iter().position(|&(id, _)| id > self.newest_output)
        })?;
        let (id, mut stamp) = self.pending.remove(index)?;
        self.newest_output = self.newest_output.max(id);
        if exact.is_none() {
            // The no-B-frame fallback cannot vouch for an embedded cursor.
            stamp.tag &= !crate::transport::media::EMBEDDED_CURSOR_TAG;
        }
        Some(stamp)
    }
}

type DecodedFrame = (Arc<VideoFrame>, Stamp);

pub struct Decoder {
    transform: IMFTransform,
    device: Option<ID3D11Device>,
    _manager: Option<IMFDXGIDeviceManager>,
    output: Option<Output>,
    pool: Vec<Arc<VideoFrame>>,
    samples: SampleTags,
}

impl Decoder {
    pub fn new(codec: VideoCodec) -> Result<Self> {
        let device = device().filter(|_| std::env::var_os("DESKPANE_SOFTWARE_DECODE").is_none());
        if let Some(device) = device {
            match Self::open(codec, Some(device)) {
                Ok(decoder) => return Ok(decoder),
                Err(error) => {
                    tracing::info!(%error, ?codec, "GPU decoding unavailable, using memory")
                }
            }
        }
        Self::open(codec, None)
    }

    fn open(codec: VideoCodec, device: Option<ID3D11Device>) -> Result<Self> {
        let transform = create_transform(codec)?;
        unsafe {
            let mut manager = None;
            if let Ok(attributes) = transform.GetAttributes() {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
                if device.is_some() && attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                    return Err(MF_E_UNSUPPORTED_D3D_TYPE.into());
                }
            }
            if let Some(device) = &device {
                let mut token = 0;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.as_ref().expect("created device manager");
                manager.ResetDevice(device, token)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype(codec))?;
            input.SetUINT32(
                &MF_MT_INTERLACE_MODE,
                MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32,
            )?;
            // Some decoders refuse a type without a size. The stream's own
            // parameter sets replace it through a format change.
            input.SetUINT64(&MF_MT_FRAME_SIZE, (1920 << 32) | 1080)?;
            transform.SetInputType(0, &input, 0)?;
            let mut decoder = Self {
                transform,
                device,
                _manager: manager,
                output: None,
                pool: Vec::new(),
                samples: SampleTags::default(),
            };
            decoder.negotiate()?;
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    /// GPUI replaced its device. Frames from the old one can no longer be drawn.
    fn outdated(&self) -> bool {
        self.device.is_some() && self.device != device()
    }

    fn negotiate(&mut self) -> Result<()> {
        unsafe {
            let mut index = 0;
            // The type list ends with an error.
            let media = loop {
                let media = self.transform.GetOutputAvailableType(0, index)?;
                if media.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    break media;
                }
                index += 1;
            };
            self.transform.SetOutputType(0, &media, 0)?;
            let size = media.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (coded_width, coded_height) = ((size >> 32) as u32, size as u32);
            let mut area = MFVideoArea::default();
            let bytes = std::slice::from_raw_parts_mut(
                std::ptr::from_mut(&mut area).cast::<u8>(),
                size_of::<MFVideoArea>(),
            );
            let visible = media
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None)
                .is_ok()
                && area.Area.cx > 0
                && area.Area.cy > 0;
            let (left, top, width, height) = if visible {
                (
                    area.OffsetX.value.max(0) as u32,
                    area.OffsetY.value.max(0) as u32,
                    (area.Area.cx as u32).min(coded_width),
                    (area.Area.cy as u32).min(coded_height),
                )
            } else {
                (0, 0, coded_width, coded_height)
            };
            // The Host sends full-range BT.601 and says so in the stream.
            // Streams that say nothing get the same default.
            let matrix = media.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or(0);
            let range = media.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap_or(0);
            self.output = Some(Output {
                encoding: Encoding {
                    bt709: matrix == MFVideoTransferMatrix_BT709.0 as u32,
                    limited: range == MFNominalRange_16_235.0 as u32,
                },
                left,
                top,
                width,
                height,
                coded_height,
                stride: media
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .unwrap_or(coded_width) as usize,
            });
            self.pool.clear();
            Ok(())
        }
    }

    fn decode(&mut self, data: &[u8], pts_us: u64, tag: u64) -> Result<Vec<DecodedFrame>> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut start = std::ptr::null_mut();
            buffer.Lock(&mut start, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), start, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let time = self.samples.next_time(pts_us);
            sample.SetSampleTime(time)?;
            let mut frames = Vec::new();
            match self.transform.ProcessInput(0, &sample, 0) {
                Err(error) if error.code() == MF_E_NOTACCEPTING => {
                    self.drain(&mut frames)?;
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                result => result?,
            }
            // Never make this tag available to the NOTACCEPTING drain.
            self.samples.accepted(time, Stamp { pts_us, tag });
            self.drain(&mut frames)?;
            Ok(frames)
        }
    }

    fn drain(&mut self, frames: &mut Vec<DecodedFrame>) -> Result<()> {
        loop {
            unsafe {
                let info = self.transform.GetOutputStreamInfo(0)?;
                let provides = info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
                    != 0;
                let sample = if provides {
                    None
                } else {
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
                    Some(sample)
                };
                let mut output = [MFT_OUTPUT_DATA_BUFFER {
                    pSample: ManuallyDrop::new(sample),
                    ..Default::default()
                }];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut output, &mut status);
                let [output] = output;
                let sample = ManuallyDrop::into_inner(output.pSample);
                drop(ManuallyDrop::into_inner(output.pEvents));
                match result {
                    Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.negotiate()?
                    }
                    Err(error) => return Err(error),
                    Ok(()) => {
                        if let Some(sample) = sample
                            && let Some(stamp) = self.samples.output(sample.GetSampleTime().ok())
                        {
                            frames.push((self.frame(&sample)?, stamp));
                        }
                    }
                }
            }
        }
    }

    unsafe fn frame(&mut self, sample: &IMFSample) -> Result<Arc<VideoFrame>> {
        let Some(output) = self.output.as_ref() else {
            return Err(MF_E_NOT_INITIALIZED.into());
        };
        let (width, height, encoding) = (output.width, output.height, output.encoding);
        // Chroma is subsampled, so copies start and end on even pixels.
        let (left, top) = (output.left & !1, output.top & !1);
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            if let Some(device) = self.device.clone()
                && let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>()
            {
                let mut source = std::ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut source)?;
                let source = ID3D11Texture2D::from_raw(source);
                let texture = self.texture(&device, width, height)?;
                // Decoder surfaces are recycled and usually not shader readable.
                device.GetImmediateContext()?.CopySubresourceRegion(
                    &texture,
                    0,
                    0,
                    0,
                    0,
                    &source,
                    dxgi.GetSubresourceIndex()?,
                    Some(&D3D11_BOX {
                        left,
                        top,
                        front: 0,
                        right: left + width.next_multiple_of(2),
                        bottom: top + height.next_multiple_of(2),
                        back: 1,
                    }),
                );
                let frame = Arc::new(VideoFrame {
                    width,
                    height,
                    encoding,
                    pixels: Pixels::Texture(texture),
                });
                self.pool.push(frame.clone());
                return Ok(frame);
            }
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut start, mut length) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut start, None, Some(&mut length))?;
            let mut bytes = std::slice::from_raw_parts(start, length as usize).to_vec();
            buffer.Unlock()?;
            let stride = output.stride;
            let chroma = stride * output.coded_height as usize;
            let (left, top) = (left as usize, top as usize);
            if (left, top) != (0, 0) && chroma < bytes.len() {
                bytes.copy_within(chroma + top / 2 * stride + left.., chroma);
                bytes.copy_within(top * stride + left..chroma, 0);
            }
            Ok(Arc::new(VideoFrame {
                width,
                height,
                encoding,
                pixels: Pixels::Memory {
                    bytes,
                    stride,
                    chroma,
                },
            }))
        }
    }

    /// Reuses a texture nobody else still holds.
    fn texture(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D> {
        if let Some(index) = self.pool.iter().position(|f| Arc::strong_count(f) == 1)
            && let Pixels::Texture(texture) = &self.pool.swap_remove(index).pixels
        {
            return Ok(texture.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width.next_multiple_of(2),
            Height: height.next_multiple_of(2),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
        texture.ok_or_else(|| MF_E_NO_VIDEO_SAMPLE_AVAILABLE.into())
    }
}

#[cfg(test)]
mod tests {
    use super::super::synthetic::{self, CHROMA, LUMA};
    use super::*;

    #[test]
    fn delayed_window_cursor_output_uses_the_accepted_sample_not_the_next_input() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        let mut samples = SampleTags::default();
        let old = Stamp { pts_us: 42, tag: (7 << 16) | 1 };
        let new = Stamp { pts_us: 42, tag: (7 << 16) | 2 | EMBEDDED_CURSOR_TAG };
        let first = samples.next_time(old.pts_us);
        samples.accepted(first, old);
        let second = samples.next_time(new.pts_us);
        assert!(second > first);
        // NOTACCEPTING drains the old picture. The retry then succeeds
        // but produces no output until the next input arrives.
        assert_eq!(samples.output(Some(first)), Some(old));
        samples.accepted(second, new);
        let third = samples.next_time(0);
        samples.accepted(third, Stamp { pts_us: 0, tag: (7 << 16) | 3 });
        assert_eq!(samples.output(Some(second)), Some(new));
        assert_eq!(samples.output(Some(third)).unwrap().tag, (7 << 16) | 3);

        // A missing output must not shift every subsequent frame by one.
        let dropped = samples.next_time(50);
        samples.accepted(dropped, old);
        let delivered = samples.next_time(60);
        samples.accepted(delivered, new);
        assert_eq!(samples.output(Some(delivered)), Some(new));
    }

    #[test]
    fn missing_times_after_a_skipped_input_keep_desktop_frames_presentable() {
        use crate::transport::media::{EMBEDDED_CURSOR_TAG, decoder_tag};
        use crate::ui::controller::accepts_decode;
        use deskpane_protocol::MediaDatagramHeader;

        let mut samples = SampleTags::default();
        let mut last = None;
        for seq in 1..=4 {
            let pts_us = u64::from(seq) * 1000;
            let mut header = MediaDatagramHeader::video_uni_frame(
                0, seq, pts_us as u32, VideoCodec::Hevc, 1, false, true,
            );
            header.set_video_epoch(7);
            header.set_ltr(seq == 1 || seq == 4, false);
            let id = samples.next_time(pts_us);
            samples.accepted(id, Stamp { pts_us, tag: decoder_tag(header) });
            if seq == 1 {
                continue; // The decoder skips this reference picture.
            }
            let output = samples.output((seq == 2).then_some(id)).unwrap();
            let actual = output.tag as u16;
            assert!(accepts_decode(last, actual), "controller rejected {actual} after {last:?}");
            assert_eq!((actual, output.pts_us), (seq, pts_us));
            assert_eq!((output.tag >> 16) as u32, 7);
            assert_eq!(output.tag & (1 << 62) != 0, seq == 4);
            assert_eq!(output.tag & EMBEDDED_CURSOR_TAG, 0);
            last = Some(actual);
        }
        assert_eq!(samples.output(None), None);
    }

    #[test]
    fn late_exact_matches_do_not_move_the_fallback_backwards() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        let mut samples = SampleTags::default();
        let stamp = |seq| Stamp { pts_us: seq, tag: EMBEDDED_CURSOR_TAG | seq };
        for seq in 1..=4 {
            samples.accepted(samples.next_time(seq), stamp(seq));
        }
        assert_eq!(samples.output(Some(30)), Some(stamp(3)));
        assert_eq!(samples.output(Some(10)), Some(stamp(1)));
        // An unknown time must skip 2 and clear the unconfirmed cursor on 4.
        assert_eq!(samples.output(Some(0)), Some(Stamp { pts_us: 4, tag: 4 }));
        assert_eq!(samples.output(None), None);
        assert_eq!(samples.output(Some(20)), Some(stamp(2)));
    }

    #[test]
    fn unknown_window_cursor_sample_time_cannot_hide_the_local_pointer() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        let mut samples = SampleTags::default();
        for time in [None, Some(0), Some(-1), Some(12345)] {
            let id = samples.next_time(0);
            samples.accepted(id, Stamp { pts_us: 0, tag: EMBEDDED_CURSOR_TAG | 7 });
            assert_eq!(samples.output(time), Some(Stamp { pts_us: 0, tag: 7 }));
            assert_eq!(samples.output(Some(id)), None);
        }
    }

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

    /// The centre of each half, away from coding artefacts at the edge.
    fn check(frame: &VideoFrame, width: u32, height: u32) {
        assert_eq!((frame.width, frame.height), (width, height));
        assert!(!frame.encoding.bt709 && !frame.encoding.limited);
        let Pixels::Memory {
            bytes,
            stride,
            chroma,
        } = &frame.pixels
        else {
            panic!("expected a frame in memory")
        };
        let (row, w) = (height as usize / 2, width as usize);
        for (x, luma) in [(w / 4, LUMA[0]), (w * 3 / 4, LUMA[1])] {
            let x = x & !1;
            let got = [
                bytes[row * stride + x],
                bytes[chroma + row / 2 * stride + x],
                bytes[chroma + row / 2 * stride + x + 1],
            ];
            let want = [luma, CHROMA[0], CHROMA[1]];
            assert!(
                got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 4),
                "{got:?} instead of {want:?}"
            );
        }
    }

    #[test]
    fn decodes_exact_pixels_in_memory_and_after_a_resolution_change() {
        let _runtime = Runtime::new().unwrap();
        for codec in supported() {
            let mut decoder = Decoder::open(codec, None).unwrap();
            // 1080 is not a multiple of the coding block, so it needs cropping.
            for (width, height) in [(640, 360), (1920, 1080), (640, 360)] {
                let data = match synthetic::encode(codec, width, height) {
                    Ok(data) => data,
                    Err(error) if codec == VideoCodec::Hevc => {
                        eprintln!("SKIPPED HEVC: no synchronous encoder here ({error})");
                        break;
                    }
                    Err(error) => panic!("{codec:?}: {error}"),
                };
                let mut frames = Vec::new();
                for n in 0..4 {
                    frames.extend(decoder.decode(&data, n * 16_667, n).unwrap());
                }
                let (frame, stamp) = frames.last().expect("a decoded frame");
                assert_eq!(stamp.pts_us, stamp.tag * 16_667);
                check(frame, width, height);
            }
        }
        assert!(supported().contains(&VideoCodec::H264));
    }
}
