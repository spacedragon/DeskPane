//! Platform differences outside the media bridge: where files live and how
//! the Host on this computer is reached.

#[cfg(target_os = "linux")]
pub mod display;
pub mod local_host;
pub(crate) mod mock_media;
pub mod tray;

use std::path::PathBuf;

/// Set to keep every file of one run apart from the user's real profile.
pub const PROFILE_VAR: &str = "DESKPANE_PROFILE_DIR";

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Pairings, preferences and session history.
pub fn profile_dir() -> PathBuf {
    if let Some(path) = var(PROFILE_VAR) {
        return path;
    }
    #[cfg(windows)]
    return var("LOCALAPPDATA")
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DeskPane")
        .join("Client");
    #[cfg(not(windows))]
    var("HOME")
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".deskpane")
}

pub fn log_dir() -> Option<PathBuf> {
    if let Some(path) = var(PROFILE_VAR) {
        return Some(path.join("Logs"));
    }
    #[cfg(target_os = "macos")]
    return Some(var("HOME")?.join("Library/Logs/DeskPane"));
    #[cfg(not(target_os = "macos"))]
    Some(profile_dir().join("Logs"))
}

/// The name other computers see when pairing.
pub fn machine_name() -> String {
    let name = if cfg!(windows) {
        "COMPUTERNAME"
    } else {
        "HOSTNAME"
    };
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "Mac"
            } else {
                "DeskPane"
            }
            .to_string()
        })
}
