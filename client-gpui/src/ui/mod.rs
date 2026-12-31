#[cfg(target_os = "linux")]
mod linux_input;
mod bitrate;
pub mod chrome;
pub mod controller;
pub mod file_transfer;
pub mod local_host;
pub mod main_window;
pub mod remote_app_window;
pub mod remote_apps_panel;
pub mod session_window;
pub mod terminal;
pub mod theme;
mod stream;
mod preferences;
mod quit_window;
mod visit_card;
pub mod updates;

#[cfg(target_os = "macos")]
pub mod dock;
