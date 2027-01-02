//! DeskPane addition: live NV12 video drawn through the polychrome sprite path.
//!
//! GPUI has no Windows surface primitive. A [`VideoSurface`] instead owns an
//! `ImageId`. The atlas gives that image a dedicated render target, and the
//! renderer converts the newest NV12 frame into it before drawing the scene.
//! Layout, clipping, stacking and scaling therefore stay GPUI's own.

use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use gpui::{DevicePixels, ImageId, Size};
use parking_lot::Mutex;
use windows::{
    Win32::Graphics::{
        Direct3D::{Fxc::D3DCompile, *},
        Direct3D11::*,
        Dxgi::Common::*,
    },
    core::{Interface, PCSTR, s},
};

/// Decoded 8-bit NV12 pixels, either in memory or on the renderer's device.
pub enum Pixels {
    /// Tightly describes one system-memory NV12 image.
    Memory {
        bytes: Vec<u8>,
        stride: usize,
        /// Byte offset of the interleaved chroma plane.
        chroma: usize,
    },
    /// A shader-readable NV12 texture created on [`device`].
    Texture(ID3D11Texture2D),
}

/// YCbCr encoding. The Host sends full-range BT.601 by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encoding {
    pub bt709: bool,
    pub limited: bool,
}

pub struct VideoFrame {
    /// Visible size. The backing store may be larger because of codec alignment.
    pub width: u32,
    pub height: u32,
    pub encoding: Encoding,
    pub pixels: Pixels,
}

// SAFETY: The texture is immutable after construction. Its device has
// multithread protection enabled before any frame can be created.
unsafe impl Send for VideoFrame {}
unsafe impl Sync for VideoFrame {}

#[derive(Default)]
struct Current {
    version: u64,
    frame: Option<Arc<VideoFrame>>,
}

/// One image identity whose content is replaced for every displayed frame.
pub struct VideoSurface {
    width: u32,
    height: u32,
    current: Mutex<Current>,
    receipts: Mutex<Weak<SwapChainReceipts>>,
    polling: std::sync::atomic::AtomicBool,
}

static SURFACES: Mutex<Option<HashMap<usize, Weak<VideoSurface>>>> = Mutex::new(None);
static VERSION: AtomicU64 = AtomicU64::new(1);

impl VideoSurface {
    pub fn new(id: ImageId, width: u32, height: u32) -> Arc<Self> {
        let surface = Arc::new(Self {
            width,
            height,
            current: Default::default(),
            receipts: Default::default(),
            polling: Default::default(),
        });
        let mut map = SURFACES.lock();
        let map = map.get_or_insert_default();
        map.retain(|_, s| s.strong_count() > 0);
        map.insert(id.0, Arc::downgrade(&surface));
        surface
    }

    pub(crate) fn attach_receipts(&self, receipts: &Arc<SwapChainReceipts>) {
        *self.receipts.lock() = Arc::downgrade(receipts);
    }

    /// Arm only one next-frame callback, including on a static final picture.
    pub fn begin_poll(&self) -> bool {
        !self.polling.swap(true, Relaxed)
    }

    /// Zero waits for the next refresh. A positive delay keeps one timer
    /// armed without continuously waking a static window.
    pub fn poll(&self) -> Option<Duration> {
        let receipts = self.receipts.lock().upgrade();
        let next = receipts.and_then(|r| r.poll());
        self.polling.store(next.is_some(), Relaxed);
        next
    }

    pub fn needs_redraw(&self) -> bool {
        self.receipts.lock().upgrade().is_some_and(|r| r.queue.lock().needs_redraw)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Sets what the next draw shows. Repeating the same frame uploads nothing.
    pub fn show(&self, frame: &Arc<VideoFrame>) {
        let mut current = self.current.lock();
        if current.frame.as_ref().is_some_and(|f| Arc::ptr_eq(f, frame)) {
            return;
        }
        *current = Current {
            version: VERSION.fetch_add(1, Relaxed),
            frame: Some(frame.clone()),
        };
    }

    fn current(&self) -> (u64, Option<Arc<VideoFrame>>) {
        let current = self.current.lock();
        (current.version, current.frame.clone())
    }
}

pub(crate) fn find(id: ImageId) -> Option<Arc<VideoSurface>> {
    SURFACES.lock().as_ref()?.get(&id.0)?.upgrade()
}

pub(crate) fn atlas_size(surface: &VideoSurface) -> Size<DevicePixels> {
    gpui::size(
        DevicePixels(surface.width as i32),
        DevicePixels(surface.height as i32),
    )
}

// ---- Presentation receipts, matching the macOS renderer patch ----

#[derive(Clone, Copy, Debug)]
pub enum SurfaceEvent {
    Committed,
    /// No evidence of which image reached the screen. Never count as an ACK.
    Unconfirmed,
    /// Statistics have been missing long enough to tell the user.
    Delayed,
    /// Seconds on the QueryPerformanceCounter clock.
    Presented(f64),
}
pub type SurfaceTrace = Arc<dyn Fn(SurfaceEvent) + Send + Sync>;
static OBSERVER: Mutex<Option<(usize, SurfaceTrace)>> = Mutex::new(None);

/// The flip queue belongs to a single swap chain. A successful Present(0)
/// can still be displaced by a later submission before the next refresh.
#[derive(Default)]
pub struct PresentQueue {
    pending: std::collections::VecDeque<(u32, SurfaceTrace)>,
    polls: u8,
    needs_redraw: bool,
}

impl PresentQueue {
    const FAST_POLLS: u8 = 8;

