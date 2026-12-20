//! Whether this Linux process can show a window.
//!
//! The executable links no window system library, so it also starts on a
//! server or over SSH. GPUI would then either fall back to an invisible
//! headless platform, where the application waits for nothing, or panic when
//! the display server cannot be reached. This check makes the same choice of
//! display server as GPUI 0.3.0 and bounds the real connection
//! including the display server handshake.

use std::ffi::{CStr, OsString, c_void};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Server {
    Wayland,
    X11,
}

/// Variables that ask for a headless application, even when empty. GPUI reads
/// `GPUI_HEADLESS`. `ZED_HEADLESS` is its name before GPUI 0.3.0, which GPUI now
/// ignores. It still refuses a window here, so existing setups keep working.
const HEADLESS: [&str; 2] = ["GPUI_HEADLESS", "ZED_HEADLESS"];

/// The display server GPUI will connect to, from `gpui_linux::current_platform`
/// and `select_backend`: a [`HEADLESS`] variable means none, then a non-empty
/// `WAYLAND_DISPLAY` means Wayland and a non-empty `DISPLAY` X11.
fn choose(var: impl Fn(&str) -> Option<OsString>) -> Result<Server, String> {
    if let Some(name) = HEADLESS.into_iter().find(|name| var(name).is_some()) {
        return Err(format!("{name} is set, which asks for no window"));
    }
    let set = |name| var(name).is_some_and(|value| !value.is_empty());
    if set("WAYLAND_DISPLAY") {
        Ok(Server::Wayland)
    } else if set("DISPLAY") {
        Ok(Server::X11)
    } else {
        Err("neither WAYLAND_DISPLAY nor DISPLAY is set".into())
    }
}

/// The reason no window can be shown, or `None` if one can.
pub fn missing() -> Option<String> {
    let server = match choose(|name| std::env::var_os(name)) {
        Ok(server) => server,
        Err(reason) => return Some(reason),
    };
    let libraries: &[&CStr] = match server {
        Server::Wayland => &[c"libwayland-client.so.0", c"libxkbcommon.so.0"],
        Server::X11 => &[
            c"libxcb.so.1",
            c"libxkbcommon.so.0",
            c"libxkbcommon-x11.so.0",
        ],
    };
    let missing: Vec<_> = libraries
        .iter()
        .filter(|name| open(name).is_none())
        .map(|name| name.to_string_lossy())
        .collect();
    if !missing.is_empty() {
        return Some(format!("{} could not be loaded", missing.join(", ")));
    }
    None
}

pub fn refuse(reason: &str) -> ! {
    eprintln!(
        "deskpane: cannot open a window: {reason}. Use deskpane-host for a Host without a desktop."
    );
    std::process::exit(1)
}

/// GPUI 0.3.0 panics in connect_initially on a failed registry or X11
/// handshake. Leave inherited sockets entirely to GPUI, and handle failure
/// on the startup thread even in builds with panic=abort.
pub fn begin() -> impl FnOnce() {
    if let Some(reason) = missing() {
        refuse(&reason);
    }
    let backend = match choose(|name| std::env::var_os(name)).unwrap() {
        Server::Wayland => "Wayland",
        Server::X11 => "X11",
    };
    let main = std::thread::current().id();
    let previous: std::sync::Arc<dyn Fn(&std::panic::PanicHookInfo) + Send + Sync> =
        std::sync::Arc::from(std::panic::take_hook());
    let fallback = previous.clone();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == main {
            refuse(&format!(
                "{backend} display initialization failed: {}",
                info.payload_as_str().unwrap_or("unknown error")
            ));
        }
        previous(info);
    }));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if rx.recv_timeout(std::time::Duration::from_secs(12)).is_err() {
            refuse(&format!(
                "{backend} display initialization timed out or was cancelled"
            ));
        }
    });
    move || {
        std::panic::set_hook(Box::new(move |info| fallback(info)));
        let _ = tx.send(());
    }
}

/// Opens a library and keeps it: GPUI opens it again.
fn open(name: &CStr) -> Option<*mut c_void> {
    // SAFETY: a valid C string.
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    (!handle.is_null()).then_some(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(vars: &[(&str, &str)]) -> Result<Server, String> {
        choose(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn chooses_the_display_server_like_gpui() {
        assert_eq!(
            with(&[("WAYLAND_DISPLAY", "wayland-0")]),
            Ok(Server::Wayland)
        );
        assert_eq!(
            with(&[("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")]),
            Ok(Server::Wayland)
        );
        assert_eq!(
            with(&[("WAYLAND_DISPLAY", ""), ("DISPLAY", ":0")]),
            Ok(Server::X11)
        );
        assert!(with(&[("WAYLAND_DISPLAY", ""), ("DISPLAY", "")]).is_err());
        assert!(with(&[]).is_err());
    }

    #[test]
    fn headless_variables_win_even_when_empty() {
        for name in ["GPUI_HEADLESS", "ZED_HEADLESS"] {
            for value in ["", "1"] {
                for display in [("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")] {
                    let reason = with(&[(name, value), display]).unwrap_err();
                    assert!(reason.contains(name), "{reason}");
                }
            }
        }
    }

    #[test]
    fn libc_is_always_loadable() {
        assert!(open(c"libc.so.6").is_some());
        assert!(open(c"libdeskpane-does-not-exist.so.0").is_none());
    }
}
