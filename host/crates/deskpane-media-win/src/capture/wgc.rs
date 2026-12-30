//! Windows Graphics Capture (WGC) single-window capture backend and composite geometry.
//!
//! Strictly binds to a single top-level main window (`hwnd`, `pid`) and optionally
//! composites its owned menus/dialogs without ever reading or falling back to
//! full-desktop DXGI capture.

use deskpane_protocol::RemoteWindowRect;

/// Even-aligned canvas dimensions for hardware NV12/HEVC/H.264 encoders.
pub const MIN_WINDOW_CAPTURE_DIM: u32 = 16;
pub const MAX_WINDOW_CAPTURE_DIM: u32 = 7680;

/// One owned popup/menu/dialog window belonging strictly to the bound main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedPopupRect {
    pub hwnd: u64,
    pub rect: RemoteWindowRect,
}

/// Blit placement inside the single-window composite canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositePlacement {
    pub hwnd: u64,
    pub dst_x: u32,
    pub dst_y: u32,
    pub width: u32,
    pub height: u32,
}

/// Computed single-window + owned-popups canvas geometry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowCompositeLayout {
    /// Virtual-desktop coordinates covered by the encoded video frame.
    pub composite_rect: RemoteWindowRect,
    /// Even-aligned encoder width/height (`>= composite_rect.width/height`, clamped to max).
    pub canvas_width: u32,
    pub canvas_height: u32,
    /// Offset of the main window inside the canvas.
    pub main_offset: (u32, u32),
    /// Placements of visible owned menus/dialogs in z-order (bottom to top).
    pub popups: Vec<CompositePlacement>,
}

pub fn align_even_dim(dim: u32) -> u32 {
    let clamped = dim.clamp(MIN_WINDOW_CAPTURE_DIM, MAX_WINDOW_CAPTURE_DIM);
    if clamped.is_multiple_of(2) {
        clamped
    } else {
        (clamped + 1).min(MAX_WINDOW_CAPTURE_DIM)
    }
}

