//! macOS Dock switcher. Menu actions carry an identity, never credentials or
//! connection commands. Resolve the live destination again at click time.
use super::{controller::AppController, terminal::TerminalWorkspaceView};
use gpui_kit::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{collections::HashMap, time::Instant};

actions!(deskpane, [ShowMainWindow]);

#[derive(Action, Clone, Debug, PartialEq)]
#[action(no_json)]
struct ShowMachine(String);

#[derive(Clone)]
struct Destination {
    window: AnyWindowHandle,
    terminal: Option<(WeakEntity<TerminalWorkspaceView>, u64)>,
}

#[derive(Clone)]
struct Entry<T> {
    id: String,
    name: String,
    used: Instant,
    target: T,
}

fn by_machine<T>(entries: impl Iterator<Item = Entry<T>>) -> Vec<Entry<T>> {
    let mut machines: Vec<_> = entries.collect();
    machines.sort_by(|a, b| a.id.cmp(&b.id).then(b.used.cmp(&a.used)));
    machines.dedup_by(|a, b| a.id == b.id);
    machines.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    machines
}

#[derive(Default)]
struct Dock {
    terminals: HashMap<WindowId, (AnyWindowHandle, WeakEntity<TerminalWorkspaceView>)>,
    last_menu: Vec<(String, String, bool)>,
}
impl Global for Dock {}

fn entries(ctrl: &AppController, cx: &App) -> Vec<Entry<Destination>> {
    let desktop = ctrl.session_window.and_then(|window| {
        let host = ctrl.session_host()?;
        (ctrl.is_session_open() && ctrl.is_host_connected_for(&host.host_id)).then(|| Entry {
            id: host.host_id.clone(),
            name: host.host_name.clone(),
            used: ctrl.desktop_used,
            target: Destination {
                window,
                terminal: None,
            },
        })
    });
    let terminals = cx
        .global::<Dock>()
        .terminals
        .values()
        .filter_map(|(window, view)| {
            let entity = view.upgrade()?;
            let (host, tab, used) = entity.read(cx).recent_online()?;
            Some(Entry {
                id: host.host_id.clone(),
                name: host.host_name.clone(),
                used,
                target: Destination {
                    window: *window,
                    terminal: Some((view.clone(), tab)),
                },
            })
        });
    by_machine(desktop.into_iter().chain(terminals))
}

fn label<T>(machine: &Entry<T>, machines: &[Entry<T>]) -> String {
    let prefix = machines
        .iter()
        .filter(|other| other.id != machine.id && other.name == machine.name)
        .map(|other| {
            machine
                .id
                .chars()
                .zip(other.id.chars())
                .take_while(|(a, b)| a == b)
                .count()
                + 1
        })
        .max();
    match prefix {
        Some(n) => format!(
            "{} · {}",
            machine.name,
            machine.id.chars().take(n.max(8)).collect::<String>()
        ),
        None => machine.name.clone(),
    }
}

fn refresh(ctrl: &Entity<AppController>, cx: &mut App) {
    let machines = entries(ctrl.read(cx), cx);
    let current = machines.iter().max_by_key(|m| m.used).map(|m| &m.id);
    let menu = machines
        .iter()
        .map(|m| {
            let name = label(m, &machines);
            (m.id.clone(), name, current == Some(&m.id))
        })
        .collect::<Vec<_>>();
    if menu == cx.global::<Dock>().last_menu {
        return;
    }
    cx.set_dock_menu(menu_items(&menu));
    cx.global_mut::<Dock>().last_menu = menu;
}

fn menu_items(machines: &[(String, String, bool)]) -> Vec<MenuItem> {
    let mut items = vec![MenuItem::action(
        deskpane_i18n::show_main_window(),
        ShowMainWindow,
    )];
    if !machines.is_empty() {
        items.push(MenuItem::separator());
        items.extend(machines.iter().map(|(id, name, checked)| {
            MenuItem::action(name.clone(), ShowMachine(id.clone())).checked(*checked)
        }));
    }
    items
}

