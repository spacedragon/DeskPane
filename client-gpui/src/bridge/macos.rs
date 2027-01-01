//! macOS adapter over the Swift `DeskPaneMacBridge` package.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use async_channel::Receiver;
use deskpane_host::clipboard_image::{ClipboardImage, EncodedImage, ImageError};
use deskpane_protocol::{CLIPBOARD_IMAGE_MAX_PIXELS, CLIPBOARD_IMAGE_MAX_SIDE, VideoCodec};
use objc2_core_foundation::CFRetained;
use objc2_core_video::CVPixelBuffer;

use super::*;
#[cfg(not(test))]
use crate::model::input::map_mac_keycode;

pub type PixelBuffer = CFRetained<CVPixelBuffer>;

/// An image in the form that the local clipboard takes.
pub type PreparedImage = EncodedImage;

/// Memory that Swift allocated for this side.
struct OwnedBytes(std::ptr::NonNull<u8>, usize);

unsafe impl Send for OwnedBytes {}

impl OwnedBytes {
    /// # Safety
    /// `start` is null or holds `length` bytes for `dp_mac_free_bytes`.
    unsafe fn new(start: *mut u8, length: usize) -> Option<Self> {
        std::ptr::NonNull::new(start).map(|start| Self(start, length))
    }
}

impl std::ops::Deref for OwnedBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.0.as_ptr(), self.1) }
    }
}

impl Drop for OwnedBytes {
    fn drop(&mut self) {
        unsafe { dp_mac_free_bytes(self.0.as_ptr()) };
    }
}

/// What `dp_mac_clipboard_read_text` and `dp_mac_clipboard_read_image` found.
enum Read {
    Nothing,
    Unreadable,
    TooLarge,
    Bytes(OwnedBytes),
}

impl Read {
    fn with(read: unsafe extern "C" fn(*mut isize) -> *mut u8) -> Self {
        let mut length = 0;
        // SAFETY: The result is null or holds as many bytes as `length` says.
        match (unsafe { OwnedBytes::new(read(&mut length), length.max(0) as usize) }, length) {
            (Some(bytes), 0..) => Self::Bytes(bytes),
            (None, 0) => Self::Nothing,
            (None, -2) => Self::TooLarge,
            _ => Self::Unreadable,
        }
    }
}

/// Slow, so call it on a worker.
fn decode_image(bytes: &[u8]) -> Result<ClipboardImage, ImageError> {
    // macOS shows the readable part of a damaged PNG as if it were all of it.
    if bytes.starts_with(b"\x89PNG") {
        ClipboardImage::from_png(bytes)?;
    }
    let (mut width, mut height, mut pixels) = (0, 0, std::ptr::null_mut());
    let result = unsafe {
        dp_mac_decode_image(
            bytes.as_ptr(),
            bytes.len() as isize,
            CLIPBOARD_IMAGE_MAX_SIDE,
            CLIPBOARD_IMAGE_MAX_PIXELS,
            &mut width,
            &mut height,
            &mut pixels,
        )
    };
    let size = width as usize * height as usize * 4;
    match (result, unsafe { OwnedBytes::new(pixels, size) }) {
        (0, Some(pixels)) => ClipboardImage::new(width, height, pixels.to_vec()),
        (1, _) => Err(ImageError::TooLarge),
        _ => Err(ImageError::Invalid("macOS cannot read the copied image".into())),
    }
}

/// Thread-safe retained `CVPixelBuffer` wrapper (CFRetain/CFRelease are thread-safe).
pub struct SendablePixelBuffer(pub PixelBuffer);
unsafe impl Send for SendablePixelBuffer {}

/// How GPUI shows a `PixelBuffer` and reports that it reached the screen.
pub mod display {
    use super::PixelBuffer;
    pub use gpui_apple::display_link::EarlyFrame;
    pub use gpui_apple::metal_renderer::{SurfaceEvent, trace_surface};
    pub use gpui_kit::surface as video_surface;

    pub fn frame_id(frame: &PixelBuffer) -> usize {
        std::ptr::from_ref(&**frame) as usize
    }
}

type DPFrameCallback = extern "C" fn(
    user_data: *mut c_void,
    stream_id: u16,
    pixel_buffer: *mut c_void,
    sequence: u64,
    width: u32,
    height: u32,
    pixel_format: u32,
    has_iosurface: u8,
    capture_host_time_ns: u64,
    pts_us: u64,
);

type DPEventCallback =
    extern "C" fn(user_data: *mut c_void, event_kind: i32, payload_cstr: *const c_char);

#[cfg(not(test))]
type DPKeyEventCallback = extern "C" fn(
    user_data: *mut c_void,
    key_code: u16,
    pressed: u8,
    is_repeat: u8,
    modifier_bits: u32,
);

