//! Performance stats overlay rendering and Control Center selector for SessionWindowView.
use deskpane_i18n as tr;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{SessionWindowView, Surface, hud_choice};
use crate::model::state::ScaleMode;
use crate::model::stats_overlay::{
    HORIZONTAL_PAD_Y, OverlayPlacement, SafeAreaInput, StatsDetail, StatsMode, StatsPosition,
    StatsSnapshot, VERTICAL_GAP, VERTICAL_PAD_X, VERTICAL_PAD_Y, choose_horizontal_layout,
    estimate_vertical_size, place_overlay, safe_overlay_bounds,
};
use crate::model::viewport::{RectF, SizeF};

const FONT_SIZE: f32 = 12.0;
const LINE_HEIGHT: f32 = 16.0;
const SHADOW_PAD: f32 = 2.0;

// Translucent dark glass background so the desktop stays visible behind the overlay.
const OVERLAY_BG: u32 = 0x0B0E1473;
const OVERLAY_BORDER: u32 = 0xFFFFFF29;
const TEXT_FG: u32 = 0xFFFFFF;
const TEXT_STROKE: u32 = 0x000000B3;
const TEXT_SHADOW: u32 = 0x000000D9;

/// Caches shaped item widths across video frames so 60–120 fps rendering does no
/// redundant text shaping between 1-second stats samples.
#[derive(Default)]
pub(super) struct StatsOverlayCache {
    items: Vec<String>,
    widths: Vec<f32>,
}

impl StatsOverlayCache {
    fn measure(&mut self, items: &[String], window: &Window) -> &[f32] {
        if self.items != items {
            let mut font = window.text_style().font();
            font.weight = FontWeight::MEDIUM;
            let text_system = window.text_system();
            self.items.clear();
            self.items.extend(items.iter().cloned());
            self.widths.clear();
            self.widths.extend(items.iter().map(|line| {
                let run = TextRun {
                    len: line.len(),
                    font: font.clone(),
                    ..Default::default()
                };
                let shaped = text_system.shape_line(
                    SharedString::from(line.clone()),
                    px(FONT_SIZE),
                    &[run],
                    None,
                );
                f32::from(shaped.width).ceil() + SHADOW_PAD
            }));
        }
        &self.widths
    }
}

pub(super) struct OverlayRenderArgs<'a> {
    pub snapshot: &'a StatsSnapshot,
    pub detail: StatsDetail,
    pub position: StatsPosition,
    pub canvas_size: SizeF,
    pub video_size: Option<(u32, u32)>,
    pub scale_mode: ScaleMode,
    pub titlebar_offset: f64,
    pub is_fullscreen: bool,
    pub obstacle: Option<Bounds<Pixels>>,
}

/// Renders crisp white text with a subtle 1-physical-pixel dark outline and drop shadow
/// so it remains readable over both pure white and pure black video frames.
fn shadowed_text(text: String, nowrap: bool) -> Div {
    let layer = |dx: f32, dy: f32, color: u32| {
        div()
            .absolute()
            .left(px(dx))
            .right(px(-dx))
            .top(px(dy))
            .text_color(rgba(color))
            .when(nowrap, |el| el.whitespace_nowrap())
            .child(text.clone())
    };
    div()
        .relative()
        .min_w_0()
        .max_w_full()
        .child(layer(-0.5, 0.0, TEXT_STROKE))
        .child(layer(0.5, 0.0, TEXT_STROKE))
        .child(layer(0.0, -0.5, TEXT_STROKE))
        .child(layer(0.0, 1.0, TEXT_SHADOW))
        .child(
            div()
                .relative()
                .text_color(rgb(TEXT_FG))
                .when(nowrap, |el| el.whitespace_nowrap())
                .child(text),
        )
}

fn bounds_to_rect(bounds: Bounds<Pixels>, y_offset: f64) -> RectF {
    RectF {
        x: f64::from(bounds.left()),
        y: f64::from(bounds.top()) - y_offset,
        width: f64::from(bounds.size.width).max(0.0),
        height: f64::from(bounds.size.height).max(0.0),
    }
}

