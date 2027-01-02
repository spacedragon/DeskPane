//! Windows Graphics Capture (WGC) single-window capture backend and composite geometry.
//!
//! Strictly binds to a single top-level main window (`hwnd`, `pid`) and optionally
//! composites its owned menus/dialogs without ever reading or falling back to
//! full-desktop DXGI capture.

use deskpane_protocol::RemoteWindowRect;

use super::ownership::{owned_popups_for_with_foreground, WindowNode};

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

#[cfg(any(windows, test))]
impl WindowCompositeLayout {
    fn needs_padding_clear(&self, copy_w: u32, copy_h: u32, had_popups: bool) -> bool {
        // A menu can extend into the even-alignment padding without resizing
        // the canvas. The parent blit cannot erase that strip on menu close.
        (had_popups || !self.popups.is_empty())
            && (self.canvas_width > copy_w || self.canvas_height > copy_h)
    }
}

/// An owned menu updates independently of the WGC parent. Repaint it even
/// when the parent is static, including once after the last menu disappears.
#[cfg(any(windows, test))]
fn idle_parent<T>(parent: &mut Option<T>, had_popups: bool, popups: &[OwnedPopupRect]) -> Option<T> {
    if had_popups || !popups.is_empty() {
        parent.take()
    } else {
        None
    }
}

#[cfg(any(windows, test))]
fn popup_cursor_origin(
    mode: deskpane_protocol::StreamCursorMode,
    canvas: RemoteWindowRect,
    popup: &CompositePlacement,
) -> Option<(i32, i32)> {
    mode.draws_host_cursor().then_some((
        canvas.x + popup.dst_x as i32,
        canvas.y + popup.dst_y as i32,
    ))
}

#[cfg(any(windows, test))]
pub(crate) const CURSOR_REFRESH_FIRST_FRAME_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Classifies a WinRT `TryGetNextFrame` `HRESULT`.
///
/// An empty frame pool returns `S_OK` (`0`) with a null interface pointer,
/// which `windows-core` surfaces as `Err(Error::empty())` (`code == 0`).
/// Any failing `HRESULT` (`< 0`, such as `RO_E_CLOSED` or
/// `DXGI_ERROR_DEVICE_REMOVED`) is a real capture error, not an idle tick.
#[cfg(any(windows, test))]
pub(crate) fn try_get_next_frame_is_empty(hresult: i32) -> bool {
    hresult >= 0
}

/// Bounds how long a replacement WGC pool started for a cursor-mode switch
/// or recovery reopen may remain empty before capture is rebuilt from scratch.
/// Cleared on the first frame so normal static windows can stay idle indefinitely.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct CursorRefreshWatch {
    deadline: Option<std::time::Instant>,
}

#[cfg(any(windows, test))]
impl CursorRefreshWatch {
    pub(crate) fn arm(&mut self, now: std::time::Instant) {
        self.deadline = Some(now + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT);
    }

    pub(crate) fn clear(&mut self) {
        self.deadline = None;
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.deadline.is_some()
    }

    pub(crate) fn timed_out(&self, now: std::time::Instant) -> bool {
        self.deadline.is_some_and(|limit| now >= limit)
    }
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

/// Shared WGC popup filter built directly on `ownership::owned_popups_for_with_foreground`.
///
/// Guarantees that WGC composition and Host session input/focus ownership always apply
/// the exact same classification rules:
/// - Independent main windows (including titled ownerless `WS_POPUP`) are never composited.
/// - Uncertain unowned popups on multi-window threads are excluded.
/// - Protected (`WDA != WDA_NONE`) popups are excluded.
/// - Returned in bottom-to-top paint order (reversing top-to-bottom z-order).
pub fn select_wgc_owned_popups(
    main_hwnd: u64,
    nodes: &[WindowNode],
    self_pid: u32,
    foreground_hwnd: Option<u64>,
) -> Vec<OwnedPopupRect> {
    let Some(main) = nodes.iter().find(|n| n.hwnd == main_hwnd) else {
        return Vec::new();
    };
    if !super::ownership::is_independent_main_window(main, self_pid) || main.is_minimized {
        return Vec::new();
    }
    let mut out: Vec<OwnedPopupRect> =
        owned_popups_for_with_foreground(main, nodes, self_pid, foreground_hwnd)
            .into_iter()
            .filter(|n| !n.is_protected && n.rect.width > 0 && n.rect.height > 0)
            .map(|n| OwnedPopupRect {
                hwnd: n.hwnd,
                rect: n.rect,
            })
            .collect();
    // `nodes` is top-to-bottom z-order; reverse so lower z-order paints first.
    out.reverse();
    out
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
        Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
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
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindow,
        GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
        GA_ROOTOWNER, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
        WS_POPUP,
    };

