//! Performance stats overlay preferences, content formatting, and safe layout math.
use deskpane_i18n as tr;
use serde::{Deserialize, Serialize};

use crate::model::state::ScaleMode;
use crate::model::store::{DevicePreferences, or_default};
use crate::model::viewport::{PointF, RectF, SizeF, effective_video_rect};
use crate::sync::AvSyncSnapshot;

pub const EDGE_MARGIN: f64 = 0.0;
pub const FULLSCREEN_CORNER_MARGIN: f64 = 0.0;
pub const AVOID_GAP: f64 = 8.0;

pub const HORIZONTAL_NORMAL_GAP: f32 = 14.0;
pub const HORIZONTAL_TIGHT_GAP: f32 = 7.0;
pub const HORIZONTAL_NORMAL_PAD_X: f32 = 10.0;
pub const HORIZONTAL_TIGHT_PAD_X: f32 = 7.0;
pub const HORIZONTAL_PAD_Y: f32 = 4.0;
const WRAP_SLACK: f32 = 4.0;
pub const VERTICAL_PAD_X: f32 = 8.0;
pub const VERTICAL_PAD_Y: f32 = 5.0;
pub const VERTICAL_GAP: f32 = 2.0;
pub const BORDER_WIDTH: f32 = 1.0;

/// Detail tier when the performance stats overlay is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StatsDetail {
    Minimal,
    #[default]
    Normal,
    Detailed,
}

impl StatsDetail {
    pub fn label(self) -> &'static str {
        match self {
            Self::Minimal => tr::stats_mode_minimal(),
            Self::Normal => tr::stats_mode_normal(),
            Self::Detailed => tr::stats_mode_detailed(),
        }
    }
}

/// Combined Control Center selector value for the stats overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsMode {
    Off,
    Minimal,
    Normal,
    Detailed,
}

impl StatsMode {
    pub const ALL: [Self; 4] = [Self::Off, Self::Minimal, Self::Normal, Self::Detailed];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => tr::off(),
            Self::Minimal => tr::stats_mode_minimal(),
            Self::Normal => tr::stats_mode_normal(),
            Self::Detailed => tr::stats_mode_detailed(),
        }
    }

    pub fn detail(self) -> Option<StatsDetail> {
        match self {
            Self::Off => None,
            Self::Minimal => Some(StatsDetail::Minimal),
            Self::Normal => Some(StatsDetail::Normal),
            Self::Detailed => Some(StatsDetail::Detailed),
        }
    }
}

/// Anchor position of the stats overlay inside the visible video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StatsPosition {
    TopLeft,
    TopCenter,
    TopRight,
    LeftCenter,
    RightCenter,
    BottomLeft,
    BottomCenter,
    #[default]
    BottomRight,
}

impl StatsPosition {
    pub const TOP_ROW: [Self; 3] = [Self::TopLeft, Self::TopCenter, Self::TopRight];
    pub const MID_ROW: [Self; 2] = [Self::LeftCenter, Self::RightCenter];
    pub const BOTTOM_ROW: [Self; 3] = [Self::BottomLeft, Self::BottomCenter, Self::BottomRight];
    pub const ALL: [Self; 8] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::LeftCenter,
        Self::RightCenter,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];

    pub fn is_horizontal(self) -> bool {
        matches!(self, Self::TopCenter | Self::BottomCenter)
    }

    pub fn is_top(self) -> bool {
        matches!(self, Self::TopLeft | Self::TopCenter | Self::TopRight)
    }

    pub fn is_bottom(self) -> bool {
        matches!(self, Self::BottomLeft | Self::BottomCenter | Self::BottomRight)
    }

    pub fn is_vertical_center(self) -> bool {
        matches!(self, Self::LeftCenter | Self::RightCenter)
    }

    pub fn is_left(self) -> bool {
        matches!(self, Self::TopLeft | Self::LeftCenter | Self::BottomLeft)
    }

    pub fn is_right(self) -> bool {
        matches!(self, Self::TopRight | Self::RightCenter | Self::BottomRight)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::TopLeft => tr::stats_pos_top_left(),
            Self::TopCenter => tr::stats_pos_top_center(),
            Self::TopRight => tr::stats_pos_top_right(),
            Self::LeftCenter => tr::stats_pos_left_center(),
            Self::RightCenter => tr::stats_pos_right_center(),
            Self::BottomLeft => tr::stats_pos_bottom_left(),
            Self::BottomCenter => tr::stats_pos_bottom_center(),
            Self::BottomRight => tr::stats_pos_bottom_right(),
        }
    }
}

/// Persisted overlay preferences per device.
/// Kept separate from `DevicePreferences::show_stats` so legacy configs with
/// `"showStats": true` automatically upgrade to enabled (`Normal`, `BottomRight`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StatsOverlayPreferences {
    #[serde(deserialize_with = "or_default")]
    pub level: StatsDetail,
    #[serde(deserialize_with = "or_default")]
    pub position: StatsPosition,
}

impl DevicePreferences {
    pub fn stats_mode(&self) -> StatsMode {
        if !self.show_stats {
            return StatsMode::Off;
        }
        match self.stats_overlay.level {
            StatsDetail::Minimal => StatsMode::Minimal,
            StatsDetail::Normal => StatsMode::Normal,
            StatsDetail::Detailed => StatsMode::Detailed,
        }
    }

    pub fn set_stats_mode(&mut self, mode: StatsMode) {
        match mode {
            StatsMode::Off => self.show_stats = false,
            StatsMode::Minimal => {
                self.show_stats = true;
                self.stats_overlay.level = StatsDetail::Minimal;
            }
            StatsMode::Normal => {
                self.show_stats = true;
                self.stats_overlay.level = StatsDetail::Normal;
            }
            StatsMode::Detailed => {
                self.show_stats = true;
                self.stats_overlay.level = StatsDetail::Detailed;
            }
        }
    }

    pub fn stats_position(&self) -> StatsPosition {
        self.stats_overlay.position
    }