    pub fn submitted(&mut self, id: Option<u32>, trace: SurfaceTrace) {
        trace(SurfaceEvent::Committed);
        let Some(id) = id.filter(|id| *id != 0) else {
            // No statistic can identify this draw. Retry the draw itself,
            // never associate its pixels with a previous ID.
            self.pending.clear();
            self.needs_redraw = true;
            self.polls = self.polls.saturating_add(1);
            trace(self.missing_event());
            return;
        };
        self.needs_redraw = false;
        if self.pending.len() == 16 {
            self.pending.pop_front();
        }
        self.pending.push_back((id, trace));
    }

    /// A count identifies the *last displayed* present, not a fence for all
    /// previous submissions. Retire skipped IDs without invoking their traces.
    pub fn displayed(&mut self, count: Option<u32>, time: f64) -> bool {
        let Some((_, latest)) = self.pending.back() else { return false };
        if let Some(index) = self.pending.iter().position(|(id, _)| Some(*id) == count) {
            let (_, trace) = self.pending.drain(..=index).next_back().unwrap();
            self.polls = 0;
            trace(SurfaceEvent::Presented(time));
        } else {
            self.polls = self.polls.saturating_add(1);
            if count.is_none() || self.polls >= Self::FAST_POLLS {
                latest(self.missing_event());
            }
        }
        !self.pending.is_empty()
    }

    fn missing_event(&self) -> SurfaceEvent {
        if self.polls >= Self::FAST_POLLS { SurfaceEvent::Delayed } else { SurfaceEvent::Unconfirmed }
    }

    /// A statistics gap is not evidence of displacement. Keep the bounded
    /// history until a matching flip, eviction by newer draws or chain teardown.
    pub fn retry_delay(&self) -> Option<Duration> {
        if self.needs_redraw {
            Some(Duration::from_millis(500))
        } else if self.pending.is_empty() {
            None
        } else if self.polls < Self::FAST_POLLS {
            Some(Duration::ZERO)
        } else {
            Some(Duration::from_millis(32 << (self.polls - Self::FAST_POLLS).min(4)))
        }
    }
}

pub(crate) struct SwapChainReceipts {
    chain: windows::Win32::Graphics::Dxgi::IDXGISwapChain1,
    queue: Mutex<PresentQueue>,
}

impl SwapChainReceipts {
    pub(crate) fn new(chain: &windows::Win32::Graphics::Dxgi::IDXGISwapChain1) -> Arc<Self> {
        Arc::new(Self { chain: chain.clone(), queue: Default::default() })
    }

    pub(crate) fn submitted(&self, trace: SurfaceTrace) {
        let id = unsafe { self.chain.GetLastPresentCount() }.ok();
        self.queue.lock().submitted(id, trace);
    }

