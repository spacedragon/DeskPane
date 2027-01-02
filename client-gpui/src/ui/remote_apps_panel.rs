//! Remote Applications section on the Paired Host detail page.
//!
//! Displays:
//! - Pinned Favorites for the selected Host
//! - Authorized Launchable Applications (launch by Host-issued opaque `app_id`)
//! - Open Running Windows (attach into an independent Mac window, or focus if already open)

use std::sync::Arc;

use deskpane_i18n as tr;
use gpui_kit::{
    App, Context, Entity, FontWeight, IntoElement, ParentElement as _, Styled as _,
    div, prelude::FluentBuilder as _, px, rgb,
};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::model::store::PairedHostRecord;
use crate::remote_app::{RemoteAppCatalogState, RemoteAppInventory, RemoteAppManager};
use crate::ui::controller::AppController;
use crate::ui::theme::tokens;

pub fn render_remote_apps_card<V: 'static>(
    host: &PairedHostRecord,
    controller: &Entity<AppController>,
    cx: &mut Context<V>,
) -> impl IntoElement {
    let host_id = host.host_id.clone();
    let (catalog_state, favorites, open_sessions) = {
        let ctrl = controller.read(cx);
        let state = ctrl.remote_app_manager.catalog_state(host, &ctrl.store_data.client_id);
        let favs = ctrl.remote_app_manager.favorites().favorite_set(&host_id);
        let sessions = ctrl.remote_app_manager.list_remote_app_sessions();
        (state, favs, sessions)
    };

    // Fetch on first open, and refresh a stale `Ready` snapshot (e.g. an
    // app launched after the panel was first shown) without requiring a
    // manual refresh click. `begin_catalog` flips the state to `Loading`
    // (or `Refreshing`, keeping the last list visible), so repeated
    // renders cannot queue duplicate fetches.
    let refresh_due = {
        let ctrl = controller.read(cx);
        ctrl.remote_app_manager
            .catalog_refresh_due(host, &ctrl.store_data.client_id)
    };
    if matches!(catalog_state, RemoteAppCatalogState::Idle) || refresh_due {
        let ctrl = controller.downgrade();
        let id = host_id.clone();
        cx.defer(move |cx| {
            let _ = ctrl.update(cx, |controller, cx| {
                let data = &controller.store_data;
                if let Some(host) = data.hosts.iter().find(|h| h.host_id == id).cloned()
                    && (matches!(controller.remote_app_manager.catalog_state(&host, &data.client_id), RemoteAppCatalogState::Idle)
                        || controller.remote_app_manager.catalog_refresh_due(&host, &data.client_id))
                {
                    controller.refresh_remote_apps(Some(id), cx);
                }
            });
        });
    }
    let ctrl_refresh = controller.clone();
    let refresh_host = host_id.clone();

    div()
        .flex_shrink_0()
        .w_full()
        .rounded(px(12.0))
        .border_1()
        .border_color(rgb(tokens::BORDER))
        .bg(rgb(tokens::BG))
        .p(px(20.0))
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    Icon::new(LucideIcon::AppWindow)
                        .size(px(18.0))
                        .text_color(rgb(tokens::PRIMARY)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(tokens::FG))
                                .child(tr::remote_apps_title()),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(tr::remote_apps_hint()),
                        ),
                )
                .child(
                    Button::new("btn-refresh-remote-apps")
                        .icon(Icon::new(LucideIcon::RefreshCw).size(px(14.0)))
                        .label(tr::remote_apps_refresh())
                        .disabled(matches!(
                            catalog_state,
                            RemoteAppCatalogState::Loading | RemoteAppCatalogState::Refreshing(_)
                        ))
                        .ghost()
                        .small()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            ctrl_refresh.update(cx, |ctrl, cx| {
                                ctrl.refresh_remote_apps(Some(refresh_host.clone()), cx);
                            });
                        })),
                ),
        )
        .child(match catalog_state {
            RemoteAppCatalogState::Idle | RemoteAppCatalogState::Loading => div()
                .text_size(px(13.0))
                .text_color(rgb(tokens::MUTED_FG))
                .child(tr::remote_apps_loading())
                .into_any_element(),
            RemoteAppCatalogState::Unsupported(msg) | RemoteAppCatalogState::Error(msg) => div()
                .px(px(12.0))
                .py(px(10.0))
                .rounded(px(8.0))
                .bg(rgb(tokens::BG))
                .text_size(px(13.0))
                .text_color(rgb(tokens::MUTED_FG))
                .child(msg)
                .into_any_element(),
            RemoteAppCatalogState::Ready(inventory)
            | RemoteAppCatalogState::Refreshing(inventory) => render_inventory_body(
                &host_id,
                &inventory,
                &favorites,
                &open_sessions,
                controller,
                cx,
            )
            .into_any_element(),
        })
}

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

