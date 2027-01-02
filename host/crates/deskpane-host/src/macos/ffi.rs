//! C entry points implemented in `capture.m`.
//!
//! The capture queue is the only caller of the callbacks. `dp_capture_stop`
//! joins that queue before returning, so the Rust context can be freed after it.

use std::os::raw::{c_char, c_int, c_void};

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DpDisplay {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width_pt: u32,
    pub height_pt: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub primary: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DpCaptureRequest {
    pub display_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub shows_cursor: u8,
    pub capture_audio: u8,
    pub bt709: u8,
    pub audio_generation: u64,
}

pub type VideoFn = unsafe extern "C" fn(*mut c_void, *const u8, usize, u8, u8, u32, u32, u64);
pub type AudioFn = unsafe extern "C" fn(*mut c_void, *const f32, u32, u32, u32, u64);
pub type EventFn = unsafe extern "C" fn(*mut c_void, c_int, *const c_char, u64);

extern "C" {
    pub fn dp_screen_recording() -> c_int;
    pub fn dp_accessibility() -> c_int;
    pub fn dp_audio_exclusion_available() -> c_int;
    pub fn dp_list_displays(out: *mut DpDisplay, cap: u32, count: *mut u32) -> c_int;
    pub fn dp_capture_start(
        request: *const DpCaptureRequest,
        ctx: *mut c_void,
        on_video: VideoFn,
        on_audio: AudioFn,
        on_event: EventFn,
    ) -> *mut c_void;
    pub fn dp_capture_request_idr(handle: *mut c_void);
    pub fn dp_capture_set_fps(handle: *mut c_void, fps: u32);
    pub fn dp_capture_set_audio(handle: *mut c_void, enabled: u8, generation: u64);
    pub fn dp_capture_stop(handle: *mut c_void);
    #[cfg(test)]
    pub fn dp_encode_synthetic(
        width: u32,
        height: u32,
        y: u8,
        out_ptr: *mut *mut u8,
        out_len: *mut usize,
        out_w: *mut u32,
        out_h: *mut u32,
    ) -> c_int;
    #[cfg(test)]
    pub fn dp_decode_y_average(
        annex_b: *const u8,
        len: usize,
        out_w: *mut u32,
        out_h: *mut u32,
        out_y: *mut u8,
    ) -> c_int;
    #[cfg(test)]
    pub fn dp_free(ptr: *mut c_void);
    #[cfg(test)]
    pub fn dp_test_idr_keeps_parameter_sets() -> c_int;
    #[cfg(test)]
    pub fn dp_test_idle_keeps_the_picture() -> c_int;
    #[cfg(test)]
    pub fn dp_test_audio_plan() -> c_int;
    #[cfg(test)]
    pub fn dp_test_fps_configuration() -> c_int;
    #[cfg(test)]
    pub fn dp_test_fps_order() -> c_int;
    #[cfg(test)]
    pub fn dp_test_audio_ready_order() -> c_int;
    #[cfg(test)]
    pub fn dp_test_audio_ready_generations() -> c_int;
    #[cfg(test)]
    pub fn dp_test_audio_superseding_bounded() -> c_int;
    #[cfg(test)]
    pub fn dp_test_audio_timeout_and_replacement() -> c_int;
    #[cfg(test)]
    pub fn dp_test_timestamp_monotonic() -> c_int;
    #[cfg(test)]
    pub fn dp_test_audio_gating(ctx: *mut c_void, notify: EventFn, registration_failure: c_int, generation: u64) -> c_int;
    pub fn dp_current_pointer(x: *mut f64, y: *mut f64) -> c_int;
    pub fn dp_post_key(keycode: u16, pressed: u8, flags: u64) -> c_int;
    pub fn dp_post_mouse(kind: i32, button: i32, x: f64, y: f64) -> c_int;
    pub fn dp_post_scroll(lines_x: i32, lines_y: i32) -> c_int;
}
