use std::ffi::OsString;
use std::sync::Arc;
use std::time::Instant;
use super::first_image::{checked_snapshot, classify, Acquired, FirstImage};
use crate::pipeline::{AcquireSample, SnapshotResult};

#[path = "snapshot.rs"]
pub(super) mod snapshot;
use std::os::windows::ffi::OsStringExt;

use deskpane_protocol::CaptureTarget;
use windows::core::Interface;
use windows::Win32::Foundation::{E_ACCESSDENIED, HANDLE, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};

use crate::capture::{
    hash_cursor_bytes, CaptureBackend, CaptureError, CapturedGpuFrame, CursorBitmapFormat,
    CursorBitmapPayload, CursorPosition, CursorShapeDelta, CursorShapeProvider,
};
use crate::color::d3d11_nv12::Plan1CursorOverlay;
use super::region::{Changed, Placement};

/// Dirty and move rectangles of one frame beyond this are not attributed.
/// Video changes use a few; 512 keep the union under about 0.25 ms.
const METADATA_RECTS: usize = 512;

/// RECTs to reserve for `bytes` of frame metadata, or None when even the
/// larger move records would exceed the budget.
fn metadata_len(bytes: usize) -> Option<usize> {
    let largest = METADATA_RECTS * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
    (bytes > 0 && bytes <= largest).then(|| bytes.div_ceil(std::mem::size_of::<RECT>()))
}

/// Whether a frame's parsed move and dirty rectangles fit the budget.
fn attributable(moves: usize, dirty: usize) -> bool {
    moves + dirty <= METADATA_RECTS
}

/// DXGI cursor shape tracker fed directly from `IDXGIOutputDuplication::AcquireNextFrame`
/// without any extra Win32 cursor syscall.
#[derive(Debug, Default)]
pub struct DxgiCursorProvider {
    last_shape_id: u64,
    position: CursorPosition,
    current_bitmap: Option<CursorBitmapPayload>,
    pending_delta: Option<CursorShapeDelta>,
}

impl DxgiCursorProvider {
    pub fn update_from_frame(
        &mut self,
        dupl: &IDXGIOutputDuplication,
        frame_info: &DXGI_OUTDUPL_FRAME_INFO,
        scratch: &mut Vec<u8>,
    ) -> Result<(), CaptureError> {
        let mut changed = false;
        if frame_info.LastMouseUpdateTime != 0 {
            let next_pos = CursorPosition {
                x: frame_info.PointerPosition.Position.x,
                y: frame_info.PointerPosition.Position.y,
                visible: frame_info.PointerPosition.Visible.as_bool(),
            };
            if next_pos != self.position {
                self.position = next_pos;
                changed = true;
            }
        }

        if frame_info.PointerShapeBufferSize > 0 {
            let buf_size = frame_info.PointerShapeBufferSize as usize;
            if scratch.len() < buf_size {
                scratch.resize(buf_size, 0);
            }
            let mut required: u32 = 0;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let res = unsafe {
                dupl.GetFramePointerShape(
                    frame_info.PointerShapeBufferSize,
                    scratch.as_mut_ptr().cast(),
                    &mut required,
                    &mut shape_info,
                )
            };
            res.map_err(|e| duplication_error("GetFramePointerShape", e))?;
            if required > 0 {
                let raw = &scratch[..(required as usize).min(scratch.len())];
                if let Some(payload) = decode_dxgi_pointer_shape(&shape_info, raw) {
                    let shape_id = hash_cursor_bytes(
                        payload.width,
                        payload.height,
                        payload.hotspot_x,
                        payload.hotspot_y,
                        &payload.bgra_pixels,
                    );
                    let shape_changed = shape_id != self.last_shape_id;
                    self.last_shape_id = shape_id;
                    self.current_bitmap = Some(payload.clone());
                    self.pending_delta = Some(CursorShapeDelta {
                        shape_id,
                        is_visible: self.position.visible,
                        position: self.position,
                        payload: if shape_changed { Some(payload) } else { None },
                    });
                    return Ok(());
                }
            }
            return Err(CaptureError::Backend("invalid DXGI pointer shape".into()));
        }

        if changed {
            self.pending_delta = Some(CursorShapeDelta {
                shape_id: self.last_shape_id,
                is_visible: self.position.visible,
                position: self.position,
                payload: None,
            });
        }
        Ok(())
    }

