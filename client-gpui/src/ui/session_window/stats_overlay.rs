//! Performance stats overlay rendering and Control Center selector for SessionWindowView.
use deskpane_i18n as tr;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{BANNER_HEIGHT, BANNER_TOP, SessionWindowView, Surface, hud_choice};
use crate::model::stats_overlay::{
    BORDER_WIDTH, FlushEdges, HORIZONTAL_PAD_Y, SafeAreaInput, StatsDetail, StatsMode,
    StatsPosition, StatsSnapshot, VERTICAL_GAP, VERTICAL_PAD_X, VERTICAL_PAD_Y,
    choose_horizontal_layout, estimate_vertical_size, minimal_visible_count, place_overlay,
    safe_overlay_bounds,
};
use crate::model::viewport::{RectF, SizeF};

const FONT_SIZE: f32 = 12.0;
const LINE_HEIGHT: f32 = 16.0;
// Fits the detailed row across a 1512 pt display in every language.
const DENSE_FONT_SIZE: f32 = 10.5;
const DENSE_LINE_HEIGHT: f32 = 15.0;
const SHADOW_PAD: f32 = 2.0;
const CORNER_RADIUS: f32 = 7.0;

const OVERLAY_BG: u32 = 0x06080D45;
const OVERLAY_BORDER: u32 = 0xFFFFFF2E;
const TEXT_FG: u32 = 0xFFFFFF;
const TEXT_STROKE: u32 = 0x000000FF;
const TEXT_CORNER: u32 = 0x000000AD;

/// Shaped item widths, reused across video frames between the 1-second samples.
///
/// Within one level, position and language a width only ever grows. Changing
/// numbers therefore never move the other items, shrink the box, or switch
/// back and forth between one row and several.
#[derive(Default)]
pub(super) struct StatsOverlayCache {
    key: Option<(StatsDetail, StatsPosition, tr::Language)>,
    snapshot: Option<StatsSnapshot>,
    banner_text: Option<(String, f64)>,
    items: Vec<SharedString>,
    #[cfg(target_os = "macos")]
    notch: Option<RectF>,
    widths: Vec<f32>,
    #[cfg(test)]
    pill: super::tests::LayoutProbe,
}

impl StatsOverlayCache {
    fn measure(
        &mut self,
        detail: StatsDetail,
        position: StatsPosition,
        snapshot: &StatsSnapshot,
        font_size: f32,
        window: &Window,
    ) {
        let key = Some((detail, position, tr::current()));
        if self.key == key && self.snapshot.as_ref() == Some(snapshot) {
            return;
        }
        self.snapshot = Some(*snapshot);
        let items: Vec<SharedString> = snapshot.items(detail).into_iter().map(Into::into).collect();
        if self.key != key || self.items.len() != items.len() {
            self.key = key;
            self.items.clear();
            self.widths = vec![0.0; items.len()];
        }
        if self.items != items {
            let mut font = window.text_style().font();
            font.weight = FontWeight::MEDIUM;
            for (width, line) in self.widths.iter_mut().zip(&items) {
                let run = TextRun {
                    len: line.len(),
                    font: font.clone(),
                    ..Default::default()
                };
                let shaped = window.text_system().shape_line(
                    line.clone(),
                    px(font_size),
                    &[run],
                    None,
                );
                *width = width.max(f32::from(shaped.width).ceil() + SHADOW_PAD);
            }
            self.items = items;
        }
    }
}

pub(super) enum Banner<'a> {
    Connecting(&'a str),
    Toast(&'a str, bool),
}

impl Banner<'_> {
    fn width(&self, cached: &mut Option<(String, f64)>, window: &Window) -> f64 {
        let (text, buttons) = match *self {
            Self::Connecting(text) => (text, 0.),
            Self::Toast(text, retry) => {
                let retry = if retry {
                    30. + text_width(tr::retry(), 12., FontWeight::MEDIUM, window)
                } else {
                    0.
                };
                (text, 24. + retry) // dismiss icon and gap
            }
        };
        let width = match cached {
            Some((last, width)) if last == text => *width,
            _ => {
                let width = text_width(text, 13., FontWeight::NORMAL, window);
                *cached = Some((text.to_owned(), width));
                width
            }
        };
        // top_banner: padding and border, status dot, gap, text and buttons.
        30. + 7. + 10. + width + buttons
    }
}

