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

/// Only the main window participates. An outgoing session or terminal has
/// its own lifetime and its own taskbar button.
#[cfg(windows)]
pub fn bind_main_window(
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
    panel: gpui_kit::Entity<crate::ui::local_host::LocalHostPanel>,
    controller: gpui_kit::Entity<crate::ui::controller::AppController>,
    tray: Option<std::rc::Rc<Tray>>,
) {
    use crate::{model::local_host::Incoming, ui::chrome};
    use deskpane_host::local::tray as native;
    use std::{cell::Cell, rc::Rc};

    let reachable = move |host: &crate::ui::local_host::LocalHostPanel| {
        if host.service_tray() {
            native::service_icon_shown()
        } else {
            tray.as_ref().is_some_and(|t| t.shown())
        }
    };
    let hidden = Rc::new(Cell::new(false));
    let on_visibility = (panel.clone(), reachable.clone(), hidden.clone());
    window
        .observe_window_visibility(move |visibility, window, cx| {
            let (panel, reachable, hidden) = &on_visibility;
            if visibility.is_visible() {
                hidden.set(false);
            } else {
                let host = panel.read(cx);
                if host.incoming() >= Incoming::Viewing
                    && reachable(host)
                    && chrome::hide_minimized(window)
                {
                    hidden.set(true);
                }
            }
        })
        .detach();

    // Wait through a short Explorer restart. If the restore path really
    // disappears, return only a minimized taskbar button, never focus.
    let main = window.window_handle();
    let mut misses = 0;
    let (check, pending) = (reachable.clone(), hidden.clone());
    cx.observe(&panel, move |host, cx| {
        if !pending.get() || check(host.read(cx)) {
            misses = 0;
        } else {
            misses += 1;
            if misses >= 3 {
                let _ = main.update(cx, |_, window, _| chrome::recover_minimized(window));
                pending.set(false);
            }
        }
    })
    .detach();

    window.on_window_should_close(cx, move |window, cx| {
        let host = panel.read(cx);
        let visiting = host.incoming() >= Incoming::Viewing;
        let can_restore = (!host.service_tray() || visiting) && reachable(host);
        let outgoing = controller
            .read(cx)
            .session_window
            .is_some_and(|session| cx.windows().contains(&session));
        if can_restore || outgoing {
            hidden.set(can_restore);
            chrome::hide(window);
            false
        } else if visiting && !host.service_tray() {
            // Closing the last window would stop the in-process Host.
            window.minimize_window();
            false
        } else {
            true
        }
    });
}
