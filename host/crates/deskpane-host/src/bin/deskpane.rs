#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(windows, test))]
#[path = "windows/model.rs"]
mod model;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() {
    if let Err(err) = windows::run() {
        if !matches!(
            std::env::args_os()
                .nth(1)
                .as_deref()
                .and_then(|s| s.to_str()),
            Some("--service" | "--agent" | "--tray" | "--audio-default")
        ) {
            windows::error(&err.to_string());
        }
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The DeskPane service and tray require Windows.");
}