unsafe extern "C" {
    fn dp_mac_free_string(ptr: *mut c_char);
    #[cfg(not(test))]
    fn dp_mac_create(
        frame_cb: DPFrameCallback,
        event_cb: Option<DPEventCallback>,
        key_cb: Option<DPKeyEventCallback>,
        user_data: *mut c_void,
    ) -> *mut c_void;
    fn dp_mac_create_decoder(
        frame_cb: DPFrameCallback,
        event_cb: Option<DPEventCallback>,
        user_data: *mut c_void,
    ) -> *mut c_void;
    fn dp_mac_destroy(handle: *mut c_void);
    fn dp_mac_list_video_devices(handle: *mut c_void) -> *mut c_char;
    fn dp_mac_select_video_device(handle: *mut c_void, device_id: *const c_char) -> i32;
    fn dp_mac_stop_video(handle: *mut c_void);
    fn dp_mac_network_video_open(
        handle: *mut c_void,
        stream_id: u16,
        codec: u8,
        label: *const c_char,
    ) -> i32;
    fn dp_mac_network_video_discard(handle: *mut c_void, keep: u32);
    fn dp_mac_network_video_metrics_v2(handle: *mut c_void, peak: *mut u64, full: *mut u64) -> u64;
    fn dp_mac_network_video_push_au(
        handle: *mut c_void,
        stream_id: u16,
        codec: u8,
        data_ptr: *const u8,
        data_len: usize,
        pts_us: u64,
        frame_tag: u64,
        is_idr: u8,
    ) -> i32;
    fn dp_mac_network_video_close(handle: *mut c_void, stream_id: u16);
    fn dp_mac_free_bytes(ptr: *mut u8);
    fn dp_mac_encode_synthetic_annex_b(
        codec: u8,
        width: u32,
        height: u32,
        out_ptr: *mut *mut u8,
        out_len: *mut usize,
    ) -> i32;

    fn dp_mac_audio_get_snapshot(handle: *mut c_void) -> *mut c_char;
    fn dp_mac_network_audio_start(
        handle: *mut c_void,
        pcm: u8,
        stream_id: u16,
        sample_rate: u32,
        channels: u8,
        frame_duration_ms: u16,
    ) -> i32;
    fn dp_mac_network_audio_push_packet(
        handle: *mut c_void,
        pcm: u8,
        stream_id: u16,
        seq: u16,
        timestamp_us: u64,
        data_ptr: *const u8,
        data_len: usize,
    ) -> i32;
    fn dp_mac_network_audio_stop(handle: *mut c_void);
    fn dp_mac_stream_audio_start(
        handle: *mut c_void,
        pcm: u8,
        stream_id: u16,
        sample_rate: u32,
        channels: u8,
        frame_duration_ms: u16,
    ) -> i32;
    fn dp_mac_stream_audio_push_packet(
        handle: *mut c_void,
        pcm: u8,
        stream_id: u16,
        seq: u16,
        timestamp_us: u64,
        data_ptr: *const u8,
        data_len: usize,
    ) -> i32;
    fn dp_mac_stream_audio_stop(handle: *mut c_void, stream_id: u16);
    fn dp_mac_stream_audio_set_muted(handle: *mut c_void, stream_id: u16, muted: u8);
    fn dp_mac_network_audio_set_extra_buffer_ms(handle: *mut c_void, extra_ms: f64);
    fn dp_mac_network_audio_clock_snapshot(
        handle: *mut c_void,
        u64_out: *mut u64,
        f64_out: *mut f64,
    ) -> i32;
    fn dp_mac_mach_now_ns() -> u64;
    #[cfg(not(deskpane_isolated_tests))]
    fn dp_mac_supports_hevc_444_decode() -> u8;
    fn dp_mac_audio_set_muted(handle: *mut c_void, muted: u8);
    fn dp_mac_audio_toggle_muted(handle: *mut c_void);
    fn dp_mac_audio_set_volume(handle: *mut c_void, volume: f32);
    fn dp_mac_audio_set_input_auto(handle: *mut c_void);
    fn dp_mac_audio_set_input_off(handle: *mut c_void);
    fn dp_mac_audio_set_input_device(handle: *mut c_void, uid: *const c_char);
    fn dp_mac_audio_set_output_default(handle: *mut c_void);
    fn dp_mac_audio_set_output_device(handle: *mut c_void, uid: *const c_char);
    fn dp_mac_audio_set_mute_when_inactive(handle: *mut c_void, enabled: u8);
    fn dp_mac_audio_retry_permission(handle: *mut c_void);
    fn dp_mac_audio_refresh_devices(handle: *mut c_void);
    fn dp_mac_set_window_active(handle: *mut c_void, active: u8);
    fn dp_mac_set_cursor_hidden(handle: *mut c_void, hidden: u8, generation: u64);
    #[cfg(all(test, deskpane_isolated_tests))]
    fn dp_mac_test_cursor_hidden(handle: *mut c_void) -> u8;
    #[cfg(all(test, deskpane_isolated_tests))]
    fn dp_mac_test_cursor_position(handle: *mut c_void, inside: u8) -> u8;
    fn dp_mac_set_key_capture(handle: *mut c_void, active: u8, forward_system_shortcuts: u8);

    #[cfg(deskpane_isolated_tests)]
    fn dp_mac_test_guard() -> u8;
    fn dp_mac_isolate_test_process();
    fn dp_mac_matches_private_board(expected: *const c_char) -> u8;
    fn dp_mac_clipboard_change_count() -> i64;
    fn dp_mac_clipboard_read_text(length: *mut isize) -> *mut u8;
    fn dp_mac_clipboard_write_string(text: *const c_char) -> u8;
    fn dp_mac_clipboard_read_image(length: *mut isize) -> *mut u8;
    fn dp_mac_decode_image(
        bytes: *const u8,
        length: isize,
        max_side: u32,
        max_pixels: u64,
        width: *mut u32,
        height: *mut u32,
        pixels: *mut *mut u8,
    ) -> i32;
    fn dp_mac_clipboard_write_png(bytes: *const u8, length: isize, expected: i64) -> i64;
    fn dp_mac_clipboard_read_file_paths() -> *mut c_char;
    fn dp_mac_clipboard_write_file_paths_if_unchanged(json: *const c_char, expected: i64) -> i64;
    fn dp_mac_pick_local_paths(directories: u8, multiple: u8, title: *const c_char) -> *mut c_char;
    fn dp_mac_toggle_key_window_fullscreen();
}