/// Builds the non-occluding stats overlay element inside the visible video frame.
/// Returns `None` when the usable video area is empty.
pub(super) fn render_overlay(
    args: OverlayRenderArgs<'_>,
    cache: &mut StatsOverlayCache,
    window: &Window,
) -> Option<Div> {
    let (overlay, _) = build_overlay(args, cache, window)?;
    Some(overlay)
}

fn build_overlay(
    args: OverlayRenderArgs<'_>,
    cache: &mut StatsOverlayCache,
    window: &Window,
) -> Option<(Div, OverlayPlacement)> {
    let safe_win = bounds_to_rect(window.fully_visible_bounds(), args.titlebar_offset);
    let safe_rect = safe_overlay_bounds(SafeAreaInput {
        canvas_size: args.canvas_size,
        video_size: args.video_size,
        scale_mode: args.scale_mode,
        window_safe_in_canvas: safe_win,
        is_fullscreen: args.is_fullscreen,
    });
    if safe_rect.width < 16.0 || safe_rect.height < 16.0 {
        return None;
    }

    let items = args.snapshot.items(args.detail);
    let widths = cache.measure(&items, window);
    let horizontal = args.position.is_horizontal();
    let initial_size = if horizontal {
        choose_horizontal_layout(widths, LINE_HEIGHT, safe_rect.width as f32).estimated_size
    } else {
        estimate_vertical_size(widths, LINE_HEIGHT, safe_rect.width as f32)
    };
    let obstacle = args
        .obstacle
        .map(|b| bounds_to_rect(b, args.titlebar_offset));
    let placement = place_overlay(safe_rect, initial_size, args.position, obstacle);
    let slot = placement.slot;
    if slot.width < 16.0 || slot.height < 16.0 {
        return None;
    }

    let mut pill = div()
        .max_w_full()
        .max_h_full()
        .overflow_hidden()
        .rounded(px(7.0))
        .border_1()
        .border_color(rgba(OVERLAY_BORDER))
        .bg(rgba(OVERLAY_BG))
        .shadow(vec![
            BoxShadow::new(px(0.0), px(1.0), rgba(0x00000048).into()).blur_radius(px(4.0)),
        ])
        .text_size(px(FONT_SIZE))
        .line_height(px(LINE_HEIGHT))
        .font_weight(FontWeight::MEDIUM);

    if horizontal {
        let layout = choose_horizontal_layout(widths, LINE_HEIGHT, slot.width as f32);
        let nowrap = !layout.wrap;
        pill = pill
            .when(layout.wrap, |el| {
                let tight_max =
                    ((layout.estimated_size.width.ceil() as f32) + 4.0).min(slot.width as f32);
                el.max_w(px(tight_max))
            })
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .px(px(layout.pad_x))
            .py(px(HORIZONTAL_PAD_Y))
            .gap_x(px(layout.gap))
            .gap_y(px(VERTICAL_GAP))
            .when(layout.wrap, |el| el.flex_wrap())
            .children(items.into_iter().map(|item| {
                div()
                    .when(nowrap, |el| el.flex_shrink_0())
                    .min_w_0()
                    .max_w_full()
                    .child(shadowed_text(item, nowrap))
            }));
    } else {
        pill = pill
            .flex()
            .flex_col()
            .items_start()
            .px(px(VERTICAL_PAD_X))
            .py(px(VERTICAL_PAD_Y))
            .gap_y(px(VERTICAL_GAP))
            .children(items.into_iter().map(|item| shadowed_text(item, false)));
    }

    let mut container = div()
        .absolute()
        .left(px(slot.x as f32))
        .top(px(slot.y as f32))
        .w(px(slot.width as f32))
        .h(px(slot.height as f32))
        .overflow_hidden()
        .flex();

    container = if placement.anchor.is_left() {
        container.justify_start()
    } else if placement.anchor.is_right() {
        container.justify_end()
    } else {
        container.justify_center()
    };

    container = if placement.anchor.is_top() {
        container.items_start()
    } else {
        container.items_end()
    };

    Some((container.child(pill), placement))
}