    pub fn plan1_overlay(&self) -> Option<Plan1CursorOverlay> {
        if !self.position.visible {
            return None;
        }
        let bmp = self.current_bitmap.as_ref()?;
        Some(Plan1CursorOverlay {
            // DXGI already reports the top-left corner, not the hot spot.
            x: self.position.x,
            y: self.position.y,
            masked: bmp.format != CursorBitmapFormat::Bgra32,
            width: bmp.width,
            height: bmp.height,
            shape_id: self.last_shape_id,
            bgra_pixels: bmp.bgra_pixels.clone(),
        })
    }
}

impl CursorShapeProvider for DxgiCursorProvider {
    fn poll_cursor_delta(&mut self) -> Option<CursorShapeDelta> {
        self.pending_delta.take()
    }
}

fn decode_dxgi_pointer_shape(
    info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    raw: &[u8],
) -> Option<CursorBitmapPayload> {
    let w = info.Width;
    let pitch = info.Pitch as usize;
    if w == 0 || pitch == 0 {
        return None;
    }

    let shape_type = info.Type;
    let masked = shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
    if masked || shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
        let h = info.Height;
        if h == 0 || pitch < (w as usize) * 4 || raw.len() < pitch * (h as usize) {
            return None;
        }
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for row in 0..(h as usize) {
            let src = &raw[row * pitch..row * pitch + (w as usize) * 4];
            let dst = &mut bgra[row * (w as usize) * 4..(row + 1) * (w as usize) * 4];
            dst.copy_from_slice(src);
        }
        Some(CursorBitmapPayload {
            width: w,
            height: h,
            hotspot_x: info.HotSpot.x,
            hotspot_y: info.HotSpot.y,
            format: if masked { CursorBitmapFormat::MaskedColor } else { CursorBitmapFormat::Bgra32 },
            bgra_pixels: bgra,
        })
    } else if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        // Monochrome shape stores AND mask in top half and XOR mask in bottom half.
        let h = info.Height / 2;
        if h == 0 || pitch < (w as usize).div_ceil(8) || raw.len() < pitch * (info.Height as usize) {
            return None;
        }
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for row in 0..(h as usize) {
            for col in 0..(w as usize) {
                let byte_idx = col / 8;
                let bit_mask = 0x80u8 >> (col % 8);
                let and_bit = (raw[row * pitch + byte_idx] & bit_mask) != 0;
                let xor_bit = (raw[(row + h as usize) * pitch + byte_idx] & bit_mask) != 0;
                let d = (row * (w as usize) + col) * 4;
                // Store monochrome cursors in the same mask representation
                // as masked-color ones: replace (0) or invert/blend (255).
                bgra[d..d + 3].fill(if xor_bit { 255 } else { 0 });
                bgra[d + 3] = if and_bit { 255 } else { 0 };
            }
        }
        Some(CursorBitmapPayload {
            width: w,
            height: h,
            hotspot_x: info.HotSpot.x,
            hotspot_y: info.HotSpot.y,
            format: CursorBitmapFormat::MonochromeXor,
            bgra_pixels: bgra,
        })
    } else {
        None
    }
}