fn take_owned_cstring(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let text = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { dp_mac_free_string(ptr) };
    Some(text)
}

extern "C" fn on_mac_frame(
    user_data: *mut c_void,
    stream_id: u16,
    pixel_buffer: *mut c_void,
    sequence: u64,
    width: u32,
    height: u32,
    pixel_format: u32,
    has_iosurface: u8,
    capture_host_time_ns: u64,
    pts_us: u64,
) {
    if user_data.is_null() || pixel_buffer.is_null() {
        return;
    }
    let Some(non_null_pb) = NonNull::new(pixel_buffer.cast::<CVPixelBuffer>()) else {
        return;
    };
    let retained_pb = unsafe { CFRetained::from_raw(non_null_pb) };
    let shared = unsafe { &*(user_data as *const SharedBridgeState) };
    shared.push_frame(IncomingFrame {
        stream_id,
        pixel_buffer: SendablePixelBuffer(retained_pb),
        sequence,
        width,
        height,
        pixel_format,
        has_iosurface: has_iosurface != 0,
        capture_host_time_ns,
        pts_us,
        received_at: Instant::now(),
    });
}

extern "C" fn on_mac_event(user_data: *mut c_void, event_kind: i32, payload_cstr: *const c_char) {
    if user_data.is_null() || payload_cstr.is_null() {
        return;
    }
    let payload = unsafe { CStr::from_ptr(payload_cstr) }
        .to_string_lossy()
        .into_owned();
    let shared = unsafe { &*(user_data as *const SharedBridgeState) };

    // Record a native cursor restore synchronously, in event order, so a
    // GPUI pointer move dispatched after the restore sees the boundary
    // before the async bridge-event task runs.
    if event_kind == 5 && payload.starts_with("cursor_restored_outside_window:") {
        if let Some(generation) = payload
            .rsplit_once(':')
            .and_then(|(_, seq)| seq.parse::<u64>().ok())
        {
            shared.note_cursor_restore(generation);
        }
    }

    let ev = match event_kind {
        1 => serde_json::from_str::<VideoSignalSnapshot>(&payload)
            .ok()
            .map(BridgeEvent::VideoSignal),
        2 => serde_json::from_str::<Vec<VideoDeviceInfo>>(&payload)
            .ok()
            .map(BridgeEvent::VideoDevices),
        3 => serde_json::from_str::<AudioSnapshot>(&payload)
            .ok()
            .map(BridgeEvent::AudioSnapshot),
        4 => Some(BridgeEvent::LocalShortcut(payload)),
        5 => Some(BridgeEvent::WindowEvent(payload)),
        6 => serde_json::from_str::<NetworkNeedIdrEvent>(&payload)
            .ok()
            .map(BridgeEvent::NetworkNeedIdr),
        _ => None,
    };

    if let Some(ev) = ev {
        let _ = shared.event_tx.try_send(ev);
    }
}

#[cfg(not(test))]
extern "C" fn on_mac_key(
    user_data: *mut c_void,
    key_code: u16,
    pressed: u8,
    is_repeat: u8,
    modifier_bits: u32,
) {
    if user_data.is_null() {
        return;
    }
    let shared = unsafe { &*(user_data as *const SharedBridgeState) };
    let Some(key) = map_mac_keycode(key_code) else {
        return;
    };
    let _ = shared.event_tx.try_send(BridgeEvent::RawKey(RawKeyEvent {
        captured: Instant::now(),
        key,
        pressed: pressed != 0,
        is_repeat: is_repeat != 0,
        modifier_bits,
    }));
}

pub struct NativeBridge {
    handle: *mut c_void,
    shared: Arc<SharedBridgeState>,
    raw_user_data: *const SharedBridgeState,
    devices: bool,
}

unsafe impl Send for NativeBridge {}
unsafe impl Sync for NativeBridge {}

// Cargo integration tests link a normal library. Opt in before starting
// any worker, including a transport that negotiates codecs without a bridge.
static TEST_PROCESS: AtomicBool = AtomicBool::new(cfg!(any(test, deskpane_isolated_tests)));