/// Computes the isolated composite canvas covering `main_rect` plus any visible
/// owned menus/dialogs in `popups`.
///
/// Popups are bounded to a reasonable halo around `main_rect` so a broken/offscreen
/// popup can never inflate the canvas to desktop scale.
pub fn compute_composite_layout(
    main_rect: RemoteWindowRect,
    popups: &[OwnedPopupRect],
) -> Option<WindowCompositeLayout> {
    if main_rect.width == 0 || main_rect.height == 0 {
        return None;
    }

    // Bound any owned popup to within 1920 px of the main window edges.
    const MAX_HALO: i32 = 1920;
    let halo_left = main_rect.x.saturating_sub(MAX_HALO);
    let halo_top = main_rect.y.saturating_sub(MAX_HALO);
    let halo_right = main_rect.right().saturating_add(MAX_HALO);
    let halo_bottom = main_rect.bottom().saturating_add(MAX_HALO);

    let mut union = main_rect;
    let mut accepted = Vec::new();
    for popup in popups {
        if popup.rect.width == 0 || popup.rect.height == 0 {
            continue;
        }
        if popup.rect.x < halo_left
            || popup.rect.y < halo_top
            || popup.rect.right() > halo_right
            || popup.rect.bottom() > halo_bottom
        {
            continue;
        }
        let candidate = union.union(popup.rect);
        if candidate.width > MAX_WINDOW_CAPTURE_DIM || candidate.height > MAX_WINDOW_CAPTURE_DIM {
            continue;
        }
        union = candidate;
        accepted.push(*popup);
    }

    let canvas_width = align_even_dim(union.width);
    let canvas_height = align_even_dim(union.height);
    let composite_rect = RemoteWindowRect {
        x: union.x,
        y: union.y,
        width: canvas_width,
        height: canvas_height,
    };

    let main_offset = (
        main_rect.x.saturating_sub(union.x).max(0) as u32,
        main_rect.y.saturating_sub(union.y).max(0) as u32,
    );

    let placements = accepted
        .into_iter()
        .map(|p| CompositePlacement {
            hwnd: p.hwnd,
            dst_x: p.rect.x.saturating_sub(union.x).max(0) as u32,
            dst_y: p.rect.y.saturating_sub(union.y).max(0) as u32,
            width: p.rect.width.min(canvas_width),
            height: p.rect.height.min(canvas_height),
        })
        .collect();

    Some(WindowCompositeLayout {
        composite_rect,
        canvas_width,
        canvas_height,
        main_offset,
        popups: placements,
    })
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use deskpane_protocol::{CaptureTarget, RemoteWindowRect, StreamCursorMode};
    use windows::core::{Interface, HSTRING};
    use windows::Foundation::TypedEventHandler;
    use windows::Graphics::Capture::{
        Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Graphics::SizeInt32;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetAncestor, GetClassNameW, GetWindow, GetWindowDisplayAffinity,
        GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
        IsWindowVisible, GA_ROOTOWNER, GWL_STYLE, GW_OWNER, WS_POPUP,
    };

    use super::{align_even_dim, compute_composite_layout, OwnedPopupRect};
    use crate::capture::{CaptureBackend, CaptureError, CapturedGpuFrame};

    const WDA_NONE: u32 = 0x0000_0000;
    const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

    #[link(name = "user32")]
    extern "system" {
        fn PrintWindow(hwnd: HWND, hdc_blt: windows::Win32::Graphics::Gdi::HDC, flags: u32) -> BOOL;
    }

    pub struct WgcCaptureBackend {
        stream_id: u16,
        target: CaptureTarget,
        hwnd: HWND,
        pid: u32,
        include_popups: bool,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        winrt_device: IDirect3DDevice,
        _item: GraphicsCaptureItem,
        frame_pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        closed_flag: Arc<AtomicBool>,
        pool_size: SizeInt32,
        canvas_texture: Option<ID3D11Texture2D>,
        canvas_size: (u32, u32),
        last_composite_rect: RemoteWindowRect,
        qpc_freq: i64,
    }

    // All WinRT/D3D11 interfaces are owned and used on one MTA capture thread.
    unsafe impl Send for WgcCaptureBackend {}

    impl WgcCaptureBackend {
        pub fn new(
            stream_id: u16,
            hwnd_raw: u64,
            pid: u32,
            include_popups: bool,
            cursor_mode: StreamCursorMode,
        ) -> Result<Self, CaptureError> {
            let hwnd = HWND(hwnd_raw as *mut c_void);
            validate_bound_window(hwnd, pid)?;

            let (device, context) = create_wgc_d3d11_device()?;
            let dxgi_device: IDXGIDevice = device
                .cast()
                .map_err(|e| CaptureError::Backend(format!("QueryInterface IDXGIDevice: {e}")))?;
            let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
                .map_err(|e| {
                    CaptureError::Backend(format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))
                })?;
            let winrt_device: IDirect3DDevice = inspectable
                .cast()
                .map_err(|e| CaptureError::Backend(format!("cast IDirect3DDevice: {e}")))?;

            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(|e| {
                        CaptureError::Backend(format!("GraphicsCaptureItem interop factory: {e}"))
                    })?;
            let item: GraphicsCaptureItem =
                unsafe { interop.CreateForWindow(hwnd) }.map_err(|e| {
                    CaptureError::WindowUnavailable(format!(
                        "WGC CreateForWindow failed (no desktop fallback): {e}"
                    ))
                })?;

            let closed_flag = Arc::new(AtomicBool::new(false));
            let closed_cb = closed_flag.clone();
            let _ = item.Closed(&TypedEventHandler::new(move |_, _| {
                closed_cb.store(true, Ordering::Release);
                Ok(())
            }));

            let initial_size = item
                .Size()
                .map_err(|e| CaptureError::WindowUnavailable(format!("WGC item.Size: {e}")))?;
            if initial_size.Width <= 0 || initial_size.Height <= 0 {
                return Err(CaptureError::WindowMinimized(
                    "target window has zero capture size".into(),
                ));
            }

            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                initial_size,
            )
            .map_err(|e| CaptureError::Backend(format!("WGC CreateFreeThreaded: {e}")))?;

            let session = frame_pool
                .CreateCaptureSession(&item)
                .map_err(|e| CaptureError::Backend(format!("WGC CreateCaptureSession: {e}")))?;
            let _ = session.SetIsCursorCaptureEnabled(cursor_mode == StreamCursorMode::RemoteOnly);
            // Best-effort border suppression (Windows 11 21H2+); ignore on older builds.
            let _ = session.SetIsBorderRequired(false);
            session
                .StartCapture()
                .map_err(|e| CaptureError::Backend(format!("WGC StartCapture: {e}")))?;

            let main_rect = query_window_rect(hwnd).unwrap_or(RemoteWindowRect {
                x: 0,
                y: 0,
                width: initial_size.Width as u32,
                height: initial_size.Height as u32,
            });
            let _ = HSTRING::new();

            Ok(Self {
                stream_id,
                target: CaptureTarget::Window {
                    hwnd: hwnd_raw,
                    pid,
                    include_popups,
                },
                hwnd,
                pid,
                include_popups,
                device,
                context,
                winrt_device,
                _item: item,
                frame_pool,
                session,
                closed_flag,
                pool_size: initial_size,
                canvas_texture: None,
                canvas_size: (0, 0),
                last_composite_rect: main_rect,
                qpc_freq: query_qpc_freq(),
            })
        }

        pub fn device(&self) -> &ID3D11Device {
            &self.device
        }

        pub fn context(&self) -> &ID3D11DeviceContext {
            &self.context
        }

        pub fn composite_rect(&self) -> RemoteWindowRect {
            self.last_composite_rect
        }

        pub fn dimensions(&self) -> (u32, u32) {
            if self.canvas_size.0 > 0 && self.canvas_size.1 > 0 {
                self.canvas_size
            } else {
                (
                    align_even_dim(self.pool_size.Width.max(1) as u32),
                    align_even_dim(self.pool_size.Height.max(1) as u32),
                )
            }
        }

        fn ensure_canvas(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D, CaptureError> {
            if let Some(tex) = &self.canvas_texture {
                if self.canvas_size == (width, height) {
                    return Ok(tex.clone());
                }
            }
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
            // Initialize to dark opaque neutral slate so any padding/halo gap never leaks pixels.
            let mut init_pixels = vec![0u8; (width as usize) * (height as usize) * 4];
            for px in init_pixels.as_chunks_mut::<4>().0 {
                px[0] = 0x18;
                px[1] = 0x18;
                px[2] = 0x1B;
                px[3] = 0xFF;
            }
            let init_data = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
                pSysMem: init_pixels.as_ptr().cast(),
                SysMemPitch: width * 4,
                SysMemSlicePitch: 0,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, Some(&init_data), Some(&mut texture))
                    .map_err(|e| CaptureError::Backend(format!("WGC CreateTexture2D canvas: {e}")))?;
            }
            let tex = texture.ok_or_else(|| CaptureError::Backend("null canvas texture".into()))?;
            self.canvas_texture = Some(tex.clone());
            self.canvas_size = (width, height);
            Ok(tex)
        }

        fn clear_canvas_bg(&self, canvas: &ID3D11Texture2D, width: u32, height: u32) {
            let mut bg = vec![0u8; (width as usize) * (height as usize) * 4];
            for px in bg.as_chunks_mut::<4>().0 {
                px[0] = 0x18;
                px[1] = 0x18;
                px[2] = 0x1B;
                px[3] = 0xFF;
            }
            unsafe {
                self.context.UpdateSubresource(
                    canvas,
                    0,
                    None,
                    bg.as_ptr().cast(),
                    width * 4,
                    0,
                );
            }
        }
    }

    impl Drop for WgcCaptureBackend {
        fn drop(&mut self) {
            let _ = self.session.Close();
            let _ = self.frame_pool.Close();
        }
    }

    impl CaptureBackend for WgcCaptureBackend {
        fn target(&self) -> &CaptureTarget {
            &self.target
        }

        fn acquire_frame(
            &mut self,
            timeout_ms: u32,
        ) -> Result<Option<CapturedGpuFrame>, CaptureError> {
            if self.closed_flag.load(Ordering::Acquire) {
                return Err(CaptureError::WindowClosed(
                    "WGC item closed by Windows".into(),
                ));
            }
            validate_bound_window(self.hwnd, self.pid)?;

            let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
            let frame = loop {
                if self.closed_flag.load(Ordering::Acquire) {
                    return Err(CaptureError::WindowClosed(
                        "WGC item closed while waiting for frame".into(),
                    ));
                }
                match self.frame_pool.TryGetNextFrame() {
                    Ok(frame) => break frame,
                    Err(_) => {
                        if Instant::now() >= deadline {
                            return Ok(None);
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            };

            let content_size = frame
                .ContentSize()
                .map_err(|e| CaptureError::Backend(format!("WGC ContentSize: {e}")))?;
            let mut force_idr = false;
            if content_size.Width <= 0 || content_size.Height <= 0 {
                return Err(CaptureError::WindowMinimized(
                    "window frame shrank to zero".into(),
                ));
            }
            if content_size != self.pool_size {
                self.frame_pool
                    .Recreate(
                        &self.winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        content_size,
                    )
                    .map_err(|e| CaptureError::Backend(format!("WGC Recreate frame pool: {e}")))?;
                self.pool_size = content_size;
                force_idr = true;
            }

            let surface = frame
                .Surface()
                .map_err(|e| CaptureError::Backend(format!("WGC frame.Surface: {e}")))?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .map_err(|e| CaptureError::Backend(format!("cast IDirect3DDxgiInterfaceAccess: {e}")))?;
            let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }
                .map_err(|e| CaptureError::Backend(format!("WGC GetInterface ID3D11Texture2D: {e}")))?;

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };
            let copy_w = (content_size.Width as u32).min(src_desc.Width);
            let copy_h = (content_size.Height as u32).min(src_desc.Height);

            let main_rect = query_window_rect(self.hwnd).unwrap_or(RemoteWindowRect {
                x: self.last_composite_rect.x,
                y: self.last_composite_rect.y,
                width: copy_w,
                height: copy_h,
            });
            let popups = if self.include_popups {
                enumerate_owned_popups(self.hwnd, self.pid)
            } else {
                Vec::new()
            };

            let layout = compute_composite_layout(
                RemoteWindowRect {
                    x: main_rect.x,
                    y: main_rect.y,
                    width: copy_w,
                    height: copy_h,
                },
                &popups,
            )
            .ok_or_else(|| CaptureError::WindowMinimized("empty window composite rect".into()))?;

            let resized = self.canvas_size != (layout.canvas_width, layout.canvas_height);
            if resized {
                force_idr = true;
            }
            let canvas = self.ensure_canvas(layout.canvas_width, layout.canvas_height)?;
            if !layout.popups.is_empty() && (layout.canvas_width > copy_w || layout.canvas_height > copy_h) {
                self.clear_canvas_bg(&canvas, layout.canvas_width, layout.canvas_height);
            }

            let src_box = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: copy_w,
                bottom: copy_h,
                back: 1,
            };
            unsafe {
                self.context.CopySubresourceRegion(
                    &canvas,
                    0,
                    layout.main_offset.0,
                    layout.main_offset.1,
                    0,
                    &src_tex,
                    0,
                    Some(&src_box),
                );
            }

            // Composite each strictly-owned popup/menu/dialog via PrintWindow (isolated to that HWND only).
            for popup in &layout.popups {
                if let Some((pw, ph, bgra)) = capture_owned_popup_bgra(HWND(popup.hwnd as *mut c_void), popup.width, popup.height) {
                    let dst_box = D3D11_BOX {
                        left: popup.dst_x,
                        top: popup.dst_y,
                        front: 0,
                        right: (popup.dst_x + pw).min(layout.canvas_width),
                        bottom: (popup.dst_y + ph).min(layout.canvas_height),
                        back: 1,
                    };
                    if dst_box.right > dst_box.left && dst_box.bottom > dst_box.top {
                        unsafe {
                            self.context.UpdateSubresource(
                                &canvas,
                                0,
                                Some(&dst_box),
                                bgra.as_ptr().cast(),
                                pw * 4,
                                0,
                            );
                        }
                    }
                }
            }

            self.last_composite_rect = layout.composite_rect;
            let _ = frame.Close();

            Ok(Some(CapturedGpuFrame {
                stream_id: self.stream_id,
                texture: canvas,
                keyed_mutex: None,
                width: layout.canvas_width,
                height: layout.canvas_height,
                capture_ts_us: query_qpc_us(self.qpc_freq),
                present_at: Some(Instant::now()),
                dirty_rects: Vec::new(),
                cursor_delta: None,
                force_idr,
            }))
        }

        fn handle_resize(&mut self, new_width: u32, new_height: u32) -> Result<(), CaptureError> {
            if new_width == 0 || new_height == 0 {
                return Ok(());
            }
            let size = SizeInt32 {
                Width: new_width as i32,
                Height: new_height as i32,
            };
            self.frame_pool
                .Recreate(
                    &self.winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    size,
                )
                .map_err(|e| CaptureError::Backend(format!("WGC Recreate on resize: {e}")))?;
            self.pool_size = size;
            Ok(())
        }
    }

    fn create_wgc_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), CaptureError> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| CaptureError::Backend(format!("D3D11CreateDevice for WGC: {e}")))?;
        }
        let device = device.ok_or_else(|| CaptureError::Backend("null D3D11 device".into()))?;
        let context = context.ok_or_else(|| CaptureError::Backend("null D3D11 context".into()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        Ok((device, context))
    }

    fn validate_bound_window(hwnd: HWND, expected_pid: u32) -> Result<(), CaptureError> {
        unsafe {
            if !IsWindow(hwnd).as_bool() {
                return Err(CaptureError::WindowClosed(
                    "bound window handle is no longer valid".into(),
                ));
            }
            let mut actual_pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut actual_pid));
            if actual_pid != expected_pid {
                return Err(CaptureError::WindowClosed(
                    "bound window handle was recycled by another process".into(),
                ));
            }
            if IsIconic(hwnd).as_bool() {
                return Err(CaptureError::WindowMinimized(
                    "bound window is minimized".into(),
                ));
            }
            if !IsWindowVisible(hwnd).as_bool() {
                return Err(CaptureError::WindowUnavailable(
                    "bound window is hidden".into(),
                ));
            }
            let mut affinity: u32 = WDA_NONE;
            if GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() && affinity != WDA_NONE {
                return Err(CaptureError::WindowProtected(
                    "bound window restricts capture via display affinity".into(),
                ));
            }
        }
        Ok(())
    }

    fn query_window_rect(hwnd: HWND) -> Option<RemoteWindowRect> {
        let mut rect = RECT::default();
        let ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut rect as *mut RECT).cast(),
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
                || GetWindowRect(hwnd, &mut rect).is_ok()
        };
        if !ok {
            return None;
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        (width > 0 && height > 0).then_some(RemoteWindowRect {
            x: rect.left,
            y: rect.top,
            width,
            height,
        })
    }

    fn enumerate_owned_popups(main_hwnd: HWND, main_pid: u32) -> Vec<OwnedPopupRect> {
        enum ZEntry {
            Main { hwnd: HWND },
            DirectOwned { rect: OwnedPopupRect },
            UnownedSameThreadPopup { rect: OwnedPopupRect },
        }

        struct EnumCtx {
            main_hwnd: HWND,
            main_pid: u32,
            main_thread: u32,
            entries: Vec<ZEntry>,
        }

        unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut cloaked: u32 = 0;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0
            {
                return BOOL(1);
            }

            let mut pid: u32 = 0;
            let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != ctx.main_pid {
                return BOOL(1);
            }

            if hwnd == ctx.main_hwnd {
                ctx.entries.push(ZEntry::Main { hwnd });
                return BOOL(1);
            }

            let owner = GetWindow(hwnd, GW_OWNER).unwrap_or(HWND(std::ptr::null_mut()));
            let root_owner = GetAncestor(hwnd, GA_ROOTOWNER);
            let direct_owned = owner == ctx.main_hwnd || root_owner == ctx.main_hwnd;
            let mut unowned_popup = false;

            if !direct_owned && tid == ctx.main_thread && owner.0.is_null() {
                let mut class_buf = [0u16; 64];
                let len = GetClassNameW(hwnd, &mut class_buf);
                let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
                let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                if class_name == "#32768"
                    || class_name == "ComboLBox"
                    || (style & WS_POPUP.0) != 0
                {
                    unowned_popup = true;
                } else if let Some(rect) = query_window_rect(hwnd) {
                    if rect.width >= 32 && rect.height >= 32 {
                        ctx.entries.push(ZEntry::Main { hwnd });
                    }
                    return BOOL(1);
                }
            }

            if !direct_owned && !unowned_popup {
                return BOOL(1);
            }

            let mut affinity: u32 = WDA_NONE;
            if GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() && affinity != WDA_NONE {
                return BOOL(1);
            }

            if let Some(rect) = query_window_rect(hwnd) {
                let popup = OwnedPopupRect {
                    hwnd: hwnd.0 as usize as u64,
                    rect,
                };
                if direct_owned {
                    ctx.entries.push(ZEntry::DirectOwned { rect: popup });
                } else {
                    ctx.entries.push(ZEntry::UnownedSameThreadPopup { rect: popup });
                }
            }
            BOOL(1)
        }

        let main_thread = unsafe { GetWindowThreadProcessId(main_hwnd, None) };
        let mut ctx = EnumCtx {
            main_hwnd,
            main_pid,
            main_thread,
            entries: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(Some(callback), LPARAM(&mut ctx as *mut EnumCtx as isize));
        }

        let topmost_main = ctx.entries.iter().find_map(|e| match e {
            ZEntry::Main { hwnd } => Some(*hwnd),
            _ => None,
        });

        let mut out = Vec::new();
        for (idx, entry) in ctx.entries.iter().enumerate() {
            match entry {
                ZEntry::DirectOwned { rect } => out.push(*rect),
                ZEntry::UnownedSameThreadPopup { rect } => {
                    let owner = ctx.entries[idx + 1..]
                        .iter()
                        .find_map(|e| match e {
                            ZEntry::Main { hwnd } => Some(*hwnd),
                            _ => None,
                        })
                        .or(topmost_main);
                    if owner == Some(main_hwnd) {
                        out.push(*rect);
                    }
                }
                ZEntry::Main { .. } => {}
            }
        }
        // EnumWindows iterates top-to-bottom; reverse so lower z-order paints first.
        out.reverse();
        out
    }

    fn capture_owned_popup_bgra(hwnd: HWND, width: u32, height: u32) -> Option<(u32, u32, Vec<u8>)> {
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return None;
        }
        unsafe {
            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            let prev = SelectObject(mem_dc, dib);
            let ok = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT).as_bool();
            let out = if ok && !bits.is_null() {
                let len = (width as usize) * (height as usize) * 4;
                let mut buf = std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec();
                for px in buf.as_chunks_mut::<4>().0 {
                    px[3] = 0xFF;
                }
                Some((width, height, buf))
            } else {
                None
            };
            SelectObject(mem_dc, prev);
            let _ = DeleteObject(dib);
            let _ = DeleteDC(mem_dc);
            out
        }
    }

    fn query_qpc_freq() -> i64 {
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1)
    }

    fn query_qpc_us(freq: i64) -> u64 {
        let mut counter = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut counter);
        }
        ((counter as u128 * 1_000_000) / (freq as u128)) as u64
    }
}