/// DXGI Desktop Duplication full-display capture backend (Track A).
///
/// Runs on a windowless `COINIT_MULTITHREADED` thread inside Session 1 `SYSTEM` `--agent`,
/// sharing a single `ID3D11Device` with the BGRA->NV12 converter and NVENC/MFT encoder.
pub struct DxgiCaptureBackend {
    stream_id: u16,
    target: CaptureTarget,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    desktop: BoundDesktop,
    duplication: IDXGIOutputDuplication,
    /// Stable GPU-resident copy of the acquired desktop frame so we can immediately release
    /// DXGI's frame slot (`ReleaseFrame`) before color conversion & hardware encoding.
    staging_gpu_tex: Arc<ID3D11Texture2D>,
    spare: Vec<Arc<ID3D11Texture2D>>,
    width: u32,
    height: u32,
    qpc_freq: i64,
    cursor_provider: DxgiCursorProvider,
    pointer_scratch: Vec<u8>,
    output: IDXGIOutput,
    first: FirstImage,
    missing_image: bool,
    first_poll: Option<Instant>,
    pub(crate) sample: AcquireSample,
    placement: Option<Placement>,
    /// Reused for frame metadata, at most `METADATA_RECTS` rectangles.
    metadata: Vec<RECT>,
    changed: Changed,
    pub(crate) foreground: Option<[i32; 4]>,
}

// `DxgiCaptureBackend` is constructed and driven on a single dedicated capture thread.
unsafe impl Send for DxgiCaptureBackend {}

impl DxgiCaptureBackend {
    pub fn new(stream_id: u16, display_id: String) -> Result<Self, String> {
        let desktop = BoundDesktop::attach()?;
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        let qpc_freq = freq.max(1);

        let (adapter, output) = find_adapter_and_output(&display_id)?;
        let (device, context) = create_shared_d3d11_device(&adapter)?;
        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|e| format!("IDXGIOutput1 cast failed: {e}"))?;

        let (duplication, width, height) = create_duplication(&output1, &device)
            .map_err(|e| format!("DuplicateOutput failed: {e}"))?;
        let staging_gpu_tex = create_bgra_gpu_texture(&device, width, height)?;
        let placement = unsafe { output.GetDesc() }.ok().map(|d| {
            let r = d.DesktopCoordinates;
            Placement {
                origin: (r.left, r.top),
                size: (r.right - r.left, r.bottom - r.top),
                // IDENTITY = 1, ROTATE90 = 2, ROTATE180 = 3, ROTATE270 = 4.
                turns: (d.Rotation.0 - 1).clamp(0, 3) as u8,
            }
        });