fn render_inventory_body<V: 'static>(
    host_id: &str,
    inventory: &RemoteAppInventory,
    favorites: &std::collections::HashSet<String>,
    open_sessions: &[crate::remote_app::RemoteAppSessionSummary],
    controller: &Entity<AppController>,
    cx: &mut Context<V>,
) -> impl IntoElement {
    let fav_apps: Vec<_> = inventory
        .apps
        .iter()
        .filter(|a| a.launchable && favorites.contains(&a.app_id))
        .cloned()
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .when(!fav_apps.is_empty(), |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(tokens::MUTED_FG))
                            .child(tr::remote_apps_favorites()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(8.0))
                            .children(fav_apps.into_iter().enumerate().map(|(i, app)| {
                                let ctrl_launch = controller.clone();
                                launch_button(
                                    Button::new(("btn-fav-launch", i))
                                        .icon(Icon::new(LucideIcon::Play).size(px(12.0)))
                                        .label(app.name)
                                        .small(),
                                    controller.read(cx).remote_app_manager.clone(),
                                    host_id.to_string(),
                                    app.app_id,
                                    move |host, app, cx| ctrl_launch.update(cx, |ctrl, cx| {
                                        ctrl.launch_remote_app_window(Some(host), app, cx);
                                    }),
                                )
                            })),
                    ),
            )
        })
        .child(
            div()
                .flex()
                .gap(px(20.0))
                .w_full()
                // Left column: Authorized Applications
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(tr::remote_apps_authorized()),
                        )
                        .child(if inventory.apps.is_empty() {
                            div()
                                .text_size(px(13.0))
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(tr::remote_apps_empty_catalog())
                                .into_any_element()
                        } else {
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .children(inventory.apps.iter().enumerate().map(
                                    |(idx, app)| {
                                        let is_fav = favorites.contains(&app.app_id);
                                        let ctrl_fav = controller.clone();
                                        let ctrl_launch = controller.clone();
                                        let h_fav = host_id.to_string();
                                        let h_launch = host_id.to_string();
                                        let aid_fav = app.app_id.clone();
                                        let aid_launch = app.app_id.clone();
                                        div()
                                            .px(px(10.0))
                                            .py(px(6.0))
                                            .rounded(px(8.0))
                                            .bg(rgb(tokens::SIDEBAR))
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_size(px(13.0))
                                                    .text_color(rgb(tokens::FG))
                                                    .child(app.name.clone()),
                                            )
                                            .child(
                                                Button::new(("btn-app-fav", idx))
                                                    .icon(
                                                        Icon::new(LucideIcon::Star)
                                                            .size(px(13.0))
                                                            .text_color(rgb(if is_fav {
                                                                0xF59E0B
                                                            } else {
                                                                tokens::MUTED_FG
                                                            })),
                                                    )
                                                    .tooltip(if is_fav {
                                                        tr::remote_app_favorite_remove()
                                                    } else {
                                                        tr::remote_app_favorite_add()
                                                    })
                                                    .ghost()
                                                    .xsmall()
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        ctrl_fav.update(cx, |ctrl, cx| {
                                                            ctrl.toggle_remote_app_favorite(
                                                                h_fav.clone(),
                                                                aid_fav.clone(),
                                                                cx,
                                                            );
                                                        });
                                                    })),
                                            )
                                            .child(
                                                Button::new(("btn-app-launch", idx))
                                                    .label(tr::remote_app_launch())
                                                    .disabled(!app.launchable)
                                                    .small()
                                                    .when(app.launchable, |b| {
                                                        launch_button(
                                                            b,
                                                            controller.read(cx).remote_app_manager.clone(),
                                                            h_launch,
                                                            aid_launch,
                                                            move |host, app, cx| ctrl_launch.update(cx, |ctrl, cx| {
                                                                ctrl.launch_remote_app_window(Some(host), app, cx);
                                                            }),
                                                        )
                                                    }),
                                            )
                                    },
                                ))
                                .into_any_element()
                        }),
                )
                // Right column: Running Windows
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(tr::remote_apps_running()),
                        )
                        .child(if inventory.windows.is_empty() {
                            div()
                                .text_size(px(13.0))
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(tr::remote_apps_empty_windows())
                                .into_any_element()
                        } else {
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .children(inventory.windows.iter().enumerate().map(
                                    |(idx, win)| {
                                        let existing_sid = open_sessions.iter().find_map(|s| {
                                            (s.host_id == host_id
                                                && s.window.window_id == win.window_id)
                                                .then(|| s.session_id.clone())
                                        });
                                        let ctrl_act = controller.clone();
                                        let h_id = host_id.to_string();
                                        let wid = win.window_id.clone();
                                        let label = if win.title.is_empty() {
                                            win.app_name.clone()
                                        } else {
                                            win.title.clone()
                                        };
                                        let subtitle = running_window_subtitle(win);
                                        div()
                                            .px(px(10.0))
                                            .py(px(6.0))
                                            .rounded(px(8.0))
                                            .bg(rgb(tokens::SIDEBAR))
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_size(px(13.0))
                                                            .text_color(rgb(tokens::FG))
                                                            .child(label),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_size(px(11.0))
                                                            .text_color(rgb(tokens::MUTED_FG))
                                                            .child(subtitle),
                                                    ),
                                            )
                                            .child(if let Some(sid) = existing_sid {
                                                Button::new(("btn-win-focus", idx))
                                                    .label(tr::remote_app_focus_window())
                                                    .ghost()
                                                    .small()
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        ctrl_act.update(cx, |ctrl, cx| {
                                                            ctrl.focus_remote_app_window(&sid, cx);
                                                        });
                                                    }))
                                                    .into_any_element()
                                            } else {
                                                Button::new(("btn-win-attach", idx))
                                                    .label(tr::remote_app_attach())
                                                    .disabled(!win.attachable)
                                                    .small()
                                                    .when(win.attachable, |b| {
                                                        b.on_click(cx.listener(
                                                            move |_, _, _, cx| {
                                                                ctrl_act.update(cx, |ctrl, cx| {
                                                                    ctrl.attach_remote_window(
                                                                        Some(h_id.clone()),
                                                                        wid.clone(),
                                                                        cx,
                                                                    );
                                                                });
                                                            },
                                                        ))
                                                    })
                                                    .into_any_element()
                                            })
                                    },
                                ))
                                .into_any_element()
                        }),
                ),
        )
}

#[cfg(test)]
mod tests;
