// A console would open next to the window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use deskpane_gpui::model::state::ControlState;
use deskpane_gpui::platform::local_host::LocalHostControl;
use deskpane_gpui::ui::chrome;
use deskpane_gpui::ui::controller::{AppController, QuitApp};
use deskpane_gpui::ui::local_host::LocalHostPanel;
use deskpane_gpui::ui::main_window::MainWindowView;
use deskpane_gpui::ui::theme::apply_deskpane_theme;
use deskpane_gpui::update::install;
use gpui_kit::*;

#[cfg(target_os = "macos")]
mod mac_menu;

actions!(
    deskpane,
    [ToggleFullscreen, ToggleControls, ToggleAudioMute]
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

struct McpStdioArgs {
    agent_id: String,
    socket: Option<std::path::PathBuf>,
}

fn parse_mcp_stdio_args() -> Option<McpStdioArgs> {
    let mut args = std::env::args().skip(1);
    let mut mcp_stdio = false;
    let mut agent_id = std::env::var("DESKPANE_MCP_AGENT").unwrap_or_default();
    let mut socket = std::env::var_os("DESKPANE_MCP_SOCKET")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mcp-stdio" => mcp_stdio = true,
            "--agent" => {
                if let Some(val) = args.next() {
                    agent_id = val;
                }
            }
            "--socket" => {
                if let Some(val) = args.next() {
                    socket = Some(std::path::PathBuf::from(val));
                }
            }
            _ => {}
        }
    }
    mcp_stdio.then_some(McpStdioArgs { agent_id, socket })
}

