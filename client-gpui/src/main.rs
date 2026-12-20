// A console would open next to the window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use deskpane_gpui::model::state::ControlState;
use deskpane_gpui::platform::local_host::LocalHostControl;
use deskpane_gpui::ui::chrome;
use deskpane_gpui::ui::controller::AppController;
use deskpane_gpui::ui::local_host::LocalHostPanel;
use deskpane_gpui::ui::main_window::MainWindowView;
use deskpane_gpui::ui::theme::apply_deskpane_theme;
use deskpane_gpui::update::install;
use gpui_kit::*;

#[cfg(target_os = "macos")]
mod mac_menu;

actions!(
    deskpane,
    [QuitApp, ToggleFullscreen, ToggleControls, ToggleAudioMute]
);

#[derive(Debug, Default)]
struct CliOptions {
    source_override: Option<String>,
    open_session: bool,
    connect_session: bool,
    open_hud: bool,
    auto_exit_secs: Option<u64>,
}

impl CliOptions {
    fn parse() -> Self {
        let mut opts = Self::default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--source" => {
                    opts.source_override = args.next();
                }
                "--open-session" => {
                    opts.open_session = true;
                }
                "--connect" => {
                    opts.connect_session = true;
                }
                "--open-hud" => {
                    opts.open_hud = true;
                }
                "--auto-exit-secs" => {
                    if let Some(val) = args.next() {
                        opts.auto_exit_secs = val.parse::<u64>().ok();
                    }
                }
                _ => {}
            }
        }
        opts
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    deskpane_host::cli::run_linux_host_if_requested();
    // One program for every role. On Windows the service, its agent and tray
    // and the installer run from here too.
    if matches!(deskpane_host::role::Role::of_process(), deskpane_host::role::Role::App) {
        let prefs = deskpane_gpui::model::store::ClientPrefsStore::open_default().load();
        deskpane_i18n::initialize(&prefs.language);
    }
    deskpane_host::role::run_unless_app();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = CliOptions::parse();
    #[cfg(windows)]
    if std::env::args_os().nth(1).is_some_and(|arg| arg == install::UPDATE_SERVICE) {
        install::update_service();
    }
    let arrival = install::Arrival::of_process();
    let updated = arrival.is_some();

    #[cfg(target_os = "linux")]
    let connected = deskpane_gpui::platform::display::begin();

    #[cfg(windows)]
    let (tray, tray_events) = {
        use deskpane_gpui::platform::tray::{self, Instance};
        // After an update the previous version waits for this one and then quits.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        arrival.map(install::Arrival::ready);
        let started = loop {
            match tray::start() {
                Ok((Instance::Running, _)) if updated && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                other => break other,
            }
        };
        match started {
            Ok((Instance::First(tray), events)) => (Some(std::rc::Rc::new(tray)), Some(events)),
            // The running one comes to the front instead.
            Ok((Instance::Running, _)) => return,
            Err(e) => {
                tracing::warn!("no tray: {e}");
                (None, None)
            }
        }
    };

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            // GPUI calls us immediately after connect_initially. Profile
            // migration and application setup may take arbitrarily long.
            #[cfg(target_os = "linux")]
            connected();
            gpui_kit::init(cx);
            deskpane_gpui::ui::controller::sync_component_locale();
            #[cfg(target_os = "linux")]
            deskpane_gpui::bridge::display::watch_windows(cx);
            apply_deskpane_theme(cx);
            deskpane_gpui::ui::terminal::bind_terminal_keys(cx);

            cx.bind_keys(
                [
                    chrome::QUIT.binding.map(|key| KeyBinding::new(key, QuitApp, None)),
                    chrome::FULLSCREEN
                        .binding
                        .map(|key| KeyBinding::new(key, ToggleFullscreen, None)),
                    chrome::CONTROLS
                        .binding
                        .map(|key| KeyBinding::new(key, ToggleControls, None)),
                    chrome::MUTE
                        .binding
                        .map(|key| KeyBinding::new(key, ToggleAudioMute, None)),
                ]
                .into_iter()
                .flatten(),
            );

            let controller = cx.new(|cx| {
                AppController::new(cli.source_override.clone(), cli.auto_exit_secs, cx)
            });

            if updated {
                controller.update(cx, |ctrl, cx| ctrl.updated(cx));
            }

            #[cfg(target_os = "macos")]
            deskpane_gpui::ui::dock::install(&controller, cx);
            let local_control = std::sync::Arc::new(LocalHostControl::default());
            let local_host = cx.new(|cx| LocalHostPanel::new(local_control.clone(), cx));

            #[cfg(windows)]
            if let Some(tray) = tray.clone() {
                let panel = local_host.clone();
                cx.subscribe(&controller, move |_, _: &deskpane_gpui::ui::controller::LanguageChanged, cx| {
                    panel.update(cx, |_, cx| cx.notify());
                }).detach();
                cx.observe(&local_host, move |panel, cx| tray.set(panel.read(cx).tray()))
                    .detach();
            }
            #[cfg(windows)]
            if let Some(events) = tray_events {
                use deskpane_gpui::platform::tray::TrayEvent;
                let (controller, control) = (controller.clone(), local_control.clone());
                cx.spawn(async move |cx| {
                    while let Ok(event) = events.recv().await {
                        match event {
                            TrayEvent::Open => {
                                controller.update(cx, |c, cx| c.focus_main_window(cx));
                            }
                            TrayEvent::Disconnect(target) => {
                                let control = control.clone();
                                cx.background_spawn(async move {
                                    if let Err(e) = control.disconnect(target) {
                                        tracing::warn!("disconnect failed: {e}");
                                    }
                                })
                                .detach();
                            }
                            TrayEvent::Quit => cx.update(|cx| cx.dispatch_action(&QuitApp)),
                        }
                    }
                })
                .detach();
            }

            let ctrl_quit = controller.clone();
            cx.on_action(move |_: &QuitApp, cx| {
                ctrl_quit.update(cx, |c, _| c.shutdown());
                cx.quit();
            });

            #[cfg(target_os = "linux")]
            let panel_control = local_control.clone();
            let ctrl_app_quit = controller.clone();
            cx.on_app_quit(move |cx| {
                ctrl_app_quit.update(cx, |c, _| c.shutdown());
                // A Host inside this process ends with it, visitors included.
                local_control.close_panel();
                async {}
            })
            .detach();

            cx.on_action(|_: &ToggleFullscreen, cx| {
                AppController::toggle_active_fullscreen(cx);
            });

            let ctrl_toggle = controller.clone();
            cx.on_action(move |_: &ToggleControls, cx| {
                ctrl_toggle.update(cx, |c, cx| {
                    c.toggle_control_center();
                    cx.notify();
                });
            });

            let ctrl_mute = controller.clone();
            cx.on_action(move |_: &ToggleAudioMute, cx| {
                ctrl_mute.update(cx, |c, cx| {
                    c.toggle_audio_mute();
                    cx.notify();
                });
            });

            #[cfg(target_os = "macos")]
            mac_menu::install(&controller, &local_host, cx);
            let main_options = main_window_options(cx);
            let ctrl_main = controller.clone();
            let opening = gpui_kit::open_window(main_options, cx, move |window, cx| {
                #[cfg(target_os = "linux")]
                let main_handle = window.window_handle();
                #[cfg(target_os = "linux")]
                cx.on_window_closed(move |_, id| {
                    if id == main_handle.window_id() {
                        panel_control.close_panel();
                    }
                }).detach();
                #[cfg(windows)]
                deskpane_gpui::platform::tray::bind_main_window(
                    window,
                    cx,
                    local_host.clone(),
                    ctrl_main.clone(),
                    tray,
                );
                // The previous version quits once this one shows its window.
                #[cfg(not(windows))]
                if let Some(arrival) = arrival {
                    window.on_next_frame(move |_, _| arrival.ready());
                }
                build_main_window(ctrl_main, local_host, window, cx)
            });
            #[cfg(not(target_os = "linux"))]
            opening.detach_and_log_err(cx);
            #[cfg(target_os = "linux")]
            cx.spawn(async move |_| {
                if let Err(error) = opening.await {
                    deskpane_gpui::platform::display::refuse(&format!("{error:#}"));
                }
            })
            .detach();

            if cli.open_session || cli.connect_session {
                let open_hud = cli.open_hud;
                let initial_mode = if cli.connect_session {
                    ControlState::Controlling
                } else {
                    ControlState::ViewOnly
                };
                controller.update(cx, |ctrl, cx| {
                    ctrl.hud_visible = open_hud;
                    ctrl.open_or_focus_session_window(initial_mode, cx);
                });
            }

            if !chrome::hidden() {
                cx.activate(true);
            }
        });
}

fn main_window_options(cx: &App) -> WindowOptions {
    let main_bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(main_bounds)),
        window_min_size: Some(size(px(960.0), px(640.0))),
        titlebar: Some(chrome::title_bar("DeskPane", point(px(20.0), px(20.0)))),
        show: !chrome::hidden(),
        focus: !chrome::hidden(),
        ..Default::default()
    }
}

fn build_main_window(
    controller: Entity<AppController>,
    local_host: Entity<LocalHostPanel>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<MainWindowView> {
    controller.update(cx, |c, _| c.main_window = Some(window.window_handle()));
    let view = cx.new(|cx| MainWindowView::new(controller, local_host, window, cx));
    #[cfg(target_os = "macos")]
    mac_menu::register_main(&view, window, cx);
    view
}
