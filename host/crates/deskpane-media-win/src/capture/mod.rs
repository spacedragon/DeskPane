use deskpane_protocol::CaptureTarget;
use thiserror::Error;

#[cfg(windows)]
pub mod dxgi;
#[cfg(any(windows, test))]
mod first_image;
pub mod ownership;
pub mod region;
pub mod wgc;
#[cfg(windows)]
pub mod still;

#[cfg(windows)]
use windows::Win32::Graphics::{
    Direct3D11::ID3D11Texture2D,
    Dxgi::IDXGIKeyedMutex,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI32 {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorBitmapFormat {
    Bgra32,
    MonochromeXor,
    MaskedColor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorBitmapPayload {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub format: CursorBitmapFormat,
    /// Tightly packed BGRA32. For masked and monochrome cursors, alpha selects replace or XOR.
    pub bgra_pixels: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorPosition {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

/// Cursor shape/visibility delta shared by `DxgiCursorProvider` (M1) and `Win32CursorProvider` (M4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShapeDelta {
    /// Stable 64-bit content hash for client-side `NSCursor` LRU caching.
    pub shape_id: u64,
    pub is_visible: bool,
    pub position: CursorPosition,
    pub payload: Option<CursorBitmapPayload>,
}

/// Dual-backend cursor shape provider trait (M1: DXGI; M4: Win32 `GetCursorInfo` + `GetIconInfo`).
pub trait CursorShapeProvider: Send {
    fn poll_cursor_delta(&mut self) -> Option<CursorShapeDelta>;
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("capture target unsupported in current milestone: {0}")]
    UnsupportedTarget(String),
    #[error("display '{0}' not found")]
    DisplayNotFound(String),
    #[error("desktop duplication access lost (rebuilding): {0}")]
    AccessLost(String),
    #[error("secure desktop (lock screen / UAC) is protected by OS policy: {0}")]
    SecureDesktopProtected(String),
    #[error("target window is closed: {0}")]
    WindowClosed(String),
    #[error("target window is minimized: {0}")]
    WindowMinimized(String),
    #[error("target window restricts capture: {0}")]
    WindowProtected(String),
    #[error("target window capture unavailable: {0}")]
    WindowUnavailable(String),
    #[error("GPU/Win32 capture failure: {0}")]
    Backend(String),
    /// Disabling cursor capture for `LocalSynced` was rejected by the
    /// capture session. The frame would embed the Host cursor, so the
    /// caller must fall back to `RemoteOnly` rather than proceed.
    #[error("cursor capture suppression rejected: {0}")]
    CursorSuppressionUnsupported(String),
}

/// Unified GPU capture frame produced by `CaptureBackend` (DXGI full-display in M1,
/// WGC per-window with cross-process NT Shared Handle in M4).
pub struct CapturedGpuFrame {
    pub stream_id: u16,
    #[cfg(windows)]
    pub texture: ID3D11Texture2D,
    /// Present only for cross-process shared textures (`D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX`).
    #[cfg(windows)]
    pub keyed_mutex: Option<IDXGIKeyedMutex>,
    pub width: u32,
    pub height: u32,
    /// Monotonic capture timestamp in microseconds (Windows QPC).
    pub capture_ts_us: u64,
    /// Presentation time on the local `Instant` clock derived from DXGI
    /// `LastPresentTime` when available, used to anchor sampler phase.
    pub present_at: Option<std::time::Instant>,
    /// Optional dirty rectangles; empty means full frame dirty.
    pub dirty_rects: Vec<RectI32>,
    /// Optional cursor shape/position update extracted alongside the frame.
    pub cursor_delta: Option<CursorShapeDelta>,
    /// Signals that the capture backend recovered from a desktop switch / resize and requires an IDR.
    pub force_idr: bool,
}

/// Unified dual-track capture abstraction (Track A: DXGI full-display / Lock / UAC; Track B: WGC per-window).
pub trait CaptureBackend: Send {
    fn target(&self) -> &CaptureTarget;

    /// Acquires the next changed GPU frame. Returns `Ok(None)` if no desktop update occurred within `timeout_ms`.
    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedGpuFrame>, CaptureError>;

    /// Notifies the backend that the target display or window resized.
    fn handle_resize(&mut self, new_width: u32, new_height: u32) -> Result<(), CaptureError>;
}

/// Fast FNV-1a 64-bit hash used for cursor shape deduplication (zero extra crate overhead).
pub fn hash_cursor_bytes(width: u32, height: u32, hotspot_x: i32, hotspot_y: i32, data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(&mut hash, &width.to_le_bytes());
    mix(&mut hash, &height.to_le_bytes());
    mix(&mut hash, &hotspot_x.to_le_bytes());
    mix(&mut hash, &hotspot_y.to_le_bytes());
    mix(&mut hash, data);
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockCaptureBackend {
        target: CaptureTarget,
        width: u32,
        height: u32,
        resizes: u32,
    }

    impl CaptureBackend for MockCaptureBackend {
        fn target(&self) -> &CaptureTarget {
            &self.target
        }

        fn acquire_frame(&mut self, _timeout_ms: u32) -> Result<Option<CapturedGpuFrame>, CaptureError> {
            Ok(None)
        }

        fn handle_resize(&mut self, new_width: u32, new_height: u32) -> Result<(), CaptureError> {
            self.width = new_width;
            self.height = new_height;
            self.resizes += 1;
            Ok(())
        }
    }

    struct MockCursorProvider {
        pending: Option<CursorShapeDelta>,
    }

    impl CursorShapeProvider for MockCursorProvider {
        fn poll_cursor_delta(&mut self) -> Option<CursorShapeDelta> {
            self.pending.take()
        }
    }

    #[test]
    fn capture_backend_and_cursor_provider_traits_work_cross_platform() {
        let mut backend = MockCaptureBackend {
            target: CaptureTarget::Display {
                display_id: "DISPLAY1".into(),
            },
            width: 3840,
            height: 2160,
            resizes: 0,
        };
        assert_eq!(
            backend.target(),
            &CaptureTarget::Display {
                display_id: "DISPLAY1".into()
            }
        );
        assert!(backend.acquire_frame(16).unwrap().is_none());
        backend.handle_resize(2560, 1440).unwrap();
        assert_eq!((backend.width, backend.height, backend.resizes), (2560, 1440, 1));

        let pixels = vec![0xFFu8; 4 * 4 * 4];
        let shape_id = hash_cursor_bytes(4, 4, 1, 1, &pixels);
        assert_ne!(shape_id, 0);
        let mut cursor = MockCursorProvider {
            pending: Some(CursorShapeDelta {
                shape_id,
                is_visible: true,
                position: CursorPosition {
                    x: 100,
                    y: 200,
                    visible: true,
                },
                payload: Some(CursorBitmapPayload {
                    width: 4,
                    height: 4,
                    hotspot_x: 1,
                    hotspot_y: 1,
                    format: CursorBitmapFormat::Bgra32,
                    bgra_pixels: pixels,
                }),
            }),
        };
        assert_eq!(cursor.poll_cursor_delta().unwrap().shape_id, shape_id);
        assert!(cursor.poll_cursor_delta().is_none());
    }
}