fn main() {
    if let Some(mcp_args) = parse_mcp_stdio_args() {
        let socket = mcp_args
            .socket
            .unwrap_or_else(deskpane_gpui::mcp::ipc::default_socket_path);
        if let Err(err) = deskpane_gpui::mcp::ipc::run_stdio_bridge(&mcp_args.agent_id, &socket) {
            eprintln!("{err}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args_os().nth(1).is_some_and(|arg| arg == install::watchdog::WATCH) {
        std::process::exit(i32::from(install::watchdog::run().is_err()));
    }
    #[cfg(target_os = "linux")]
    deskpane_host::cli::run_linux_host_if_requested();
    // The GUI Host and the installed agent share the package updater.
    // The standalone CLI has no application restart contract.
    #[cfg(any(windows, target_os = "linux"))]
    deskpane_gpui::update::remote::register();
    // One program for every role. On Windows the service, its agent and tray
    // and the installer run from here too.
    if matches!(deskpane_host::role::Role::of_process(), deskpane_host::role::Role::App) {
        let language = deskpane_gpui::model::store::ClientPrefsStore::open_default().read_language();
        deskpane_i18n::initialize(&language);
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
    // Only a local update may report immediate success or offer a service
    // upgrade with a UAC prompt. The watchdog starts after the old app exits.
    let updated = arrival.as_ref().is_some_and(|a| !a.requires_host());

    #[cfg(target_os = "linux")]
    let connected = deskpane_gpui::platform::display::begin();

    #[cfg(target_os = "linux")]
    let (tray, tray_events) = if !chrome::hidden() {
        use deskpane_gpui::platform::tray::{self, Instance};
        // On an updated launch the new process queues for the instance name
        // and continues immediately so it can show its window and signal ready
        // before the old process exits.
        match tray::start(updated) {
            (Instance::First(tray), events) => (Some(std::rc::Rc::new(tray)), Some(events)),
            // The running instance was asked to show its window instead.
            (Instance::Running, _) => return,
        }
    } else {
        (None, None)
    };

    #[cfg(windows)]
    let arrival = arrival.and_then(|arrival| {
        // Local updates still have to release the old instance first.
        if arrival.requires_host() {
            Some(arrival)
        } else {
            arrival.ready();
            None
        }
    });

    #[cfg(windows)]
    let (tray, tray_events) = {
        use deskpane_gpui::platform::tray::{self, Instance};
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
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
            install::watchdog::attach(&local_control);
            let local_host = cx.new(|cx| LocalHostPanel::new(local_control.clone(), cx));

            #[cfg(target_os = "linux")]
            let linux_window_state = deskpane_gpui::platform::tray::MainWindowTrayState::default();

            #[cfg(any(windows, target_os = "linux"))]
            if let Some(tray) = tray.clone() {
                let panel = local_host.clone();
                cx.subscribe(&controller, move |_, _: &deskpane_gpui::ui::controller::LanguageChanged, cx| {
                    panel.update(cx, |_, cx| cx.notify());
                }).detach();
                #[cfg(target_os = "linux")]
                tray.set(local_host.read(cx).tray());
                cx.observe(&local_host, move |panel, cx| tray.set(panel.read(cx).tray()))
                    .detach();
            }
            #[cfg(windows)]
            if let Some(events) = tray_events {
                use deskpane_gpui::platform::tray::TrayEvent;
                let (controller, control, panel) = (controller.clone(), local_control.clone(), local_host.clone());
                cx.spawn(async move |cx| {
                    while let Ok(event) = events.recv().await {
                        match event {
                            TrayEvent::Access => {
                                controller.update(cx, |c, cx| c.focus_main_window(cx));
                                panel.update(cx, |panel, cx| panel.manage(cx));
                            }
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
            #[cfg(target_os = "linux")]
            if let Some(events) = tray_events {
                use deskpane_gpui::platform::tray::TrayEvent;
                let (
                    controller,
                    local_host,
                    control,
                    tray_ref,
                    window_state,
                ) = (
                    controller.clone(),
                    local_host.clone(),
                    local_control.clone(),
                    tray.clone(),
                    linux_window_state.clone(),
                );
                cx.spawn(async move |cx| {
                    while let Ok(event) = events.recv().await {
                        let manage = matches!(event, TrayEvent::Access(_));
                        match event {
                            TrayEvent::Open(token) | TrayEvent::Access(token) => {
                                let (ctrl, host, control, tray_ref, window_state) = (
                                    controller.clone(),
                                    local_host.clone(),
                                    control.clone(),
                                    tray_ref.clone(),
                                    window_state.clone(),
                                );
                                cx.update(|cx| {
                                    if manage { window_state.request_access(); }
                                    show_or_reopen_linux_main_window(
                                        ctrl,
                                        host,
                                        control,
                                        tray_ref,
                                        window_state,
                                        true,
                                        token,
                                        cx,
                                    );
                                });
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
                            TrayEvent::Quit => {
                                let window_state = window_state.clone();
                                cx.update(|cx| {
                                    window_state.set_hidden(false);
                                    cx.set_quit_mode(QuitMode::LastWindowClosed);
                                    cx.dispatch_action(&QuitApp);
                                });
                            }
                            TrayEvent::Availability(true) => {
                                window_state.bump_loss_generation();
                            }
                            TrayEvent::Availability(false) => {
                                // Wait through a brief plasmashell/tray restart before
                                // restoring a hidden window so it never stays stranded.
                                let generation = window_state.bump_loss_generation();
                                let (ctrl, host, control, tray_ref, window_state) = (
                                    controller.clone(),
                                    local_host.clone(),
                                    control.clone(),
                                    tray_ref.clone(),
                                    window_state.clone(),
                                );
                                cx.spawn(async move |cx| {
                                    cx.background_executor()
                                        .timer(std::time::Duration::from_secs(3))
                                        .await;
                                    cx.update(|cx| {
                                        if window_state.loss_generation() != generation
                                            || tray_ref.as_ref().is_some_and(|t| t.shown())
                                        {
                                            return;
                                        }
                                        cx.set_quit_mode(QuitMode::LastWindowClosed);
                                        if window_state.is_hidden() && !chrome::hidden() {
                                            show_or_reopen_linux_main_window(
                                                ctrl,
                                                host,
                                                control,
                                                tray_ref,
                                                window_state,
                                                false,
                                                None,
                                                cx,
                                            );
                                        }
                                    });
                                })
                                .detach();
                            }
                        }
                    }
                })
                .detach();
            }

            let ctrl_quit = controller.clone();
            let quit = move |cx: &mut App| ctrl_quit.update(cx, AppController::quit);
            // Windows keeps its tray window alive. Linux removes it and
            // switches to explicit quit. macOS stays open by default.
            #[cfg(any(windows, target_os = "linux"))]
            {
                #[cfg(target_os = "linux")]
                let quit_on_close = {
                    let state = linux_window_state.clone();
                    move || !state.is_hidden()
                };
                #[cfg(windows)]
                let quit_on_close = || true;
                let ctrl_closed = controller.clone();
                AppController::watch_last_window(
                    cx, controller.read(cx).host_client.clone(),
                    controller.read(cx).everything_is_saved(), quit_on_close,
                    move |cx| ctrl_closed.update(cx, AppController::last_window_closed),
                );
            }
            cx.on_action(move |_: &QuitApp, cx| quit(cx));

            #[cfg(target_os = "linux")]
            let panel_control = local_control.clone();
            #[cfg(target_os = "linux")]
            let quit_tray = tray.clone();
            let ctrl_app_quit = controller.clone();
            cx.on_app_quit(move |cx| {
                let finished = ctrl_app_quit.update(cx, |c, _| c.finish());
                // A Host inside this process ends with it, visitors included.
                local_control.close_panel();
                #[cfg(target_os = "linux")]
                if let Some(tray) = &quit_tray {
                    tray.close();
                }
                finished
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
                bind_linux_main_window(
                    window,
                    cx,
                    local_host.clone(),
                    ctrl_main.clone(),
                    panel_control,
                    tray,
                    linux_window_state,
                );
                #[cfg(windows)]
                deskpane_gpui::platform::tray::bind_main_window(
                    window,
                    cx,
                    local_host.clone(),
                    ctrl_main.clone(),
                    tray,
                );
                // Remote updates also require a healthy foreground Host.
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
    main_window_options_with_focus(cx, true)
}

fn main_window_options_with_focus(cx: &App, focus: bool) -> WindowOptions {
    let main_bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(main_bounds)),
        window_min_size: Some(size(px(960.0), px(640.0))),
        titlebar: Some(chrome::title_bar("DeskPane", point(px(20.0), px(20.0)))),
        #[cfg(target_os = "linux")]
        app_id: Some("deskpane".into()),
        show: !chrome::hidden(),
        focus: !chrome::hidden() && focus,
        ..Default::default()
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn bind_linux_main_window(
    window: &mut Window,
    cx: &mut App,
    local_host: Entity<LocalHostPanel>,
    controller: Entity<AppController>,
    panel_control: std::sync::Arc<LocalHostControl>,
    tray: Option<std::rc::Rc<deskpane_gpui::platform::tray::Tray>>,
    window_state: deskpane_gpui::platform::tray::MainWindowTrayState,
) {
    let main_handle = window.window_handle();
    let closed_state = window_state.clone();
    cx.on_window_closed(move |_, id| {
        if id == main_handle.window_id() && !closed_state.is_hidden() {
            panel_control.close_panel();
        }
    })
    .detach();
    deskpane_gpui::platform::tray::bind_main_window(
        window, cx, local_host, controller, tray, window_state,
    );
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn show_or_reopen_linux_main_window(
    controller: Entity<AppController>,
    local_host: Entity<LocalHostPanel>,
    panel_control: std::sync::Arc<LocalHostControl>,
    tray: Option<std::rc::Rc<deskpane_gpui::platform::tray::Tray>>,
    window_state: deskpane_gpui::platform::tray::MainWindowTrayState,
    focus: bool,
    activation_token: Option<String>,
    cx: &mut App,
) {
    if chrome::hidden() {
        return;
    }
    cx.set_quit_mode(QuitMode::LastWindowClosed);
    if let Some(handle) = controller.read(cx).main_window {
        window_state.set_hidden(false);
        let ok = handle
            .update(cx, |_, window, _| {
                if focus {
                    gpui_linux::with_activation_token(activation_token.clone(), || {
                        chrome::restore_main(window);
                    });
                }
            })
            .is_ok();
        if ok {
            if window_state.take_access() {
                local_host.update(cx, |panel, cx| panel.manage(cx));
            }
            if focus {
                cx.activate(true);
            }
            return;
        }
    }
    if !window_state.begin_reopen() {
        return;
    }
    let options = main_window_options_with_focus(cx, focus);
    let reopen_state = window_state.clone();
    let opening = gpui_kit::open_window(options, cx, move |window, cx| {
        reopen_state.finish_reopen();
        let manage = reopen_state.take_access();
        local_host.update(cx, |panel, _| panel.tray_only(false));
        bind_linux_main_window(
            window,
            cx,
            local_host.clone(),
            controller.clone(),
            panel_control,
            tray,
            reopen_state,
        );
        let view = build_main_window(controller, local_host.clone(), window, cx);
        if manage {
            cx.defer(move |cx| local_host.update(cx, |panel, cx| panel.manage(cx)));
        }
        view
    });
    cx.spawn(async move |cx| {
        match opening.await {
            Ok((handle, _)) if focus => cx.update(|cx| {
                let _ = handle.update(cx, |_, window, _| {
                    gpui_linux::with_activation_token(activation_token, || {
                        window.activate_window();
                    });
                });
                cx.activate(true);
            }),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(?error, "failed to reopen main window from tray");
                window_state.cancel_reopen();
            }
        }
    })
    .detach();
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
