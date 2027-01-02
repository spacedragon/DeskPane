//! Pure, cross-platform window geometry reconciliation helpers shared by the
//! native Windows backend and integration tests:
//! - FIFO pending-move queue tracked in a single **raw outer window** coordinate system
//! - Mixed-DPI DWM shadow-border inset scaling (both directions)
//! - Bounded post-settle size correction validated against the **scaled** insets used
//!   to issue the resize and guarded by a per-window monotonic request sequence.

use std::collections::{HashMap, VecDeque};

/// Simple signed rectangle mirroring Win32 `RECT` without requiring `windows-sys`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundsRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Default)]
struct WindowMoveQueue {
    /// Queued asynchronous (`SWP_ASYNCWINDOWPOS`) target **raw outer** origins.
    queue: VecDeque<(i32, i32)>,
    last_observed_raw: Option<(i32, i32)>,
}

/// Tracks queued asynchronous moves per window strictly in **raw outer**
/// window coordinates so DWM visible inset changes (e.g. estimated 16px vs
/// actual 20px) never prevent a completed move from draining.
#[derive(Default)]
pub struct PendingMoveTracker {
    entries: HashMap<String, WindowMoveQueue>,
}

impl PendingMoveTracker {
    /// Returns the latest queued raw outer origin for `window_id`, if any.
    pub fn target_for(&self, window_id: &str) -> Option<(i32, i32)> {
        self.entries.get(window_id)?.queue.back().copied()
    }

    /// Returns `true` when no move is still pending to a different raw outer
    /// origin than `observed_raw`. Handles completed round trips (`A -> B -> A`
    /// finishing between two observations) without blocking size correction.
    pub fn is_destination_settled(&self, window_id: &str, observed_raw: (i32, i32)) -> bool {
        self.target_for(window_id)
            .is_none_or(|target| target == observed_raw)
    }

    pub fn record(
        &mut self,
        window_id: &str,
        target_raw_origin: (i32, i32),
        observed_raw_at_issue: (i32, i32),
    ) {
        let state = self.entries.entry(window_id.to_string()).or_default();
        if state.last_observed_raw.is_none() {
            state.last_observed_raw = Some(observed_raw_at_issue);
        }
        state.queue.push_back(target_raw_origin);
    }

    pub fn observe(&mut self, window_id: &str, observed_raw: (i32, i32)) {
        let remove_entry = if let Some(state) = self.entries.get_mut(window_id) {
            if state.queue.front() == Some(&observed_raw) {
                state.queue.pop_front();
                state.last_observed_raw = Some(observed_raw);
            } else if state.last_observed_raw != Some(observed_raw) {
                // Only skip ahead when the observed raw origin actually changed, so an
                // immediate observation of A during A -> B -> A cannot drain [B, A].
                if let Some(idx) = state.queue.iter().position(|&t| t == observed_raw) {
                    state.queue.drain(0..=idx);
                }
                state.last_observed_raw = Some(observed_raw);
            }
            state.queue.is_empty()
        } else {
            false
        };
        if remove_entry {
            self.entries.remove(window_id);
        }
    }

    pub fn remove(&mut self, window_id: &str) {
        self.entries.remove(window_id);
    }
}

/// Tracks the latest requested visible size and the **scaled** frame insets
/// actually used to issue the resize so a settled mixed-DPI transition can
/// remeasure and correct unchanged, partially scaled, or over-scaled borders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingSizeCorrection {
    pub request_seq: u64,
    pub desired_vis: (u32, u32),
    pub issued_insets: (i32, i32, i32, i32),
    pub retries_left: u8,
}

impl PendingSizeCorrection {
    pub fn needs_correction(
        &self,
        current_seq: u64,
        observed_insets: (i32, i32, i32, i32),
        observed_vis: (u32, u32),
    ) -> bool {
        self.request_seq == current_seq
            && self.retries_left > 0
            && observed_insets != self.issued_insets
            && (observed_vis.0.abs_diff(self.desired_vis.0) >= 2
                || observed_vis.1.abs_diff(self.desired_vis.1) >= 2)
    }

