//! Whether this Linux process can show a window.
//!
//! The executable links no window system library, so it also starts on a
//! server or over SSH. GPUI would then fall back to an invisible headless
//! platform and the application would wait for nothing. This check names what
//! is missing first.

use std::ffi::CStr;

/// The reason no window can be shown, or `None` if one can.
pub fn missing() -> Option<String> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    // GPUI prefers Wayland and uses X11 otherwise.
    let libraries: &[&CStr] = if set("WAYLAND_DISPLAY") {
        &[c"libwayland-client.so.0", c"libxkbcommon.so.0"]
    } else if set("DISPLAY") {
        &[
            c"libxcb.so.1",
            c"libxkbcommon.so.0",
            c"libxkbcommon-x11.so.0",
        ]
    } else {
        return Some("neither WAYLAND_DISPLAY nor DISPLAY is set".into());
    };
    let missing: Vec<_> = libraries
        .iter()
        .filter(|name| !loadable(name))
        .map(|name| name.to_string_lossy())
        .collect();
    (!missing.is_empty()).then(|| format!("{} could not be loaded", missing.join(", ")))
}

fn loadable(name: &CStr) -> bool {
    // SAFETY: a valid C string. The handle is kept: GPUI opens it again.
    !unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) }.is_null()
}

#[cfg(test)]
mod tests {
    #[test]
    fn libc_is_always_loadable() {
        assert!(super::loadable(c"libc.so.6"));
        assert!(!super::loadable(c"libdeskpane-does-not-exist.so.0"));
    }
}