        Ok(Self {
            stream_id,
            target: CaptureTarget::Display {
                display_id: display_id.clone(),
            },
            device,
            context,
            desktop,
            duplication,
            staging_gpu_tex: Arc::new(staging_gpu_tex),
            spare: Vec::new(),
            width,
            height,
            qpc_freq,
            cursor_provider: DxgiCursorProvider::default(),
            pointer_scratch: Vec::with_capacity(16 * 1024),
            output,
            first: FirstImage::default(),
            missing_image: false,
            first_poll: None,
            sample: AcquireSample::default(),
            placement,
            metadata: Vec::new(),
            changed: Changed::default(),
            foreground: None,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Retain the pixels, not just the COM object, until conversion finishes.
    pub(crate) fn lease(&self) -> Arc<ID3D11Texture2D> {
        self.staging_gpu_tex.clone()
    }

    pub(crate) fn parallel_safe(&self) -> bool {
        self.context.cast::<ID3D11Multithread>().is_ok_and(|mt| unsafe {
            let _ = mt.SetMultithreadProtected(true);
            mt.GetMultithreadProtected().as_bool()
        })
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn plan1_cursor_overlay(&self) -> Option<Plan1CursorOverlay> {
        self.cursor_provider.plan1_overlay()
    }

    pub fn cursor_provider_mut(&mut self) -> &mut DxgiCursorProvider {
        &mut self.cursor_provider
    }

    pub fn now_qpc_us(&self) -> u64 {
        qpc_us()
    }

    fn present_instant(&self, last_present_qpc: i64, now: Instant) -> Option<Instant> {
        if last_present_qpc <= 0 {
            return None;
        }
        let mut now_qpc = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut now_qpc);
        }
        if now_qpc <= last_present_qpc {
            return Some(now);
        }
        let delta_ticks = (now_qpc - last_present_qpc) as u128;
        let age_ns = delta_ticks.saturating_mul(1_000_000_000) / (self.qpc_freq as u128);
        let age = std::time::Duration::from_nanos(age_ns.min(u128::from(u64::MAX)) as u64);
        now.checked_sub(age)
    }

    pub fn desktop_id(&self) -> u64 {
        self.desktop.id
    }

    pub fn ordinary(&self) -> bool {
        self.desktop.ordinary
    }

    /// Called only after successful DXGI binding and a no-change observation.
    /// Keep the duplication alive while sampling the very same display once.
    fn initial_snapshot(&mut self) -> Result<Option<CapturedGpuFrame>, CaptureError> {
        let elapsed = self.first_poll.expect("started polling").elapsed();
        if !self.first.try_snapshot(elapsed, self.desktop.ordinary) {
            return Ok(None);
        }
        let result = checked_snapshot(
            || self.still_current() && bound_desktop_id() == Ok(self.desktop.id),
            || snapshot::copy(&self.output, &self.context, &self.staging_gpu_tex, self.width, self.height),
        ).ok_or_else(|| CaptureError::AccessLost("input desktop changed or unavailable".into()))?;
        self.sample.snapshot = result;
        if result == SnapshotResult::OutputChanged {
            return Err(CaptureError::AccessLost("display changed; recreate device".into()));
        }
        if result != SnapshotResult::Copied {
            return Ok(None);
        }
        unsafe { self.device.GetDeviceRemovedReason() }
            .map_err(|e| CaptureError::Backend(format!("snapshot upload failed: {e}")))?;
        Ok(Some(self.frame(None)))
    }

    fn frame(&mut self, present_at: Option<Instant>) -> CapturedGpuFrame {
        let force_idr = !self.first.ready();
        self.first.desktop();
        CapturedGpuFrame {
            stream_id: self.stream_id,
            texture: (*self.staging_gpu_tex).clone(),
            keyed_mutex: None,
            width: self.width,
            height: self.height,
            capture_ts_us: self.now_qpc_us(),
            present_at,
            dirty_rects: Vec::new(),
            cursor_delta: self.cursor_provider.poll_cursor_delta(),
            force_idr,
        }
    }

    pub fn still_current(&self) -> bool {
        use crate::pipeline::monotonic_us;
        let begin =
            tracing::enabled!(target: "video_timing", tracing::Level::TRACE).then(monotonic_us);
        let matches = current_desktop_id().is_ok_and(|id| id == self.desktop.id);
        if let Some(begin_us) = begin {
            tracing::trace!(target: "video_timing", site = "dxgi", stream_id = self.stream_id,
                begin_us, end_us = monotonic_us(), matches, "desktop_query");
        }
        matches
    }
}

// Bind before enumerating adapters. Restore the original desktop before
// closing the owned handle (CloseDesktop fails on an attached handle).
pub(super) struct BoundDesktop {
    original: HDESK,
    attached: HDESK,
    pub(super) id: u64,
    pub(super) ordinary: bool,
}

fn desktop_identity(handle: HDESK) -> Result<(u64, bool), String> {
    let mut name = [0u16; 256];
    unsafe {
        GetUserObjectInformationW(
            HANDLE(handle.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            std::mem::size_of_val(&name) as u32,
            None,
        )
        .map_err(|e| format!("desktop identity unavailable: {e}"))?;
    }
    let name = &name[..name.iter().position(|&v| v == 0).unwrap_or(name.len())];
    let id = name.iter().fold(14695981039346656037u64, |h, c| {
        (h ^ u64::from(*c)).wrapping_mul(1099511628211)
    });
    Ok((id, name.iter().copied().eq("Default".encode_utf16())))
}

fn desktop_id(handle: HDESK) -> Result<u64, String> {
    desktop_identity(handle).map(|(id, _)| id)
}

fn open_input() -> Result<HDESK, String> {
    unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0),
        )
    }
    .map_err(|e| format!("OpenInputDesktop: {e}"))
}