pub fn install(controller: &Entity<AppController>, cx: &mut App) {
    cx.set_global(Dock::default());
    cx.set_dock_menu(menu_items(&[]));
    cx.subscribe(controller, |_, _: &super::controller::LanguageChanged, cx| {
        cx.set_dock_menu(menu_items(&cx.global::<Dock>().last_menu));
    }).detach();
    let ctrl = controller.clone();
    cx.on_action(move |action: &ShowMachine, cx| {
        let Some(machine) = entries(ctrl.read(cx), cx)
            .into_iter()
            .find(|m| m.id == action.0)
        else {
            return;
        };
        let target = machine.target;
        // The current window may be dispatching this action. Wait for GPUI
        // to return it to the window map before requesting focus.
        let ctrl = ctrl.clone();
        cx.defer(move |cx| {
            let _ = target.window.update(cx, |_, window, cx| {
                if let Some((view, tab)) = target.terminal {
                    if !view
                        .update(cx, |v, cx| v.select_online(tab, cx))
                        .unwrap_or(false)
                    {
                        return;
                    }
                } else if !ctrl.read(cx).is_host_connected_for(&machine.id)
                    || ctrl.read(cx).session_window != Some(target.window)
                {
                    return;
                }
                cx.activate(true);
                native_window(window, true);
                window.activate_window();
            });
        });
    });
    let ctrl = controller.clone();
    cx.on_window_closed(move |cx, id| {
        cx.global_mut::<Dock>().terminals.remove(&id);
        // A window can close inside a controller or terminal update.
        // Wait for GPUI to return all borrowed entities before reading them.
        let ctrl = ctrl.clone();
        cx.defer(move |cx| refresh(&ctrl, cx));
    })
    .detach();
    let mut previous = None;
    cx.observe(controller, move |ctrl, cx| {
        let c = ctrl.read(cx);
        let state = (
            c.session_window,
            c.host_link().is_connected(),
            c.desktop_used,
        );
        if previous != Some(state) {
            previous = Some(state);
            refresh(&ctrl, cx);
        }
    })
    .detach();
}

pub(super) fn register_terminal(
    controller: &Entity<AppController>,
    view: &Entity<TerminalWorkspaceView>,
    window: &Window,
    cx: &mut App,
) {
    native_window(window, false);
    let handle = window.window_handle();
    cx.global_mut::<Dock>()
        .terminals
        .insert(handle.window_id(), (handle, view.downgrade()));
    let ctrl = controller.clone();
    let initial = controller.clone();
    cx.defer(move |cx| refresh(&initial, cx));
    // A tab may already be online when the window is registered. Its
    // first notification can be the loss of that last connection.
    let activity =
        |v: &TerminalWorkspaceView| v.recent_online().map(|(_, tab, stamp)| (tab, stamp));
    let mut last = activity(view.read(cx));
    cx.observe(view, move |v, cx| {
        let next = activity(v.read(cx));
        if next != last {
            last = next;
            refresh(&ctrl, cx);
        }
    })
    .detach();
}

pub fn native_window(window: &Window, restore: bool) {
    unsafe extern "C" {
        fn dp_mac_session_window(view: *mut std::ffi::c_void, restore: u8);
    }
    if let Ok(handle) = HasWindowHandle::window_handle(window)
        && let RawWindowHandle::AppKit(appkit) = handle.as_raw()
    {
        // GPUI owns the NSView for the duration of this main-thread call.
        unsafe { dp_mac_session_window(appkit.ns_view.as_ptr(), restore.into()) }
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, Instant, by_machine};
    #[test]
    fn main_window_survives_connect_and_disconnect() {
        use super::{MenuItem, ShowMachine, ShowMainWindow, menu_items};
        let connected = [("id".into(), "Example".into(), true)];
        for machines in [&[][..], &connected[..], &[][..]] {
            let items = menu_items(machines);
            assert!(matches!(&items[0], MenuItem::Action { action, .. }
                if action.as_any().is::<ShowMainWindow>()));
            if machines.is_empty() {
                assert_eq!(items.len(), 1);
            } else {
                assert!(matches!(&items[1..], [MenuItem::Separator,
                    MenuItem::Action { action, checked: true, .. }]
                    if action.as_any().downcast_ref::<ShowMachine>().unwrap().0 == "id"));
            }
        }
    }

    #[test]
    fn same_names_remain_distinguishable_even_when_identifiers_share_a_prefix() {
        let entries = ["machine-12345", "machine-12346"].map(|id| Entry {
            id: id.into(),
            name: "PC".into(),
            used: Instant::now(),
            target: (),
        });
        assert_ne!(
            super::label(&entries[0], &entries),
            super::label(&entries[1], &entries)
        );
        assert_eq!(super::label(&entries[0], &entries[..1]), "PC");
    }

    #[test]
    fn most_recent_live_session_wins_across_windows_and_tabs() {
        let t = Instant::now();
        let e = |id: &str, target, offset| Entry {
            id: id.into(),
            name: "PC".into(),
            target,
            used: t + std::time::Duration::from_secs(offset),
        };
        let a = e("a", "desktop", 1);
        let b = e("b", "terminal", 2);
        let tab = e("a", "tab 2", 3);
        let collect = |entries: Vec<Entry<&'static str>>| {
            by_machine(entries.into_iter())
                .into_iter()
                .map(|e| e.target)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            collect(vec![a.clone(), tab.clone(), b.clone()]),
            ["tab 2", "terminal"]
        );
        assert_eq!(collect(vec![a.clone(), b.clone()]), ["desktop", "terminal"]);
        assert_eq!(collect(vec![b.clone()]), ["terminal"]);
        assert_eq!(
            collect(vec![tab, b, e("a", "desktop", 4)]),
            ["desktop", "terminal"]
        );
        assert!(collect(vec![]).is_empty());
    }
}
