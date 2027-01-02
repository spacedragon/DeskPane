//! Remote Applications UI embedded inside the device home hero preview card:
//! - Bottom horizontal row of tiles (favorited apps first in fixed insertion order,
//!   followed by other running windows, and a sticky `+` tile always visible on the right).
//! - Running windows show lightly-frosted static snapshots (or clear icon/name
//!   placeholders for minimized, protected, elevated, or older-Host windows).
//! - Stopped favorited apps show a visually distinct launch tile with in-tile
//!   launching and retryable failure states.
//! - `+` opens the App Launcher modal with search by name, favorites sorted first,
//!   right-side star toggles (without triggering launch), and manual refresh.

use std::collections::HashMap;
use std::sync::Arc;

use deskpane_i18n as tr;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputState},
    tooltip::Tooltip,
};
#[cfg(test)]
use gpui_kit::App;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Corners, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement as _, PathBuilder, Pixels, Point, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, canvas, div, point,
    prelude::FluentBuilder as _, px, rgb, rgba,
};

use crate::model::store::PairedHostRecord;
use crate::remote_app::{
    FavoriteApp, FavoriteLaunchState, PreviewTile, RemoteAppCatalogState, RemoteAppManager,
    build_preview_tiles, running_window_app_group_key, running_window_tile_label,
    running_window_tooltip, sorted_launcher_apps,
};
use crate::ui::controller::{AppController, NoticeLevel};
use crate::ui::main_window::still_picture;
use crate::ui::theme::{status_dot, tokens};

const TILE_WIDTH: f32 = 148.0;
const TILE_HEIGHT: f32 = 86.0;
const ADD_TILE_WIDTH: f32 = 96.0;