fn overlaps_banner(rect: RectF, left: f64, width: f64) -> bool {
    rect.y < f64::from(BANNER_TOP + BANNER_HEIGHT)
        && rect.y + rect.height > f64::from(BANNER_TOP)
        && rect.x < left + width && rect.x + rect.width > left
}

pub(super) struct OverlayRenderArgs<'a> {
    pub snapshot: &'a StatsSnapshot,
    pub detail: StatsDetail,
    pub position: StatsPosition,
    pub canvas_size: SizeF,
    pub titlebar_offset: f64,
    pub is_fullscreen: bool,
    pub banner: Option<Banner<'a>>,
    pub picture_hint: Option<&'a str>,
    pub obstacle: Option<Bounds<Pixels>>,
}

/// Paint a one-pixel outline without changing text measurement or wrapping.
/// Softer diagonal copies close gaps around curves on bright backgrounds.
fn outlined_text(text: SharedString, nowrap: bool) -> Div {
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
        .child(layer(-1.0, -1.0, TEXT_CORNER))
        .child(layer(1.0, -1.0, TEXT_CORNER))
        .child(layer(-1.0, 1.0, TEXT_CORNER))
        .child(layer(1.0, 1.0, TEXT_CORNER))
        .child(layer(-1.0, 0.0, TEXT_STROKE))
        .child(layer(1.0, 0.0, TEXT_STROKE))
        .child(layer(0.0, -1.0, TEXT_STROKE))
        .child(layer(0.0, 1.0, TEXT_STROKE))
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

/// Platform safe bounds in canvas coordinates, including macOS camera-notch
/// screen safe-area insets when a fullscreen window extends behind the notch.
impl StatsOverlayCache {
    pub(super) fn invalidate_screen(&mut self) {
        #[cfg(target_os = "macos")]
        { self.notch = None; }
    }

    fn window_safe_in_canvas(&mut self, window: &Window, titlebar_offset: f64, fullscreen: bool) -> RectF {
        let base = bounds_to_rect(window.fully_visible_bounds(), titlebar_offset);
        if !fullscreen {
            return base;
        }
        #[cfg(target_os = "macos")]
        {
            let notch = self.notch.get_or_insert_with(|| fullscreen_safe_bounds(window));
            crate::model::stats_overlay::intersect_rect(base, RectF {
                y: notch.y - titlebar_offset, ..*notch
            })
        }
        #[cfg(not(target_os = "macos"))]
        base
    }
}

#[cfg(target_os = "macos")]
fn fullscreen_safe_bounds(window: &Window) -> RectF {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    unsafe extern "C" {
        fn dp_mac_window_safe_insets(
            view: *mut std::ffi::c_void,
            top: *mut f64,
            left: *mut f64,
            bottom: *mut f64,
            right: *mut f64,
        );
    }
    let (mut top, mut left, mut bottom, mut right) = (0.0, 0.0, 0.0, 0.0);
    if let Ok(handle) = HasWindowHandle::window_handle(window)
        && let RawWindowHandle::AppKit(appkit) = handle.as_raw()
    {
        // SAFETY: synchronous UI-thread call with the window’s borrowed NSView.
        unsafe {
            dp_mac_window_safe_insets(
                appkit.ns_view.as_ptr(),
                &mut top,
                &mut left,
                &mut bottom,
                &mut right,
            );
        }
    }
    let vp = window.viewport_size();
    RectF {
        x: left,
        y: top,
        width: (f64::from(vp.width) - left - right).max(0.0),
        height: (f64::from(vp.height) - top - bottom).max(0.0),
    }
}

fn text_width(line: &str, font_size: f32, weight: FontWeight, window: &Window) -> f64 {
    let mut font = window.text_style().font();
    font.weight = weight;
    let run = TextRun {
        len: line.len(),
        font,
        ..Default::default()
    };
    let shaped = window.text_system().shape_line(
        SharedString::from(line.to_owned()),
        px(font_size),
        &[run],
        None,
    );
    f64::from(shaped.width).ceil()
}

/// Applies rounded corners and borders only on the inward-facing sides of the overlay.
fn apply_flush_chrome(mut pill: Div, flush: FlushEdges) -> Div {
    let r = px(CORNER_RADIUS);
    if !flush.top && !flush.left {
        pill = pill.rounded_tl(r);
    }
    if !flush.top && !flush.right {
        pill = pill.rounded_tr(r);
    }
    if !flush.bottom && !flush.left {
        pill = pill.rounded_bl(r);
    }
    if !flush.bottom && !flush.right {
        pill = pill.rounded_br(r);
    }
    if !flush.top {
        pill = pill.border_t_1();
    }
    if !flush.right {
        pill = pill.border_r_1();
    }
    if !flush.bottom {
        pill = pill.border_b_1();
    }
    if !flush.left {
        pill = pill.border_l_1();
    }
    pill
}

/// Builds the non-occluding stats overlay element inside the visible video frame.
/// Returns `None` when the usable video area is empty.
pub(super) fn render_overlay(
    args: OverlayRenderArgs<'_>,
    cache: &mut StatsOverlayCache,
    window: &Window,
) -> Option<Div> {
    let safe_win = cache.window_safe_in_canvas(window, args.titlebar_offset, args.is_fullscreen);
    let area_input = SafeAreaInput {
        canvas_size: args.canvas_size,
        window_safe_in_canvas: safe_win,
        top_banner_bottom: None,
    };
    let (edge_rect, safe_rect) = safe_overlay_bounds(area_input);
    if safe_rect.width < 16.0 || safe_rect.height < 16.0 {
        return None;
    }

    let horizontal = args.position.is_horizontal();
    let (font_size, line_height) = if horizontal && args.detail == StatsDetail::Detailed {
        (DENSE_FONT_SIZE, DENSE_LINE_HEIGHT)
    } else {
        (FONT_SIZE, LINE_HEIGHT)
    };
    cache.measure(args.detail, args.position, args.snapshot, font_size, window);
    let mut items = cache.items.as_slice();

    // In Minimal mode, drop secondary items when the available width is too narrow,
    // keeping only the most important metric (displayed FPS).
    let mut widths = cache.widths.as_slice();
    let (compact_item, compact_width);
    if args.detail == StatsDetail::Minimal {
        let keep = minimal_visible_count(widths, safe_rect.width as f32, horizontal);
        items = &items[..keep];
        widths = &widths[..keep];
        if items.len() == 1 {
            let pad = if horizontal {
                crate::model::stats_overlay::HORIZONTAL_TIGHT_PAD_X * 2.0 + BORDER_WIDTH * 2.0
            } else {
                VERTICAL_PAD_X * 2.0 + BORDER_WIDTH * 2.0
            };
            if widths[0] + pad > safe_rect.width as f32 {
                let compact = args.snapshot.minimal_compact_item();
                compact_width = [text_width(&compact, font_size, FontWeight::MEDIUM, window) as f32 + SHADOW_PAD];
                compact_item = [compact.into()];
                widths = &compact_width;
                items = &compact_item;
            }
        }
    }

    let initial_size = if horizontal {
        choose_horizontal_layout(widths, line_height, safe_rect.width as f32).estimated_size
    } else {
        estimate_vertical_size(widths, line_height, safe_rect.width as f32)
    };
    let obstacle = args
        .obstacle
        .map(|b| bounds_to_rect(b, args.titlebar_offset));
    let mut placement = place_overlay(safe_rect, initial_size, args.position, obstacle);
    if placement.anchor.is_top() {
        let rect = placement.rect;
        let covered = args.banner.is_some_and(|banner| {
            let width = banner.width(&mut cache.banner_text, window);
            overlaps_banner(rect, (args.canvas_size.width - width) / 2., width)
        }) || args.picture_hint.is_some_and(|message| {
            let width = 24. + text_width(message, 13., FontWeight::NORMAL, window);
            overlaps_banner(rect, 16., width)
        });
        if covered {
            let (_, below) = safe_overlay_bounds(SafeAreaInput {
                top_banner_bottom: Some(f64::from(BANNER_TOP + BANNER_HEIGHT)),
                ..area_input
            });
            placement = place_overlay(below, initial_size, args.position, obstacle);
        }
    }
    let slot = placement.slot;
    if slot.width < 16.0 || slot.height < 16.0 {
        return None;
    }

    let slot_w = slot.width as f32;
    let flush = FlushEdges::between(placement.rect, edge_rect);
    let mut pill = apply_flush_chrome(
        div()
            .flex_none()
            .max_h_full()
            .overflow_hidden()
            .border_color(rgba(OVERLAY_BORDER))
            .bg(rgba(OVERLAY_BG))
            .text_size(px(font_size))
            .line_height(px(line_height))
            .font_weight(FontWeight::MEDIUM),
        flush,
    );
    #[cfg(test)]
    {
        pill = pill.child(cache.pill.marker());
    }

    if horizontal {
        let layout = choose_horizontal_layout(widths, line_height, slot_w);
        let nowrap = !layout.wrap;
        pill = pill
            .w(px(layout.estimated_size.width as f32))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .px(px(layout.pad_x))
            .py(px(HORIZONTAL_PAD_Y))
            .gap_x(px(layout.gap))
            .gap_y(px(VERTICAL_GAP))
            .when(layout.wrap, |el| el.flex_wrap())
            .children(items.iter().cloned().zip(widths).map(|(item, width)| {
                div()
                    .w(px(*width))
                    .max_w_full()
                    .flex_none()
                    .child(outlined_text(item, nowrap))
            }));
    } else {
        pill = pill
            .w(px(
                estimate_vertical_size(widths, line_height, slot_w).width as f32,
            ))
            .flex()
            .flex_col()
            .items_start()
            .px(px(VERTICAL_PAD_X))
            .py(px(VERTICAL_PAD_Y))
            .gap_y(px(VERTICAL_GAP))
            .children(items.iter().cloned().map(|item| outlined_text(item, false)));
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
    } else if placement.anchor.is_bottom() {
        container.items_end()
    } else {
        container.items_center()
    };

    Some(container.child(pill))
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

    let pos_choice = |id: (&'static str, usize), pos: StatsPosition| {
        let label = pos.label();
        hud_choice(
            id,
            format!("{} · {label}", tr::stats_position()),
            label,
            position == pos,
        )
        .on_click(cx.listener(move |this, _, _, cx| on_position(this, pos, cx)))
    };

    let pos_row = |row_id: &'static str, row: [StatsPosition; 3]| {
        div()
            .flex()
            .gap(px(4.0))
            .children(row.into_iter().enumerate().map(|(index, pos)| pos_choice((row_id, index), pos)))
    };

    let mid_row = div()
        .flex()
        .gap(px(4.0))
        .child(pos_choice(("hud-stats-pos-mid", 0), StatsPosition::LeftCenter))
        .child(div().flex_1())
        .child(pos_choice(("hud-stats-pos-mid", 1), StatsPosition::RightCenter));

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
            .child(mid_row)
            .child(pos_row("hud-stats-pos-bottom", StatsPosition::BOTTOM_ROW))
        })
}

