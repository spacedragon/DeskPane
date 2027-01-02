//! Pure, cross-platform window geometry reconciliation helpers shared by the
//! native Windows backend and integration tests:
//! - Completion-evidenced FIFO pending-move queue keyed by monotonic `seq`
//!   (no heuristic origin guessing, so finished `A -> B -> A` round trips never
//!   outlive a later local move to `C`)
//! - Per-window isolated, bounded, coalescing, epoch-cancellable geometry runner
//!   (a stalled window never blocks other windows or `handoff_mu`, and control
//!   handoff retires pending work from the previous controller before execution)
//! - Mixed-DPI DWM shadow-border inset scaling (both directions)
//! - Bounded post-settle size correction that cannot retire while the resize
//!   write (`seq` + `issued_outer`) is still pending, validated against the
//!   **scaled** insets actually used to issue the resize.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

type GeometryJob = Box<dyn FnOnce(u64, &AtomicU64) + Send>;

/// Default responsiveness probe attempts allocated to each pending geometry
/// operation (`move` or `resize`) and request sequence.
pub const DEFAULT_PROBE_BUDGET: u8 = 4;

/// Per-operation, per-request-sequence responsiveness probe budgets.
///
/// Separate budgets ensure two active streams owning different operations on
/// the same window (for example stream A owns a deferred move while stream B
/// owns a resize waiting on that move) never exhaust each other's retry
/// budget during unresponsive polls.
#[derive(Debug, Default)]
pub struct ProbeBudgetTracker {
    moves: HashMap<String, (u64, u8)>,
    resizes: HashMap<String, (u64, u8)>,
}

impl ProbeBudgetTracker {
    pub fn reset_move(&mut self, window_id: &str, seq: u64) {
        self.moves
            .insert(window_id.to_string(), (seq, DEFAULT_PROBE_BUDGET));
    }

    pub fn reset_resize(&mut self, window_id: &str, seq: u64) {
        self.resizes
            .insert(window_id.to_string(), (seq, DEFAULT_PROBE_BUDGET));
    }

    pub fn has_move_budget(&self, window_id: &str, seq: u64) -> bool {
        Self::has_budget(&self.moves, window_id, seq)
    }

    pub fn has_resize_budget(&self, window_id: &str, seq: u64) -> bool {
        Self::has_budget(&self.resizes, window_id, seq)
    }

    pub fn consume_move(&mut self, window_id: &str, seq: u64) -> bool {
        Self::consume(&mut self.moves, window_id, seq)
    }

    pub fn consume_resize(&mut self, window_id: &str, seq: u64) -> bool {
        Self::consume(&mut self.resizes, window_id, seq)
    }

    pub fn remove_move(&mut self, window_id: &str) {
        self.moves.remove(window_id);
    }

    /// Removes the move probe budget only when its sequence is `<= max_seq`,
    /// preserving any newer move's budget.
    pub fn remove_move_up_to(&mut self, window_id: &str, max_seq: u64) {
        if self
            .moves
            .get(window_id)
            .is_some_and(|&(budget_seq, _)| budget_seq <= max_seq)
        {
            self.moves.remove(window_id);
        }
    }

    pub fn remove_resize(&mut self, window_id: &str) {
        self.resizes.remove(window_id);
    }

    pub fn remove_window(&mut self, window_id: &str) {
        self.moves.remove(window_id);
        self.resizes.remove(window_id);
    }

    fn has_budget(map: &HashMap<String, (u64, u8)>, window_id: &str, seq: u64) -> bool {
        match map.get(window_id) {
            Some((budget_seq, left)) if *budget_seq == seq => *left > 0,
            _ => true,
        }
    }

    fn consume(map: &mut HashMap<String, (u64, u8)>, window_id: &str, seq: u64) -> bool {
        match map.get_mut(window_id) {
            Some((budget_seq, left)) if *budget_seq == seq => {
                if *left > 0 {
                    *left -= 1;
                    true
                } else {
                    false
                }
            }
            _ => {
                map.insert(
                    window_id.to_string(),
                    (seq, DEFAULT_PROBE_BUDGET.saturating_sub(1)),
                );
                true
            }
        }
    }
}

/// Simple signed rectangle mirroring Win32 `RECT` without requiring `windows-sys`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundsRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Outcome returned by `PerWindowGeometryRunner::submit_*_checked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    Completed,
    TimedOut,
    SpawnFailed,
}

