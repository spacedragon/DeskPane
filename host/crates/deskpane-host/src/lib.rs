pub mod audio_stream;
pub mod capabilities;
pub mod clipboard;
pub mod cli;
pub mod config;
pub mod gamepad;
pub mod desktop;
pub mod elevation;
pub mod input_state;
pub mod iroh_server;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod local;
pub mod pairing;
pub mod role;
mod policy;
#[cfg(test)]
mod lan_probe;
pub mod scene;
pub mod server;
pub mod service_clipboard;
pub mod session;
pub mod terminal;
pub mod video_stream;
#[cfg(any(windows, test))]
#[path = "winsvc/model.rs"]
mod winsvc_model;
#[cfg(windows)]
pub mod winsvc;

/// The release version, taken from the tag for release builds.
pub const VERSION: &str = env!("DESKPANE_VERSION");