    pub fn is_satisfied(&self, observed_vis: (u32, u32)) -> bool {
        observed_vis.0.abs_diff(self.desired_vis.0) < 2
            && observed_vis.1.abs_diff(self.desired_vis.1) < 2
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ResizeContext {
    pub raw: BoundsRect,
    pub vis: BoundsRect,
    pub work_area: Option<BoundsRect>,
    pub req_width: u32,
    pub req_height: u32,
    pub source_dpi_scale: f64,
    pub dest_dpi_scale: f64,
    /// Queued target **raw outer** origin from `PendingMoveTracker`, if any.
    pub pending_raw_origin: Option<(i32, i32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizePlan {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub target_vis_w: u32,
    pub target_vis_h: u32,
    pub clamped_vis_x: i32,
    pub clamped_vis_y: i32,
    /// Scaled `(left_inset, top_inset, border_w, border_h)` actually applied
    /// to compute `(x, y, width, height)`.
    pub used_insets: (i32, i32, i32, i32),
    pub move_origin: bool,
}

/// Compensates requested visible client bounds for DWM invisible shadow frame
/// margins, scales measured insets by `dest_dpi_scale / source_dpi_scale` when
/// moving across mixed-DPI monitors, clamps the size to the destination monitor
/// work area, and pulls the origin back inside that work area when growing would
/// push an edge off-screen.
///
/// Never skips an equal-size request so queued asynchronous (`SWP_ASYNCWINDOWPOS`)
/// resizes (e.g. A -> B -> A, immediate observation, or delays) always converge
/// to the last requested size in FIFO order.
/// When `pending_raw_origin` is `Some`, anchors clamping to that raw destination
/// translated by the scaled destination insets so cross-monitor moves are never
/// overwritten and stay in one coordinate system.
pub fn compute_compensated_resize_rect(ctx: ResizeContext) -> ResizePlan {
    let raw_w = (ctx.raw.right - ctx.raw.left).max(0);
    let raw_h = (ctx.raw.bottom - ctx.raw.top).max(0);
    let vis_w = (ctx.vis.right - ctx.vis.left).max(0);
    let vis_h = (ctx.vis.bottom - ctx.vis.top).max(0);

    let src_scale = ctx.source_dpi_scale.max(0.5);
    let dst_scale = ctx.dest_dpi_scale.max(0.5);
    let inset_ratio = dst_scale / src_scale;
    let scale_inset = |px: i32| ((f64::from(px.max(0)) * inset_ratio).round() as i32).max(0);

    let max_shadow = ((32.0 * dst_scale.max(1.0)).ceil() as i32).max(24);
    let border_w = scale_inset(raw_w - vis_w).clamp(0, max_shadow);
    let border_h = scale_inset(raw_h - vis_h).clamp(0, max_shadow);
    let left_inset = scale_inset(ctx.vis.left - ctx.raw.left).clamp(0, max_shadow);
    let top_inset = scale_inset(ctx.vis.top - ctx.raw.top).clamp(0, max_shadow);

    let (max_vis_w, max_vis_h) = ctx
        .work_area
        .map_or((ctx.req_width as i32, ctx.req_height as i32), |wa| {
            ((wa.right - wa.left).max(160), (wa.bottom - wa.top).max(120))
        });
    let target_vis_w = (ctx.req_width as i32).clamp(160, max_vis_w);
    let target_vis_h = (ctx.req_height as i32).clamp(120, max_vis_h);

    let (anchor_x, anchor_y) = ctx
        .pending_raw_origin
        .map_or((ctx.vis.left, ctx.vis.top), |(rx, ry)| {
            (rx + left_inset, ry + top_inset)
        });
    let mut desired_vis_left = anchor_x;
    let mut desired_vis_top = anchor_y;
    let mut move_origin = false;
    if let Some(wa) = ctx.work_area {
        if desired_vis_left < wa.left {
            desired_vis_left = wa.left;
            move_origin = true;
        } else if desired_vis_left + target_vis_w > wa.right {
            desired_vis_left = (wa.right - target_vis_w).max(wa.left);
            move_origin = true;
        }
        if desired_vis_top < wa.top {
            desired_vis_top = wa.top;
            move_origin = true;
        } else if desired_vis_top + target_vis_h > wa.bottom {
            desired_vis_top = (wa.bottom - target_vis_h).max(wa.top);
            move_origin = true;
        }
    }

    ResizePlan {
        x: desired_vis_left - left_inset,
        y: desired_vis_top - top_inset,
        width: target_vis_w + border_w,
        height: target_vis_h + border_h,
        target_vis_w: target_vis_w as u32,
        target_vis_h: target_vis_h as u32,
        clamped_vis_x: desired_vis_left,
        clamped_vis_y: desired_vis_top,
        used_insets: (left_inset, top_inset, border_w, border_h),
        move_origin,
    }
}