/// Renders a crisp solid filled golden star when favorited, and a muted outline
/// Lucide star when not favorited, so favorited state is immediately unmistakable.
fn star_icon(is_favorite: bool, size_px: f32, unfavorited_color: u32) -> AnyElement {
    if !is_favorite {
        return Icon::new(LucideIcon::Star)
            .size(px(size_px))
            .text_color(rgb(unfavorited_color))
            .into_any_element();
    }
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            let bw = f32::from(bounds.size.width);
            let bh = f32::from(bounds.size.height);
            let cx = ox + bw * 0.5;
            let cy = oy + bh * 0.52;
            let outer_r = bw.min(bh) * 0.46;
            let inner_r = outer_r * 0.42;
            let mut builder = PathBuilder::fill();
            for i in 0..10 {
                let angle = -std::f32::consts::FRAC_PI_2
                    + (i as f32) * (std::f32::consts::PI / 5.0);
                let r = if i % 2 == 0 { outer_r } else { inner_r };
                let pt = point(px(cx + r * angle.cos()), px(cy + r * angle.sin()));
                if i == 0 {
                    builder.move_to(pt);
                } else {
                    builder.line_to(pt);
                }
            }
            builder.close();
            if let Ok(path) = builder.build() {
                window.paint_path(path, rgb(0xF59E0B));
            }
        },
    )
    .w(px(size_px))
    .h(px(size_px))
    .flex_shrink_0()
    .into_any_element()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TileMenuAction {
    OpenWindow {
        window_id: String,
        open_session_id: Option<String>,
        attachable: bool,
        unavailable_message: String,
    },
    LaunchFavorite {
        app_id: String,
        unavailable: bool,
        failed: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TileFavoriteTarget {
    pub(crate) app_id: String,
    pub(crate) name: String,
    pub(crate) is_favorite: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AppTileContextMenu {
    pub(crate) host_id: String,
    pub(crate) position: Point<Pixels>,
    pub(crate) action: TileMenuAction,
    pub(crate) favorite: Option<TileFavoriteTarget>,
}

#[cfg(test)]
fn launch_button(
    button: Button,
    manager: Arc<RemoteAppManager>,
    host_id: String,
    app_id: String,
    launch: impl Fn(String, String, &mut App) + 'static,
) -> Button {
    button.on_click(move |event, _, cx| {
        if manager.accept_panel_launch(&host_id, &app_id, event.click_count()) {
            launch(host_id.clone(), app_id.clone(), cx);
        }
    })
}

/// Subtitle for a running window. Always keep the process/app name
/// alongside a restricted reason so a protected/elevated window is
/// identifiable (e.g. `magpie · <protected reason>`), instead of showing
/// only the reason and losing which app is affected.
pub(crate) fn running_window_subtitle(win: &deskpane_protocol::RemoteWindowInfo) -> String {
    if let Some(reason) = &win.unavailable_reason {
        format!("{} · {}", win.app_name, tr::peer_message(reason))
    } else if win.minimized {
        format!("{} · {}", win.app_name, tr::app_window_minimized())
    } else {
        format!("{} · {}×{}", win.app_name, win.width, win.height)
    }
}

fn app_monogram(name: &str) -> String {
    let trimmed = name.trim();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return "A".into();
    };
    if first.is_ascii() {
        let mut out = String::new();
        out.extend(first.to_uppercase());
        if let Some(second) = trimmed
            .split_whitespace()
            .nth(1)
            .and_then(|word| word.chars().next())
        {
            out.extend(second.to_uppercase());
        } else if let Some(second) = chars.next()
            && second.is_ascii_alphanumeric()
        {
            out.extend(second.to_uppercase());
        }
        out
    } else {
        first.to_string()
    }
}

fn schedule_catalog_refresh_if_needed<V: 'static>(
    host: &PairedHostRecord,
    controller: &Entity<AppController>,
    cx: &mut Context<V>,
) -> RemoteAppCatalogState {
    let host_id = host.host_id.clone();
    let (catalog_state, refresh_due) = {
        let ctrl = controller.read(cx);
        let state = ctrl
            .remote_app_manager
            .catalog_state(host, &ctrl.store_data.client_id);
        let due = ctrl
            .remote_app_manager
            .catalog_refresh_due(host, &ctrl.store_data.client_id);
        (state, due)
    };
    if matches!(catalog_state, RemoteAppCatalogState::Idle) || refresh_due {
        let ctrl = controller.downgrade();
        let id = host_id;
        cx.defer(move |cx| {
            let _ = ctrl.update(cx, |controller, cx| {
                let data = &controller.store_data;
                if let Some(host) = data.hosts.iter().find(|h| h.host_id == id).cloned()
                    && (matches!(
                        controller
                            .remote_app_manager
                            .catalog_state(&host, &data.client_id),
                        RemoteAppCatalogState::Idle
                    ) || controller
                        .remote_app_manager
                        .catalog_refresh_due(&host, &data.client_id))
                {
                    controller.refresh_remote_apps(Some(id), cx);
                }
            });
        });
    }
    catalog_state
}

/// Renders the bottom horizontal strip of remote app tiles and the sticky `+`
/// button inside the hero preview card.
///
/// Returns `None` when the Host does not support remote applications (or before
/// support is confirmed when no favorites are stored), so unsupported Hosts
/// keep the clean preview card without tiles or `+`.
pub(crate) fn render_hero_app_strip<V: 'static>(
    host: &PairedHostRecord,
    controller: &Entity<AppController>,
    cx: &mut Context<V>,
    on_open_launcher: fn(&mut V, &mut Window, &mut Context<V>),
    on_open_menu: fn(&mut V, AppTileContextMenu, &mut Window, &mut Context<V>),
) -> Option<AnyElement> {
    let host_id = host.host_id.clone();
    let catalog_state = schedule_catalog_refresh_if_needed(host, controller, cx);

    let (favorites, open_sessions, launch_states, manager) = {
        let ctrl = controller.read(cx);
        let mgr = ctrl.remote_app_manager.clone();
        let favs = mgr.favorites().favorites_entries(&host_id);
        let sessions = mgr.list_remote_app_sessions();
        let launches = mgr.favorite_launch_states(&host_id);
        (favs, sessions, launches, mgr)
    };

    let (inventory, catalog_error) = match catalog_state {
        RemoteAppCatalogState::Unsupported(_) => return None,
        RemoteAppCatalogState::Idle | RemoteAppCatalogState::Loading => {
            if favorites.is_empty() {
                return None;
            }
            (None, None)
        }
        RemoteAppCatalogState::Ready(inv) | RemoteAppCatalogState::Refreshing(inv) => {
            (Some(inv), None)
        }
        RemoteAppCatalogState::Error(msg) => (None, Some(msg)),
    };

    let tiles = build_preview_tiles(
        &host_id,
        &favorites,
        inventory.as_ref(),
        &open_sessions,
        &launch_states,
    );

    // Count windows per application so multi-window apps display distinguishing titles.
    let mut app_window_counts: HashMap<String, usize> = HashMap::new();
    for tile in &tiles {
        if let PreviewTile::RunningWindow { window, .. } = tile {
            *app_window_counts
                .entry(running_window_app_group_key(window))
                .or_insert(0) += 1;
        }
    }
    let mut app_window_seen: HashMap<String, usize> = HashMap::new();

    let strip_tiles: Vec<AnyElement> = tiles
        .into_iter()
        .enumerate()
        .map(|(idx, tile)| {
            let (same_app_count, same_app_index) = match &tile {
                PreviewTile::RunningWindow { window, .. } => {
                    let key = running_window_app_group_key(window);
                    let total = app_window_counts.get(&key).copied().unwrap_or(1);
                    let seen = app_window_seen.entry(key).or_insert(0);
                    *seen += 1;
                    (total, *seen)
                }
                PreviewTile::FavoriteStopped { .. } => (1, 1),
            };
            render_preview_tile(
                idx,
                &host_id,
                tile,
                same_app_count,
                same_app_index,
                &manager,
                controller,
                cx,
                on_open_menu,
            )
        })
        .collect();

    let ctrl_retry = controller.clone();
    let retry_host = host_id.clone();

    let add_tile = div()
        .id("btn-remote-apps-add")
        .role(Role::Button)
        .aria_label(tr::remote_apps_launcher_title())
        .tab_index(0)
        .flex_none()
        .w(px(ADD_TILE_WIDTH))
        .h(px(TILE_HEIGHT))
        .rounded(px(8.0))
        .border_1()
        .border_color(rgba(0xFFFFFF40))
        .bg(rgba(0xFFFFFF16))
        .cursor_pointer()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .hover(|s| s.bg(rgba(0xFFFFFF29)).border_color(rgba(0xFFFFFF85)))
        .focus_visible(|s| s.bg(rgba(0xFFFFFF2E)).border_color(rgb(tokens::CONTROL_TAG_BG)))
        .on_click(cx.listener(move |view, _, window, cx| {
            on_open_launcher(view, window, cx);
        }))
        .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                cx.stop_propagation();
                on_open_launcher(view, window, cx);
            }
        }))
        .child(
            Icon::new(LucideIcon::Plus)
                .size(px(22.0))
                .text_color(rgb(0xFFFFFF)),
        );

    let strip = div()
        .id("hero-remote-app-strip")
        .flex_shrink_0()
        .w_full()
        .px(px(14.0))
        .pb(px(12.0))
        .pt(px(4.0))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .when_some(catalog_error, |col, err| {
            col.child(
                div()
                    .id("hero-remote-app-error")
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(rgba(0x18181BD9))
                    .border_1()
                    .border_color(rgba(0xF8717173))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(rgb(0xFECACA))
                            .child(err),
                    )
                    .child(
                        Button::new("btn-hero-app-retry")
                            .icon(Icon::new(LucideIcon::RefreshCw).size(px(12.0)))
                            .label(tr::remote_app_retry())
                            .ghost()
                            .xsmall()
                            .on_click(cx.listener(move |_, _, _, cx| {
                                ctrl_retry.update(cx, |ctrl, cx| {
                                    ctrl.refresh_remote_apps_force(Some(retry_host.clone()), cx);
                                });
                            })),
                    ),
            )
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(10.0))
                .when(!strip_tiles.is_empty(), |row| {
                    row.child(
                        div()
                            .id("hero-remote-app-scroll")
                            .min_w_0()
                            .overflow_x_scroll()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .children(strip_tiles),
                    )
                })
                .child(add_tile),
        )
        .into_any_element();

    Some(strip)
}