#[cfg(test)]
mod tests {
    use super::super::{picture_hint, render_picture_hint, tests::LayoutProbe, top_banner};
    use super::*;
    use crate::model::stats_overlay::tests::{large_snapshot, lock_language, sample_snapshot};
    // `gpui_kit::*` also exports a `test` macro.
    use core::prelude::v1::test;
    use gpui_kit::{TestAppContext, VisualTestContext};

    struct OverlayProbe {
        snapshot: StatsSnapshot,
        detail: StatsDetail,
        position: StatsPosition,
        is_fullscreen: bool,
        obstacle: Option<Bounds<Pixels>>,
        capsule: Option<LayoutProbe>,
        message: &'static str,
        cache: StatsOverlayCache,
        canvas_events: Vec<&'static str>,
    }

    impl OverlayProbe {
        fn new(detail: StatsDetail, position: StatsPosition) -> Self {
            Self {
                snapshot: sample_snapshot(),
                detail,
                position,
                is_fullscreen: false,
                obstacle: None,
                capsule: None,
                message: "Remote input paused",
                cache: Default::default(),
                canvas_events: Vec::new(),
            }
        }
    }

    impl Render for OverlayProbe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let vp = window.viewport_size();
            let overlay = render_overlay(
                OverlayRenderArgs {
                    snapshot: &self.snapshot,
                    detail: self.detail,
                    position: self.position,
                    canvas_size: SizeF {
                        width: f64::from(vp.width),
                        height: f64::from(vp.height),
                    },
                    titlebar_offset: 0.0,
                    is_fullscreen: self.is_fullscreen,
                    banner: self.capsule.as_ref().map(|_| Banner::Toast(self.message, false)),
                    picture_hint: None,
                    obstacle: self.obstacle,
                },
                &mut self.cache,
                window,
            );
            div()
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
                .children(overlay)
                .when_some(self.capsule.as_ref(), |root, capsule| {
                    root.child(top_banner(
                        div().child(capsule.marker())
                            .child(super::super::status_dot(0, 7.))
                            .child(self.message)
                            .child(div().size(px(14.))),
                    ))
                })
        }
    }

    type Probe<'a> = (Entity<OverlayProbe>, &'a mut VisualTestContext);

    fn open(app: &mut TestAppContext, detail: StatsDetail, position: StatsPosition) -> Probe<'_> {
        app.update(gpui_kit::init);
        app.add_window_view(|_, _| OverlayProbe::new(detail, position))
    }

    /// Applies a change, redraws, and returns where the overlay box was painted.
    fn paint((view, cx): &mut Probe<'_>, change: impl FnOnce(&mut OverlayProbe)) -> Bounds<Pixels> {
        view.update(*cx, |s, cx| {
            change(s);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(*cx, |s, _| s.cache.pill.bounds())
    }

    fn near(a: Pixels, b: f32) -> bool {
        (f32::from(a) - b).abs() < 1.5
    }

    #[test]
    fn overlay_never_intercepts_mouse_clicks_or_scrolls() {
        let _language = lock_language();
        let mut app = TestAppContext::single();
        let mut probe = open(&mut app, StatsDetail::Normal, StatsPosition::BottomRight);
        probe.1.simulate_resize(size(px(1280.0), px(720.0)));
        let target = paint(&mut probe, |_| {}).center();
        let (view, cx) = probe;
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

    #[cfg(target_os = "macos")]
    #[test]
    fn windowed_canvas_ignores_fullscreen_insets_after_crossing_displays() {
        let mut app = TestAppContext::single();
        let mut probe = open(&mut app, StatsDetail::Normal, StatsPosition::TopRight);
        probe.1.simulate_resize(size(px(1000.), px(600.)));
        let pill = paint(&mut probe, |s| {
            s.cache.notch = Some(RectF { x: 0., y: 38., width: 800., height: 562. });
            s.is_fullscreen = false;
        });
        assert!(near(pill.top(), 0.) && near(pill.right(), 1000.));
        let pill = paint(&mut probe, |s| s.is_fullscreen = true);
        assert!(near(pill.top(), 38.) && near(pill.right(), 800.));
        let pill = paint(&mut probe, |s| s.cache.invalidate_screen());
        assert!(near(pill.top(), 0.) && near(pill.right(), 1000.));
    }

    #[test]
    fn painted_box_sits_at_each_position_and_avoids_the_fullscreen_button() {
        let _language = lock_language();
        let mut app = TestAppContext::single();
        let mut probe = open(&mut app, StatsDetail::Normal, StatsPosition::BottomRight);
        // A 16:9 source would have pillarboxes and letterboxes respectively.
        for (w, h) in [(1200., 900.), (1800., 900.)] {
            probe.1.simulate_resize(size(px(w), px(h)));
            for detail in [StatsDetail::Minimal, StatsDetail::Normal, StatsDetail::Detailed] {
                for position in StatsPosition::ALL {
                    let pill = paint(&mut probe, |s| { s.position = position; s.detail = detail; });
                    let horizontal = if position.is_left() {
                        near(pill.left(), 0.)
                    } else if position.is_right() {
                        near(pill.right(), w)
                    } else {
                        near(pill.center().x, w / 2.)
                    };
                    let vertical = if position.is_top() {
                        near(pill.top(), 0.)
                    } else if position.is_bottom() {
                        near(pill.bottom(), h)
                    } else {
                        near(pill.center().y, h / 2.)
                    };
                    assert!(horizontal && vertical, "{detail:?} {position:?}: {pill:?}");
                }
            }
        }

        let button = Bounds::new(point(px(1740.0), px(848.0)), size(px(40.0), px(40.0)));
        let dodged = paint(&mut probe, |s| {
            s.position = StatsPosition::BottomRight;
            s.is_fullscreen = true;
            s.obstacle = Some(button);
        });
        assert!(!dodged.intersects(&button), "{dodged:?}");
    }

    #[test]
    fn painted_row_wraps_only_when_narrow_and_never_moves_with_the_numbers() {
        let _language = lock_language();
        let mut app = TestAppContext::single();
        let mut probe = open(&mut app, StatsDetail::Normal, StatsPosition::BottomCenter);
        probe.1.simulate_resize(size(px(1280.0), px(720.0)));
        let small = paint(&mut probe, |_| {});
        assert!(small.size.height < px(LINE_HEIGHT * 2.0), "{small:?}");

        let large = paint(&mut probe, |s| s.snapshot = large_snapshot());
        assert!(large.size.width > small.size.width);
        assert_eq!(large.size.height, small.size.height);
        assert_eq!(paint(&mut probe, |s| s.snapshot = sample_snapshot()), large);

        probe.1.simulate_resize(size(px(190.0), px(400.0)));
        let narrow = paint(&mut probe, |_| {});
        assert!(
            narrow.left() >= px(0.0) && narrow.right() <= px(190.0),
            "{narrow:?}"
        );
        assert!(narrow.size.height > px(LINE_HEIGHT * 2.0), "{narrow:?}");
        // Still several rows once the numbers shrink again.
        for snapshot in [large_snapshot(), sample_snapshot()] {
            assert_eq!(paint(&mut probe, |s| s.snapshot = snapshot), narrow);
        }
    }

    #[test]
    fn painted_top_center_box_stays_clear_of_session_hints() {
        let _language = lock_language();
        let mut app = TestAppContext::single();
        let mut probe = open(&mut app, StatsDetail::Minimal, StatsPosition::TopCenter);
        for (w, h) in [(1512.0, 851.0), (800.0, 450.0), (480.0, 270.0)] {
            probe.1.simulate_resize(size(px(w), px(h)));
            for detail in [
                StatsDetail::Minimal,
                StatsDetail::Normal,
                StatsDetail::Detailed,
            ] {
                let alone = paint(&mut probe, |s| {
                    s.detail = detail;
                    s.capsule = None;
                });
                assert!(near(alone.top(), 0.0), "{detail:?}: {alone:?}");
                let moved = paint(&mut probe, |s| s.capsule = Some(Default::default()));
                let hint = probe
                    .0
                    .read_with(probe.1, |s, _| s.capsule.as_ref().unwrap().bounds());
                assert!(
                    moved.top() > hint.bottom(),
                    "{detail:?}: {moved:?} {hint:?}"
                );
                assert!(near(moved.center().x, w / 2.0), "{detail:?}: {moved:?}");
            }
        }
    }

    #[test]
    fn top_corners_move_only_when_the_centered_toast_overlaps() {
        let _language = lock_language();
        let mut app = TestAppContext::single();
        let mut probe = open(&mut app, StatsDetail::Detailed, StatsPosition::TopLeft);
        for width in [800., 1000., 1440.] {
            probe.1.simulate_resize(size(px(width), px(700.)));
            for position in [StatsPosition::TopLeft, StatsPosition::TopRight] {
                for message in ["OK", tr::displays_changed_input_paused()] {
                    let pill = paint(&mut probe, |s| {
                        s.position = position;
                        s.message = message;
                        s.capsule = Some(Default::default());
                    });
                    let toast = probe.0.read_with(probe.1, |s, _| s.capsule.as_ref().unwrap().bounds());
                    let overlap = pill.left() < toast.right() && pill.right() > toast.left();
                    assert_eq!(pill.top() > toast.bottom(), overlap, "{message}: {pill:?} {toast:?}");
                    assert!(!pill.intersects(&toast));
                    if !overlap {
                        assert!(near(pill.top(), 0.));
                    }
                }
            }
        }
    }

    #[test]
    fn minimal_mode_stays_single_row_by_dropping_latency_when_narrow() {
        let _language = lock_language();
        let mut app = TestAppContext::single();
        let mut probe = open(&mut app, StatsDetail::Minimal, StatsPosition::TopCenter);
        probe.1.simulate_resize(size(px(1280.0), px(720.0)));
        let wide = paint(&mut probe, |_| {});
        assert!(wide.size.height < px(LINE_HEIGHT * 2.0), "{wide:?}");

        // Narrow window where both "Display 60 fps" and "Latency 18 ms" cannot fit on one row.
        probe.1.simulate_resize(size(px(150.0), px(400.0)));
        let narrow = paint(&mut probe, |_| {});
        assert!(narrow.size.width < wide.size.width, "{narrow:?} vs {wide:?}");
        assert!(
            narrow.size.height < px(LINE_HEIGHT * 2.0),
            "minimal mode should drop secondary items rather than wrap: {narrow:?}"
        );
    }

    /// The other tests use a placeholder font. Only real glyph widths can show
    /// that the detailed row fits a 1512 pt MacBook display.
    #[cfg(target_os = "macos")]
    #[test]
    fn detailed_row_fits_a_macbook_display_in_every_language() {
        use ::gpui::HeadlessAppContext;
        let _language = lock_language();
        let mut app = HeadlessAppContext::with_platform(
            std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
            std::sync::Arc::new(()),
            || Ok(None),
        );
        app.update(gpui_kit::init);
        let window = app
            .open_window(size(px(1512.0), px(982.0)), |_, cx| {
                cx.new(|_| OverlayProbe::new(StatsDetail::Detailed, StatsPosition::BottomCenter))
            })
            .unwrap();
        for language in ["en", "zh-Hans", "zh-Hant"] {
            deskpane_i18n::apply(language);
            for position in [StatsPosition::BottomCenter, StatsPosition::BottomRight] {
                for snapshot in [sample_snapshot(), large_snapshot()] {
                    let pill = app
                        .update_window(window.into(), |view, window, cx| {
                            let view = view.downcast::<OverlayProbe>().unwrap();
                            view.update(cx, |s, cx| {
                                s.is_fullscreen = true;
                                s.position = position;
                                s.snapshot = snapshot;
                                cx.notify();
                            });
                            window.draw(cx).clear(cx);
                            view.read(cx).cache.pill.bounds()
                        })
                        .unwrap();
                    if position.is_horizontal() {
                        assert!(
                            pill.size.height < px(LINE_HEIGHT * 2.0),
                            "{language}: {pill:?}"
                        );
                    } else {
                        assert!(pill.size.width < px(250.0), "{language}: {pill:?}");
                    }
                }
            }
        }
    }

    struct ControlsProbe {
        store: crate::model::store::ClientPrefsStore,
        prefs: crate::model::store::ClientPrefsData,
        cache: StatsOverlayCache,
        controls: LayoutProbe,
        holding: bool,
        delayed: bool,
        hint: LayoutProbe,
        shown: bool,
    }

    impl ControlsProbe {
        fn new(path: std::path::PathBuf) -> Self {
            let store = crate::model::store::ClientPrefsStore::new(path);
            let mut prefs = store.load();
            prefs.local_preview = Some(Default::default());
            Self {
                store,
                prefs,
                cache: Default::default(),
                controls: Default::default(),
                holding: false,
                delayed: false,
                hint: Default::default(),
                shown: false,
            }
        }
    }

    impl Render for ControlsProbe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let vp = window.viewport_size();
            let profile = self.prefs.profile(None);
            let (mode, position) = (profile.stats_mode(), profile.stats_position());
            let hint = picture_hint(self.holding, self.delayed);
            let overlay = mode.detail().and_then(|detail| {
                render_overlay(
                    OverlayRenderArgs {
                        snapshot: &sample_snapshot(),
                        detail,
                        position,
                        canvas_size: SizeF {
                            width: f64::from(vp.width),
                            height: f64::from(vp.height),
                        },
                        titlebar_offset: 0.0,
                        is_fullscreen: false,
                        banner: None,
                        picture_hint: hint,
                        obstacle: None,
                    },
                    &mut self.cache,
                    window,
                )
            });
            self.shown = overlay.is_some();
            let root = div().size_full().children(overlay);
            if let Some(text) = hint {
                return root.child(render_picture_hint(text).child(self.hint.marker()));
            }
            root.child(
                div()
                    .absolute()
                    .left(px(16.0))
                    .top(px(16.0))
                    .w(px(308.0))
                    .child(self.controls.marker())
                    .child(build_controls(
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
                    )),
            )
        }
    }

    #[test]
    fn picture_hints_keep_stats_clear_until_the_picture_recovers() {
        let _language = lock_language();
        let dir = tempfile::tempdir().unwrap();
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let path = dir.path().join("client_prefs.json");
        let (view, cx) = app.add_window_view(|_, _| ControlsProbe::new(path));
        assert_eq!(picture_hint(true, true), Some(tr::waiting_for_display()));
        // On a narrower canvas only the longer hint can reach the right corner.
        for (width, position) in [(1280., StatsPosition::TopLeft), (640., StatsPosition::TopRight)] {
            cx.simulate_resize(size(px(width), px(720.)));
            for (holding, delayed) in [(false, true), (true, true), (true, false), (false, false)] {
                for mode in StatsMode::ALL {
                    view.update(cx, |s, cx| {
                        let profile = s.prefs.profile_mut(None);
                        profile.set_stats_mode(mode);
                        profile.set_stats_position(position);
                        s.holding = holding;
                        s.delayed = delayed;
                        cx.notify();
                    });
                    cx.update(|window, cx| window.draw(cx).clear(cx));
                    view.read_with(cx, |s, _| {
                        assert_eq!(s.shown, mode != StatsMode::Off);
                        let hint = (holding || delayed).then(|| s.hint.bounds());
                        if !s.shown {
                            return;
                        }
                        let pill = s.cache.pill.bounds();
                        if let Some(hint) = hint.filter(|h| pill.left() < h.right()) {
                            assert!(pill.top() > hint.bottom(), "{mode:?} {pill:?} {hint:?}");
                        } else {
                            assert!(near(pill.top(), 0.), "{mode:?} {pill:?}");
                        }
                    });
                }
            }
        }
    }

    #[test]
    fn control_center_clicks_immediately_update_overlay_and_persist() {
        let _language = lock_language();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client_prefs.json");
        let store = crate::model::store::ClientPrefsStore::new(path.clone());
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| ControlsProbe::new(path));
        cx.simulate_resize(size(px(1280.0), px(720.0)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // Starts Off -> no overlay rendered.
        view.read_with(cx, |s, _| assert!(!s.shown));

        let box_bounds = view.read_with(cx, |s, _| s.controls.bounds());
        let mode_y = box_bounds.top() + px(35.0);
        // Click 3rd button ("Normal").
        cx.simulate_click(
            point(box_bounds.left() + px(190.0), mode_y),
            Modifiers::none(),
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let normal_br_pill = view.read_with(cx, |s, _| {
            assert_eq!(s.prefs.profile(None).stats_mode(), StatsMode::Normal);
            s.cache.pill.bounds()
        });
        assert!((f32::from(normal_br_pill.right()) - 1280.0).abs() < 1.5);
        assert!((f32::from(normal_br_pill.bottom()) - 720.0).abs() < 1.5);
        assert_eq!(store.load().profile(None).stats_mode(), StatsMode::Normal);

        // Position selector is now visible; click BottomCenter (row 2, middle column).
        let expanded = view.read_with(cx, |s, _| s.controls.bounds());
        let bottom_row_y = expanded.bottom() - px(13.0);
        let center_x = expanded.left() + expanded.size.width / 2.0;
        cx.simulate_click(point(center_x, bottom_row_y), Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let normal_bc_pill = view.read_with(cx, |s, _| {
            assert_eq!(
                s.prefs.profile(None).stats_position(),
                StatsPosition::BottomCenter
            );
            s.cache.pill.bounds()
        });
        assert!((f32::from(normal_bc_pill.center().x) - 640.0).abs() < 1.5);
        assert!(normal_bc_pill.size.height < normal_br_pill.size.height);
        assert_eq!(
            store.load().profile(None).stats_position(),
            StatsPosition::BottomCenter
        );

        // Click 4th mode button ("Detailed").
        cx.simulate_click(
            point(box_bounds.left() + px(270.0), mode_y),
            Modifiers::none(),
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let detailed_pill = view.read_with(cx, |s, _| {
            assert_eq!(s.prefs.profile(None).stats_mode(), StatsMode::Detailed);
            s.cache.pill.bounds()
        });
        assert!(detailed_pill.size.width > normal_bc_pill.size.width);

        // Click 1st mode button ("Off") -> overlay disappears immediately.
        cx.simulate_click(
            point(box_bounds.left() + px(35.0), mode_y),
            Modifiers::none(),
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(cx, |s, _| {
            assert_eq!(s.prefs.profile(None).stats_mode(), StatsMode::Off);
            assert!(!s.shown);
        });
        assert_eq!(store.load().profile(None).stats_mode(), StatsMode::Off);
    }
}