    fn poll(&self) -> Option<Duration> {
        let mut queue = self.queue.lock();
        if queue.pending.is_empty() {
            return queue.retry_delay();
        }
        let mut stats = Default::default();
        let count = unsafe { self.chain.GetFrameStatistics(&mut stats) }
            .ok().map(|()| stats.PresentCount);
        queue.displayed(count, now_secs());
        queue.retry_delay()
    }
}

// Independent application windows can be drawn between desktop frames.
type WindowLookup = fn(usize) -> Option<SurfaceTrace>;
pub static WINDOW_TRACE: std::sync::OnceLock<WindowLookup> = std::sync::OnceLock::new();

/// Watches for the frame at address `id` reaching a window.
pub fn trace_surface(observer: Option<(usize, SurfaceTrace)>) {
    *OBSERVER.lock() = observer;
}

pub fn frame_id(frame: &Arc<VideoFrame>) -> usize {
    Arc::as_ptr(frame) as usize
}

pub(crate) fn observer_for(drawn: &[usize]) -> Option<SurfaceTrace> {
    if let Some((_, callback)) = OBSERVER.lock().as_ref().filter(|(id, _)| drawn.contains(id)) {
        return Some(callback.clone());
    }
    drawn.iter().copied().find_map(WINDOW_TRACE.get()?)
}

// ---- Device shared with the decoder ----

static DEVICE: Mutex<Option<ID3D11Device>> = Mutex::new(None);

pub(crate) fn publish_device(device: &ID3D11Device) {
    unsafe {
        let Ok(threads) = device.cast::<ID3D11Multithread>() else {
            *DEVICE.lock() = None;
            return;
        };
        let _ = threads.SetMultithreadProtected(true);
    }
    *DEVICE.lock() = Some(device.clone());
}

/// The renderer's device, once GPUI has created one. Decoding straight onto it
/// avoids sharing handles between devices. It changes after a device loss.
pub fn device() -> Option<ID3D11Device> {
    DEVICE.lock().clone()
}

// ---- NV12 conversion ----

const SHADER: &str = r#"
Texture2D<float>  luma   : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState samp : register(s0);
cbuffer Params : register(b0) { float2 visible; float limited; float bt709; };
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) {
    V v;
    float2 t = float2((id << 1) & 2, id & 2);
    v.pos = float4(t * float2(2, -2) + float2(-1, 1), 0, 1);
    v.uv = t * visible;
    return v;
}
float4 ps(V v) : SV_Target {
    float  y = luma.Load(int3(v.pos.xy, 0));
    float2 c = chroma.Sample(samp, v.uv) - 128.0 / 255.0;
    if (limited > 0.5) { y = (y - 16.0 / 255.0) * 255.0 / 219.0; c *= 255.0 / 224.0; }
    float3 rgb = bt709 > 0.5
        ? float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x)
        : float3(y + 1.4020 * c.y, y - 0.344136 * c.x - 0.714136 * c.y, y + 1.7720 * c.x);
    return float4(saturate(rgb), 1);
}
"#;

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    let result = unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(error) = result {
        let detail = errors.map(|e| unsafe {
            String::from_utf8_lossy(std::slice::from_raw_parts(
                e.GetBufferPointer().cast::<u8>(),
                e.GetBufferSize(),
            ))
            .into_owned()
        });
        anyhow::bail!("compiling NV12 shader: {error} {}", detail.unwrap_or_default());
    }
    code.context("NV12 shader is empty")
}

struct Planes {
    size: (u32, u32),
    luma: ID3D11Texture2D,
    chroma: ID3D11Texture2D,
    views: [Option<ID3D11ShaderResourceView>; 2],
}

pub(crate) struct Converter {
    device: ID3D11Device,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    params: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    depth: ID3D11DepthStencilState,
    planes: Option<Planes>,
}