#[allow(clippy::too_many_arguments)]
fn render_tile_star_button<V: 'static>(
    idx: usize,
    group_name: SharedString,
    host_id: String,
    app_id: String,
    app_name: String,
    is_favorite: bool,
    controller: &Entity<AppController>,
    cx: &mut Context<V>,
) -> AnyElement {
    let label = if is_favorite {
        tr::remote_app_favorite_remove_for(&app_name)
    } else {
        tr::remote_app_favorite_add_for(&app_name)
    };
    let ctrl_click = controller.clone();
    let ctrl_key = controller.clone();
    let h_click = host_id.clone();
    let aid_click = app_id.clone();
    let name_click = app_name.clone();

    div()
        .id(("btn-tile-star", idx))
        .role(Role::Button)
        .aria_label(label)
        .tab_index(0)
        .absolute()
        .top(px(5.0))
        .right(px(5.0))
        .w(px(22.0))
        .h(px(22.0))
        .rounded(px(6.0))
        .bg(rgba(0x18181BCC))
        .border_1()
        .border_color(rgba(0xFFFFFF2E))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .opacity(0.0)
        .group_hover(group_name, |s| s.opacity(1.0))
        .hover(|s| s.opacity(1.0).bg(rgba(0x18181BF0)).border_color(rgba(0xFFFFFF70)))
        .focus_visible(|s| s.opacity(1.0).bg(rgba(0x18181BF0)).border_color(rgb(tokens::CONTROL_TAG_BG)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |_, _, _, cx| {
            cx.stop_propagation();
            ctrl_click.update(cx, |ctrl, cx| {
                ctrl.toggle_remote_app_favorite_named(
                    h_click.clone(),
                    aid_click.clone(),
                    name_click.clone(),
                    cx,
                );
            });
        }))
        .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                cx.stop_propagation();
                ctrl_key.update(cx, |ctrl, cx| {
                    ctrl.toggle_remote_app_favorite_named(
                        host_id.clone(),
                        app_id.clone(),
                        app_name.clone(),
                        cx,
                    );
                });
            }
        }))
        .child(star_icon(is_favorite, 12.5, 0xE4E4E7))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_preview_tile<V: 'static>(
    idx: usize,
    host_id: &str,
    tile: PreviewTile,
    same_app_count: usize,
    same_app_index: usize,
    manager: &Arc<RemoteAppManager>,
    controller: &Entity<AppController>,
    cx: &mut Context<V>,
    on_open_menu: fn(&mut V, AppTileContextMenu, &mut Window, &mut Context<V>),
) -> AnyElement {
    let group_name = SharedString::from(format!("app-tile-{idx}"));
    match tile {
        PreviewTile::RunningWindow {
            window,
            catalog_app_id,
            catalog_app_name,
            is_favorite,
            open_session_id,
        } => {
            let snapshot = if window.minimized || !window.attachable {
                None
            } else {
                manager.window_snapshot(host_id, &window.window_id)
            };
            let display_name =
                running_window_tile_label(&window, same_app_count, same_app_index);
            let tooltip_text = running_window_tooltip(&window);
            let subtitle = running_window_subtitle(&window);
            let aria_label = if !window.attachable || window.minimized {
                tooltip_text.clone()
            } else {
                tr::remote_app_open_tile(&display_name)
            };

            let ctrl_click = controller.clone();
            let ctrl_key = controller.clone();
            let h_click = host_id.to_string();
            let h_key = host_id.to_string();
            let wid_click = window.window_id.clone();
            let wid_key = window.window_id.clone();
            let sid_click = open_session_id.clone();
            let sid_key = open_session_id.clone();
            let attachable = window.attachable;
            let unavail_click = subtitle.clone();
            let unavail_key = subtitle.clone();

            let menu_host = host_id.to_string();
            let menu_wid = window.window_id.clone();
            let menu_sid = open_session_id.clone();
            let menu_unavail = subtitle.clone();
            let menu_fav = catalog_app_id.as_ref().map(|aid| TileFavoriteTarget {
                app_id: aid.clone(),
                name: catalog_app_name
                    .clone()
                    .unwrap_or_else(|| display_name.clone()),
                is_favorite,
            });

            let star_el = catalog_app_id.map(|aid| {
                let name = catalog_app_name.unwrap_or_else(|| display_name.clone());
                render_tile_star_button(
                    idx,
                    group_name.clone(),
                    host_id.to_string(),
                    aid,
                    name,
                    is_favorite,
                    controller,
                    cx,
                )
            });

            let status_badge: Option<AnyElement> = if !window.attachable {
                Some(
                    div()
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(4.0))
                        .bg(rgba(0x92400EE0))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0xFEF3C7))
                        .child(tr::remote_app_restricted())
                        .into_any_element(),
                )
            } else if window.minimized {
                Some(
                    div()
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(4.0))
                        .bg(rgba(0x18181BD6))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0xE4E4E7))
                        .child(tr::remote_app_minimized_short())
                        .into_any_element(),
                )
            } else if open_session_id.is_some() {
                Some(
                    div()
                        .p(px(4.0))
                        .rounded(px(99.0))
                        .bg(rgba(0x18181BC0))
                        .child(status_dot(tokens::SUCCESS_BRIGHT, 6.0))
                        .into_any_element(),
                )
            } else {
                None
            };

            div()
                .id(("hero-app-tile", idx))
                .group(group_name)
                .role(Role::Button)
                .aria_label(aria_label)
                .aria_description(subtitle.clone())
                .tooltip(move |_, cx| {
                    let tip = tooltip_text.clone();
                    cx.new(|_| Tooltip::new(tip)).into()
                })
                .tab_index(0)
                .relative()
                .flex_none()
                .w(px(TILE_WIDTH))
                .h(px(TILE_HEIGHT))
                .rounded(px(8.0))
                .overflow_hidden()
                .border_1()
                .border_color(rgba(if is_favorite { 0xF59E0B73 } else { 0xFFFFFF38 }))
                .bg(rgba(0x131926E6))
                .cursor_pointer()
                .hover(|s| s.border_color(rgba(0xFFFFFF99)))
                .focus_visible(|s| s.border_color(rgb(tokens::CONTROL_TAG_BG)))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        on_open_menu(
                            view,
                            AppTileContextMenu {
                                host_id: menu_host.clone(),
                                position: event.position,
                                action: TileMenuAction::OpenWindow {
                                    window_id: menu_wid.clone(),
                                    open_session_id: menu_sid.clone(),
                                    attachable,
                                    unavailable_message: menu_unavail.clone(),
                                },
                                favorite: menu_fav.clone(),
                            },
                            window,
                            cx,
                        );
                    }),
                )
                .on_click(cx.listener(move |_, _, _, cx| {
                    ctrl_click.update(cx, |ctrl, cx| {
                        if let Some(sid) = &sid_click {
                            ctrl.focus_remote_app_window(sid, cx);
                        } else if attachable {
                            ctrl.attach_remote_window(Some(h_click.clone()), wid_click.clone(), cx);
                        } else {
                            ctrl.push_notice(NoticeLevel::Warning, unavail_click.clone());
                            cx.notify();
                        }
                    });
                }))
                .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        cx.stop_propagation();
                        ctrl_key.update(cx, |ctrl, cx| {
                            if let Some(sid) = &sid_key {
                                ctrl.focus_remote_app_window(sid, cx);
                            } else if attachable {
                                ctrl.attach_remote_window(Some(h_key.clone()), wid_key.clone(), cx);
                            } else {
                                ctrl.push_notice(NoticeLevel::Warning, unavail_key.clone());
                                cx.notify();
                            }
                        });
                    }
                }))
                // Snapshot background or clean icon/monogram placeholder (never blank).
                .child(if let Some(image) = snapshot {
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(7.0))
                        .overflow_hidden()
                        .child(still_picture(image, Corners::all(px(7.0))).size_full())
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(px(7.0))
                                .bg(rgba(0x090B102E)),
                        )
                        .into_any_element()
                } else {
                    let placeholder_icon = if !window.attachable {
                        LucideIcon::Shield
                    } else {
                        LucideIcon::AppWindow
                    };
                    div()
                        .absolute()
                        .inset_0()
                        .pb(px(22.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(rgba(0x161E30E0))
                        .child(
                            div()
                                .w(px(30.0))
                                .h(px(30.0))
                                .rounded(px(8.0))
                                .bg(rgba(0xFFFFFF18))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(placeholder_icon)
                                        .size(px(16.0))
                                        .text_color(rgb(if window.attachable {
                                            0xE4E4E7
                                        } else {
                                            0xFCD34D
                                        })),
                                ),
                        )
                        .into_any_element()
                })
                // Top-left status indicator
                .when_some(status_badge, |tile_el, badge| {
                    tile_el.child(div().absolute().top(px(6.0)).left(px(6.0)).child(badge))
                })
                // Bottom app name bar
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(rgba(0x090B10BF))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0xFFFFFF))
                                .child(display_name),
                        ),
                )
                .children(star_el)
                .into_any_element()
        }
        PreviewTile::FavoriteStopped {
            app_id,
            name,
            unavailable,
            launch_state,
        } => {
            let is_launching = matches!(launch_state, FavoriteLaunchState::Launching);
            let failure_msg = match &launch_state {
                FavoriteLaunchState::Failed(msg) => Some(msg.clone()),
                _ => None,
            };
            let status_text: SharedString = if unavailable {
                tr::remote_app_unavailable().into()
            } else if is_launching {
                tr::remote_app_launching().into()
            } else if failure_msg.is_some() {
                tr::remote_app_launch_failed_retry().into()
            } else {
                tr::remote_app_launch().into()
            };
            let aria_label = if unavailable {
                format!("{name} · {}", tr::remote_app_unavailable())
            } else {
                tr::remote_app_launch_tile(&name)
            };
            let aria_desc = failure_msg
                .clone()
                .unwrap_or_else(|| status_text.to_string());

            let border_color = if unavailable {
                rgba(0xFFFFFF24)
            } else if is_launching {
                rgba(0x60A5FAD9)
            } else if failure_msg.is_some() {
                rgba(0xF87171CC)
            } else {
                rgba(0xFFFFFF4D)
            };
            let surface_bg = if unavailable {
                rgba(0x141926CC)
            } else if is_launching {
                rgba(0x1E3A8AD9)
            } else if failure_msg.is_some() {
                rgba(0x7F1D1DD9)
            } else {
                rgba(0x1B2438D4)
            };

            let ctrl_click = controller.clone();
            let ctrl_key = controller.clone();
            let h_click = host_id.to_string();
            let h_key = host_id.to_string();
            let aid_click = app_id.clone();
            let aid_key = app_id.clone();

            let menu_host = host_id.to_string();
            let menu_aid = app_id.clone();
            let menu_name = name.clone();
            let menu_failed = failure_msg.is_some();

            let star_el = render_tile_star_button(
                idx,
                group_name.clone(),
                host_id.to_string(),
                app_id.clone(),
                name.clone(),
                true,
                controller,
                cx,
            );

            div()
                .id(("hero-fav-tile", idx))
                .group(group_name)
                .role(Role::Button)
                .aria_label(aria_label)
                .aria_description(aria_desc)
                .tab_index(0)
                .relative()
                .flex_none()
                .w(px(TILE_WIDTH))
                .h(px(TILE_HEIGHT))
                .rounded(px(8.0))
                .overflow_hidden()
                .border_1()
                .border_color(border_color)
                .bg(surface_bg)
                .when(!unavailable && !is_launching, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(rgba(0xFFFFFF2E)).border_color(rgba(0xFFFFFF99)))
                })
                .focus_visible(|s| s.border_color(rgb(tokens::CONTROL_TAG_BG)))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        on_open_menu(
                            view,
                            AppTileContextMenu {
                                host_id: menu_host.clone(),
                                position: event.position,
                                action: TileMenuAction::LaunchFavorite {
                                    app_id: menu_aid.clone(),
                                    unavailable,
                                    failed: menu_failed,
                                },
                                favorite: Some(TileFavoriteTarget {
                                    app_id: menu_aid.clone(),
                                    name: menu_name.clone(),
                                    is_favorite: true,
                                }),
                            },
                            window,
                            cx,
                        );
                    }),
                )
                .when(!unavailable && !is_launching, |d| {
                    d.on_click(cx.listener(move |_, event: &gpui_kit::ClickEvent, _, cx| {
                        let clicks = event.click_count();
                        ctrl_click.update(cx, |ctrl, cx| {
                            ctrl.launch_favorite_remote_app(
                                h_click.clone(),
                                aid_click.clone(),
                                clicks,
                                cx,
                            );
                        });
                    }))
                    .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            ctrl_key.update(cx, |ctrl, cx| {
                                ctrl.launch_favorite_remote_app(
                                    h_key.clone(),
                                    aid_key.clone(),
                                    1,
                                    cx,
                                );
                            });
                        }
                    }))
                })
                .px(px(10.0))
                .py(px(8.0))
                .flex()
                .flex_col()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w(px(28.0))
                                .h(px(28.0))
                                .flex_shrink_0()
                                .rounded(px(7.0))
                                .bg(rgba(if unavailable { 0xFFFFFF12 } else { 0xFFFFFF29 }))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(if unavailable { 0xA1A1AA } else { 0xFFFFFF }))
                                .child(app_monogram(&name)),
                        )
                        .when(!unavailable, |row| {
                            row.child(
                                div()
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .rounded(px(99.0))
                                    .bg(rgba(if is_launching {
                                        0x3B82F6CC
                                    } else if failure_msg.is_some() {
                                        0xEF4444B3
                                    } else {
                                        0xFFFFFF26
                                    }))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(if failure_msg.is_some() {
                                            LucideIcon::RefreshCw
                                        } else {
                                            LucideIcon::Play
                                        })
                                        .size(px(10.0))
                                        .text_color(rgb(0xFFFFFF)),
                                    ),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(if unavailable { 0xA1A1AA } else { 0xFFFFFF }))
                                .child(name),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(10.5))
                                .text_color(rgb(if unavailable {
                                    0xA1A1AA
                                } else if failure_msg.is_some() {
                                    0xFECACA
                                } else if is_launching {
                                    0xBFDBFE
                                } else {
                                    0xD4D4D8
                                }))
                                .child(status_text),
                        ),
                )
                .child(star_el)
                .into_any_element()
        }
    }
}