/// Renders the Control Center performance stats mode and position selectors.
pub(super) fn render_controls(
    mode: StatsMode,
    position: StatsPosition,
    cx: &Context<SessionWindowView>,
) -> Div {
    build_controls(
        mode,
        position,
        cx,
        |this, item, cx| {
            this.controller.update(cx, |ctrl, cx| {
                ctrl.edit_profile(Surface::Session, |p| p.set_stats_mode(item));
                cx.notify();
            });
        },
        |this, pos, cx| {
            this.controller.update(cx, |ctrl, cx| {
                ctrl.edit_profile(Surface::Session, |p| p.set_stats_position(pos));
                cx.notify();
            });
        },
    )
}

fn build_controls<V: 'static>(
    mode: StatsMode,
    position: StatsPosition,
    cx: &Context<V>,
    on_mode: fn(&mut V, StatsMode, &mut Context<V>),
    on_position: fn(&mut V, StatsPosition, &mut Context<V>),
) -> Div {
    let mode_row = div()
        .flex()
        .gap(px(4.0))
        .children(StatsMode::ALL.into_iter().enumerate().map(|(index, item)| {
            let label = item.label();
            hud_choice(
                ("hud-stats-mode", index),
                format!("{} · {label}", tr::show_stats()),
                label,
                mode == item,
            )
            .on_click(cx.listener(move |this, _, _, cx| on_mode(this, item, cx)))
        }));

    let pos_row = |row_id: &'static str, row: [StatsPosition; 3]| {
        div()
            .flex()
            .gap(px(4.0))
            .children(row.into_iter().enumerate().map(move |(index, pos)| {
                let label = pos.label();
                hud_choice(
                    (row_id, index),
                    format!("{} · {label}", tr::stats_position()),
                    label,
                    position == pos,
                )
                .on_click(cx.listener(move |this, _, _, cx| on_position(this, pos, cx)))
            }))
    };

    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .pt(px(4.0))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(rgb(0xA1A1AA))
                .child(tr::show_stats()),
        )
        .child(mode_row)
        .when(mode != StatsMode::Off, |col| {
            col.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(0xA1A1AA))
                    .pt(px(2.0))
                    .child(tr::stats_position()),
            )
            .child(pos_row("hud-stats-pos-top", StatsPosition::TOP_ROW))
            .child(pos_row("hud-stats-pos-bottom", StatsPosition::BOTTOM_ROW))
        })
}

#[cfg(test)]
mod tests {
    use super::{
        OverlayPlacement, OverlayRenderArgs, StatsOverlayCache, build_controls, build_overlay,
    };
    use crate::model::state::ScaleMode;
    use crate::model::stats_overlay::{
        StatsDetail, StatsMode, StatsPosition, StatsRoute, StatsSnapshot, StatsTxSnapshot,
    };
    use crate::model::viewport::SizeF;
    use crate::sync::{AvSyncSnapshot, EffectiveSyncMode, SyncModePolicy, SyncValidity};
    use crate::ui::session_window::tests::LayoutProbe;
    use gpui_kit::prelude::FluentBuilder as _;
    use gpui_kit::{
        Bounds, Context, InteractiveElement, IntoElement, Modifiers, MouseButton, ParentElement,
        Pixels, Render, ScrollDelta, ScrollEvent, Styled, TestAppContext, Window, div, point, px,
        size,
    };

    fn sample_snapshot() -> StatsSnapshot {
        StatsSnapshot {
            sampled: true,
            has_presented: true,
            target: Some((60, 45_000_000)),
            route: StatsRoute::DirectIpv4,
            rtt_ms: Some(18),
            tx: Some(StatsTxSnapshot {
                mbps: 8.3,
                peak_mbps: 24.1,
                skips: 0,
                drops: 0,
            }),
            rx_mbps: 24.7,
            decoded_fps: 59.8,
            submitted_fps: 59.9,
            displayed_fps: 60.0,
            max_gap_ms: 18.4,
            long_gaps: 0,
            decoder_drops: 0,
            sequence_gaps: 1,
            av_sync: AvSyncSnapshot {
                policy: SyncModePolicy::Auto,
                effective_mode: EffectiveSyncMode::Office,
                validity: SyncValidity::Locked,
                offset_ms: Some(-2.4),
                uncertainty_ms: Some(10.0),
                ..Default::default()
            },
        }
    }