pub fn bound_desktop_id() -> Result<u64, String> {
    let handle =
        unsafe { GetThreadDesktop(windows::Win32::System::Threading::GetCurrentThreadId()) }
            .map_err(|e| e.to_string())?;
    desktop_id(handle)
}

pub fn current_desktop_id() -> Result<u64, String> {
    let handle = open_input()?;
    let id = desktop_id(handle);
    unsafe {
        let _ = CloseDesktop(handle);
    }
    id
}

impl BoundDesktop {
    pub(super) fn attach() -> Result<Self, String> {
        unsafe {
            let original =
                GetThreadDesktop(windows::Win32::System::Threading::GetCurrentThreadId())
                    .map_err(|e| e.to_string())?;
            let attached = open_input()?;
            let result = desktop_identity(attached).and_then(|(id, ordinary)| {
                SetThreadDesktop(attached).map_err(|e| format!("SetThreadDesktop: {e}"))?;
                Ok(Self {
                    original,
                    attached,
                    id,
                    ordinary,
                })
            });
            if result.is_err() {
                let _ = CloseDesktop(attached);
            }
            result
        }
    }
}

impl Drop for BoundDesktop {
    fn drop(&mut self) {
        unsafe {
            if SetThreadDesktop(self.original).is_ok() {
                let _ = CloseDesktop(self.attached);
            }
        }
    }
}

fn duplication_error(operation: &str, error: windows::core::Error) -> CaptureError {
    match error.code() {
        DXGI_ERROR_ACCESS_LOST => CaptureError::AccessLost("DXGI_ERROR_ACCESS_LOST".into()),
        E_ACCESSDENIED => CaptureError::SecureDesktopProtected(format!("{operation} E_ACCESSDENIED")),
        // Localized descriptions can span multiple lines and hide the HRESULT.
        _ => CaptureError::Backend(format!("{operation} failed: 0x{:08X}", error.code().0 as u32)),
    }
}