    use super::{
        align_even_dim, compute_composite_layout, select_wgc_owned_popups, OwnedPopupRect,
        WindowNode,
    };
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
        item: GraphicsCaptureItem,
        frame_pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        cursor_mode: StreamCursorMode,
        // Keep one of the two pool slots for repainting independent popups.
        parent: Option<Direct3D11CaptureFrame>,
        had_popups: bool,
        cursor_refresh: super::CursorRefreshWatch,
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
        pub fn supports_cursor_suppression() -> bool {
            use windows::Foundation::Metadata::ApiInformation;
            ApiInformation::IsWriteablePropertyPresent(
                &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
                &HSTRING::from("IsCursorCaptureEnabled"),
            ).unwrap_or(false)
        }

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

            let (frame_pool, session) =
                Self::start_session(&winrt_device, &item, initial_size, cursor_mode)?;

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
                item,
                frame_pool,
                session,
                cursor_mode,
                parent: None,
                had_popups: false,
                cursor_refresh: super::CursorRefreshWatch::default(),
                closed_flag,
                pool_size: initial_size,
                canvas_texture: None,
                canvas_size: (0, 0),
                last_composite_rect: main_rect,
                qpc_freq: query_qpc_freq(),
            })
        }

        fn start_session(
            winrt_device: &IDirect3DDevice,
            item: &GraphicsCaptureItem,
            size: SizeInt32,
            cursor_mode: StreamCursorMode,
        ) -> Result<(Direct3D11CaptureFramePool, GraphicsCaptureSession), CaptureError> {
            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )
            .map_err(|e| CaptureError::Backend(format!("WGC CreateFreeThreaded: {e}")))?;

            let session = frame_pool
                .CreateCaptureSession(item)
                .map_err(|e| CaptureError::Backend(format!("WGC CreateCaptureSession: {e}")))?;
            // Fresh WGC sessions include the pointer by default, including
            // on older Windows versions that lack this property entirely.
            if cursor_mode == StreamCursorMode::LocalSynced {
                let enabled = session
                    .SetIsCursorCaptureEnabled(false)
                    .and_then(|()| session.IsCursorCaptureEnabled())
                    .map_err(|e| CaptureError::CursorSuppressionUnsupported(e.to_string()))?;
                if enabled {
                    return Err(CaptureError::CursorSuppressionUnsupported(
                        "WGC left cursor capture enabled".into(),
                    ));
                }
            } else if matches!(session.IsCursorCaptureEnabled(), Ok(false)) {
                return Err(CaptureError::Backend("WGC left cursor capture disabled".into()));
            }
            // Best-effort border suppression (Windows 11 21H2+); ignore on older builds.
            let _ = session.SetIsBorderRequired(false);
            session
                .StartCapture()
                .map_err(|e| CaptureError::Backend(format!("WGC StartCapture: {e}")))?;

            Ok((frame_pool, session))
        }

        pub fn set_cursor_mode(&mut self, mode: StreamCursorMode) -> Option<StreamCursorMode> {
            if mode == self.cursor_mode {
                return Some(mode);
            }
            // Toggling IsCursorCaptureEnabled in place need not produce a frame
            // for a static HWND. Start a new pool with the mode set before its
            // first capture. Neither queued pixels nor a cached popup background
            // from the previous session can then acquire the new cursor tag.
            let (pool, session) = match Self::start_session(
                &self.winrt_device, &self.item, self.pool_size, mode,
            ) {
                Ok(pair) => pair,
                Err(CaptureError::CursorSuppressionUnsupported(_)) => return Some(self.cursor_mode),
                Err(err) => {
                    tracing::warn!(%err, "Failed to refresh the WGC cursor session");
                    return None;
                }
            };
            self.release_parent();
            let _ = self.session.Close();
            let _ = self.frame_pool.Close();
            self.frame_pool = pool;
            self.session = session;
            self.cursor_mode = mode;
            self.cursor_refresh.arm(Instant::now());
            Some(mode)
        }

        pub fn arm_first_frame_deadline(&mut self) {
            self.cursor_refresh.arm(Instant::now());
        }

        pub fn awaiting_first_frame(&self) -> bool {
            self.cursor_refresh.is_armed()
        }

        fn release_parent(&mut self) {
            if let Some(frame) = self.parent.take() {
                let _ = frame.Close();
            }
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

        /// Samples the same QPC microsecond time base used by `acquire_frame`.
        pub fn now_capture_ts_us(&self) -> u64 {
            query_qpc_us(self.qpc_freq)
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
            self.release_parent();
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
                    Ok(frame) => {
                        self.release_parent();
                        break Some(frame);
                    }
                    Err(err) if super::try_get_next_frame_is_empty(err.code().0) => {
                        if Instant::now() >= deadline {
                            break None;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(err) => {
                        if self.closed_flag.load(Ordering::Acquire) {
                            return Err(CaptureError::WindowClosed(
                                "WGC item closed while waiting for frame".into(),
                            ));
                        }
                        validate_bound_window(self.hwnd, self.pid)?;
                        return Err(CaptureError::Backend(format!("WGC TryGetNextFrame: {err}")));
                    }
                }
            };
            if frame.is_none() && self.cursor_refresh.timed_out(Instant::now()) {
                return Err(CaptureError::Backend(
                    "WGC cursor mode refresh timed out waiting for first frame".into(),
                ));
            }

            let popups = if self.include_popups {
                enumerate_owned_popups(self.hwnd, self.pid)
            } else {
                Vec::new()
            };
            let Some(frame) = frame.or_else(|| super::idle_parent(
                &mut self.parent, self.had_popups, &popups,
            )) else {
                return Ok(None);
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
            if layout.needs_padding_clear(copy_w, copy_h, self.had_popups) {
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
                let origin = super::popup_cursor_origin(self.cursor_mode, layout.composite_rect, popup);
                if let Some((pw, ph, bgra)) = capture_owned_popup_bgra(
                    HWND(popup.hwnd as *mut c_void), popup.width, popup.height, origin,
                ) {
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

            self.cursor_refresh.clear();
            self.last_composite_rect = layout.composite_rect;
            self.had_popups = !layout.popups.is_empty();
            if self.include_popups {
                self.parent = Some(frame);
            } else {
                let _ = frame.Close();
            }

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
            self.release_parent();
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
            let mut cloaked = 0u32;
            if !IsWindowVisible(hwnd).as_bool() || DwmGetWindowAttribute(
                hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            ).is_err() || cloaked != 0 {
                return Err(CaptureError::WindowUnavailable(
                    "bound window is hidden or cloaked".into(),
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
        struct EnumCtx {
            main_pid: u32,
            nodes: Vec<WindowNode>,
        }

        unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);
            let is_visible = IsWindowVisible(hwnd).as_bool();
            let is_minimized = IsIconic(hwnd).as_bool();
            let mut cloaked: u32 = 0;
            let is_cloaked = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0;

            let mut pid: u32 = 0;
            let thread_id = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != ctx.main_pid {
                return BOOL(1);
            }

            // Keep structural siblings even when hidden, cloaked or between
            // layouts, just as the Host does. Empty bounds cannot be painted.
            let rect = query_window_rect(hwnd).unwrap_or(RemoteWindowRect {
                x: 0, y: 0, width: 0, height: 0,
            });

            let mut class_buf = [0u16; 128];
            let class_len = GetClassNameW(hwnd, &mut class_buf);
            let class_name = if class_len > 0 {
                String::from_utf16_lossy(&class_buf[..class_len as usize])
            } else {
                String::new()
            };

            let title_len = GetWindowTextLengthW(hwnd);
            let title = if title_len > 0 {
                let mut title_buf = vec![0u16; (title_len as usize) + 1];
                let read = GetWindowTextW(hwnd, &mut title_buf);
                String::from_utf16_lossy(&title_buf[..read.max(0) as usize])
            } else {
                String::new()
            };

            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let owner_hwnd = GetWindow(hwnd, GW_OWNER)
                .unwrap_or(HWND(std::ptr::null_mut()))
                .0 as usize as u64;
            let root_owner_hwnd = GetAncestor(hwnd, GA_ROOTOWNER).0 as usize as u64;

            let mut affinity: u32 = WDA_NONE;
            let is_protected =
                GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() && affinity != WDA_NONE;

            ctx.nodes.push(WindowNode {
                hwnd: hwnd.0 as usize as u64,
                pid,
                thread_id,
                owner_hwnd,
                root_owner_hwnd,
                class_name,
                is_popup: (style & WS_POPUP.0) != 0,
                is_tool_window: (ex_style & WS_EX_TOOLWINDOW.0) != 0,
                is_app_window: (ex_style & WS_EX_APPWINDOW.0) != 0,
                is_visible,
                is_minimized,
                is_cloaked,
                is_elevated: false,
                is_protected,
                rect,
                title,
                app_name: String::new(),
                dpi_scale: 1.0,
            });
            BOOL(1)
        }

        let mut ctx = EnumCtx {
            main_pid,
            nodes: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(Some(callback), LPARAM(&mut ctx as *mut EnumCtx as isize));
        }
        let self_pid = unsafe { GetCurrentProcessId() };
        let fg_hwnd = unsafe { GetForegroundWindow() }.0 as usize as u64;
        let fg = (fg_hwnd != 0).then_some(fg_hwnd);
        select_wgc_owned_popups(main_hwnd.0 as usize as u64, &ctx.nodes, self_pid, fg)
    }

    // PrintWindow overwrites the WGC pointer, including where an owned
    // menu extends beyond the parent. Clip the icon to this popup's DIB.
    fn draw_popup_cursor(dc: windows::Win32::Graphics::Gdi::HDC, origin: (i32, i32)) {
        use windows::Win32::UI::WindowsAndMessaging::{
            DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HICON, ICONINFO,
        };
        let mut cursor = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            if GetCursorInfo(&mut cursor).is_err() || cursor.flags != CURSOR_SHOWING {
                return;
            }
            let icon = HICON::from(cursor.hCursor);
            let mut info = ICONINFO::default();
            if GetIconInfo(icon, &mut info).is_err() {
                return;
            }
            let x = cursor.ptScreenPos.x - origin.0 - info.xHotspot as i32;
            let y = cursor.ptScreenPos.y - origin.1 - info.yHotspot as i32;
            let _ = DrawIconEx(dc, x, y, icon, 0, 0, 0, None, DI_NORMAL);
            for bitmap in [info.hbmMask, info.hbmColor] {
                if !bitmap.is_invalid() {
                    let _ = DeleteObject(bitmap);
                }
            }
        }
    }

    fn capture_owned_popup_bgra(hwnd: HWND, width: u32, height: u32, cursor_origin: Option<(i32, i32)>) -> Option<(u32, u32, Vec<u8>)> {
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
                if let Some(origin) = cursor_origin {
                    draw_popup_cursor(mem_dc, origin);
                }
                let _ = windows::Win32::Graphics::Gdi::GdiFlush();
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

    #[test]
    #[ignore = "requires an interactive Windows desktop with WGC cursor suppression"]
    fn static_window_refreshes_on_both_cursor_transitions_without_a_repaint() {
        use deskpane_protocol::StreamCursorMode::{LocalSynced, RemoteOnly};
        use windows::core::w;
        use windows::Win32::Graphics::Gdi::UpdateWindow;
        use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };

        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                    RoUninitialize();
                }
            }
        }
        let window = unsafe {
            RoInitialize(RO_INIT_MULTITHREADED).unwrap();
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, w!("STATIC"), w!("DeskPane WGC cursor test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE, 50, 50, 320, 240, None, None, None, None,
            ).unwrap();
            let _ = UpdateWindow(hwnd);
            TestWindow(hwnd)
        };
        let mut capture = WgcCaptureBackend::new(
            1, window.0.0 as u64, std::process::id(), true, LocalSynced,
        ).unwrap();
        // Only the initial paint above. Keep a parent for popup composition
        // and verify it never leaks across a session boundary.
        assert!(capture.acquire_frame(2000).unwrap().is_some());
        for mode in [RemoteOnly, LocalSynced] {
            assert!(capture.parent.is_some());
            assert_eq!(capture.set_cursor_mode(mode), Some(mode));
            assert!(capture.parent.is_none());
            assert_eq!(capture.session.IsCursorCaptureEnabled().unwrap(), mode.draws_host_cursor());
            assert!(capture.acquire_frame(2000).unwrap().is_some(), "{mode:?}");
            assert_eq!(capture.set_cursor_mode(mode), Some(mode));
            assert!(capture.parent.is_some(), "same mode must keep the cached parent");
        }
        // Reverse before consuming the first output. Only the last pool survives.
        assert_eq!(capture.set_cursor_mode(RemoteOnly), Some(RemoteOnly));
        assert_eq!(capture.set_cursor_mode(LocalSynced), Some(LocalSynced));
        assert!(!capture.session.IsCursorCaptureEnabled().unwrap());
        assert!(capture.acquire_frame(2000).unwrap().is_some());
    }
}

