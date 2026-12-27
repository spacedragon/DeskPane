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

#[cfg(test)]
thread_local! {
    /// Stands in for `PROFILE_VAR` in one test, since the environment is shared.
    pub(crate) static TEST_PROFILE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

fn var(name: &str) -> Option<PathBuf> {
    #[cfg(test)]
    if name == PROFILE_VAR
        && let Some(path) = TEST_PROFILE.with_borrow(Clone::clone)
    {
        return Some(path);
    }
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

/// For what all profiles of the user share, such as the clipboard. Does not
/// follow variables that a profile may change.
pub fn user_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return Some(var("LOCALAPPDATA")?.join("DeskPane").join("Client"));
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut buffer = vec![0; 16 * 1024];
        let mut user = std::mem::MaybeUninit::uninit();
        let mut found = std::ptr::null_mut();
        // SAFETY: `found` points to `user` only if the call filled it. The
        // strings are in `buffer`, which lives until they are copied.
        let home = unsafe {
            libc::getpwuid_r(
                libc::getuid(), user.as_mut_ptr(), buffer.as_mut_ptr(), buffer.len(), &mut found,
            );
            let user: &libc::passwd = found.as_ref()?;
            if user.pw_dir.is_null() {
                return None;
            }
            std::ffi::CStr::from_ptr(user.pw_dir).to_bytes().to_vec()
        };
        let home = PathBuf::from(std::ffi::OsString::from_vec(home));
        home.is_absolute().then(|| home.join(".deskpane"))
    }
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
    #[cfg(target_os = "linux")]
    return deskpane_host::config::computer_name();
    #[cfg(not(target_os = "linux"))]
    {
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
}