/// Renders the right-click context menu for an app tile.
pub(crate) fn render_tile_context_menu<V: 'static>(
    menu: &AppTileContextMenu,
    focus_handle: &FocusHandle,
    window: &Window,
    controller: &Entity<AppController>,
    cx: &mut Context<V>,
    on_close: fn(&mut V, &mut Context<V>),
) -> AnyElement {
    let viewport = window.viewport_size();
    let menu_w = px(188.0);
    let menu_h = px(120.0);
    let left = menu.position.x.min((viewport.width - menu_w - px(12.0)).max(px(8.0)));
    let top = menu.position.y.min((viewport.height - menu_h - px(12.0)).max(px(8.0)));

    let host_id = menu.host_id.clone();
    let action = menu.action.clone();
    let favorite = menu.favorite.clone();

    let ctrl_act = controller.clone();
    let ctrl_fav = controller.clone();
    let ctrl_refresh = controller.clone();
    let refresh_host = host_id.clone();

    let primary_item: Option<AnyElement> = match action {
        TileMenuAction::OpenWindow {
            window_id,
            open_session_id,
            attachable,
            unavailable_message,
        } => {
            let label = if open_session_id.is_some() {
                tr::remote_app_focus_window()
            } else {
                tr::remote_app_open()
            };
            let disabled = !attachable && open_session_id.is_none();
            let h = host_id.clone();
            Some(
                div()
                    .id("ctx-tile-open")
                    .role(Role::Button)
                    .aria_label(label)
                    .tab_index(0)
                    .w_full()
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(13.0))
                    .text_color(rgb(if disabled {
                        tokens::MUTED_FG
                    } else {
                        tokens::FG
                    }))
                    .when(!disabled, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(rgb(tokens::LIST_ACTIVE)))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                on_close(view, cx);
                                ctrl_act.update(cx, |ctrl, cx| {
                                    if let Some(sid) = &open_session_id {
                                        ctrl.focus_remote_app_window(sid, cx);
                                    } else if attachable {
                                        ctrl.attach_remote_window(
                                            Some(h.clone()),
                                            window_id.clone(),
                                            cx,
                                        );
                                    } else {
                                        ctrl.push_notice(
                                            NoticeLevel::Warning,
                                            unavailable_message.clone(),
                                        );
                                        cx.notify();
                                    }
                                });
                            }))
                    })
                    .child(
                        Icon::new(LucideIcon::AppWindow)
                            .size(px(13.5))
                            .text_color(rgb(tokens::MUTED_FG)),
                    )
                    .child(label)
                    .into_any_element(),
            )
        }
        TileMenuAction::LaunchFavorite {
            app_id,
            unavailable,
            failed,
        } => {
            let label = if failed {
                tr::remote_app_retry()
            } else {
                tr::remote_app_launch()
            };
            let h = host_id.clone();
            Some(
                div()
                    .id("ctx-tile-launch")
                    .role(Role::Button)
                    .aria_label(label)
                    .tab_index(0)
                    .w_full()
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(13.0))
                    .text_color(rgb(if unavailable {
                        tokens::MUTED_FG
                    } else {
                        tokens::FG
                    }))
                    .when(!unavailable, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(rgb(tokens::LIST_ACTIVE)))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                on_close(view, cx);
                                ctrl_act.update(cx, |ctrl, cx| {
                                    ctrl.launch_favorite_remote_app(
                                        h.clone(),
                                        app_id.clone(),
                                        1,
                                        cx,
                                    );
                                });
                            }))
                    })
                    .child(
                        Icon::new(LucideIcon::Play)
                            .size(px(13.5))
                            .text_color(rgb(tokens::MUTED_FG)),
                    )
                    .child(label)
                    .into_any_element(),
            )
        }
    };

    let fav_item: Option<AnyElement> = favorite.map(|fav| {
        let h = host_id.clone();
        let label = if fav.is_favorite {
            tr::remote_app_favorite_remove()
        } else {
            tr::remote_app_favorite_add()
        };
        let is_fav = fav.is_favorite;
        let aid = fav.app_id.clone();
        let name = fav.name.clone();
        div()
            .id("ctx-tile-favorite")
            .role(Role::Button)
            .aria_label(label)
            .tab_index(0)
            .w_full()
            .h(px(28.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(13.0))
            .text_color(rgb(tokens::FG))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(tokens::LIST_ACTIVE)))
            .on_click(cx.listener(move |view, _, _, cx| {
                on_close(view, cx);
                ctrl_fav.update(cx, |ctrl, cx| {
                    ctrl.toggle_remote_app_favorite_named(
                        h.clone(),
                        aid.clone(),
                        name.clone(),
                        cx,
                    );
                });
            }))
            .child(star_icon(is_fav, 13.5, tokens::MUTED_FG))
            .child(label)
            .into_any_element()
    });

    div()
        .id("tile-context-backdrop")
        .track_focus(focus_handle)
        .absolute()
        .inset_0()
        .occlude()
        .on_key_down(cx.listener(move |view, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key.as_str() == "escape" {
                cx.stop_propagation();
                on_close(view, cx);
            }
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |view, _, _, cx| {
                on_close(view, cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |view, _, _, cx| {
                on_close(view, cx);
            }),
        )
        .child(
            div()
                .id("tile-context-menu")
                .absolute()
                .left(left)
                .top(top)
                .w(menu_w)
                .p(px(6.0))
                .rounded(px(8.0))
                .bg(rgb(tokens::BG))
                .border_1()
                .border_color(rgb(tokens::BORDER))
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .children(primary_item)
                .children(fav_item)
                .child(
                    div()
                        .id("ctx-tile-refresh")
                        .role(Role::Button)
                        .aria_label(tr::remote_apps_refresh())
                        .tab_index(0)
                        .w_full()
                        .h(px(28.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(13.0))
                        .text_color(rgb(tokens::FG))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(tokens::LIST_ACTIVE)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            on_close(view, cx);
                            ctrl_refresh.update(cx, |ctrl, cx| {
                                ctrl.refresh_remote_apps_force(Some(refresh_host.clone()), cx);
                            });
                        }))
                        .child(
                            Icon::new(LucideIcon::RefreshCw)
                                .size(px(13.5))
                                .text_color(rgb(tokens::MUTED_FG)),
                        )
                        .child(tr::remote_apps_refresh()),
                ),
        )
        .into_any_element()
}