#[derive(Default)]
struct SlotQueue {
    /// Latest coalesced move and resize jobs (at most one of each waiting),
    /// tagged with `(epoch, job_id, job)`.
    pending_move: Option<(u64, u64, GeometryJob)>,
    pending_resize: Option<(u64, u64, GeometryJob)>,
}

struct WindowGeometrySlot {
    busy: AtomicBool,
    move_epoch: AtomicU64,
    resize_epoch: AtomicU64,
    next_job_id: AtomicU64,
    queue: Mutex<SlotQueue>,
}

impl WindowGeometrySlot {
    fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            move_epoch: AtomicU64::new(0),
            resize_epoch: AtomicU64::new(0),
            next_job_id: AtomicU64::new(1),
            queue: Mutex::new(SlotQueue::default()),
        }
    }

    fn take_next(&self) -> Option<(bool, u64, GeometryJob)> {
        let mut q = self.queue.lock().unwrap();
        if let Some((epoch, _job_id, job)) = q.pending_move.take() {
            Some((true, epoch, job))
        } else {
            q.pending_resize
                .take()
                .map(|(epoch, _job_id, job)| (false, epoch, job))
        }
    }
}

/// Dispatches geometry operations on per-window bounded workers.
///
/// - **Isolated per window:** a stalled window never blocks another window.
/// - **Bounded & coalesced:** at most one worker thread per window and at most
///   one waiting move + one waiting resize per window (newer requests overwrite
///   older unstarted ones instead of accumulating unboundedly).
/// - **Independently epoch-cancellable:** `cancel_move`, `cancel_resize`, and
///   `cancel_window` bump the relevant epoch and clear queued work so stale
///   operations from a previous controller or exhausted retry budget never run.
#[derive(Default)]
pub struct PerWindowGeometryRunner {
    slots: Mutex<HashMap<String, Arc<WindowGeometrySlot>>>,
}

impl PerWindowGeometryRunner {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot_for(&self, window_id: &str) -> Arc<WindowGeometrySlot> {
        self.slots
            .lock()
            .unwrap()
            .entry(window_id.to_string())
            .or_insert_with(|| Arc::new(WindowGeometrySlot::new()))
            .clone()
    }

    /// Invalidates any queued or in-flight move for `window_id`.
    pub fn cancel_move(&self, window_id: &str) {
        if let Some(slot) = self.slots.lock().unwrap().get(window_id).cloned() {
            slot.move_epoch.fetch_add(1, Ordering::AcqRel);
            slot.queue.lock().unwrap().pending_move = None;
        }
    }

    /// Invalidates any queued or in-flight resize/correction for `window_id`.
    pub fn cancel_resize(&self, window_id: &str) {
        if let Some(slot) = self.slots.lock().unwrap().get(window_id).cloned() {
            slot.resize_epoch.fetch_add(1, Ordering::AcqRel);
            slot.queue.lock().unwrap().pending_resize = None;
        }
    }

    /// Invalidates any queued or in-flight work for `window_id` and bumps both epochs.
    pub fn cancel_window(&self, window_id: &str) {
        if let Some(slot) = self.slots.lock().unwrap().get(window_id).cloned() {
            slot.move_epoch.fetch_add(1, Ordering::AcqRel);
            slot.resize_epoch.fetch_add(1, Ordering::AcqRel);
            let mut q = slot.queue.lock().unwrap();
            q.pending_move = None;
            q.pending_resize = None;
        }
    }

    /// Removes the slot record for a closed window (after cancelling queued work).
    pub fn remove_window(&self, window_id: &str) {
        if let Some(slot) = self.slots.lock().unwrap().remove(window_id) {
            slot.move_epoch.fetch_add(1, Ordering::AcqRel);
            slot.resize_epoch.fetch_add(1, Ordering::AcqRel);
            let mut q = slot.queue.lock().unwrap();
            q.pending_move = None;
            q.pending_resize = None;
        }
    }

    /// Coalesces `job` as the latest pending move for `window_id` and ensures a
    /// worker thread is draining that window's slot, waiting up to `timeout`.
    pub fn submit_move(
        &self,
        window_id: &str,
        timeout: Duration,
        job: impl FnOnce(u64, &AtomicU64) + Send + 'static,
    ) -> bool {
        self.submit_move_checked(window_id, timeout, job) == SubmitOutcome::Completed
    }

