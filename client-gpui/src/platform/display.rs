//! Whether this Linux process can show a window.
//!
//! The executable links no window system library, so it also starts on a
//! server or over SSH. GPUI would then either fall back to an invisible
//! headless platform, where the application waits for nothing, or panic when
//! the display server cannot be reached. This check makes the same choice of
//! display server as GPUI 0.3.16 and connects to it once first, so that every
//! such case ends with a reason instead.

use std::ffi::{CStr, OsString, c_char, c_int, c_void};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Server {
    Wayland,
    X11,
}

/// The display server GPUI will connect to, from `gpui_linux::current_platform`
/// and `select_backend`: `ZED_HEADLESS` in any form means headless, then a
/// non-empty `WAYLAND_DISPLAY` means Wayland and a non-empty `DISPLAY` X11.
fn choose(var: impl Fn(&str) -> Option<OsString>) -> Result<Server, String> {
    if var("ZED_HEADLESS").is_some() {
        return Err("ZED_HEADLESS is set, which makes GPUI headless".into());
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
    match server {
        Server::Wayland => connect_wayland(),
        Server::X11 => connect_x11(),
    }
    .err()
}

/// Opens a library and keeps it: GPUI opens it again.
fn open(name: &CStr) -> Option<*mut c_void> {
    // SAFETY: a valid C string.
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    (!handle.is_null()).then_some(handle)
}

/// A function of a library opened by `open`.
///
/// # Safety
/// `F` must be the function pointer type of the symbol.
unsafe fn symbol<F: Copy>(library: *mut c_void, name: &CStr) -> Option<F> {
    // SAFETY: the handle came from dlopen and the name is a valid C string.
    let address = unsafe { libc::dlsym(library, name.as_ptr()) };
    // SAFETY: the caller names the right type, and function pointers have the size of a pointer.
    (!address.is_null()).then(|| unsafe { std::mem::transmute_copy(&address) })
}

/// Connects the way GPUI's Wayland client does and disconnects again.
fn connect_wayland() -> Result<(), String> {
    // libwayland would take over an inherited socket and close it for GPUI.
    if std::env::var_os("WAYLAND_SOCKET").is_some() {
        return Ok(());
    }
    let library = open(c"libwayland-client.so.0").ok_or("libwayland-client.so.0")?;
    type Connect = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type Disconnect = unsafe extern "C" fn(*mut c_void);
    // SAFETY: the prototypes of wayland-client.h.
    let (Some(connect), Some(disconnect)) = (unsafe {
        (
            symbol::<Connect>(library, c"wl_display_connect"),
            symbol::<Disconnect>(library, c"wl_display_disconnect"),
        )
    }) else {
        return Err("libwayland-client.so.0 is incomplete".into());
    };
    // SAFETY: NULL selects WAYLAND_DISPLAY, as in GPUI.
    let display = unsafe { connect(std::ptr::null()) };
    if display.is_null() {
        return Err(format!(
            "the Wayland display {} cannot be reached",
            std::env::var("WAYLAND_DISPLAY").unwrap_or_default()
        ));
    }
    // SAFETY: a display that wl_display_connect returned.
    unsafe { disconnect(display) };
    Ok(())
}

/// Connects the way GPUI's X11 client does, authentication included.
fn connect_x11() -> Result<(), String> {
    let library = open(c"libxcb.so.1").ok_or("libxcb.so.1")?;
    type Connect = unsafe extern "C" fn(*const c_char, *mut c_int) -> *mut c_void;
    type HasError = unsafe extern "C" fn(*mut c_void) -> c_int;
    type Disconnect = unsafe extern "C" fn(*mut c_void);
    // SAFETY: the prototypes of xcb.h.
    let (Some(connect), Some(has_error), Some(disconnect)) = (unsafe {
        (
            symbol::<Connect>(library, c"xcb_connect"),
            symbol::<HasError>(library, c"xcb_connection_has_error"),
            symbol::<Disconnect>(library, c"xcb_disconnect"),
        )
    }) else {
        return Err("libxcb.so.1 is incomplete".into());
    };
    // SAFETY: NULL selects DISPLAY. xcb_connect never returns NULL; a failed
    // connection is an error object that must still be disconnected.
    let connection = unsafe { connect(std::ptr::null(), std::ptr::null_mut()) };
    let failed = connection.is_null() || unsafe { has_error(connection) } != 0;
    if !connection.is_null() {
        // SAFETY: a connection that xcb_connect returned.
        unsafe { disconnect(connection) };
    }
    if failed {
        return Err(format!(
            "the X11 display {} cannot be reached",
            std::env::var("DISPLAY").unwrap_or_default()
        ));
    }
    Ok(())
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
    fn zed_headless_wins_even_when_empty() {
        for value in ["", "1"] {
            let reason =
                with(&[("ZED_HEADLESS", value), ("WAYLAND_DISPLAY", "wayland-0")]).unwrap_err();
            assert!(reason.contains("ZED_HEADLESS"), "{reason}");
        }
    }

    #[test]
    fn libc_is_always_loadable() {
        assert!(open(c"libc.so.6").is_some());
        assert!(open(c"libdeskpane-does-not-exist.so.0").is_none());
    }
}
