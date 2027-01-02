mod arrivals;
pub mod audio_stream;
pub mod capabilities;
pub mod clipboard;
pub mod clipboard_image;
pub mod cli;
pub mod config;
pub mod gamepad;
pub mod image_transfer;
pub mod image_writer;
#[cfg(any(windows, test))]
pub mod gamepad_driver;
pub mod desktop;
pub mod display_driver;
pub mod elevation;
pub mod file_transfer;
pub mod input_state;
pub mod iroh_server;
mod directory;
mod short_id;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
pub mod local;
mod logging;
pub mod pairing;
pub mod power;
pub mod remote_app;
pub mod preview {
    use deskpane_protocol::FrostedPreview;

    pub fn frost_bgra(width: u32, height: u32, stride: usize, pixels: &[u8]) -> Option<FrostedPreview> {
        FrostedPreview::from_bgra(width, height, stride, pixels)
    }
}
pub mod role;
mod policy;
#[cfg(test)]
mod lan_probe;
pub mod scene;
pub mod server;
pub mod service_clipboard;
pub mod session;
mod temporary;
mod webrtc;
mod session_images;
mod snapshot;
pub mod terminal;
pub mod update;
pub mod video_stream;
pub mod virtual_display;
#[cfg(any(windows, test))]
#[path = "winsvc/model.rs"]
mod winsvc_model;
#[cfg(windows)]
pub mod winsvc;

/// The release version, taken from the tag for release builds.
pub const VERSION: &str = env!("DESKPANE_VERSION");
/// With the commit, such as `1.2.3 (7eef636)`. For people only. Compare, send
/// and store `VERSION`.
pub const FULL_VERSION: &str = env!("DESKPANE_FULL_VERSION");
/// The commit has changes that are not part of it.
pub const MODIFIED: bool = matches!(env!("DESKPANE_MODIFIED").as_bytes(), b"true");

/// Unix time of the release. Absent in a development build.
pub fn released() -> Option<i64> {
    env!("DESKPANE_RELEASED").parse().ok()
}

/// Unix time of the commit, if the build could ask Git.
pub fn committed() -> Option<i64> {
    env!("DESKPANE_COMMITTED").parse().ok()
}