#[cfg(windows)]
pub use win_impl::WgcCaptureBackend;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_the_last_menu_clears_reused_even_padding_once() {
        for (width, height, x, y) in [(319, 240, 270, 30), (320, 239, 30, 190)] {
            let main = RemoteWindowRect { x: 0, y: 0, width, height };
            let menu = OwnedPopupRect {
                hwnd: 1,
                rect: RemoteWindowRect { x, y, width: 50, height: 50 },
            };
            let open = compute_composite_layout(main, &[menu]).unwrap();
            let closed = compute_composite_layout(main, &[]).unwrap();
            assert_eq!(open.composite_rect, closed.composite_rect);
            assert!(open.needs_padding_clear(width, height, false));
            assert!(closed.needs_padding_clear(width, height, true));
            assert!(!closed.needs_padding_clear(width, height, false));
            assert!(!closed.needs_padding_clear(320, 240, true));
        }
    }

    #[test]
    fn remote_cursor_on_a_menu_spanning_the_parent_edge_uses_popup_coordinates() {
        use deskpane_protocol::StreamCursorMode::{LocalSynced, RemoteOnly};
        let main = RemoteWindowRect { x: -400, y: 10, width: 400, height: 400 };
        let menu = OwnedPopupRect {
            hwnd: 1,
            rect: RemoteWindowRect { x: -50, y: 30, width: 140, height: 90 },
        };
        // No new parent frames while the pointer crosses the window edge.
        let mut parent = Some(main);
        assert!(idle_parent(&mut parent, false, &[]).is_none());
        let still = idle_parent(&mut parent, false, &[menu]).unwrap();
        let layout = compute_composite_layout(still, &[menu]).unwrap();
        let origin = |mode| popup_cursor_origin(mode, layout.composite_rect, &layout.popups[0]);
        assert_eq!(origin(LocalSynced), None);
        let (left, top) = origin(RemoteOnly).unwrap();
        assert_eq!((-10 - left, 50 - top), (40, 20));
        assert_eq!((20 - left, 50 - top), (70, 20));
        parent = Some(still);
        assert_eq!(idle_parent(&mut parent, true, &[]), Some(main));
        // A mode switch invalidates the parent until a fresh frame arrives.
        assert!(idle_parent(&mut parent, true, &[menu]).is_none());
    }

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

    #[allow(clippy::too_many_arguments)]
    fn test_node(
        hwnd: u64,
        pid: u32,
        tid: u32,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        title: &str,
    ) -> WindowNode {
        WindowNode {
            hwnd,
            pid,
            thread_id: tid,
            owner_hwnd: 0,
            root_owner_hwnd: 0,
            class_name: "TestWindow".into(),
            is_popup: false,
            is_tool_window: false,
            is_app_window: true,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x,
                y,
                width: w,
                height: h,
            },
            title: title.into(),
            app_name: "App".into(),
            dpi_scale: 1.0,
        }
    }

    #[test]
    fn wgc_excludes_borderless_ws_popup_main_window_and_assigns_menu_exclusively() {
        let win_a = test_node(0x100, 5000, 1, 0, 0, 800, 600, "Main A");
        // Borderless independent main window B: WS_POPUP with title and no owner!
        let mut win_b = test_node(0x200, 5000, 1, 820, 0, 800, 600, "Main B");
        win_b.is_popup = true;
        win_b.is_app_window = false;

        let mut menu = test_node(0x300, 5000, 1, 860, 40, 200, 240, "");
        menu.class_name = "#32768".into();
        menu.is_popup = true;
        menu.is_app_window = false;

        let mut dialog_a = test_node(0x101, 5000, 1, 100, 100, 320, 220, "Save As");
        dialog_a.class_name = "#32770".into();
        dialog_a.owner_hwnd = 0x100;
        dialog_a.root_owner_hwnd = 0x100;
        dialog_a.is_popup = true;
        dialog_a.is_app_window = false;

        // Z-order [B, A]: A MUST NOT composite independent borderless WS_POPUP window B!
        let ba = vec![win_b.clone(), win_a.clone()];
        assert!(select_wgc_owned_popups(win_a.hwnd, &ba, 9999, Some(win_b.hwnd)).is_empty());
        assert!(select_wgc_owned_popups(win_a.hwnd, &ba, 9999, None).is_empty());

        // Z-order [#32768, B, A]: ONLY B gets #32768; A gets neither B nor #32768!
        let mba = vec![menu.clone(), win_b.clone(), win_a.clone()];
        let popups_a = select_wgc_owned_popups(win_a.hwnd, &mba, 9999, Some(win_b.hwnd));
        let popups_b = select_wgc_owned_popups(win_b.hwnd, &mba, 9999, Some(win_b.hwnd));
        assert!(popups_a.is_empty(), "A must exclude both B and B's menu");
        assert_eq!(popups_b.len(), 1);
        assert_eq!(popups_b[0].hwnd, menu.hwnd);

        // A disappearing sibling must never reassign its menu to A.
        for (visible, cloaked) in [(true, false), (false, false), (true, true)] {
            let mut sibling = win_b.clone();
            sibling.is_visible = visible;
            sibling.is_cloaked = cloaked;
            let nodes = [menu.clone(), sibling, win_a.clone()];
            for fg in [None, Some(0), Some(0x9999)] {
                assert!(select_wgc_owned_popups(win_a.hwnd, &nodes, 9999, fg).is_empty());
                assert!(select_wgc_owned_popups(win_b.hwnd, &nodes, 9999, fg).is_empty());
            }
            assert!(select_wgc_owned_popups(win_a.hwnd, &nodes, 9999, Some(win_b.hwnd)).is_empty());
        }

        // When foreground is an unrelated window (uncertain ownership), NEITHER A nor B claims #32768!
        assert!(select_wgc_owned_popups(win_a.hwnd, &mba, 9999, Some(0x9999)).is_empty());
        assert!(select_wgc_owned_popups(win_b.hwnd, &mba, 9999, Some(0x9999)).is_empty());

        // Legitimate owned #32770 dialog belongs strictly to A (even if B is foreground) and never to B!
        let with_dialog = vec![dialog_a.clone(), win_b.clone(), win_a.clone()];
        let a_with_dlg = select_wgc_owned_popups(win_a.hwnd, &with_dialog, 9999, Some(win_b.hwnd));
        let b_with_dlg = select_wgc_owned_popups(win_b.hwnd, &with_dialog, 9999, Some(win_b.hwnd));
        assert_eq!(a_with_dlg.len(), 1);
        assert_eq!(a_with_dlg[0].hwnd, dialog_a.hwnd);
        assert!(b_with_dlg.is_empty());

        // If independent borderless WS_POPUP main window B temporarily clears its title
        // while staying visible, A MUST STILL exclude B and B's menu!
        let mut untitled_b = win_b.clone();
        untitled_b.title.clear();
        let ba_untitled = vec![untitled_b.clone(), win_a.clone()];
        assert!(select_wgc_owned_popups(win_a.hwnd, &ba_untitled, 9999, Some(win_a.hwnd)).is_empty());
        assert!(select_wgc_owned_popups(win_a.hwnd, &ba_untitled, 9999, None).is_empty());

        let mba_untitled = vec![menu.clone(), untitled_b.clone(), win_a.clone()];
        assert!(select_wgc_owned_popups(win_a.hwnd, &mba_untitled, 9999, Some(untitled_b.hwnd)).is_empty());
        assert!(select_wgc_owned_popups(win_a.hwnd, &mba_untitled, 9999, None).is_empty());

        // Ambiguous generic unowned non-menu WS_POPUP (owner_hwnd == 0, not #32768/ComboLBox)
        // is ALWAYS excluded from composition even on a single-window thread!
        let mut generic_unowned_popup = test_node(0x400, 5000, 1, 50, 50, 24, 24, "");
        generic_unowned_popup.class_name = "CustomOverlayPopup".into();
        generic_unowned_popup.is_popup = true;
        generic_unowned_popup.is_app_window = false;
        let single_with_ambiguous = vec![generic_unowned_popup, win_a.clone()];
        assert!(
            select_wgc_owned_popups(win_a.hwnd, &single_with_ambiguous, 9999, Some(win_a.hwnd))
                .is_empty()
        );
    }

    #[test]
    fn try_get_next_frame_distinguishes_empty_pool_from_real_hresult_errors() {
        assert!(try_get_next_frame_is_empty(0)); // S_OK (Error::empty())
        assert!(!try_get_next_frame_is_empty(0x8000_0013_u32 as i32)); // RO_E_CLOSED
        assert!(!try_get_next_frame_is_empty(0x887A_0005_u32 as i32)); // DXGI_ERROR_DEVICE_REMOVED
        assert!(!try_get_next_frame_is_empty(0x887A_0007_u32 as i32)); // DXGI_ERROR_DEVICE_RESET
        assert!(!try_get_next_frame_is_empty(0x8000_4005_u32 as i32)); // E_FAIL
    }

    #[test]
    fn cursor_refresh_watch_bounds_stalled_pool_without_disrupting_static_idle() {
        use std::time::{Duration, Instant};
        let mut watch = CursorRefreshWatch::default();
        let t0 = Instant::now();
        // Normal static windows never time out before a pool swap.
        assert!(!watch.is_armed());
        assert!(!watch.timed_out(t0 + Duration::from_secs(60)));

        // Swapping pools for a cursor change bounds how long the pool can stay empty.
        watch.arm(t0);
        assert!(watch.is_armed());
        assert!(!watch.timed_out(t0 + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT - Duration::from_millis(1)));
        assert!(watch.timed_out(t0 + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT));

        // A rapid mode reversal resets the deadline for the new replacement pool.
        let t1 = t0 + Duration::from_secs(1);
        watch.arm(t1);
        assert!(watch.is_armed());
        assert!(!watch.timed_out(t0 + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT));
        assert!(watch.timed_out(t1 + CURSOR_REFRESH_FIRST_FRAME_TIMEOUT));

        // Once the replacement pool delivers its first frame, static idle resumes safely.
        watch.clear();
        assert!(!watch.is_armed());
        assert!(!watch.timed_out(t1 + Duration::from_secs(60)));
    }
}