// Only these exact libtest child invocations may carry the fixture
// variables. Bind their paths to the runner's private working directory,
// independently of the caller's profile and before following any links.
#[cfg(deskpane_isolated_tests)]
fn check_clipboard_fixture() {
    use std::env::{args, current_dir, var_os};
    use std::os::unix::fs::MetadataExt;

    const PASTE: &str = "ui::controller::paste_tests::child";
    const IMAGE: &str = "ui::controller::images::tests::controller::child";
    const OWNER: &str = "model::clipboard_owner::tests::child";
    let exact_child = |name| args().skip(1).eq(["--exact", name, "--ignored", "--nocapture"]);
    let paste = exact_child(PASTE);
    assert_eq!(var_os("DESKPANE_TEST_PASTE_CHILD"), paste.then(|| "1".into()));
    let image = exact_child(IMAGE);
    let owner = exact_child(OWNER);
    let root = current_dir().unwrap();
    let profile = root.join("profile");
    let user = root.join("user");
    assert_eq!(var_os("DESKPANE_TEST_IMAGE_CHILD"), image.then(|| "1".into()));
    assert_eq!(var_os("DESKPANE_TEST_OWNER_USER"), owner.then(|| user.clone().into_os_string()));

    let name = args().nth(2).unwrap_or_default();
    if !name.starts_with("ui::controller::images::tests::")
        && !name.starts_with("model::clipboard_owner::tests::")
        && !name.starts_with("ui::controller::paste_tests::")
    {
        return;
    }
    assert_eq!(name == PASTE, paste);
    assert_eq!(name == IMAGE, image);
    assert_eq!(name == OWNER, owner);
    assert!(var_os("DESKPANE_PASTEBOARD").is_none());
    assert_eq!(var_os("DESKPANE_MOCK_DESKTOP"), (image || paste).then(|| "1".into()));
    assert_eq!(root.parent(), Some(std::path::Path::new("/private/tmp")));
    assert!(root.file_name().unwrap().to_string_lossy().starts_with("deskpane-"));
    assert_eq!(var_os("TMPDIR").as_deref(), Some(root.as_os_str()));
    let home = if image { &profile } else { &root };
    assert_eq!(var_os("HOME").as_deref(), Some(home.as_os_str()));
    let guards = root.join("guards");
    assert_eq!(var_os("DESKPANE_GUARD_DIR").as_deref(), Some(guards.as_os_str()));
    // The two processes that share the clipboard have a profile each.
    let own = std::path::PathBuf::from(var_os(crate::platform::PROFILE_VAR).unwrap());
    if owner {
        assert!([profile.join("a"), profile.join("b")].contains(&own));
    } else {
        assert_eq!(own, profile);
    }
    let shared = if owner { &user } else { &profile };
    for dir in [&root, &guards, &profile, &own, shared] {
        let meta = dir.symlink_metadata().unwrap();
        assert!(meta.is_dir() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() });
    }
    for file in ["clipboard-owner", "clipboard-owner.lock", "clipboard-owner.focus", "clipboard-owner.intent"] {
        match shared.join(file).symlink_metadata() {
            Ok(meta) => assert!(owner && meta.is_file() && meta.nlink() == 1 && meta.uid() == unsafe { libc::geteuid() }),
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::NotFound),
        }
    }
}

impl NativeBridge {
    #[doc(hidden)]
    pub fn isolate_test_process() {
        unsafe { dp_mac_isolate_test_process() };
        TEST_PROCESS.store(true, Ordering::Release);
        #[cfg(deskpane_isolated_tests)]
        {
            assert_eq!(unsafe { dp_mac_test_guard() }, 1);
            assert!(deskpane_iroh::loopback_only());
            check_clipboard_fixture();
            for (key, _) in std::env::vars_os() {
                let key = key.to_string_lossy();
                if key.starts_with("DESKPANE_") {
                    let allowed = matches!(key.as_ref(),
                        "DESKPANE_LOOPBACK_ONLY" | "DESKPANE_PROFILE_DIR" | "DESKPANE_PASTEBOARD"
                        | "DESKPANE_TEST_REMOTE_CLIPBOARD_CHILD" | "DESKPANE_TEST_PASTE_CHILD"
                        | "DESKPANE_TEST_HOST_LEAVES_EARLY" | "DESKPANE_MOCK_DESKTOP"
                        | "DESKPANE_TEST_BOARD_CHILD" | "DESKPANE_GUARD_DIR"
                        | "DESKPANE_TEST_IMAGE_CHILD" | "DESKPANE_TEST_OWNER_USER"
                    );
                    assert!(allowed, "unexpected setting {key}");
                }
            }
            let dir = std::path::PathBuf::from(std::env::var_os("DESKPANE_GUARD_DIR").unwrap());
            let profile = crate::platform::profile_dir().canonicalize().unwrap();
            assert!(profile.starts_with(dir.parent().unwrap().canonicalize().unwrap()));
            std::fs::write(dir.join(std::process::id().to_string()), b"guarded").unwrap();
        }
    }

    #[cfg(deskpane_isolated_tests)]
    pub fn supports_hevc_444_decode() -> bool {
        false
    }

    #[cfg(not(deskpane_isolated_tests))]
    /// Cached real VideoToolbox hardware HEVC 4:4:4 -> `444f` IOSurface Metal decode probe.
    pub fn supports_hevc_444_decode() -> bool {
        if TEST_PROCESS.load(Ordering::Acquire) {
            return false;
        }
        static PROBED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *PROBED.get_or_init(|| unsafe { dp_mac_supports_hevc_444_decode() != 0 })
    }