    /// Like `submit_move`, but distinguishes worker thread spawn failure from timeout.
    pub fn submit_move_checked(
        &self,
        window_id: &str,
        timeout: Duration,
        job: impl FnOnce(u64, &AtomicU64) + Send + 'static,
    ) -> SubmitOutcome {
        self.submit(window_id, true, timeout, job)
    }

    /// Coalesces `job` as the latest pending resize/correction for `window_id`
    /// and ensures a worker thread is draining that window's slot, waiting up
    /// to `timeout`.
    pub fn submit_resize(
        &self,
        window_id: &str,
        timeout: Duration,
        job: impl FnOnce(u64, &AtomicU64) + Send + 'static,
    ) -> bool {
        self.submit_resize_checked(window_id, timeout, job) == SubmitOutcome::Completed
    }

    /// Like `submit_resize`, but distinguishes worker thread spawn failure from timeout.
    pub fn submit_resize_checked(
        &self,
        window_id: &str,
        timeout: Duration,
        job: impl FnOnce(u64, &AtomicU64) + Send + 'static,
    ) -> SubmitOutcome {
        self.submit(window_id, false, timeout, job)
    }

    fn submit(
        &self,
        window_id: &str,
        is_move: bool,
        timeout: Duration,
        job: impl FnOnce(u64, &AtomicU64) + Send + 'static,
    ) -> SubmitOutcome {
        let slot = self.slot_for(window_id);
        let epoch = if is_move {
            slot.move_epoch.load(Ordering::Acquire)
        } else {
            slot.resize_epoch.load(Ordering::Acquire)
        };
        let job_id = slot.next_job_id.fetch_add(1, Ordering::AcqRel);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let wrapped: GeometryJob = Box::new(move |job_epoch, cur_epoch| {
            if cur_epoch.load(Ordering::Acquire) == job_epoch {
                job(job_epoch, cur_epoch);
            }
            let _ = done_tx.send(());
        });

        {
            let mut q = slot.queue.lock().unwrap();
            if is_move {
                q.pending_move = Some((epoch, job_id, wrapped));
            } else {
                q.pending_resize = Some((epoch, job_id, wrapped));
            }
        }

        if slot
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let worker_slot = slot.clone();
            let name = format!("deskpane-geom-{}", &window_id[..window_id.len().min(12)]);
            let spawned = std::thread::Builder::new().name(name).spawn(move || loop {
                while let Some((is_mv, job_epoch, task)) = worker_slot.take_next() {
                    let cur_epoch = if is_mv {
                        &worker_slot.move_epoch
                    } else {
                        &worker_slot.resize_epoch
                    };
                    if cur_epoch.load(Ordering::Acquire) == job_epoch {
                        task(job_epoch, cur_epoch);
                    }
                }
                // Release `busy` and re-check once so an enqueue racing with exit cannot strand.
                let q = worker_slot.queue.lock().unwrap();
                if q.pending_move.is_none() && q.pending_resize.is_none() {
                    worker_slot.busy.store(false, Ordering::Release);
                    break;
                }
            });
            if spawned.is_err() {
                // Only clear our own unstarted job; never touch a newer concurrent enqueue.
                let mut q = slot.queue.lock().unwrap();
                if is_move {
                    if q.pending_move
                        .as_ref()
                        .is_some_and(|(_, id, _)| *id == job_id)
                    {
                        q.pending_move = None;
                    }
                } else if q
                    .pending_resize
                    .as_ref()
                    .is_some_and(|(_, id, _)| *id == job_id)
                {
                    q.pending_resize = None;
                }
                slot.busy.store(false, Ordering::Release);
                return SubmitOutcome::SpawnFailed;
            }
        }

        if done_rx.recv_timeout(timeout).is_ok() {
            SubmitOutcome::Completed
        } else {
            SubmitOutcome::TimedOut
        }
    }
}