#[cfg(windows)]
pub use win_impl::WgcCaptureBackend;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_layout_keeps_even_dimensions_and_includes_owned_menus_and_dialogs() {
        let main = RemoteWindowRect {
            x: 100,
            y: 200,
            width: 801,
            height: 601,
        };
        let menu = OwnedPopupRect {
            hwnd: 0x200,
            rect: RemoteWindowRect {
                x: 820,
                y: 250,
                width: 220,
                height: 300,
            },
        };
        let dialog = OwnedPopupRect {
            hwnd: 0x300,
            rect: RemoteWindowRect {
                x: 50,
                y: 240,
                width: 400,
                height: 260,
            },
        };
        let layout = compute_composite_layout(main, &[menu, dialog]).unwrap();
        assert_eq!(layout.composite_rect.x, 50);
        assert_eq!(layout.composite_rect.y, 200);
        assert!(layout.canvas_width.is_multiple_of(2));
        assert!(layout.canvas_height.is_multiple_of(2));
        assert_eq!(layout.main_offset, (50, 0));
        assert_eq!(layout.popups.len(), 2);
        assert_eq!(layout.popups[0].dst_x, 770);
        assert_eq!(layout.popups[1].dst_x, 0);
    }

    #[test]
    fn composite_layout_rejects_far_offscreen_popup_so_it_never_expands_to_desktop() {
        let main = RemoteWindowRect {
            x: 100,
            y: 100,
            width: 800,
            height: 600,
        };
        let runaway = OwnedPopupRect {
            hwnd: 0x999,
            rect: RemoteWindowRect {
                x: 5000,
                y: 5000,
                width: 300,
                height: 300,
            },
        };
        let layout = compute_composite_layout(main, &[runaway]).unwrap();
        assert_eq!(layout.canvas_width, 800);
        assert_eq!(layout.canvas_height, 600);
        assert!(layout.popups.is_empty());
    }
}