    #[cfg(test)]
    /// An independent, downscaled copy. The decoder surface is only read here.
    pub(crate) fn still(frame: &PixelBuffer) -> Option<image::RgbImage> {
        use objc2_core_video::*;
        let (limited, chroma_444) = match CVPixelBufferGetPixelFormatType(frame) {
            n if n == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange => (false, false),
            n if n == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange => (true, false),
            n if n == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange => (false, true),
            n if n == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange => (true, true),
            _ => return None,
        };
        let flags = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: the planes are only read while the buffer is locked, within
        // the row size and height that CoreVideo reports for them.
        unsafe {
            if CVPixelBufferLockBaseAddress(frame, flags) != kCVReturnSuccess {
                return None;
            }
            let plane = |index| {
                let start = NonNull::new(CVPixelBufferGetBaseAddressOfPlane(frame, index))?;
                let stride = CVPixelBufferGetBytesPerRowOfPlane(frame, index);
                let len = stride * CVPixelBufferGetHeightOfPlane(frame, index);
                Some((std::slice::from_raw_parts(start.as_ptr().cast::<u8>(), len), stride))
            };
            let still = plane(0).zip(plane(1)).and_then(|((luma, luma_stride), (chroma, chroma_stride))| {
                let width = CVPixelBufferGetWidth(frame) as u32;
                let height = CVPixelBufferGetHeight(frame) as u32;
                if chroma_444 {
                    still::biplanar_444(&still::Yuv444BiPlanar {
                        width,
                        height,
                        luma,
                        luma_stride,
                        chroma,
                        chroma_stride,
                        // The same matrix the Metal renderer uses.
                        bt709: false,
                        limited,
                    })
                } else {
                    still::nv12(&still::Nv12 {
                        width,
                        height,
                        luma,
                        luma_stride,
                        chroma,
                        chroma_stride,
                        // The same matrix the Metal renderer uses.
                        bt709: false,
                        limited,
                    })
                }
            });
            CVPixelBufferUnlockBaseAddress(frame, flags);
            still
        }
    }

    pub(super) fn with_devices<const DEVICES: bool>() -> (
        Self,
        Arc<SharedBridgeState>,
        Receiver<()>,
        Receiver<BridgeEvent>,
    ) {
        let (shared, frame_wakeup_rx, event_rx) = SharedBridgeState::create();
        let raw_user_data = Arc::into_raw(shared.clone());

        let user_data = raw_user_data as *mut c_void;
        let handle = unsafe {
            if DEVICES {
                #[cfg(test)]
                panic!("local devices are unavailable in unit tests");
                #[cfg(not(test))]
                {
                    assert!(!TEST_PROCESS.load(Ordering::Acquire), "local devices disabled");
                    dp_mac_create(on_mac_frame, Some(on_mac_event), Some(on_mac_key), user_data)
                }
            } else {
                dp_mac_create_decoder(on_mac_frame, Some(on_mac_event), user_data)
            }
        };
        assert!(!handle.is_null(), "Mac bridge initialization failed");

        (
            Self {
                handle,
                shared: shared.clone(),
                raw_user_data,
                devices: DEVICES,
            },
            shared,
            frame_wakeup_rx,
            event_rx,
        )
    }

    pub fn list_video_devices(&self) -> Vec<VideoDeviceInfo> {
        if !self.devices {
            return Vec::new();
        }
        let raw = unsafe { dp_mac_list_video_devices(self.handle) };
        let Some(json) = take_owned_cstring(raw) else {
            return Vec::new();
        };
        serde_json::from_str(&json).unwrap_or_default()
    }