    struct OverlayProbe {
        snapshot: StatsSnapshot,
        detail: StatsDetail,
        position: StatsPosition,
        video_size: Option<(u32, u32)>,
        is_fullscreen: bool,
        obstacle: Option<Bounds<Pixels>>,
        cache: StatsOverlayCache,
        pill_probe: LayoutProbe,
        last_placement: Option<OverlayPlacement>,
        canvas_events: Vec<&'static str>,
    }

    impl Render for OverlayProbe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let vp = window.viewport_size();
            let canvas_size = SizeF {
                width: f64::from(vp.width).max(1.0),
                height: f64::from(vp.height).max(1.0),
            };
            let built = build_overlay(
                OverlayRenderArgs {
                    snapshot: &self.snapshot,
                    detail: self.detail,
                    position: self.position,
                    canvas_size,
                    video_size: self.video_size,
                    scale_mode: ScaleMode::FitWindow,
                    titlebar_offset: 0.0,
                    is_fullscreen: self.is_fullscreen,
                    obstacle: self.obstacle,
                },
                &mut self.cache,
                window,
            );
            self.last_placement = built.as_ref().map(|(_, p)| *p);
            div()
                .relative()
                .size_full()
                .child(
                    div()
                        .id("canvas-input")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|s, _, _, _| s.canvas_events.push("down")),
                        )
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|s, _, _, _| s.canvas_events.push("up")),
                        )
                        .on_scroll(cx.listener(|s, _, _, _| s.canvas_events.push("scroll"))),
                )
                .when_some(built, |root, (overlay, _)| {
                    root.child(overlay.child(self.pill_probe.marker()))
                })
        }
    }

    #[test]
    fn overlay_never_intercepts_mouse_clicks_or_scrolls() {
        deskpane_i18n::apply("en");
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| OverlayProbe {
            snapshot: sample_snapshot(),
            detail: StatsDetail::Normal,
            position: StatsPosition::BottomRight,
            video_size: Some((1920, 1080)),
            is_fullscreen: false,
            obstacle: None,
            cache: StatsOverlayCache::default(),
            pill_probe: LayoutProbe::default(),
            last_placement: None,
            canvas_events: Vec::new(),
        });
        cx.simulate_resize(size(px(1280.0), px(720.0)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let placement = view.read_with(cx, |s, _| s.last_placement.expect("overlay placed"));
        let target = point(
            px((placement.rect.x + placement.rect.width * 0.5) as f32),
            px((placement.rect.y + placement.rect.height * 0.5) as f32),
        );
        cx.simulate_mouse_down(target, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
        cx.simulate_event(ScrollEvent {
            position: target,
            delta: ScrollDelta::Lines(point(0.0, 1.0)),
            ..Default::default()
        });
        view.read_with(cx, |s, _| {
            assert_eq!(s.canvas_events, ["down", "up", "scroll"]);
        });
    }

    #[test]
    fn all_six_positions_and_fullscreen_button_avoidance_stay_in_video_rect() {
        deskpane_i18n::apply("en");
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| OverlayProbe {
            snapshot: sample_snapshot(),
            detail: StatsDetail::Normal,
            position: StatsPosition::BottomRight,
            video_size: Some((1920, 1080)),
            is_fullscreen: true,
            obstacle: Some(Bounds::new(
                point(px(1560.0), px(848.0)),
                size(px(40.0), px(40.0)),
            )),
            cache: StatsOverlayCache::default(),
            pill_probe: LayoutProbe::default(),
            last_placement: None,
            canvas_events: Vec::new(),
        });
        // Pillarboxed: 16:9 inside 1800x900 -> video sits at x: 100..1700, y: 0..900.
        cx.simulate_resize(size(px(1800.0), px(900.0)));
        for position in StatsPosition::ALL {
            for detail in [
                StatsDetail::Minimal,
                StatsDetail::Normal,
                StatsDetail::Detailed,
            ] {
                view.update(cx, |s, cx| {
                    s.position = position;
                    s.detail = detail;
                    cx.notify();
                });
                cx.update(|window, cx| window.draw(cx).clear(cx));
                let placement =
                    view.read_with(cx, |s, _| s.last_placement.expect("overlay placed"));
                // Strictly inside actual video x-bounds (100..1700) and y-bounds (0..900).
                assert!(
                    placement.rect.x >= 100.0 && placement.rect.x + placement.rect.width <= 1700.0,
                    "{position:?} {detail:?}: {:?}",
                    placement.rect
                );
                assert!(
                    placement.rect.y >= 0.0 && placement.rect.y + placement.rect.height <= 900.0,
                    "{position:?} {detail:?}: {:?}",
                    placement.rect
                );
                if position == StatsPosition::BottomRight {
                    assert!(
                        placement.avoided_obstacle,
                        "BottomRight should move aside for obstacle at BottomRight"
                    );
                }
            }
        }
    }

    #[test]
    fn switching_mode_and_position_updates_preferences_immediately() {
        deskpane_i18n::apply("en");
        let dir = tempfile::tempdir().unwrap();
        let store = crate::model::store::ClientPrefsStore::new(dir.path().join("prefs.json"));
        let mut prefs = store.load();
        prefs.local_preview = Some(Default::default());

        let p = prefs.profile_mut(None);
        assert_eq!(p.stats_mode(), StatsMode::Off);
        p.set_stats_mode(StatsMode::Normal);
        p.set_stats_position(StatsPosition::BottomCenter);
        assert_eq!(p.stats_mode(), StatsMode::Normal);
        assert_eq!(p.stats_position(), StatsPosition::BottomCenter);
        store.save(&prefs).unwrap();

        let loaded = store.load();
        assert_eq!(loaded.profile(None).stats_mode(), StatsMode::Normal);
        assert_eq!(
            loaded.profile(None).stats_position(),
            StatsPosition::BottomCenter
        );
    }

    #[test]
    fn horizontal_overlay_wraps_without_overflowing_narrow_video_frame() {
        deskpane_i18n::apply("en");
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| OverlayProbe {
            snapshot: sample_snapshot(),
            detail: StatsDetail::Normal,
            position: StatsPosition::BottomCenter,
            video_size: Some((1920, 1080)),
            is_fullscreen: false,
            obstacle: None,
            cache: StatsOverlayCache::default(),
            pill_probe: LayoutProbe::default(),
            last_placement: None,
            canvas_events: Vec::new(),
        });

        // Wide window: single horizontal line.
        cx.simulate_resize(size(px(1280.0), px(720.0)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let wide_rect = view.read_with(cx, |s, _| s.last_placement.unwrap().rect);

        // Narrow window: wraps onto multiple rows without exceeding canvas width.
        cx.simulate_resize(size(px(240.0), px(400.0)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let narrow_rect = view.read_with(cx, |s, _| s.last_placement.unwrap().rect);
        assert!(narrow_rect.width <= 240.0);
        assert!(narrow_rect.x >= 0.0 && narrow_rect.x + narrow_rect.width <= 240.0);
        assert!(narrow_rect.height > wide_rect.height);
    }

    struct ControlsAndOverlayProbe {
        store: crate::model::store::ClientPrefsStore,
        prefs: crate::model::store::ClientPrefsData,
        snapshot: StatsSnapshot,
        cache: StatsOverlayCache,
        controls_probe: LayoutProbe,
        last_placement: Option<OverlayPlacement>,
    }

    impl Render for ControlsAndOverlayProbe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let vp = window.viewport_size();
            let canvas_size = SizeF {
                width: f64::from(vp.width).max(1.0),
                height: f64::from(vp.height).max(1.0),
            };
            let p = self.prefs.profile(None);
            let mode = p.stats_mode();
            let position = p.stats_position();
            let built = mode.detail().and_then(|detail| {
                build_overlay(
                    OverlayRenderArgs {
                        snapshot: &self.snapshot,
                        detail,
                        position,
                        canvas_size,
                        video_size: Some((1920, 1080)),
                        scale_mode: ScaleMode::FitWindow,
                        titlebar_offset: 0.0,
                        is_fullscreen: false,
                        obstacle: None,
                    },
                    &mut self.cache,
                    window,
                )
            });
            self.last_placement = built.as_ref().map(|(_, pl)| *pl);
            div()
                .relative()
                .size_full()
                .when_some(built, |root, (overlay, _)| root.child(overlay))
                .child(
                    div()
                        .absolute()
                        .left(px(16.0))
                        .top(px(16.0))
                        .w(px(308.0))
                        .child(div().relative().child(self.controls_probe.marker()).child(
                            build_controls(
                                mode,
                                position,
                                cx,
                                |this, next, cx| {
                                    this.prefs.profile_mut(None).set_stats_mode(next);
                                    this.store.save(&this.prefs).unwrap();
                                    cx.notify();
                                },
                                |this, pos, cx| {
                                    this.prefs.profile_mut(None).set_stats_position(pos);
                                    this.store.save(&this.prefs).unwrap();
                                    cx.notify();
                                },
                            ),
                        )),
                )
        }
    }

    #[test]
    fn control_center_clicks_immediately_update_overlay_and_persist() {
        deskpane_i18n::apply("en");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client_prefs.json");
        let store = crate::model::store::ClientPrefsStore::new(path.clone());
        let mut prefs = store.load();
        prefs.local_preview = Some(Default::default());

        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| ControlsAndOverlayProbe {
            store: crate::model::store::ClientPrefsStore::new(path.clone()),
            prefs,
            snapshot: sample_snapshot(),
            cache: StatsOverlayCache::default(),
            controls_probe: LayoutProbe::default(),
            last_placement: None,
        });
        cx.simulate_resize(size(px(1280.0), px(720.0)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // Starts Off -> no overlay rendered.
        view.read_with(cx, |s, _| assert!(s.last_placement.is_none()));

        let box_bounds = view.read_with(cx, |s, _| s.controls_probe.bounds());
        let mode_y = box_bounds.top() + px(35.0);
        // Click 3rd button ("Normal", x around 62% of 308px width).
        cx.simulate_click(
            point(box_bounds.left() + px(190.0), mode_y),
            Modifiers::none(),
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let normal_br = view.read_with(cx, |s, _| {
            assert_eq!(s.prefs.profile(None).stats_mode(), StatsMode::Normal);
            s.last_placement.expect("overlay appears immediately")
        });
        assert_eq!(normal_br.anchor, StatsPosition::BottomRight);
        assert_eq!(store.load().profile(None).stats_mode(), StatsMode::Normal);

        // Position selector is now visible; click BottomCenter (row 2, middle column).
        let expanded = view.read_with(cx, |s, _| s.controls_probe.bounds());
        let bottom_row_y = expanded.bottom() - px(13.0);
        let center_x = expanded.left() + expanded.size.width / 2.0;
        cx.simulate_click(point(center_x, bottom_row_y), Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let normal_bc = view.read_with(cx, |s, _| {
            assert_eq!(
                s.prefs.profile(None).stats_position(),
                StatsPosition::BottomCenter
            );
            s.last_placement.expect("overlay moved immediately")
        });
        assert_eq!(normal_bc.anchor, StatsPosition::BottomCenter);
        assert_eq!(
            store.load().profile(None).stats_position(),
            StatsPosition::BottomCenter
        );

        // Click 4th mode button ("Detailed") -> height grows immediately.
        cx.simulate_click(
            point(box_bounds.left() + px(270.0), mode_y),
            Modifiers::none(),
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let detailed = view.read_with(cx, |s, _| {
            assert_eq!(s.prefs.profile(None).stats_mode(), StatsMode::Detailed);
            s.last_placement.expect("detailed overlay rendered")
        });
        assert!(detailed.rect.height > normal_bc.rect.height);

        // Click 1st mode button ("Off") -> overlay disappears immediately.
        cx.simulate_click(
            point(box_bounds.left() + px(35.0), mode_y),
            Modifiers::none(),
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(cx, |s, _| {
            assert_eq!(s.prefs.profile(None).stats_mode(), StatsMode::Off);
            assert!(s.last_placement.is_none());
        });
        assert_eq!(store.load().profile(None).stats_mode(), StatsMode::Off);
    }
}
