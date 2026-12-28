//! One running application per profile and its icon in the notification area.
//! Windows has both single-instance and a Win32 tray icon; Linux has a
//! StatusNotifierItem D-Bus tray icon. macOS activates a running bundle by itself.

#[cfg(target_os = "linux")]
#[path = "tray_linux.rs"]
mod linux;

#[cfg(windows)]
pub use deskpane_host::local::tray::{IconLook, Instance, Tray, TrayEvent, TrayState};
#[cfg(target_os = "linux")]
pub use linux::{IconLook, Instance, MenuLabels, Tray, TrayEvent, TrayState};

#[cfg(windows)]
pub fn start() -> std::io::Result<(Instance, async_channel::Receiver<TrayEvent>)> {
    let (tx, rx) = async_channel::unbounded();
    let instance = Tray::start(&profile_name(), move |event| {
        let _ = tx.try_send(event);
    })?;
    Ok((instance, rx))
}

#[cfg(target_os = "linux")]
pub fn start(updated: bool) -> (Instance, async_channel::Receiver<TrayEvent>) {
    let (tx, rx) = async_channel::unbounded();
    let (item_id, instance_name) = match std::env::var_os(super::PROFILE_VAR) {
        Some(_) => {
            let hash = profile_name();
            (
                format!("deskpane-{hash}"),
                format!("io.deskpane.Instance.p_{hash}"),
            )
        }
        None => ("deskpane".into(), "io.deskpane.Instance".into()),
    };
    let activation_token = std::env::var("XDG_ACTIVATION_TOKEN").ok();
    let instance = Tray::start(
        None,
        Some(instance_name),
        activation_token,
        updated,
        item_id,
        TrayState::default(),
        move |event| {
            let _ = tx.try_send(event);
        },
    );
    (instance, rx)
}

/// An isolated profile runs next to the user's own application.
#[cfg(any(windows, target_os = "linux"))]
fn profile_name() -> String {
    use sha2::{Digest, Sha256};
    let Some(dir) = std::env::var_os(super::PROFILE_VAR) else {
        return "v1".into();
    };
    let hash = Sha256::digest(dir.as_encoded_bytes());
    hash[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Tracks whether the Linux main window is currently hidden to the tray and
/// coordinates reopening it if the user clicks the tray or the tray disappears.
#[cfg(target_os = "linux")]
#[derive(Clone, Default)]
pub struct MainWindowTrayState {
    inner: std::rc::Rc<std::cell::RefCell<LinuxWindowState>>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct LinuxWindowState {
    hidden_to_tray: bool,
    reopening: bool,
    manage: bool,
    loss_generation: u64,
}

#[cfg(target_os = "linux")]
impl MainWindowTrayState {
    pub fn is_hidden(&self) -> bool {
        self.inner.borrow().hidden_to_tray
    }

    pub fn set_hidden(&self, hidden: bool) {
        self.inner.borrow_mut().hidden_to_tray = hidden;
    }

    pub fn request_access(&self) { self.inner.borrow_mut().manage = true; }
    pub fn take_access(&self) -> bool { std::mem::take(&mut self.inner.borrow_mut().manage) }

    pub fn begin_reopen(&self) -> bool {
        let mut state = self.inner.borrow_mut();
        if state.reopening {
            return false;
        }
        state.reopening = true;
        true
    }

    pub fn finish_reopen(&self) {
        let mut state = self.inner.borrow_mut();
        state.reopening = false;
        state.hidden_to_tray = false;
    }

    pub fn cancel_reopen(&self) {
        self.inner.borrow_mut().reopening = false;
    }

    pub fn bump_loss_generation(&self) -> u64 {
        let mut state = self.inner.borrow_mut();
        state.loss_generation = state.loss_generation.wrapping_add(1);
        state.loss_generation
    }

    pub fn loss_generation(&self) -> u64 {
        self.inner.borrow().loss_generation
    }
}

/// Only the main window participates. An outgoing session or terminal has
/// its own lifetime and its own taskbar button.
#[cfg(target_os = "linux")]
pub fn bind_main_window(
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
    panel: gpui_kit::Entity<crate::ui::local_host::LocalHostPanel>,
    controller: gpui_kit::Entity<crate::ui::controller::AppController>,
    tray: Option<std::rc::Rc<Tray>>,
    window_state: MainWindowTrayState,
) {
    use crate::model::local_host::Incoming;

    window.on_window_should_close(cx, move |window, cx| {
        let host = panel.read(cx);
        let visiting = host.incoming() >= Incoming::Viewing;
        let can_restore = tray.as_ref().is_some_and(|t| t.shown());
        if can_restore {
            cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
            panel.update(cx, |p, _| p.tray_only(true));
            window_state.set_hidden(true);
            true
        } else if visiting {
            // Closing the last window would stop the in-process Host.
            controller.update(cx, |ctrl, cx| ctrl.main_window_hidden(cx));
            window.minimize_window();
            false
        } else {
            cx.set_quit_mode(gpui_kit::QuitMode::LastWindowClosed);
            window_state.set_hidden(false);
            true
        }
    });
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
                panel.update(cx, |p, _| p.tray_only(false));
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
        let service = host.service_tray();
        let can_restore = (!service || visiting) && reachable(host);
        let outgoing = controller
            .read(cx)
            .session_window
            .is_some_and(|session| cx.windows().contains(&session));
        let minimize = visiting && !service;
        if can_restore || outgoing || minimize {
            // For the user the window is closed, so its dialog is over too.
            controller.update(cx, |ctrl, cx| ctrl.main_window_hidden(cx));
        }
        if can_restore || outgoing {
            panel.update(cx, |p, _| p.tray_only(true));
            hidden.set(can_restore);
            chrome::hide(window);
            false
        } else if minimize {
            // Closing the last window would stop the in-process Host.
            window.minimize_window();
            false
        } else {
            true
        }
    });
}