    pub fn set_stats_position(&mut self, position: StatsPosition) {
        self.stats_overlay.position = position;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatsRoute {
    DirectIpv4,
    DirectIpv6,
    Relay,
    Other,
    #[default]
    Unknown,
}

impl StatsRoute {
    pub fn from_path(path: &str) -> Self {
        match path {
            "direct_ipv4" => Self::DirectIpv4,
            "direct_ipv6" => Self::DirectIpv6,
            "relay" => Self::Relay,
            "other" => Self::Other,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DirectIpv4 => tr::route_direct_v4(),
            Self::DirectIpv6 => tr::route_direct_v6(),
            Self::Relay => tr::route_relay(),
            Self::Other => tr::route_other(),
            Self::Unknown => tr::unknown(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatsTxSnapshot {
    pub mbps: f64,
    pub peak_mbps: f64,
    pub captured_fps: Option<f64>,
    pub sent_fps: Option<f64>,
    pub skips: u32,
    pub drops: u32,
}

/// Structured performance stats sampled on the existing 1-second `Stream::sample` rhythm.
/// Formatting happens only when the overlay is enabled and rendered.
#[derive(Debug, Clone, Copy, Default)]
pub struct StatsSnapshot {
    pub sampled: bool,
    pub has_presented: bool,
    pub target: Option<(u32, u32)>,
    pub route: StatsRoute,
    pub rtt_ms: Option<u64>,
    pub tx: Option<StatsTxSnapshot>,
    pub rx_mbps: f64,
    pub decoded_fps: f64,
    pub submitted_fps: f64,
    pub displayed_fps: f64,
    pub max_gap_ms: f64,
    pub long_gaps: u32,
    pub decoder_drops: u64,
    pub sequence_gaps: u64,
    pub av_sync: AvSyncSnapshot,
}

impl StatsSnapshot {
    pub fn primary_fps(&self) -> Option<f64> {
        if !self.sampled {
            return None;
        }
        Some(if self.has_presented {
            self.displayed_fps
        } else {
            self.decoded_fps
        })
    }

    /// Compact fallback for Minimal mode when even `"Display 60 fps"` is too wide.
    pub fn minimal_compact_item(&self) -> String {
        let fps_str = self.primary_fps().map(format_fps);
        tr::fps_value(fps_str.as_deref().unwrap_or("—"))
    }

    /// Ten short rows distinguishing Cap, Host frame rate, Sent rate, and Displayed
    /// rate. The count stays constant while any value is unknown, so rows never jump.
    fn detailed_items(&self, latency: String) -> Vec<String> {
        if !self.sampled {
            return vec![tr::waiting_stats().to_owned()];
        }
        let sync = &self.av_sync;
        let host_fps = self
            .tx
            .and_then(|tx| tx.captured_fps)
            .map(short)
            .unwrap_or_else(|| "—".to_owned());
        let sent_fps = self
            .tx
            .and_then(|tx| tx.sent_fps)
            .map(short)
            .unwrap_or_else(|| "—".to_owned());
        vec![
            match self.target {
                Some((fps, bps)) => tr::stats_detail_cap(fps, bps / 1_000_000),
                None => tr::stats_detail_cap_unknown().to_owned(),
            },
            tr::stats_detail_host_sent(host_fps, sent_fps),
            tr::stats_detail_fps(
                short(self.decoded_fps),
                short(self.submitted_fps),
                short(self.displayed_fps),
            ),
            format!("{} · {latency}", self.route.label()),
            match self.tx {
                Some(tx) => tr::stats_detail_bitrate(
                    short(tx.mbps),
                    short(tx.peak_mbps),
                    short(self.rx_mbps),
                ),
                None => tr::stats_detail_bitrate_recv_only(short(self.rx_mbps)),
            },
            match self.tx {
                Some(tx) => tr::stats_detail_skips(tx.skips, tx.drops),
                None => tr::stats_detail_skips("—", "—"),
            },
            tr::stats_detail_gap(short(self.max_gap_ms), self.long_gaps),
            tr::stats_detail_losses(self.decoder_drops, self.sequence_gaps),
            tr::stats_detail_sync(sync.mode_badge(), sync.video_hold_ms, sync.audio_extra_ms),
            match (
                sync.validity.is_valid(),
                sync.offset_ms,
                sync.uncertainty_ms,
            ) {
                (true, Some(offset), Some(range)) => {
                    let sign = if offset < 0.0 { "-" } else { "+" };
                    tr::stats_detail_offset(format!("{sign}{}", short(offset.abs())), range)
                }
                _ => tr::stats_detail_offset_unknown(sync.validity.label()),
            },
        ]
    }

    pub fn items(&self, detail: StatsDetail) -> Vec<String> {
        let fps_str = self.primary_fps().map(format_fps);
        let display_fps = fps_str.as_deref().unwrap_or("—");
        let latency = self
            .rtt_ms
            .map(tr::stats_latency)
            .unwrap_or_else(|| tr::stats_latency_pending().to_owned());

        match detail {
            StatsDetail::Minimal => vec![tr::stats_minimal_display(display_fps), latency],
            StatsDetail::Normal => {
                let cap = self
                    .target
                    .map(|(fps, _)| fps.to_string())
                    .unwrap_or_else(|| "—".to_owned());
                let host = self
                    .tx
                    .and_then(|tx| tx.captured_fps)
                    .map(format_fps)
                    .unwrap_or_else(|| "—".to_owned());
                let sent = self
                    .tx
                    .and_then(|tx| tx.sent_fps)
                    .map(format_fps)
                    .unwrap_or_else(|| "—".to_owned());
                vec![
                    tr::stats_normal_cap(self.av_sync.effective_mode.label(), cap),
                    tr::stats_normal_rates(host, sent, display_fps),
                    format!("{} · {latency}", self.route.label()),
                ]
            }
            StatsDetail::Detailed => self.detailed_items(latency),
        }
    }
}

/// In Minimal mode, keep only the highest-priority prefix that fits `max_width`
/// without wrapping or overflowing.
pub fn minimal_visible_count(item_widths: &[f32], max_width: f32, horizontal: bool) -> usize {
    if item_widths.len() <= 1 {
        return item_widths.len();
    }
    let border = BORDER_WIDTH * 2.0;
    if horizontal {
        let sum: f32 = item_widths.iter().copied().sum();
        let gaps = (item_widths.len() - 1) as f32 * HORIZONTAL_TIGHT_GAP;
        let needed = sum + gaps + HORIZONTAL_TIGHT_PAD_X * 2.0 + border;
        if needed <= max_width {
            item_widths.len()
        } else {
            1
        }
    } else {
        let inner_max = (max_width - VERTICAL_PAD_X * 2.0 - border).max(1.0);
        if item_widths[1..].iter().all(|&w| w <= inner_max) {
            item_widths.len()
        } else {
            1
        }
    }
}

/// One decimal place, dropped from 100 up to keep the detailed row short.
fn short(value: f64) -> String {
    format!("{value:.*}", usize::from(value < 99.95))
}

fn format_fps(fps: f64) -> String {
    let clamped = if fps.is_finite() { fps.max(0.0) } else { 0.0 };
    if clamped > 0.0 && clamped < 10.0 {
        format!("{clamped:.1}")
    } else {
        format!("{clamped:.0}")
    }
}

/// Chosen horizontal packing strategy for `TopCenter` / `BottomCenter`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HorizontalLayout {
    pub gap: f32,
    pub pad_x: f32,
    pub wrap: bool,
    pub estimated_size: SizeF,
}

/// Picks normal gap -> tight gap -> wrapped rows so horizontal overlays never overflow `max_width`.
pub fn choose_horizontal_layout(
    item_widths: &[f32],
    line_height: f32,
    max_width: f32,
) -> HorizontalLayout {
    let max_width = max_width.max(1.0);
    let border = BORDER_WIDTH * 2.0;
    let count = item_widths.len();
    if count == 0 {
        return HorizontalLayout {
            gap: HORIZONTAL_NORMAL_GAP,
            pad_x: HORIZONTAL_NORMAL_PAD_X,
            wrap: false,
            estimated_size: SizeF {
                width: (HORIZONTAL_NORMAL_PAD_X * 2.0 + border).min(max_width) as f64,
                height: (line_height + HORIZONTAL_PAD_Y * 2.0 + border) as f64,
            },
        };
    }

    let sum_items: f32 = item_widths.iter().copied().sum();
    let gaps = count.saturating_sub(1) as f32;

    let normal_w =
        sum_items + gaps * HORIZONTAL_NORMAL_GAP + HORIZONTAL_NORMAL_PAD_X * 2.0 + border;
    if normal_w <= max_width {
        return HorizontalLayout {
            gap: HORIZONTAL_NORMAL_GAP,
            pad_x: HORIZONTAL_NORMAL_PAD_X,
            wrap: false,
            estimated_size: SizeF {
                width: normal_w as f64,
                height: (line_height + HORIZONTAL_PAD_Y * 2.0 + border) as f64,
            },
        };
    }

    let tight_w = sum_items + gaps * HORIZONTAL_TIGHT_GAP + HORIZONTAL_TIGHT_PAD_X * 2.0 + border;
    if tight_w <= max_width {
        return HorizontalLayout {
            gap: HORIZONTAL_TIGHT_GAP,
            pad_x: HORIZONTAL_TIGHT_PAD_X,
            wrap: false,
            estimated_size: SizeF {
                width: tight_w as f64,
                height: (line_height + HORIZONTAL_PAD_Y * 2.0 + border) as f64,
            },
        };
    }

    // The slack absorbs device-pixel rounding, so painted rows break where planned.
    let pad = HORIZONTAL_TIGHT_PAD_X * 2.0 + border + WRAP_SLACK;
    let inner_max = (max_width - pad).max(1.0);
    let mut rows: usize = 0;
    let mut current_row_w = 0.0f32;
    let mut max_row_w = 0.0f32;
    for &w in item_widths {
        let clamped_w = w.min(inner_max);
        let extra_lines = (w / inner_max).ceil().max(1.0) as usize;
        if current_row_w == 0.0 {
            current_row_w = clamped_w;
            rows += extra_lines;
        } else if current_row_w + HORIZONTAL_TIGHT_GAP + clamped_w <= inner_max && extra_lines == 1
        {
            current_row_w += HORIZONTAL_TIGHT_GAP + clamped_w;
        } else {
            max_row_w = max_row_w.max(current_row_w);
            current_row_w = clamped_w;
            rows += extra_lines;
        }
    }
    max_row_w = max_row_w.max(current_row_w);
    let total_w = (max_row_w + pad).min(max_width);
    let total_h = rows as f32 * line_height
        + rows.saturating_sub(1) as f32 * VERTICAL_GAP
        + HORIZONTAL_PAD_Y * 2.0
        + border;

    HorizontalLayout {
        gap: HORIZONTAL_TIGHT_GAP,
        pad_x: HORIZONTAL_TIGHT_PAD_X,
        wrap: true,
        estimated_size: SizeF {
            width: total_w as f64,
            height: total_h as f64,
        },
    }
}

/// Estimates the rendered box size for vertical corner layouts.
pub fn estimate_vertical_size(item_widths: &[f32], line_height: f32, max_width: f32) -> SizeF {
    let max_width = max_width.max(1.0);
    let border = BORDER_WIDTH * 2.0;
    let inner_max = (max_width - VERTICAL_PAD_X * 2.0 - border).max(1.0);
    let mut widest = 0.0f32;
    let mut total_lines: usize = 0;
    for &w in item_widths {
        widest = widest.max(w.min(inner_max));
        total_lines += (w / inner_max).ceil().max(1.0) as usize;
    }
    let total_lines = total_lines.max(1);
    let width = (widest + VERTICAL_PAD_X * 2.0 + border).min(max_width);
    let height = total_lines as f32 * line_height
        + total_lines.saturating_sub(1) as f32 * VERTICAL_GAP
        + VERTICAL_PAD_Y * 2.0
        + border;
    SizeF {
        width: width as f64,
        height: height as f64,
    }
}

/// Inputs for computing the safe rectangle inside the actual displayed video frame.
#[derive(Debug, Clone, Copy)]
pub struct SafeAreaInput {
    pub canvas_size: SizeF,
    pub video_size: Option<(u32, u32)>,
    pub scale_mode: ScaleMode,
    /// Platform safe bounds (`window.fully_visible_bounds()`) already shifted into canvas coordinates.
    pub window_safe_in_canvas: RectF,
    pub is_fullscreen: bool,
    /// Bottom edge (in canvas coordinates) of a visible top banner/toast/pill in the same zone.
    pub top_banner_bottom: Option<f64>,
}

fn intersect_rect(a: RectF, b: RectF) -> RectF {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    if right <= left || bottom <= top {
        RectF::ZERO
    } else {
        RectF {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

fn inflate_rect(r: RectF, amount: f64) -> RectF {
    RectF {
        x: r.x - amount,
        y: r.y - amount,
        width: r.width + amount * 2.0,
        height: r.height + amount * 2.0,
    }
}

fn rects_overlap(a: RectF, b: RectF) -> bool {
    a.width > 0.0
        && a.height > 0.0
        && b.width > 0.0
        && b.height > 0.0
        && a.x < b.x + b.width
        && a.x + a.width > b.x
        && a.y < b.y + b.height
        && a.y + a.height > b.y
}

fn overlap_area(a: RectF, b: RectF) -> f64 {
    let i = intersect_rect(a, b);
    i.width * i.height
}

/// Which outer sides of the overlay sit flush against the visible video/screen
/// boundary (no gap, zero corner radius, no outer border on flush sides).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FlushEdges {
    pub top: bool,
    pub right: bool,
    pub bottom: bool,
    pub left: bool,
}

impl FlushEdges {
    pub fn between(rect: RectF, boundary: RectF) -> Self {
        const EPS: f64 = 1.5;
        Self {
            top: (rect.y - boundary.y).abs() <= EPS,
            left: (rect.x - boundary.x).abs() <= EPS,
            right: ((rect.x + rect.width) - (boundary.x + boundary.width)).abs() <= EPS,
            bottom: ((rect.y + rect.height) - (boundary.y + boundary.height)).abs() <= EPS,
        }
    }
}

/// Exact flush boundary of the displayed video inside platform safe insets
/// (excluding letterbox/pillarbox bars and notch/safe-area cutouts).
pub fn video_edge_bounds(input: SafeAreaInput) -> RectF {
    let canvas_rect = RectF {
        x: 0.0,
        y: 0.0,
        width: input.canvas_size.width.max(0.0),
        height: input.canvas_size.height.max(0.0),
    };
    let visible_canvas =
        if input.window_safe_in_canvas.width > 0.0 && input.window_safe_in_canvas.height > 0.0 {
            intersect_rect(canvas_rect, input.window_safe_in_canvas)
        } else {
            canvas_rect
        };

    match input.video_size {
        Some((vw, vh)) if vw > 0 && vh > 0 => {
            let effective = effective_video_rect(input.canvas_size, vw, vh, input.scale_mode);
            intersect_rect(effective, visible_canvas)
        }
        _ => visible_canvas,
    }
}

/// Computes the usable rectangle inside the actual displayed video frame,
/// flush against the video edges while avoiding letterbox/pillarbox black bars,
/// platform safe-area insets (notch/menu), and any active top session banner.
pub fn safe_overlay_bounds(input: SafeAreaInput) -> RectF {
    let video_rect = video_edge_bounds(input);
    if video_rect.width <= 0.0 || video_rect.height <= 0.0 {
        return RectF::ZERO;
    }

    let bottom = video_rect.y + video_rect.height;
    let mut top = video_rect.y;
    if let Some(banner_bottom) = input.top_banner_bottom {
        top = top.max(banner_bottom + AVOID_GAP).min(bottom);
    }

    RectF {
        x: video_rect.x,
        y: top,
        width: video_rect.width,
        height: (bottom - top).max(0.0),
    }
}

/// Result of placing the overlay in `safe_rect` while avoiding any obstacle (such as
/// the fullscreen floating Control Center button).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayPlacement {
    /// Expected overlay rectangle in canvas coordinates.
    pub rect: RectF,
    /// Disjoint sub-rectangle of `safe_rect` used to anchor the GPUI element cleanly.
    pub slot: RectF,
    /// Anchor position inside `slot`.
    pub anchor: StatsPosition,
    /// Whether the overlay moved aside to avoid `obstacle`.
    pub avoided_obstacle: bool,
}

fn anchored_rect(slot: RectF, size: SizeF, anchor: StatsPosition) -> RectF {
    let w = size.width.min(slot.width).max(0.0);
    let h = size.height.min(slot.height).max(0.0);
    let x = if anchor.is_left() {
        slot.x
    } else if anchor.is_right() {
        slot.x + slot.width - w
    } else {
        slot.x + (slot.width - w) * 0.5
    };
    let y = if anchor.is_top() {
        slot.y
    } else if anchor.is_bottom() {
        slot.y + slot.height - h
    } else {
        slot.y + (slot.height - h) * 0.5
    };
    RectF {
        x,
        y,
        width: w,
        height: h,
    }
}

fn distance_sq(a: PointF, b: PointF) -> f64 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    dx * dx + dy * dy
}

fn center_of(r: RectF) -> PointF {
    PointF {
        x: r.x + r.width * 0.5,
        y: r.y + r.height * 0.5,
    }
}

/// Places the overlay inside `safe_rect` at `position`, shifting cleanly into a
/// disjoint sub-slot if `obstacle` overlaps the preferred placement.
pub fn place_overlay(
    safe_rect: RectF,
    overlay_size: SizeF,
    position: StatsPosition,
    obstacle: Option<RectF>,
) -> OverlayPlacement {
    let preferred = anchored_rect(safe_rect, overlay_size, position);
    let Some(raw_obs) = obstacle else {
        return OverlayPlacement {
            rect: preferred,
            slot: safe_rect,
            anchor: position,
            avoided_obstacle: false,
        };
    };
    let obs = inflate_rect(raw_obs, AVOID_GAP);
    if !rects_overlap(preferred, obs) {
        return OverlayPlacement {
            rect: preferred,
            slot: safe_rect,
            anchor: position,
            avoided_obstacle: false,
        };
    }

    let safe_right = safe_rect.x + safe_rect.width;
    let safe_bottom = safe_rect.y + safe_rect.height;
    let obs_right = obs.x + obs.width;
    let obs_bottom = obs.y + obs.height;

    let left_anchor = if position.is_top() {
        StatsPosition::TopRight
    } else if position.is_bottom() {
        StatsPosition::BottomRight
    } else {
        StatsPosition::RightCenter
    };
    let right_anchor = if position.is_top() {
        StatsPosition::TopLeft
    } else if position.is_bottom() {
        StatsPosition::BottomLeft
    } else {
        StatsPosition::LeftCenter
    };
    let below_anchor = if position.is_left() {
        StatsPosition::TopLeft
    } else if position.is_right() {
        StatsPosition::TopRight
    } else {
        StatsPosition::TopCenter
    };
    let above_anchor = if position.is_left() {
        StatsPosition::BottomLeft
    } else if position.is_right() {
        StatsPosition::BottomRight
    } else {
        StatsPosition::BottomCenter
    };

    let mut candidates = Vec::with_capacity(4);
    if obs.x > safe_rect.x {
        candidates.push((
            RectF {
                x: safe_rect.x,
                y: safe_rect.y,
                width: (obs.x - safe_rect.x).min(safe_rect.width),
                height: safe_rect.height,
            },
            left_anchor,
        ));
    }
    if obs_right < safe_right {
        candidates.push((
            RectF {
                x: obs_right.max(safe_rect.x),
                y: safe_rect.y,
                width: (safe_right - obs_right.max(safe_rect.x)).max(0.0),
                height: safe_rect.height,
            },
            right_anchor,
        ));
    }
    if obs_bottom < safe_bottom {
        candidates.push((
            RectF {
                x: safe_rect.x,
                y: obs_bottom.max(safe_rect.y),
                width: safe_rect.width,
                height: (safe_bottom - obs_bottom.max(safe_rect.y)).max(0.0),
            },
            below_anchor,
        ));
    }
    if obs.y > safe_rect.y {
        candidates.push((
            RectF {
                x: safe_rect.x,
                y: safe_rect.y,
                width: safe_rect.width,
                height: (obs.y - safe_rect.y).min(safe_rect.height),
            },
            above_anchor,
        ));
    }

    let pref_center = center_of(preferred);
    let mut best_fit: Option<(f64, OverlayPlacement)> = None;
    let mut best_fallback: Option<(f64, f64, OverlayPlacement)> = None;

    for (slot, anchor) in candidates {
        if slot.width <= 0.0 || slot.height <= 0.0 {
            continue;
        }
        let rect = anchored_rect(slot, overlay_size, anchor);
        let dist = distance_sq(center_of(rect), pref_center);
        let fits_completely =
            slot.width + 0.5 >= overlay_size.width && slot.height + 0.5 >= overlay_size.height;
        let placement = OverlayPlacement {
            rect,
            slot,
            anchor,
            avoided_obstacle: true,
        };
        if fits_completely && !rects_overlap(rect, obs) {
            if best_fit.as_ref().is_none_or(|(best_d, _)| dist < *best_d) {
                best_fit = Some((dist, placement));
            }
        } else {
            let area = overlap_area(rect, obs);
            if best_fallback.as_ref().is_none_or(|(best_area, best_d, _)| {
                area < *best_area || ((area - *best_area).abs() < 1e-6 && dist < *best_d)
            }) {
                best_fallback = Some((area, dist, placement));
            }
        }
    }

    if let Some((_, placement)) = best_fit {
        return placement;
    }
    if let Some((_, _, placement)) = best_fallback {
        return placement;
    }

    OverlayPlacement {
        rect: preferred,
        slot: safe_rect,
        anchor: position,
        avoided_obstacle: false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::store::{ClientPrefsStore, DevicePreferences};
    use crate::sync::{EffectiveSyncMode, SyncModePolicy, SyncValidity};

    static LANGUAGE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The language is global and tests run in parallel. Starts in English.
    pub(crate) fn lock_language() -> std::sync::MutexGuard<'static, ()> {
        let guard = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        deskpane_i18n::apply("en");
        guard
    }

    pub(crate) fn sample_snapshot() -> StatsSnapshot {
        StatsSnapshot {
            sampled: true,
            has_presented: true,
            target: Some((60, 45_000_000)),
            route: StatsRoute::DirectIpv4,
            rtt_ms: Some(18),
            tx: Some(StatsTxSnapshot {
                mbps: 8.3,
                peak_mbps: 24.1,
                captured_fps: Some(60.0),
                sent_fps: Some(59.9),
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

    pub(crate) fn large_snapshot() -> StatsSnapshot {
        let mut snapshot = sample_snapshot();
        snapshot.target = Some((120, 120_000_000));
        snapshot.route = StatsRoute::DirectIpv6;
        snapshot.rtt_ms = Some(185);
        snapshot.tx = Some(StatsTxSnapshot {
            mbps: 98.4,
            peak_mbps: 142.8,
            captured_fps: Some(120.0),
            sent_fps: Some(119.9),
            skips: 120,
            drops: 45,
        });
        snapshot.rx_mbps = 112.6;
        snapshot.decoded_fps = 119.8;
        snapshot.submitted_fps = 119.9;
        snapshot.displayed_fps = 120.0;
        snapshot.max_gap_ms = 125.4;
        snapshot.long_gaps = 18;
        snapshot.decoder_drops = 312;
        snapshot.sequence_gaps = 234;
        snapshot.av_sync.offset_ms = Some(-112.5);
        snapshot.av_sync.uncertainty_ms = Some(18.0);
        snapshot.av_sync.video_hold_ms = 120.0;
        snapshot.av_sync.audio_extra_ms = 60.0;
        snapshot
    }

    #[test]
    fn defaults_and_legacy_prefs_migration() {
        let fresh = DevicePreferences::default();
        assert_eq!(fresh.stats_mode(), StatsMode::Off);
        assert_eq!(fresh.stats_overlay.level, StatsDetail::Normal);
        assert_eq!(fresh.stats_position(), StatsPosition::BottomRight);

        // Existing user who had stats enabled stays enabled at Normal + BottomRight.
        let legacy_on: DevicePreferences = serde_json::from_str(r#"{"showStats": true}"#).unwrap();
        assert_eq!(legacy_on.stats_mode(), StatsMode::Normal);
        assert_eq!(legacy_on.stats_position(), StatsPosition::BottomRight);

        // Existing user who had stats disabled stays Off.
        let legacy_off: DevicePreferences =
            serde_json::from_str(r#"{"showStats": false}"#).unwrap();
        assert_eq!(legacy_off.stats_mode(), StatsMode::Off);
        assert_eq!(legacy_off.stats_overlay.level, StatsDetail::Normal);
        assert_eq!(legacy_off.stats_position(), StatsPosition::BottomRight);
    }

    #[test]
    fn unknown_values_reset_only_their_own_field_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("client_prefs.json");
        std::fs::write(
            &file,
            r#"{
                "language": "zh-Hans",
                "syncModePolicy": "future",
                "videoLimitsMbps": { "a": 35 },
                "localPreview": {},
                "hostProfiles": {
                    "a": {
                        "showStats": true,
                        "brightnessPercent": 40,
                        "statsOverlay": { "level": "future", "position": "topLeft" }
                    },
                    "b": {
                        "showStats": true,
                        "statsOverlay": { "level": "minimal", "position": "future" }
                    },
                    "c": { "showStats": true, "statsOverlay": null },
                    "d": {
                        "hideCursor": false,
                        "source": { "kind": "future" },
                        "syncMode": "future",
                        "audioQuality": "future",
                        "audio": { "volumePercent": 30, "input": "future" }
                    }
                }
            }"#,
        )
        .unwrap();
        let store = ClientPrefsStore::new(file);
        // The client may write the file back at startup.
        store.save(&store.load()).unwrap();
        let prefs = store.load();
        assert_eq!(prefs.language, "zh-Hans");
        assert_eq!(prefs.video_limits_mbps["a"], 35);
        let stats = |host| {
            let profile = prefs.profile(Some(host));
            (profile.stats_mode(), profile.stats_position())
        };
        assert_eq!(stats("a"), (StatsMode::Normal, StatsPosition::TopLeft));
        assert_eq!(prefs.profile(Some("a")).brightness_percent, 40);
        assert_eq!(stats("b"), (StatsMode::Minimal, StatsPosition::BottomRight));
        assert_eq!(stats("c"), (StatsMode::Normal, StatsPosition::BottomRight));

        let mut expected = DevicePreferences {
            hide_cursor: false,
            ..Default::default()
        };
        expected.audio.volume_percent = 30;
        assert_eq!(*prefs.profile(Some("d")), expected);
    }

    #[test]
    fn prefs_round_trip_through_store() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("client_prefs.json");
        std::fs::write(
            &file,
            r#"{"hostProfiles":{"legacy-on":{"showStats":true},"legacy-off":{}}}"#,
        )
        .unwrap();
        let store = ClientPrefsStore::new(file);
        let mut prefs = store.load();
        assert_eq!(
            prefs.profile(Some("legacy-on")).stats_mode(),
            StatsMode::Normal
        );
        assert_eq!(
            prefs.profile(Some("legacy-on")).stats_position(),
            StatsPosition::BottomRight
        );
        assert_eq!(
            prefs.profile(Some("legacy-off")).stats_mode(),
            StatsMode::Off
        );

        prefs
            .profile_mut(Some("legacy-on"))
            .set_stats_mode(StatsMode::Detailed);
        prefs
            .profile_mut(Some("legacy-on"))
            .set_stats_position(StatsPosition::BottomCenter);
        prefs
            .profile_mut(Some("legacy-off"))
            .set_stats_mode(StatsMode::Minimal);
        prefs
            .profile_mut(Some("legacy-off"))
            .set_stats_position(StatsPosition::TopLeft);
        store.save(&prefs).unwrap();

        let reloaded = store.load();
        assert_eq!(
            reloaded.profile(Some("legacy-on")).stats_mode(),
            StatsMode::Detailed
        );
        assert_eq!(
            reloaded.profile(Some("legacy-on")).stats_position(),
            StatsPosition::BottomCenter
        );
        assert_eq!(
            reloaded.profile(Some("legacy-off")).stats_mode(),
            StatsMode::Minimal
        );
        assert_eq!(
            reloaded.profile(Some("legacy-off")).stats_position(),
            StatsPosition::TopLeft
        );
    }

    #[test]
    fn all_levels_share_units_and_wording_in_every_language() {
        let _language = lock_language();
        for lang in ["en", "zh-Hans", "zh-Hant"] {
            deskpane_i18n::apply(lang);
            let snap = sample_snapshot();
            let levels = [
                (StatsDetail::Minimal, 2),
                (StatsDetail::Normal, 3),
                (StatsDetail::Detailed, 10),
            ];
            for (detail, rows) in levels {
                let items = snap.items(detail);
                assert_eq!(items.len(), rows, "{lang}: {items:?}");
                let text = items.join("\n");
                assert!(text.contains(" fps"), "{lang}: {text}");
                assert!(text.contains(&tr::stats_latency(18)), "{lang}: {text}");
                assert!(
                    !text.to_ascii_lowercase().contains("iroh"),
                    "{lang}: {text}"
                );
                // Cap must never be labeled "Target" in any language.
                assert!(!text.contains("Target"), "{lang}: {text}");
                assert!(!text.contains("\u{76ee}\u{6807}"), "{lang}: {text}");
                assert!(!text.contains("\u{76ee}\u{6a19}"), "{lang}: {text}");
            }

            // Normal and Detailed distinguish Cap, Host, Sent, and Display.
            let normal = snap.items(StatsDetail::Normal).join("\n");
            let detailed = snap.items(StatsDetail::Detailed).join("\n");
            let cap_prefix = tr::stats_detail_cap_unknown()
                .split_whitespace()
                .next()
                .unwrap();
            assert!(normal.contains(cap_prefix), "{lang} normal missing cap: {normal}");
            assert!(detailed.contains(cap_prefix), "{lang} detailed missing cap: {detailed}");
            assert!(
                normal.contains(&tr::stats_normal_rates("60", "60", "60")),
                "{lang} normal missing rates: {normal}"
            );
            assert!(
                detailed.contains(&tr::stats_detail_host_sent("60.0", "59.9")),
                "{lang} detailed missing host/sent: {detailed}"
            );

            // Unknown values keep their row, so the box does not change shape.
            let mut unknown = snap;
            unknown.target = None;
            unknown.tx = None;
            unknown.rtt_ms = None;
            unknown.av_sync = Default::default();
            assert_eq!(unknown.items(StatsDetail::Detailed).len(), 10);
        }
    }

    #[test]
    fn relay_route_and_pending_values_render_cleanly() {
        let _language = lock_language();
        let mut snap = sample_snapshot();
        snap.route = StatsRoute::Relay;
        snap.rtt_ms = None;
        snap.av_sync.effective_mode = EffectiveSyncMode::Game;
        let normal = snap.items(StatsDetail::Normal);
        assert_eq!(normal[0], "Game · Cap 60 fps");
        assert_eq!(normal[1], "Host 60 · Sent 60 · Display 60 fps");
        assert_eq!(normal[2], "Relay · Latency —");
    }

    #[test]
    fn minimal_drops_secondary_items_when_narrow() {
        let widths = [95.0, 90.0];
        assert_eq!(minimal_visible_count(&widths, 300.0, true), 2);
        assert_eq!(minimal_visible_count(&widths, 140.0, true), 1);
        assert_eq!(minimal_visible_count(&widths, 150.0, false), 2);
        assert_eq!(minimal_visible_count(&widths, 95.0, false), 1);
    }

    #[test]
    fn orientation_follows_position() {
        assert!(!StatsPosition::TopLeft.is_horizontal());
        assert!(!StatsPosition::TopRight.is_horizontal());
        assert!(!StatsPosition::LeftCenter.is_horizontal());
        assert!(!StatsPosition::RightCenter.is_horizontal());
        assert!(!StatsPosition::BottomLeft.is_horizontal());
        assert!(!StatsPosition::BottomRight.is_horizontal());
        assert!(StatsPosition::TopCenter.is_horizontal());
        assert!(StatsPosition::BottomCenter.is_horizontal());
    }

    #[test]
    fn horizontal_layout_shrinks_gap_before_wrapping() {
        let widths = [90.0, 80.0, 75.0];
        // Plenty of width -> normal gap, single line.
        let wide = choose_horizontal_layout(&widths, 16.0, 400.0);
        assert!(!wide.wrap);
        assert_eq!(wide.gap, HORIZONTAL_NORMAL_GAP);
        assert!(wide.estimated_size.width <= 400.0);

        // Between tight_w (245 + 14 + 14 + 2 = 275) and normal_w (245 + 28 + 20 + 2 = 295).
        let medium = choose_horizontal_layout(&widths, 16.0, 285.0);
        assert!(!medium.wrap);
        assert_eq!(medium.gap, HORIZONTAL_TIGHT_GAP);
        assert!(medium.estimated_size.width <= 285.0);

        // Narrower than tight_w -> wraps cleanly without exceeding max_width.
        let narrow = choose_horizontal_layout(&widths, 16.0, 200.0);
        assert!(narrow.wrap);
        assert_eq!(narrow.gap, HORIZONTAL_TIGHT_GAP);
        assert!(narrow.estimated_size.width <= 200.0);
        assert!(narrow.estimated_size.height > wide.estimated_size.height);
    }

    #[test]
    fn safe_bounds_stay_inside_letterboxed_pillarboxed_and_clear_top_banners() {
        // 16:9 video inside a wider 2000x900 canvas -> pillarbox bars on left & right.
        let pillar = safe_overlay_bounds(SafeAreaInput {
            canvas_size: SizeF {
                width: 2000.0,
                height: 900.0,
            },
            video_size: Some((1920, 1080)),
            scale_mode: ScaleMode::FitWindow,
            window_safe_in_canvas: RectF {
                x: 0.0,
                y: 0.0,
                width: 2000.0,
                height: 900.0,
            },
            is_fullscreen: false,
            top_banner_bottom: None,
        });
        // Video occupies x: 200..1800, y: 0..900 -> flush against video edges (0 margin).
        assert!((pillar.x - 200.0).abs() < 0.01);
        assert!((pillar.x + pillar.width - 1800.0).abs() < 0.01);
        assert!((pillar.y - 0.0).abs() < 0.01);
        assert!((pillar.y + pillar.height - 900.0).abs() < 0.01);

        // 16:9 video inside a taller 1200x1000 canvas -> letterbox bars top & bottom.
        let letter = safe_overlay_bounds(SafeAreaInput {
            canvas_size: SizeF {
                width: 1200.0,
                height: 1000.0,
            },
            video_size: Some((1920, 1080)),
            scale_mode: ScaleMode::FitWindow,
            window_safe_in_canvas: RectF {
                x: 0.0,
                y: 0.0,
                width: 1200.0,
                height: 1000.0,
            },
            is_fullscreen: false,
            top_banner_bottom: Some(52.0),
        });
        // Video occupies y: 162.5..837.5, already below banner (52 + 8 = 60).
        assert!((letter.y - 162.5).abs() < 0.01);
        assert!((letter.y + letter.height - 837.5).abs() < 0.01);

        // Fullscreen notch safe area at top (y >= 38) + active top toast (bottom 52).
        let with_toast = safe_overlay_bounds(SafeAreaInput {
            canvas_size: SizeF {
                width: 1512.0,
                height: 982.0,
            },
            video_size: Some((1512, 982)),
            scale_mode: ScaleMode::FitWindow,
            window_safe_in_canvas: RectF {
                x: 0.0,
                y: 38.0,
                width: 1512.0,
                height: 944.0,
            },
            is_fullscreen: true,
            top_banner_bottom: Some(52.0),
        });
        assert!((with_toast.y - (52.0 + AVOID_GAP)).abs() < 0.01);
        assert!((with_toast.x - 0.0).abs() < 0.01);

        // Fullscreen notch without toast sits flush right below the notch (y = 38), never under it.
        let notch_only = safe_overlay_bounds(SafeAreaInput {
            canvas_size: SizeF {
                width: 1512.0,
                height: 982.0,
            },
            video_size: Some((1512, 982)),
            scale_mode: ScaleMode::FitWindow,
            window_safe_in_canvas: RectF {
                x: 0.0,
                y: 38.0,
                width: 1512.0,
                height: 944.0,
            },
            is_fullscreen: true,
            top_banner_bottom: None,
        });
        assert!((notch_only.y - 38.0).abs() < 0.01);
        assert!((notch_only.y + notch_only.height - 982.0).abs() < 0.01);
    }

    #[test]
    fn flush_edges_round_only_inward_sides_for_all_eight_positions() {
        let boundary = RectF {
            x: 100.0,
            y: 38.0,
            width: 1200.0,
            height: 800.0,
        };
        let size = SizeF {
            width: 180.0,
            height: 44.0,
        };
        let cases = [
            (StatsPosition::TopLeft, FlushEdges { top: true, left: true, right: false, bottom: false }),
            (StatsPosition::TopCenter, FlushEdges { top: true, left: false, right: false, bottom: false }),
            (StatsPosition::TopRight, FlushEdges { top: true, right: true, left: false, bottom: false }),
            (StatsPosition::LeftCenter, FlushEdges { left: true, top: false, right: false, bottom: false }),
            (StatsPosition::RightCenter, FlushEdges { right: true, top: false, left: false, bottom: false }),
            (StatsPosition::BottomLeft, FlushEdges { bottom: true, left: true, top: false, right: false }),
            (StatsPosition::BottomCenter, FlushEdges { bottom: true, top: false, left: false, right: false }),
            (StatsPosition::BottomRight, FlushEdges { bottom: true, right: true, top: false, left: false }),
        ];
        for (pos, expected) in cases {
            let placement = place_overlay(boundary, size, pos, None);
            assert_eq!(FlushEdges::between(placement.rect, boundary), expected, "{pos:?}");
        }
    }

    #[test]
    fn avoids_fullscreen_corner_button_when_colliding_and_stays_inside_safe_rect() {
        let safe = RectF {
            x: 16.0,
            y: 16.0,
            width: 1408.0,
            height: 868.0,
        };
        let overlay = SizeF {
            width: 140.0,
            height: 60.0,
        };
        let top_right_btn = RectF {
            x: 1400.0,
            y: 12.0,
            width: 40.0,
            height: 40.0,
        };

        // BottomRight does not collide with default TopRight button.
        let br = place_overlay(
            safe,
            overlay,
            StatsPosition::BottomRight,
            Some(top_right_btn),
        );
        assert!(!br.avoided_obstacle);
        assert_eq!(br.slot, safe);

        // TopRight collides with TopRight button -> moves cleanly aside with gap.
        let tr = place_overlay(safe, overlay, StatsPosition::TopRight, Some(top_right_btn));
        assert!(tr.avoided_obstacle);
        assert!(!rects_overlap(
            tr.rect,
            inflate_rect(top_right_btn, AVOID_GAP - 0.1)
        ));
        assert_eq!(intersect_rect(tr.rect, safe), tr.rect);

        // Dragging button to BottomRight pushes BottomRight overlay aside.
        let br_btn = RectF {
            x: 1400.0,
            y: 848.0,
            width: 40.0,
            height: 40.0,
        };
        let br_moved = place_overlay(safe, overlay, StatsPosition::BottomRight, Some(br_btn));
        assert!(br_moved.avoided_obstacle);
        assert!(!rects_overlap(
            br_moved.rect,
            inflate_rect(br_btn, AVOID_GAP - 0.1)
        ));
        assert_eq!(intersect_rect(br_moved.rect, safe), br_moved.rect);

        // Dragging button to BottomCenter pushes horizontal BottomCenter overlay upward cleanly.
        let bar = SizeF {
            width: 280.0,
            height: 26.0,
        };
        let bc_btn = RectF {
            x: 700.0,
            y: 860.0,
            width: 40.0,
            height: 40.0,
        };
        let bc_moved = place_overlay(safe, bar, StatsPosition::BottomCenter, Some(bc_btn));
        assert!(bc_moved.avoided_obstacle);
        assert!(!rects_overlap(
            bc_moved.rect,
            inflate_rect(bc_btn, AVOID_GAP - 0.1)
        ));
        assert_eq!(bc_moved.anchor, StatsPosition::BottomCenter);
        assert!(bc_moved.rect.y + bc_moved.rect.height <= bc_btn.y - AVOID_GAP + 0.1);
        assert_eq!(intersect_rect(bc_moved.rect, safe), bc_moved.rect);
    }
}