impl CaptureBackend for DxgiCaptureBackend {
    fn target(&self) -> &CaptureTarget {
        &self.target
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedGpuFrame>, CaptureError> {
        self.first_poll.get_or_insert_with(Instant::now);
        self.sample = AcquireSample { source_updates: Some(0), ..Default::default() };
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_resource: Option<IDXGIResource> = None;

        let hr = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_resource)
        };
        if !self.still_current() {
            if hr.is_ok() {
                unsafe {
                    let _ = self.duplication.ReleaseFrame();
                }
            }
            return Err(CaptureError::AccessLost(
                "input desktop changed or unavailable".into(),
            ));
        }
        if let Err(err) = hr {
            let code = err.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                self.sample.wait_timeout = true;
                return self.initial_snapshot();
            }
            return Err(duplication_error("AcquireNextFrame", err));
        }

        // Always release the DXGI frame before returning!
        let _release_guard = DxgiFrameGuard {
            dupl: &self.duplication,
        };

        // Count here, before a newer present replaces a parked image. DXGI
        // reports zero for pointer-only updates and coalesces desktop presents.
        if frame_info.LastPresentTime != 0 {
            self.sample.source_updates = Some(frame_info.AccumulatedFrames.max(1));
        }
        self.sample.protected = frame_info.ProtectedContentMaskedOut.as_bool();
        self.first.observe_mask(self.sample.protected);
        self.cursor_provider.update_from_frame(
            &self.duplication,
            &frame_info,
            &mut self.pointer_scratch,
        )?;
        let updated_at = frame_info.LastPresentTime.max(frame_info.LastMouseUpdateTime);
        // A successful acquire may describe only the pointer. Retain its
        // shape, but never bootstrap from its potentially empty texture.
        match classify(frame_info.LastPresentTime, frame_info.LastMouseUpdateTime,
            frame_info.PointerShapeBufferSize, desktop_resource.is_some()) {
            Acquired::Empty => {
                self.sample.wait_timeout = !self.sample.protected;
                drop(_release_guard);
                return self.initial_snapshot();
            }
            Acquired::PointerOnly => {
                self.sample.pointer_only = true;
                if self.missing_image {
                    return Ok(None);
                }
                drop(_release_guard);
                if self.first.ready() {
                    let at = self.present_instant(updated_at, Instant::now());
                    return Ok(Some(self.frame(at)));
                }
                return self.initial_snapshot();
            }
            Acquired::NoTexture => {
                self.sample.missing_texture = true;
                self.missing_image = true;
                return Ok(None);
            }
            Acquired::Image => self.missing_image = false,
        }
        self.sample.foreground = match self.placement.zip(self.foreground) {
            Some((placement, window)) => {
                self.changed.start(placement, window);
                changed_in_foreground(&self.duplication, &mut self.metadata, &mut self.changed, &frame_info)
            }
            None => None,
        };
        let resource = desktop_resource.expect("classified as an image");
        let src_tex: ID3D11Texture2D = resource
            .cast()
            .map_err(|e| CaptureError::Backend(format!("desktop resource cast failed: {e}")))?;

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };
        if src_desc.Width != self.width || src_desc.Height != self.height {
            return Err(CaptureError::AccessLost("display resized".into()));
        }

        // Only the producer can create new leases. The encoder retains the
        // cached image and possibly a parked sample. Never write either one.
        if Arc::strong_count(&self.staging_gpu_tex) > 1 {
            let next = if let Some(i) = self.spare.iter().position(|t| Arc::strong_count(t) == 1) {
                self.spare.swap_remove(i)
            } else {
                // Cache, parked sample, in-flight poll, mailbox and this copy.
                if self.spare.len() >= 4 {
                    return Err(CaptureError::Backend("capture surface pool exhausted".into()));
                }
                Arc::new(create_bgra_gpu_texture(&self.device, self.width, self.height)
                    .map_err(CaptureError::Backend)?)
            };
            self.spare.push(std::mem::replace(&mut self.staging_gpu_tex, next));
        }
        unsafe {
            self.context.CopyResource(&*self.staging_gpu_tex, &src_tex);
        }

        let present_at = self.present_instant(updated_at, Instant::now());
        drop(_release_guard);
        Ok(Some(self.frame(present_at)))
    }

    fn handle_resize(&mut self, new_width: u32, new_height: u32) -> Result<(), CaptureError> {
        if new_width == 0 || new_height == 0 {
            return Ok(());
        }
        Err(CaptureError::AccessLost(
            "display changed; recreate device".into(),
        ))
    }
}

/// Reads this frame's move and dirty rectangles. Failure only loses the
/// attribution, never the frame.
fn changed_in_foreground(
    duplication: &IDXGIOutputDuplication,
    metadata: &mut Vec<RECT>,
    changed: &mut Changed,
    info: &DXGI_OUTDUPL_FRAME_INFO,
) -> Option<(u32, u32)> {
    let rect = std::mem::size_of::<RECT>();
    let len = metadata_len(info.TotalMetadataBufferSize as usize)?;
    if metadata.len() < len {
        metadata.resize(len, RECT::default());
    }
    let buffer = (len * rect) as u32;
    let mut used = 0;
    let moved;
    unsafe {
        // RECT and DXGI_OUTDUPL_MOVE_RECT are both 4-byte aligned.
        let moves = metadata.as_mut_ptr().cast::<DXGI_OUTDUPL_MOVE_RECT>();
        duplication.GetFrameMoveRects(buffer, moves, &mut used).ok()?;
        moved = used as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        for m in std::slice::from_raw_parts(moves, moved) {
            let d = m.DestinationRect;
            changed.add([d.left, d.top, d.right, d.bottom]);
        }
        duplication
            .GetFrameDirtyRects(buffer, metadata.as_mut_ptr(), &mut used)
            .ok()?;
    }
    let dirty = used as usize / rect;
    if !attributable(moved, dirty) {
        return None;
    }
    for d in &metadata[..dirty] {
        changed.add([d.left, d.top, d.right, d.bottom]);
    }
    Some(changed.result())
}