/// Tracks the **latest** uncompleted raw outer move target per window strictly
/// by monotonic sequence number and completion evidence (`complete_up_to`).
///
/// Storing only the latest entry guarantees O(1) bounded memory under arbitrary
/// coalesced bursts while still preserving the latest target until its own
/// sequence completes (or is cleared on retry exhaustion / cancellation / close).
#[derive(Default)]
pub struct PendingMoveTracker {
    entries: HashMap<String, (u64, (i32, i32))>,
}

impl PendingMoveTracker {
    /// Returns the number of windows with an uncompleted move target.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the latest uncompleted raw outer target origin for `window_id`, if any.
    pub fn target_for(&self, window_id: &str) -> Option<(i32, i32)> {
        self.entries.get(window_id).map(|&(_, origin)| origin)
    }

    /// Returns `true` only when no move target is pending for `window_id`.
    pub fn is_destination_settled(&self, window_id: &str) -> bool {
        !self.entries.contains_key(window_id)
    }

    /// Replaces any older uncompleted move target for `window_id` with `(seq, origin)`.
    pub fn record(&mut self, window_id: &str, seq: u64, target_raw_origin: (i32, i32)) {
        self.entries
            .insert(window_id.to_string(), (seq, target_raw_origin));
    }

    /// Clears the target for `window_id` if its sequence is `<= completed_seq`.
    pub fn complete_up_to(&mut self, window_id: &str, completed_seq: u64) {
        let clear = self
            .entries
            .get(window_id)
            .is_some_and(|&(seq, _)| seq <= completed_seq);
        if clear {
            self.entries.remove(window_id);
        }
    }

    /// Clears the target for `window_id` only if its sequence matches `target_seq`
    /// (e.g. if `SetWindowPos` failed or deferred retries were exhausted).
    pub fn remove_seq(&mut self, window_id: &str, target_seq: u64) {
        let clear = self
            .entries
            .get(window_id)
            .is_some_and(|&(seq, _)| seq == target_seq);
        if clear {
            self.entries.remove(window_id);
        }
    }

    pub fn remove(&mut self, window_id: &str) {
        self.entries.remove(window_id);
    }
}

/// Tracks the latest requested visible size (un-clamped, for deferred retries),
/// the effective clamped target from the last successful write (for retirement),
/// the outer dimensions actually written, and the **scaled** frame insets used
/// to issue the resize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingSizeCorrection {
    pub request_seq: u64,
    /// Original un-clamped requested visible dimensions (used while deferred).
    pub desired_vis: (u32, u32),
    /// Clamped visible target from the last successful write (used to retire).
    pub effective_target: (u32, u32),
    pub issued_outer: (i32, i32),
    pub issued_insets: (i32, i32, i32, i32),
    /// True when a responsiveness probe or initial write failed and this target
    /// still needs its first successful write once the window recovers.
    pub deferred_apply: bool,
    pub retries_left: u8,
    /// Bounded observation polls allowed after a successful write before a
    /// stable size mismatch (e.g. app min/max limit or local user resize) retires.
    pub stable_polls_left: u8,
}

impl PendingSizeCorrection {
    /// Returns `true` only once the latest resize write has completed, the
    /// observed outer dimensions match what was issued, and the visible size
    /// matches the **effective** (clamped) target within 1px.
    pub fn can_retire(
        &self,
        completed_seq: u64,
        observed_outer: (i32, i32),
        observed_vis: (u32, u32),
    ) -> bool {
        !self.deferred_apply
            && completed_seq >= self.request_seq
            && observed_outer.0.abs_diff(self.issued_outer.0) < 2
            && observed_outer.1.abs_diff(self.issued_outer.1) < 2
            && self.is_satisfied(observed_vis)
    }

    pub fn needs_correction(
        &self,
        current_seq: u64,
        completed_seq: u64,
        observed_insets: (i32, i32, i32, i32),
        observed_vis: (u32, u32),
    ) -> bool {
        self.request_seq == current_seq
            && self.retries_left > 0
            && (self.deferred_apply
                || (completed_seq >= self.request_seq
                    && observed_insets != self.issued_insets
                    && (observed_vis.0.abs_diff(self.effective_target.0) >= 2
                        || observed_vis.1.abs_diff(self.effective_target.1) >= 2)))
    }

    pub fn is_satisfied(&self, observed_vis: (u32, u32)) -> bool {
        observed_vis.0.abs_diff(self.effective_target.0) < 2
            && observed_vis.1.abs_diff(self.effective_target.1) < 2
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