    pub fn select_video_device(&self, device_id: Option<&str>) -> Result<(), i32> {
        if !self.devices {
            return Err(-1);
        }
        self.shared.reset_slot(0);
        let rc = match device_id {
            Some(id) => {
                let cstr = CString::new(id).unwrap_or_else(|_| CString::new("").unwrap());
                unsafe { dp_mac_select_video_device(self.handle, cstr.as_ptr()) }
            }
            None => unsafe { dp_mac_select_video_device(self.handle, std::ptr::null()) },
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn stop_video(&self) {
        unsafe { dp_mac_stop_video(self.handle) };
        self.shared.reset_slot(0);
    }

    pub fn open_network_video(
        &self,
        stream_id: u16,
        codec: VideoCodec,
        label: Option<&str>,
    ) -> Result<(), i32> {
        self.shared.reset_slot(stream_id);
        let rc = match label {
            Some(text) => {
                let cstr = CString::new(text).unwrap_or_else(|_| CString::new("").unwrap());
                unsafe {
                    dp_mac_network_video_open(
                        self.handle,
                        stream_id,
                        codec.to_wire_byte(),
                        cstr.as_ptr(),
                    )
                }
            }
            None => unsafe {
                dp_mac_network_video_open(
                    self.handle,
                    stream_id,
                    codec.to_wire_byte(),
                    std::ptr::null(),
                )
            },
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn discard_video(&self, keep: Option<u32>) {
        unsafe { dp_mac_network_video_discard(self.handle, keep.unwrap_or_default()) };
    }

    pub fn take_video_metrics(&self) -> DecoderMetrics {
        let mut metrics = DecoderMetrics::default();
        metrics.drops = unsafe {
            dp_mac_network_video_metrics_v2(self.handle, &mut metrics.peak_us, &mut metrics.queue_full)
        };
        metrics
    }

    pub fn push_network_video_au(
        &self,
        stream_id: u16,
        codec: VideoCodec,
        data: &[u8],
        pts_us: u64,
        frame_tag: u64,
        is_idr: bool,
    ) -> Result<(), i32> {
        if data.is_empty() {
            return Err(-1);
        }
        let rc = unsafe {
            dp_mac_network_video_push_au(
                self.handle,
                stream_id,
                codec.to_wire_byte(),
                data.as_ptr(),
                data.len(),
                pts_us,
                frame_tag,
                u8::from(is_idr),
            )
        };
        if rc == 0 {
            self.shared.note_video_au_submitted(stream_id);
            Ok(())
        } else {
            Err(rc)
        }
    }

    pub fn close_network_video(&self, stream_id: u16) {
        unsafe { dp_mac_network_video_close(self.handle, stream_id) };
        self.shared.reset_slot(stream_id);
    }

    /// Generates a real VideoToolbox-encoded Annex-B keyframe for end-to-end tests.
    pub fn encode_synthetic_annex_b_for_test(
        codec: VideoCodec,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, i32> {
        #[cfg(test)]
        unsafe { dp_mac_isolate_test_process() };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: usize = 0;
        let rc = unsafe {
            dp_mac_encode_synthetic_annex_b(codec.to_wire_byte(), width, height, &mut ptr, &mut len)
        };
        if rc != 0 || ptr.is_null() || len == 0 {
            if !ptr.is_null() {
                unsafe { dp_mac_free_bytes(ptr) };
            }
            return Err(rc);
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
        unsafe { dp_mac_free_bytes(ptr) };
        Ok(bytes)
    }

    /// Codecs to offer a Host, in order of preference.
    pub fn supported_codecs(&self) -> Vec<VideoCodec> {
        vec![VideoCodec::Hevc, VideoCodec::H264]
    }

    pub fn audio_snapshot(&self) -> AudioSnapshot {
        let raw = unsafe { dp_mac_audio_get_snapshot(self.handle) };
        let Some(json) = take_owned_cstring(raw) else {
            return AudioSnapshot::default();
        };
        serde_json::from_str(&json).unwrap_or_default()
    }

    pub fn start_network_audio(
        &self,
        pcm: bool,
        stream_id: u16,
        sample_rate: u32,
        channels: u8,
        frame_duration_ms: u16,
    ) -> Result<(), i32> {
        let rc = unsafe {
            dp_mac_network_audio_start(
                self.handle,
                u8::from(pcm),
                stream_id,
                sample_rate,
                channels,
                frame_duration_ms,
            )
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn push_network_audio_packet(
        &self,
        pcm: bool,
        stream_id: u16,
        seq: u16,
        timestamp_us: u64,
        data: &[u8],
    ) -> Result<i32, i32> {
        if data.is_empty() {
            return Err(-1);
        }
        let rc = unsafe {
            dp_mac_network_audio_push_packet(
                self.handle,
                u8::from(pcm),
                stream_id,
                seq,
                timestamp_us,
                data.as_ptr(),
                data.len(),
            )
        };
        if rc >= 0 { Ok(rc) } else { Err(rc) }
    }

    pub fn shared(&self) -> &Arc<SharedBridgeState> {
        &self.shared
    }

    pub fn stop_network_audio(&self) {
        unsafe { dp_mac_network_audio_stop(self.handle) };
    }

    pub fn start_stream_audio(
        &self,
        pcm: bool,
        stream_id: u16,
        sample_rate: u32,
        channels: u8,
        frame_duration_ms: u16,
    ) -> Result<(), i32> {
        let rc = unsafe {
            dp_mac_stream_audio_start(
                self.handle,
                u8::from(pcm),
                stream_id,
                sample_rate,
                channels,
                frame_duration_ms,
            )
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn push_stream_audio_packet(
        &self,
        pcm: bool,
        stream_id: u16,
        seq: u16,
        timestamp_us: u64,
        data: &[u8],
    ) -> Result<i32, i32> {
        if data.is_empty() {
            return Err(-1);
        }
        let rc = unsafe {
            dp_mac_stream_audio_push_packet(
                self.handle,
                u8::from(pcm),
                stream_id,
                seq,
                timestamp_us,
                data.as_ptr(),
                data.len(),
            )
        };
        if rc >= 0 { Ok(rc) } else { Err(rc) }
    }

    pub fn stop_stream_audio(&self, stream_id: u16) {
        unsafe { dp_mac_stream_audio_stop(self.handle, stream_id) };
    }

    pub fn set_stream_audio_muted(&self, stream_id: u16, muted: bool) {
        unsafe { dp_mac_stream_audio_set_muted(self.handle, stream_id, u8::from(muted)) };
    }

    pub fn set_network_audio_extra_buffer_ms(&self, extra_ms: f64) {
        unsafe { dp_mac_network_audio_set_extra_buffer_ms(self.handle, extra_ms) };
    }

    pub fn network_audio_clock_snapshot(&self) -> AudioClockObservation {
        let mut u64_out = [0u64; 8];
        let mut f64_out = [0.0f64; 4];
        let rc = unsafe {
            dp_mac_network_audio_clock_snapshot(
                self.handle,
                u64_out.as_mut_ptr(),
                f64_out.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return AudioClockObservation::default();
        }
        let flags = u64_out[0];
        AudioClockObservation {
            valid: (flags & (1 << 0)) != 0,
            is_active: (flags & (1 << 1)) != 0,
            is_muted: (flags & (1 << 2)) != 0,
            has_active_signal: (flags & (1 << 3)) != 0,
            generation: u64_out[1],
            host_ts_us: u64_out[2],
            mac_host_time_ns: u64_out[3],
            underrun_count: u64_out[4],
            overrun_count: u64_out[5],
            rx_packets: u64_out[6],
            lost_packets: u64_out[7],
            ring_latency_ms: f64_out[0],
            hw_output_latency_ms: f64_out[1],
            drift_ppm: f64_out[2],
            input_peak_dbfs: f64_out[3],
        }
    }

    pub fn mach_now_ns() -> u64 {
        unsafe { dp_mac_mach_now_ns() }
    }

    pub fn set_audio_muted(&self, muted: bool) {
        unsafe { dp_mac_audio_set_muted(self.handle, u8::from(muted)) };
    }

    pub fn toggle_audio_muted(&self) {
        unsafe { dp_mac_audio_toggle_muted(self.handle) };
    }

    pub fn set_audio_volume(&self, volume: f32) {
        unsafe { dp_mac_audio_set_volume(self.handle, volume.clamp(0.0, 1.0)) };
    }

    pub fn set_audio_input_auto(&self) {
        unsafe { dp_mac_audio_set_input_auto(self.handle) };
    }

    pub fn set_audio_input_off(&self) {
        unsafe { dp_mac_audio_set_input_off(self.handle) };
    }

    pub fn set_audio_input_device(&self, uid: &str) {
        if let Ok(cstr) = CString::new(uid) {
            unsafe { dp_mac_audio_set_input_device(self.handle, cstr.as_ptr()) };
        }
    }

    pub fn set_audio_output_default(&self) {
        unsafe { dp_mac_audio_set_output_default(self.handle) };
    }

    pub fn set_audio_output_device(&self, uid: &str) {
        if let Ok(cstr) = CString::new(uid) {
            unsafe { dp_mac_audio_set_output_device(self.handle, cstr.as_ptr()) };
        }
    }

    pub fn set_audio_mute_when_inactive(&self, enabled: bool) {
        unsafe { dp_mac_audio_set_mute_when_inactive(self.handle, u8::from(enabled)) };
    }

    pub fn retry_audio_permission(&self) {
        unsafe { dp_mac_audio_retry_permission(self.handle) };
    }

    pub fn refresh_audio_devices(&self) {
        unsafe { dp_mac_audio_refresh_devices(self.handle) };
    }

    pub fn set_window_active(&self, active: bool) {
        unsafe { dp_mac_set_window_active(self.handle, u8::from(active)) };
    }

    #[cfg(all(test, deskpane_isolated_tests))]
    pub(crate) fn test_cursor_hidden(&self) -> bool {
        unsafe { dp_mac_test_cursor_hidden(self.handle) != 0 }
    }

    #[cfg(all(test, deskpane_isolated_tests))]
    pub(crate) fn test_cursor_position(&self, inside: bool) -> u8 {
        unsafe { dp_mac_test_cursor_position(self.handle, u8::from(inside)) }
    }

    pub fn set_cursor_hidden(&self, hidden: bool, generation: u64) {
        unsafe { dp_mac_set_cursor_hidden(self.handle, u8::from(hidden), generation) };
    }

    pub fn set_key_capture(&self, active: bool, forward_system_shortcuts: bool) {
        unsafe {
            dp_mac_set_key_capture(
                self.handle,
                u8::from(active),
                u8::from(forward_system_shortcuts),
            );
        }
    }

    pub fn clipboard_change_count() -> i64 {
        if !Self::clipboard_supported() {
            return 0;
        }
        unsafe { dp_mac_clipboard_change_count() }
    }

    /// Every copy raises the change count at once, so none is ever pending.
    pub fn clipboard_pending() -> Option<i64> {
        None
    }

    /// The pasteboard has no busy state. A program that promised text and does
    /// not deliver it leaves nothing to share.
    pub fn clipboard_read_text() -> super::ClipboardText {
        if !Self::clipboard_supported() {
            return super::ClipboardText::None;
        }
        match Read::with(dp_mac_clipboard_read_text) {
            Read::Bytes(text) => super::ClipboardText::from_read(Some(String::from_utf8_lossy(&text).into_owned())),
            Read::Nothing => super::ClipboardText::None,
            Read::Unreadable | Read::TooLarge => super::ClipboardText::Busy,
        }
    }

    pub fn clipboard_write_string(text: &str) -> bool {
        if !Self::clipboard_supported() {
            return false;
        }
        CString::new(text)
            .is_ok_and(|cstr| unsafe { dp_mac_clipboard_write_string(cstr.as_ptr()) != 0 })
    }

    /// For something the user does on this computer, such as copying from a
    /// terminal. Works without a session. Desktop sync must never use it.
    pub fn local_clipboard_read_string() -> Option<String> {
        if !Self::clipboard_supported() {
            return None;
        }
        match Read::with(dp_mac_clipboard_read_text) {
            Read::Bytes(text) => Some(String::from_utf8_lossy(&text).into_owned()),
            _ => None,
        }
    }

    /// See `local_clipboard_read_string`. False if the copy failed.
    pub fn local_clipboard_write_string(text: &str) -> bool {
        Self::clipboard_write_string(text)
    }

    /// Whether text on the clipboard can be read and written here.
    pub fn clipboard_supported() -> bool {
        if !TEST_PROCESS.load(Ordering::Acquire) {
            return true;
        }
        std::env::var("DESKPANE_PASTEBOARD")
            .ok()
            .and_then(|name| CString::new(name).ok())
            .is_some_and(|name| unsafe { dp_mac_matches_private_board(name.as_ptr()) == 1 })
    }

    pub fn clipboard_set_access(_access: super::ClipboardAccess) {}

    /// Independent of `clipboard_supported`, which covers text.
    pub fn clipboard_image_supported() -> bool {
        Self::clipboard_supported()
    }

    /// Takes the raw bytes. Nothing if the clipboard also has text or files.
    pub fn clipboard_read_image() -> Result<Option<super::PendingImage>, super::Unreadable> {
        if !Self::clipboard_supported() {
            return Ok(None);
        }
        match Read::with(dp_mac_clipboard_read_image) {
            Read::Bytes(bytes) => Ok(Some(Box::new(move || decode_image(&bytes)))),
            Read::Nothing => Ok(None),
            Read::TooLarge => Ok(Some(Box::new(|| Err(ImageError::TooLarge)))),
            Read::Unreadable => Err(super::Unreadable),
        }
    }

    /// Verifies and converts. Slow, so call it on a worker.
    pub fn clipboard_prepare_image(image: EncodedImage) -> Result<PreparedImage, ImageError> {
        image.decode()?;
        Ok(image)
    }

    /// Writes only while the change count is still `expected`, and returns
    /// the new one. Otherwise a newer copy stays on the clipboard.
    pub fn clipboard_write_image(image: PreparedImage, expected: i64) -> Option<i64> {
        if !Self::clipboard_supported() {
            return None;
        }
        let png = image.png();
        let count = unsafe { dp_mac_clipboard_write_png(png.as_ptr(), png.len() as isize, expected) };
        (count >= 0).then_some(count)
    }

    pub fn clipboard_read_file_paths() -> Option<Vec<std::path::PathBuf>> {
        if !Self::clipboard_supported() {
            return None;
        }
        let raw = unsafe { dp_mac_clipboard_read_file_paths() };
        let json = take_owned_cstring(raw)?;
        let paths: Vec<String> = serde_json::from_str(&json).ok()?;
        let out: Vec<std::path::PathBuf> = paths.into_iter().map(std::path::PathBuf::from).collect();
        (!out.is_empty()).then_some(out)
    }

    /// Writes only while the change count is still `expected`, and returns the
    /// count of this write. That of a copy made right after it differs.
    pub fn clipboard_write_file_paths_if_unchanged(
        paths: &[std::path::PathBuf],
        expected: i64,
    ) -> Option<i64> {
        if !Self::clipboard_supported() {
            return None;
        }
        let strings: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let json = CString::new(serde_json::to_string(&strings).ok()?).ok()?;
        let count = unsafe { dp_mac_clipboard_write_file_paths_if_unchanged(json.as_ptr(), expected) };
        (count >= 0).then_some(count)
    }

    pub fn pick_local_paths(
        directories: bool,
        multiple: bool,
        title: &str,
    ) -> Vec<std::path::PathBuf> {
        let title_cstr = CString::new(title).ok();
        let raw = unsafe {
            dp_mac_pick_local_paths(
                u8::from(directories),
                u8::from(multiple),
                title_cstr.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            )
        };
        let Some(json) = take_owned_cstring(raw) else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<String>>(&json)
            .unwrap_or_default()
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect()
    }

    pub fn toggle_key_window_fullscreen() {
        unsafe { dp_mac_toggle_key_window_fullscreen() };
    }
}

impl Drop for NativeBridge {
    fn drop(&mut self) {
        unsafe {
            dp_mac_destroy(self.handle);
            let _ = Arc::from_raw(self.raw_user_data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_arch = "aarch64", not(deskpane_isolated_tests)))]
    #[test]
    #[ignore = "requires the hardware decoder"]
    fn macos_hevc_444_hardware_probe() {
        assert_ne!(unsafe { dp_mac_supports_hevc_444_decode() }, 0);
    }

    #[test]
    fn macos_444f_still_roundtrip() {
        use objc2_core_video::*;

        NativeBridge::isolate_test_process();
        assert!(!NativeBridge::supports_hevc_444_decode());
        // Create a real CoreVideo 444f (bi-planar 4:4:4 full-range) pixel buffer
        // with alternating pure red and pure cyan columns and verify still() decodes both cleanly.
        let mut pb: *mut CVPixelBuffer = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                4,
                2,
                kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
                None,
                NonNull::from(&mut pb),
            )
        };
        assert_eq!(status, kCVReturnSuccess);
        let frame = unsafe { CFRetained::from_raw(NonNull::new(pb).unwrap()) };
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&frame, CVPixelBufferLockFlags::empty()),
                kCVReturnSuccess
            );
            let y_base = CVPixelBufferGetBaseAddressOfPlane(&frame, 0).cast::<u8>();
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&frame, 0);
            let uv_base = CVPixelBufferGetBaseAddressOfPlane(&frame, 1).cast::<u8>();
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&frame, 1);
            let red = [76u8, 85, 255];
            let cyan = [179u8, 171, 0];
            for y in 0..2usize {
                for x in 0..4usize {
                    let px = if x % 2 == 0 { red } else { cyan };
                    *y_base.add(y * y_stride + x) = px[0];
                    *uv_base.add(y * uv_stride + x * 2) = px[1];
                    *uv_base.add(y * uv_stride + x * 2 + 1) = px[2];
                }
            }
            CVPixelBufferUnlockBaseAddress(&frame, CVPixelBufferLockFlags::empty());
        }

        let img = NativeBridge::still(&frame).expect("444f still extraction failed");
        let p0 = img.get_pixel(0, 0).0;
        let p1 = img.get_pixel(1, 0).0;
        assert!(p0[0] > 250 && p0[1] < 5 && p0[2] < 5, "red pixel: {p0:?}");
        assert!(p1[0] < 5 && p1[1] > 250 && p1[2] > 250, "cyan pixel: {p1:?}");
    }
}