struct DxgiFrameGuard<'a> {
    dupl: &'a IDXGIOutputDuplication,
}

impl Drop for DxgiFrameGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.dupl.ReleaseFrame();
        }
    }
}

fn find_adapter_and_output(display_id: &str) -> Result<(IDXGIAdapter1, IDXGIOutput), String> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))? };
    let normalized_target = display_id.trim_start_matches(r"\\.\").to_ascii_uppercase();
    let mut fallback: Option<(IDXGIAdapter1, IDXGIOutput)> = None;

    let mut adapter_idx = 0u32;
    loop {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(format!("EnumAdapters1 failed: {e}")),
        };
        adapter_idx += 1;

        let mut out_idx = 0u32;
        loop {
            let output = match unsafe { adapter.EnumOutputs(out_idx) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(format!("EnumOutputs failed: {e}")),
            };
            out_idx += 1;

            let desc = match unsafe { output.GetDesc() } {
                Ok(d) => d,
                Err(_) => continue,
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let nul = desc
                .DeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.DeviceName.len());
            let name = OsString::from_wide(&desc.DeviceName[..nul])
                .to_string_lossy()
                .into_owned();
            let clean = name.trim_start_matches(r"\\.\").to_ascii_uppercase();

            if fallback.is_none() {
                fallback = Some((adapter.clone(), output.clone()));
            }
            if !normalized_target.is_empty() && clean == normalized_target {
                return Ok((adapter, output));
            }
        }
    }

    if !normalized_target.is_empty() {
        return Err(format!("DXGI display unavailable: {display_id}"));
    }
    fallback.ok_or_else(|| format!("no desktop-attached DXGI output found for '{display_id}'"))
}

pub(crate) fn qpc_us() -> u64 {
    static FREQUENCY: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let freq = *FREQUENCY.get_or_init(|| {
        let mut freq = 0;
        unsafe { let _ = QueryPerformanceFrequency(&mut freq); }
        freq.max(1)
    });
    let mut counter = 0;
    unsafe { let _ = QueryPerformanceCounter(&mut counter); }
    ((counter.max(0) as u128) * 1_000_000 / (freq as u128)) as u64
}

fn create_shared_d3d11_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
    }

    let device = device.ok_or("D3D11CreateDevice returned null device")?;
    let context = context.ok_or("D3D11CreateDevice returned null context")?;

    // Enable multithread protection + high GPU priority (7)
    // so full-load games never starve DeskPane's capture/NV12/NVENC pipeline.
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
        unsafe {
            let _ = dxgi_dev.SetGPUThreadPriority(7);
        }
    }
    let _ = HANDLE::default();

    Ok((device, context))
}

fn create_duplication(
    output1: &IDXGIOutput1,
    device: &ID3D11Device,
) -> Result<(IDXGIOutputDuplication, u32, u32), CaptureError> {
    let dupl = unsafe { output1.DuplicateOutput(device) }.map_err(|e| {
        if e.code() == E_ACCESSDENIED {
            CaptureError::SecureDesktopProtected(format!("DuplicateOutput E_ACCESSDENIED: {e}"))
        } else if e.code() == DXGI_ERROR_ACCESS_LOST {
            CaptureError::AccessLost(format!("DuplicateOutput access lost: {e}"))
        } else {
            CaptureError::Backend(format!("DuplicateOutput failed: {e}"))
        }
    })?;

    let dupl_desc = unsafe { dupl.GetDesc() };
    let width = dupl_desc.ModeDesc.Width.max(2);
    let height = dupl_desc.ModeDesc.Height.max(2);
    Ok((dupl, width, height))
}