impl Converter {
    pub(crate) fn new(device: &ID3D11Device) -> Result<Self> {
        let code = |b: &ID3DBlob| unsafe {
            std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())
                .to_vec()
        };
        let (vs, ps) = (
            compile(s!("vs"), s!("vs_4_0"))?,
            compile(s!("ps"), s!("ps_4_0"))?,
        );
        unsafe {
            let (mut vertex, mut pixel, mut params) = (None, None, None);
            let (mut sampler, mut blend, mut raster, mut depth) = (None, None, None, None);
            device.CreateVertexShader(&code(&vs), None, Some(&mut vertex))?;
            device.CreatePixelShader(&code(&ps), None, Some(&mut pixel))?;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut params),
            )?;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: D3D11_FLOAT32_MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
            device.CreateBlendState(&desc, Some(&mut blend))?;
            device.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    ..Default::default()
                },
                Some(&mut raster),
            )?;
            device.CreateDepthStencilState(
                &D3D11_DEPTH_STENCIL_DESC::default(),
                Some(&mut depth),
            )?;
            Ok(Self {
                device: device.clone(),
                vertex: vertex.context("vertex shader")?,
                pixel: pixel.context("pixel shader")?,
                params: params.context("parameter buffer")?,
                sampler: sampler.context("sampler")?,
                blend: blend.context("blend state")?,
                raster: raster.context("rasterizer state")?,
                depth: depth.context("depth state")?,
                planes: None,
            })
        }
    }

    fn view(
        &self,
        texture: &ID3D11Texture2D,
        format: DXGI_FORMAT,
    ) -> Result<Option<ID3D11ShaderResourceView>> {
        let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut view = None;
        unsafe {
            self.device
                .CreateShaderResourceView(texture, Some(&desc), Some(&mut view))?
        };
        Ok(view)
    }

    fn plane(&self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?
        };
        texture.context("plane texture")
    }

    /// Draws `frame` over all of `target`. Leaves the caller to restore the
    /// output merger, rasterizer and viewport state it depends on.
    pub(crate) fn convert(
        &mut self,
        context: &ID3D11DeviceContext,
        frame: &VideoFrame,
        target: &ID3D11Texture2D,
    ) -> Result<()> {
        let (w, h) = (frame.width, frame.height);
        // Fraction of the chroma plane that is visible after codec padding.
        let (views, visible) = match &frame.pixels {
            Pixels::Texture(texture) => {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut desc) };
                (
                    [
                        self.view(texture, DXGI_FORMAT_R8_UNORM)?,
                        self.view(texture, DXGI_FORMAT_R8G8_UNORM)?,
                    ],
                    [w as f32 / desc.Width as f32, h as f32 / desc.Height as f32],
                )
            }
            Pixels::Memory {
                bytes,
                stride,
                chroma,
            } => {
                let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                let luma_end = stride * (h as usize - 1) + w as usize;
                let chroma_end = chroma + stride * (ch as usize - 1) + 2 * cw as usize;
                anyhow::ensure!(
                    *stride >= 2 * cw as usize
                        && luma_end <= bytes.len()
                        && chroma_end <= bytes.len(),
                    "NV12 buffer is smaller than {w}x{h}"
                );
                if self.planes.as_ref().is_none_or(|p| p.size != (w, h)) {
                    let luma = self.plane(w, h, DXGI_FORMAT_R8_UNORM)?;
                    let chroma = self.plane(cw, ch, DXGI_FORMAT_R8G8_UNORM)?;
                    let views = [
                        self.view(&luma, DXGI_FORMAT_R8_UNORM)?,
                        self.view(&chroma, DXGI_FORMAT_R8G8_UNORM)?,
                    ];
                    self.planes = Some(Planes {
                        size: (w, h),
                        luma,
                        chroma,
                        views,
                    });
                }
                let planes = self.planes.as_ref().context("planes")?;
                unsafe {
                    context.UpdateSubresource(
                        &planes.luma,
                        0,
                        None,
                        bytes.as_ptr().cast(),
                        *stride as u32,
                        0,
                    );
                    context.UpdateSubresource(
                        &planes.chroma,
                        0,
                        None,
                        bytes[*chroma..].as_ptr().cast(),
                        *stride as u32,
                        0,
                    );
                }
                (planes.views.clone(), [1., 1.])
            }
        };
        let params: [f32; 4] = [
            visible[0],
            visible[1],
            f32::from(u8::from(frame.encoding.limited)),
            f32::from(u8::from(frame.encoding.bt709)),
        ];
        unsafe {
            let mut output = None;
            self.device
                .CreateRenderTargetView(target, None, Some(&mut output))?;
            context.UpdateSubresource(&self.params, 0, None, params.as_ptr().cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[output]), None);
            context.OMSetBlendState(&self.blend, None, u32::MAX);
            context.OMSetDepthStencilState(&self.depth, 0);
            context.RSSetState(&self.raster);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: w as f32,
                Height: h as f32,
                MaxDepth: 1.,
                ..Default::default()
            }]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.VSSetShader(&self.vertex, None);
            context.PSSetShader(&self.pixel, None);
            let buffer = [Some(self.params.clone())];
            context.VSSetConstantBuffers(0, Some(&buffer));
            context.PSSetConstantBuffers(0, Some(&buffer));
            context.PSSetShaderResources(0, Some(&views));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None, None]));
            context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}

/// Atlas bookkeeping for one window.
pub(crate) struct Attached {
    pub(crate) surface: Weak<VideoSurface>,
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) version: u64,
    pub(crate) frame: usize,
}

impl Attached {
    /// The frame this window must convert before drawing, if any.
    pub(crate) fn pending(&self) -> Option<(u64, Arc<VideoFrame>)> {
        let (version, frame) = self.surface.upgrade()?.current();
        (version != self.version).then_some((version, frame?))
    }
}

/// QueryPerformanceCounter in seconds, the clock used for receipts.
pub fn now_secs() -> f64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut t, mut f) = (0, 0);
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    t as f64 / f.max(1) as f64
}
