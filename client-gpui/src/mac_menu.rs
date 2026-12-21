//! AppKit owns window commands. GPUI routes editing to the focused view.
use super::*;
use deskpane_gpui::ui::dock::{ShowMainWindow, native_window};
use deskpane_i18n as tr;
use gpui_kit::component::input;
use std::ffi::{CString, c_char};

actions!(deskpane, [About, Settings, Hide, HideOthers, ShowAll]);

unsafe extern "C" {
    fn dp_mac_window_menu(title: *const c_char, minimize: *const c_char, zoom: *const c_char);
    fn dp_mac_about(version: *const c_char, build: *const c_char, details: *const c_char);
}

#[derive(Default)]
struct MainWindow {
    view: Option<WeakEntity<MainWindowView>>,
    opening: bool,
    settings: bool,
}
impl Global for MainWindow {}

pub(super) fn register_main(view: &Entity<MainWindowView>, window: &Window, cx: &mut App) {
    // The explicit entry also works after close. Suppress AppKit's second row.
    native_window(window, false);
    let state = cx.global_mut::<MainWindow>();
    state.view = Some(view.downgrade());
    state.opening = false;
    if std::mem::take(&mut state.settings) {
        view.update(cx, MainWindowView::show_settings);
    }
}

fn show_main(
    controller: Entity<AppController>,
    local_host: Entity<LocalHostPanel>,
    settings: bool,
    cx: &mut App,
) {
    // The dispatching window can itself be the destination.
    cx.defer(move |cx| {
        if chrome::hidden() {
            return;
        }
        cx.activate(true);
        if let Some(handle) = controller.read(cx).main_window
            && handle
                .update(cx, |_, window, cx| {
                    if settings && let Some(view) = cx.global::<MainWindow>().view.clone() {
                        let _ = view.update(cx, MainWindowView::show_settings);
                    }
                    native_window(window, true);
                    window.activate_window();
                })
                .is_ok()
        {
            return;
        }
        // On macOS the application stays alive after its last window closes.
        let state = cx.global_mut::<MainWindow>();
        state.settings |= settings;
        if state.opening {
            return;
        }
        state.opening = true;
        let opening = gpui_kit::open_window(main_window_options(cx), cx, move |window, cx| {
            build_main_window(controller, local_host, window, cx)
        });
        cx.spawn(async move |cx| {
            if let Err(error) = opening.await {
                tracing::warn!(?error, "failed to reopen main window");
                cx.update(|cx| cx.set_global(MainWindow::default()));
            }
        })
        .detach();
    });
}

pub(super) fn install(
    controller: &Entity<AppController>,
    local_host: &Entity<LocalHostPanel>,
    cx: &mut App,
) {
    cx.set_global(MainWindow {
        opening: true,
        ..Default::default()
    });
    let (ctrl, host) = (controller.clone(), local_host.clone());
    cx.on_action(move |_: &ShowMainWindow, cx| show_main(ctrl.clone(), host.clone(), false, cx));
    let (ctrl, host) = (controller.clone(), local_host.clone());
    cx.on_action(move |_: &Settings, cx| show_main(ctrl.clone(), host.clone(), true, cx));
    cx.on_action(|_: &About, _| {
        // The panel puts the build in parentheses behind the version itself.
        let build = deskpane_host::FULL_VERSION
            .strip_prefix(deskpane_host::VERSION)
            .unwrap_or_default()
            .trim_matches([' ', '(', ')']);
        let details = deskpane_gpui::ui::theme::build_details(
            deskpane_host::released(),
            deskpane_host::committed(),
            deskpane_host::MODIFIED,
        );
        let [version, build, details] =
            [deskpane_host::VERSION, build, &details].map(|text| CString::new(text).unwrap());
        // The bridge copies all three before returning.
        unsafe { dp_mac_about(version.as_ptr(), build.as_ptr(), details.as_ptr()) }
    });
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.bind_keys([
        KeyBinding::new("cmd-,", Settings, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("cmd-alt-h", HideOthers, None),
    ]);

    cx.subscribe(controller, |_, _: &deskpane_gpui::ui::controller::LanguageChanged, cx| {
        set_menus(cx);
    }).detach();
    set_menus(cx);
}

fn set_menus(cx: &mut App) {
    cx.set_menus([
        Menu::new("DeskPane").items(vec![
            MenuItem::action(tr::menu_about(), About),
            MenuItem::separator(),
            MenuItem::action(tr::menu_settings(), Settings),
            MenuItem::separator(),
            MenuItem::action(tr::menu_hide(), Hide),
            MenuItem::action(tr::menu_hide_others(), HideOthers),
            MenuItem::action(tr::menu_show_all(), ShowAll),
            MenuItem::separator(),
            MenuItem::action(tr::quit_app(), QuitApp),
        ]),
        Menu::new(tr::menu_edit()).items(vec![
            MenuItem::os_action(tr::menu_undo(), input::Undo, OsAction::Undo),
            MenuItem::os_action(tr::menu_redo(), input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action(tr::menu_cut(), input::Cut, OsAction::Cut),
            MenuItem::os_action(tr::copy(), input::Copy, OsAction::Copy),
            MenuItem::os_action(tr::paste(), input::Paste, OsAction::Paste),
            MenuItem::os_action(tr::menu_select_all(), input::SelectAll, OsAction::SelectAll),
        ]),
        // GPUI registers NSApp.windowsMenu only for this literal name.
        Menu::new("Window").items(vec![MenuItem::action(
            tr::show_main_window(),
            ShowMainWindow,
        )]),
    ]);
    let [title, minimize, zoom] = [tr::menu_window(), tr::menu_minimize(), tr::menu_zoom()]
        .map(|label| CString::new(label).unwrap());
    // GPUI launches on the main thread. The bridge copies all three labels.
    unsafe { dp_mac_window_menu(title.as_ptr(), minimize.as_ptr(), zoom.as_ptr()) }
}
