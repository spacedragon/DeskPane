//! One running application per profile and its icon in the notification area.
//! Only Windows has either here. macOS activates a running bundle by itself.

#[cfg(windows)]
pub use deskpane_host::local::tray::{IconLook, Instance, Tray, TrayEvent, TrayState};

#[cfg(windows)]
pub fn start() -> std::io::Result<(Instance, async_channel::Receiver<TrayEvent>)> {
    let (tx, rx) = async_channel::unbounded();
    let instance = Tray::start(&profile_name(), move |event| {
        let _ = tx.try_send(event);
    })?;
    Ok((instance, rx))
}

/// An isolated profile runs next to the user's own application.
#[cfg(windows)]
fn profile_name() -> String {
    use sha2::{Digest, Sha256};
    let Some(dir) = std::env::var_os(super::PROFILE_VAR) else {
        return "v1".into();
    };
    let hash = Sha256::digest(dir.as_encoded_bytes());
    hash[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}