/// Renders the `+` App Launcher modal for searching, favoriting, refreshing,
/// and launching authorized remote applications on the selected Host.
pub(crate) fn render_app_launcher_modal<V: 'static>(
    host: &PairedHostRecord,
    controller: &Entity<AppController>,
    search_input: &Entity<InputState>,
    search_query: &str,
    cx: &mut Context<V>,
    on_close: fn(&mut V, &mut Context<V>),
) -> AnyElement {
    let host_id = host.host_id.clone();
    let catalog_state = schedule_catalog_refresh_if_needed(host, controller, cx);
    let favorites: Vec<FavoriteApp> = controller
        .read(cx)
        .remote_app_manager
        .favorites()
        .favorites_entries(&host_id);
    let is_loading = matches!(
        catalog_state,
        RemoteAppCatalogState::Loading | RemoteAppCatalogState::Refreshing(_)
    );

    let ctrl_refresh = controller.clone();
    let refresh_host = host_id.clone();

    let body: AnyElement = match catalog_state {
        RemoteAppCatalogState::Idle | RemoteAppCatalogState::Loading => div()
            .py(px(28.0))
            .text_size(px(13.0))
            .text_color(rgb(tokens::MUTED_FG))
            .flex()
            .items_center()
            .justify_center()
            .child(tr::remote_apps_loading())
            .into_any_element(),
        RemoteAppCatalogState::Unsupported(msg) | RemoteAppCatalogState::Error(msg) => {
            let ctrl_retry = controller.clone();
            let h_retry = host_id.clone();
            div()
                .py(px(20.0))
                .px(px(12.0))
                .rounded(px(8.0))
                .bg(rgb(tokens::SIDEBAR))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(rgb(tokens::SECONDARY_FG))
                        .child(msg),
                )
                .child(
                    Button::new("btn-launcher-retry")
                        .icon(Icon::new(LucideIcon::RefreshCw).size(px(13.0)))
                        .label(tr::remote_app_retry())
                        .small()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            ctrl_retry.update(cx, |ctrl, cx| {
                                ctrl.refresh_remote_apps_force(Some(h_retry.clone()), cx);
                            });
                        })),
                )
                .into_any_element()
        }
        RemoteAppCatalogState::Ready(inventory)
        | RemoteAppCatalogState::Refreshing(inventory) => {
            let sorted = sorted_launcher_apps(&inventory.apps, &favorites, search_query);
            if inventory.apps.is_empty() {
                div()
                    .py(px(28.0))
                    .text_size(px(13.0))
                    .text_color(rgb(tokens::MUTED_FG))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(tr::remote_apps_empty_catalog())
                    .into_any_element()
            } else if sorted.is_empty() {
                div()
                    .py(px(28.0))
                    .text_size(px(13.0))
                    .text_color(rgb(tokens::MUTED_FG))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(tr::remote_apps_search_empty())
                    .into_any_element()
            } else {
                let manager = controller.read(cx).remote_app_manager.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .children(sorted.into_iter().enumerate().map(|(idx, (app, is_fav))| {
                        let ctrl_fav = controller.clone();
                        let ctrl_launch = controller.clone();
                        let ctrl_row = controller.clone();
                        let h_fav = host_id.clone();
                        let h_launch = host_id.clone();
                        let h_row = host_id.clone();
                        let aid_fav = app.app_id.clone();
                        let aid_launch = app.app_id.clone();
                        let aid_row = app.app_id.clone();
                        let app_name_fav = app.name.clone();
                        let star_aria = if is_fav {
                            tr::remote_app_favorite_remove_for(&app.name)
                        } else {
                            tr::remote_app_favorite_add_for(&app.name)
                        };
                        let mgr_row = manager.clone();
                        let launchable = app.launchable;

                        div()
                            .id(("launcher-app-row", idx))
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .bg(rgb(tokens::SIDEBAR))
                            .border_1()
                            .border_color(rgb(if is_fav {
                                tokens::PRIMARY_SOFT_BORDER
                            } else {
                                tokens::BORDER_SUBTLE
                            }))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .when(launchable, |row| {
                                row.cursor_pointer()
                                    .hover(|s| s.bg(rgb(tokens::LIST_ACTIVE)))
                                    .on_click(cx.listener(move |view, event: &gpui_kit::ClickEvent, _, cx| {
                                        if mgr_row.accept_panel_launch(
                                            &h_row,
                                            &aid_row,
                                            event.click_count(),
                                        ) {
                                            ctrl_row.update(cx, |ctrl, cx| {
                                                ctrl.launch_remote_app_window(
                                                    Some(h_row.clone()),
                                                    aid_row.clone(),
                                                    cx,
                                                );
                                            });
                                            on_close(view, cx);
                                        }
                                    }))
                            })
                            .child(
                                div()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .flex_shrink_0()
                                    .rounded(px(7.0))
                                    .bg(rgb(if is_fav {
                                        tokens::PRIMARY_SOFT_BG
                                    } else {
                                        tokens::BG
                                    }))
                                    .border_1()
                                    .border_color(rgb(tokens::BORDER))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(if is_fav {
                                        tokens::PRIMARY
                                    } else {
                                        tokens::SECONDARY_FG
                                    }))
                                    .child(app_monogram(&app.name)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(tokens::FG))
                                            .child(app.name.clone()),
                                    )
                                    .when_some(app.publisher.clone(), |col, pub_name| {
                                        col.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(11.0))
                                                .text_color(rgb(tokens::MUTED_FG))
                                                .child(pub_name),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        Button::new(("btn-launcher-launch", idx))
                                            .label(tr::remote_app_launch())
                                            .disabled(!launchable)
                                            .small()
                                            .when(launchable, |b| {
                                                let mgr = manager.clone();
                                                b.on_click(cx.listener(
                                                    move |view, event: &gpui_kit::ClickEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        if mgr.accept_panel_launch(
                                                            &h_launch,
                                                            &aid_launch,
                                                            event.click_count(),
                                                        ) {
                                                            ctrl_launch.update(cx, |ctrl, cx| {
                                                                ctrl.launch_remote_app_window(
                                                                    Some(h_launch.clone()),
                                                                    aid_launch.clone(),
                                                                    cx,
                                                                );
                                                            });
                                                            on_close(view, cx);
                                                        }
                                                    },
                                                ))
                                            }),
                                    ),
                            )
                            // Rightmost star button: solid golden star when favorited, outline when not;
                            // toggles favorite without triggering launch.
                            .child({
                                let ctrl_fav_key = ctrl_fav.clone();
                                let h_fav_key = h_fav.clone();
                                let aid_fav_key = aid_fav.clone();
                                let app_name_fav_key = app_name_fav.clone();
                                let tip_text = if is_fav {
                                    tr::remote_app_favorite_remove()
                                } else {
                                    tr::remote_app_favorite_add()
                                };
                                div()
                                    .id(("btn-launcher-star", idx))
                                    .role(Role::Button)
                                    .aria_label(star_aria)
                                    .tab_index(0)
                                    .flex_shrink_0()
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(tokens::LIST_ACTIVE)))
                                    .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
                                    .tooltip(move |_, cx| {
                                        cx.new(|_| Tooltip::new(tip_text)).into()
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.stop_propagation();
                                        ctrl_fav.update(cx, |ctrl, cx| {
                                            ctrl.toggle_remote_app_favorite_named(
                                                h_fav.clone(),
                                                aid_fav.clone(),
                                                app_name_fav.clone(),
                                                cx,
                                            );
                                        });
                                    }))
                                    .on_key_down(cx.listener(
                                        move |_, event: &KeyDownEvent, _, cx| {
                                            if matches!(
                                                event.keystroke.key.as_str(),
                                                "enter" | "space"
                                            ) {
                                                cx.stop_propagation();
                                                ctrl_fav_key.update(cx, |ctrl, cx| {
                                                    ctrl.toggle_remote_app_favorite_named(
                                                        h_fav_key.clone(),
                                                        aid_fav_key.clone(),
                                                        app_name_fav_key.clone(),
                                                        cx,
                                                    );
                                                });
                                            }
                                        },
                                    ))
                                    .child(star_icon(is_fav, 15.0, tokens::MUTED_FG))
                            })
                    }))
                    .into_any_element()
            }
        }
    };

    div()
        .id("app-launcher-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .bg(rgba(0x00000066))
        .p(px(20.0))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |view, _, _, cx| {
                on_close(view, cx);
            }),
        )
        .on_key_down(cx.listener(move |view, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key.as_str() == "escape" {
                cx.stop_propagation();
                on_close(view, cx);
            }
        }))
        .child(
            div()
                .id("app-launcher-dialog")
                .role(Role::Dialog)
                .aria_label(tr::remote_apps_launcher_title())
                .w(px(480.0))
                .max_w_full()
                .max_h(px(548.0))
                .rounded(px(12.0))
                .bg(rgb(tokens::BG))
                .border_1()
                .border_color(rgb(tokens::BORDER))
                .shadow_lg()
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(14.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                // Header
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            Icon::new(LucideIcon::AppWindow)
                                .size(px(18.0))
                                .text_color(rgb(tokens::PRIMARY)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(tokens::FG))
                                .child(tr::remote_apps_launcher_title()),
                        )
                        .child(
                            Button::new("btn-launcher-refresh")
                                .icon(Icon::new(LucideIcon::RefreshCw).size(px(14.0)))
                                .label(tr::remote_apps_refresh())
                                .disabled(is_loading)
                                .ghost()
                                .small()
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    ctrl_refresh.update(cx, |ctrl, cx| {
                                        ctrl.refresh_remote_apps_force(
                                            Some(refresh_host.clone()),
                                            cx,
                                        );
                                    });
                                })),
                        )
                        .child(
                            Button::new("btn-launcher-close")
                                .accessibility_label(tr::close())
                                .icon(Icon::new(LucideIcon::X).size(px(15.0)))
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    on_close(view, cx);
                                })),
                        ),
                )
                // Search by name
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(rgb(tokens::SIDEBAR))
                        .border_1()
                        .border_color(rgb(tokens::BORDER))
                        .child(
                            Icon::new(LucideIcon::Search)
                                .size(px(14.0))
                                .text_color(rgb(tokens::MUTED_FG)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(search_input).appearance(false).cleanable(true)),
                        ),
                )
                // Scrollable list of apps
                .child(
                    div()
                        .id("app-launcher-list")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .child(body),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests;