fn create_bgra_gpu_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .map_err(|e| format!("CreateTexture2D BGRA failed: {e}"))?;
    }
    tex.ok_or_else(|| "CreateTexture2D BGRA returned null".into())
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    #[test]
    fn budget_counts_records_not_bytes() {
        let mv = std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        let rect = std::mem::size_of::<RECT>();
        assert_eq!(metadata_len(0), None);
        // Move records are larger than dirty ones; 341 and 342 both fit.
        assert_eq!(metadata_len(341 * mv), Some((341 * mv).div_ceil(rect)));
        assert_eq!(metadata_len(342 * mv), Some((342 * mv).div_ceil(rect)));
        assert!(metadata_len(512 * mv).is_some());
        assert_eq!(metadata_len(512 * mv + 1), None);
        // Mixed batches are limited by their combined count.
        assert!(metadata_len(256 * mv + 256 * rect).is_some());
        assert!(attributable(342, 0));
        assert!(attributable(256, 256));
        assert!(attributable(0, 512));
        assert!(!attributable(256, 257));
        assert!(!attributable(0, 513));
    }
}
#[cfg(test)]
mod cursor_tests {
    use super::*;

    #[test]
    fn shape_and_frame_access_loss_use_the_same_recovery_path() {
        for operation in ["GetFramePointerShape", "AcquireNextFrame"] {
            let error = duplication_error(operation, DXGI_ERROR_ACCESS_LOST.into());
            assert!(matches!(error, CaptureError::AccessLost(reason) if reason == "DXGI_ERROR_ACCESS_LOST"));
            assert!(matches!(duplication_error(operation, E_ACCESSDENIED.into()),
                CaptureError::SecureDesktopProtected(_)));
            let invalid = windows::Win32::Graphics::Dxgi::DXGI_ERROR_INVALID_CALL;
            assert!(matches!(duplication_error(operation, invalid.into()),
                CaptureError::Backend(reason) if reason == format!("{operation} failed: 0x887A0001")));
        }
    }

    #[test]
    fn visibility_affects_the_overlay_not_delivery_or_shape_retention() {
        let mut provider = DxgiCursorProvider {
            position: CursorPosition { x: 12, y: -3, visible: false },
            ..Default::default()
        };
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32,
            Width: 2, Height: 2, Pitch: 8,
            HotSpot: windows::Win32::Foundation::POINT { x: 1, y: 1 },
        };
        provider.current_bitmap = decode_dxgi_pointer_shape(&info, &[255; 16]);
        assert!(provider.plan1_overlay().is_none());
        provider.position.visible = true;
        let shown = provider.plan1_overlay().unwrap();
        assert_eq!((shown.x, shown.y), (12, -3));
        assert!(!shown.masked);
        provider.position.visible = false;
        assert!(provider.plan1_overlay().is_none());
        provider.current_bitmap = decode_dxgi_pointer_shape(&info, &[33; 16]);
        provider.position.visible = true;
        assert_eq!(provider.plan1_overlay().unwrap().bgra_pixels, [33; 16]);
    }

    #[test]
    fn monochrome_preserves_replace_transparent_and_inverse_masks() {
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            Width: 4, Height: 2, Pitch: 1, ..Default::default()
        };
        let bitmap = decode_dxgi_pointer_shape(&info, &[0x30, 0x50]).unwrap();
        assert_eq!(bitmap.bgra_pixels, [
            0, 0, 0, 0, 255, 255, 255, 0, 0, 0, 0, 255, 255, 255, 255, 255
        ]);
        info.Type = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
        info.Height = 1;
        assert!(decode_dxgi_pointer_shape(&info, &[0; 16]).is_none());
        info.Pitch = 16;
        let color = decode_dxgi_pointer_shape(&info, &bitmap.bgra_pixels).unwrap();
        assert_eq!(color.bgra_pixels, bitmap.bgra_pixels);
    }
}
