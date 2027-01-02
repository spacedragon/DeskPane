use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Sel},
    sel,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes};
pub use objc2_quartz_core::{CADisplayLink, CAFrameRateRange, CAFrameRateRangeDefault};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// Frame-rate range for a display link on a display refreshing at `hz`.
/// Asking for the display's own rate instead of the `(0, 0, 0)` default
/// keeps macOS from throttling a ProMotion panel to 60 Hz while it
/// judges the content static. Returns `None` when the rate is unknown
/// (`0`), so the link keeps the system default instead of guessing.
/// Only video windows call this; ordinary windows never set a range.
pub fn frame_rate_range_for_hz(hz: u32) -> Option<CAFrameRateRange> {
    (hz > 0).then(|| CAFrameRateRange::new(1.0, hz as f32, hz as f32))
}

/// The frame-rate range one link should apply, remembered so
/// `DisplayLink::recreate` can reapply it after a display move.
/// `None` is a distinct unknown state, never a remembered 60 Hz.
struct FrameRateRangeState(Cell<Option<CAFrameRateRange>>);

impl FrameRateRangeState {
    fn new() -> Self {
        Self(Cell::new(None))
    }

    /// Stores the range for `hz` and returns what the live link should
    /// be set to: the range, or `CAFrameRateRangeDefault` to restore
    /// the native default when the rate is unknown.
    fn set_for_hz(&self, hz: u32) -> CAFrameRateRange {
        let range = frame_rate_range_for_hz(hz);
        self.0.set(range);
        range.unwrap_or(unsafe { CAFrameRateRangeDefault })
    }

    fn get(&self) -> Option<CAFrameRateRange> {
        self.0.get()
    }
}

struct DisplayLinkTargetIvars {
    callback: Box<dyn Fn()>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DisplayLinkTargetIvars]
    struct DisplayLinkTarget;

    unsafe impl NSObjectProtocol for DisplayLinkTarget {}

    impl DisplayLinkTarget {
        #[unsafe(method(displayLinkFired:))]
        fn display_link_fired(&self, _link: &CADisplayLink) {
            // The callback may drop its `DisplayLink`, which calls `invalidate`
            // and releases the link's strong reference to `self`.
            let target = self.retain();
            (target.ivars().callback)();
        }
    }
);

impl DisplayLinkTarget {
    fn new(main_thread: MainThreadMarker, callback: impl Fn() + 'static) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(DisplayLinkTargetIvars {
            callback: Box::new(callback),
        });
        // SAFETY: `NSObject`'s `init` is its designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// A main-run-loop `CADisplayLink` shared across Apple platforms (macOS 14+ and
/// iOS/iPadOS).
///
/// Unlike `CAMetalDisplayLink`, `CADisplayLink` only paces frames: the renderer
/// acquires drawables from `CAMetalLayer` and presents them immediately instead
/// of queuing them for a `targetPresentationTimestamp` several refreshes ahead.
pub struct DisplayLink {
    link: Retained<CADisplayLink>,
    target: Retained<DisplayLinkTarget>,
    invalidated: Cell<bool>,
    /// Video windows only. Reapplied by [`Self::recreate`], so a window
    /// moved between displays keeps the range its owner last set.
    frame_rate_range: FrameRateRangeState,
    _main_thread: MainThreadMarker,
}

impl DisplayLink {
    /// Starts delivering vsync ticks on the main run loop in common modes using
    /// the `CADisplayLink` returned by `create(target, selector)`.
    pub fn new(
        main_thread: MainThreadMarker,
        create: impl FnOnce(&AnyObject, Sel) -> Retained<CADisplayLink>,
        callback: impl Fn() + 'static,
    ) -> Self {
        Self::build(main_thread, false, create, callback)
    }

    /// Creates a `CADisplayLink` registered on the main run loop in common
    /// modes, initially paused until [`Self::set_paused`] resumes it.
    pub fn new_paused(
        main_thread: MainThreadMarker,
        create: impl FnOnce(&AnyObject, Sel) -> Retained<CADisplayLink>,
        callback: impl Fn() + 'static,
    ) -> Self {
        Self::build(main_thread, true, create, callback)
    }

    fn build(
        main_thread: MainThreadMarker,
        paused: bool,
        create: impl FnOnce(&AnyObject, Sel) -> Retained<CADisplayLink>,
        callback: impl Fn() + 'static,
    ) -> Self {
        let target = DisplayLinkTarget::new(main_thread, callback);
        let link = Self::attach(&target, paused, None, create);
        Self {
            link,
            target,
            invalidated: Cell::new(false),
            frame_rate_range: FrameRateRangeState::new(),
            _main_thread: main_thread,
        }
    }

    fn attach(
        target: &DisplayLinkTarget,
        paused: bool,
        frame_rate_range: Option<CAFrameRateRange>,
        create: impl FnOnce(&AnyObject, Sel) -> Retained<CADisplayLink>,
    ) -> Retained<CADisplayLink> {
        let link = create(target, sel!(displayLinkFired:));
        if let Some(range) = frame_rate_range {
            link.setPreferredFrameRateRange(range);
        }
        link.setPaused(paused);
        // SAFETY: `DisplayLinkTarget` is main-thread-only, so this runs on the
        // main thread, and the main run loop outlives the link.
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        link
    }

    /// Replaces the `CADisplayLink` with a new one from `create`, keeping the
    /// callback and paused state. Does nothing once invalidated.
    pub fn recreate(&mut self, create: impl FnOnce(&AnyObject, Sel) -> Retained<CADisplayLink>) {
        if self.is_invalidated() {
            return;
        }
        let paused = self.is_paused();
        let frame_rate_range = self.frame_rate_range.get();
        self.link.invalidate();
        self.link = Self::attach(&self.target, paused, frame_rate_range, create);
    }

    /// Sets the frame-rate range for the display refreshing at `hz`.
    /// An unknown rate (`0`) restores the native default on the live
    /// link instead of keeping or inventing a previous rate. The stored
    /// value survives [`Self::recreate`].
    pub fn set_frame_rate_range_for_hz(&self, hz: u32) {
        self.link
            .setPreferredFrameRateRange(self.frame_rate_range.set_for_hz(hz));
    }

    pub fn frame_rate_range(&self) -> Option<CAFrameRateRange> {
        self.frame_rate_range.get()
    }

    /// Starts delivering vsync ticks for the main display on iOS/iPadOS.
    #[cfg(target_os = "ios")]
    pub fn for_main_display(main_thread: MainThreadMarker, callback: impl Fn() + 'static) -> Self {
        Self::new(
            main_thread,
            |target, selector| {
                // SAFETY: `DisplayLink::new` supplies a target implementing `selector`.
                unsafe { CADisplayLink::displayLinkWithTarget_selector(target, selector) }
            },
            callback,
        )
    }

    pub fn set_paused(&self, paused: bool) {
        self.link.setPaused(paused);
    }

    pub fn is_paused(&self) -> bool {
        self.link.isPaused()
    }

    pub fn invalidate(&self) {
        if !self.invalidated.replace(true) {
            self.link.invalidate();
        }
    }

    pub fn is_invalidated(&self) -> bool {
        self.invalidated.get()
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        self.invalidate();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DisplayLinkDebugState {
    pub attached: bool,
    pub active: bool,
    pub paused: bool,
    pub woken: bool,
    pub unsynced_video: bool,
    pub frame_rate_range: Option<CAFrameRateRange>,
}

#[derive(Default)]
struct FrameDemand {
    /// Whether the owner currently permits display-link ticks (e.g. visible and
    /// not inside a synchronous transaction draw).
    active: Cell<bool>,
    /// Whether GPUI asked for a frame since the current tick began.
    woken: Cell<bool>,
    /// Whether GPUI has presented since the previous tick began.
    presented: Cell<bool>,
    // DeskPane modification. An early draw calls begin_frame too, so only a
    // native tick may allow the next extra video draw.
    extra_used: Cell<bool>,
    video_generation: Cell<u64>,
    last_video_tick: Cell<Option<(f64, f32)>>,
    missed_refresh: Cell<bool>,
    /// DeskPane modification. When set by a video window with VSync off,
    /// `request_video` may present again between native ticks. Only a
    /// wake (a genuinely new decoded frame) can trigger it, so an idle
    /// window still draws nothing; the plain `request` path keeps its
    /// one-draw-per-tick limit.
    unsynced_video: Cell<bool>,
}

impl FrameDemand {
    fn stop(&self) {
        self.active.set(false);
        self.presented.set(false);
        self.reset_video();
    }

    fn reset_video(&self) {
        self.extra_used.set(false);
        self.reset_video_cadence();
        self.unsynced_video.set(false);
    }

    fn reset_video_cadence(&self) {
        self.last_video_tick.set(None);
        self.missed_refresh.set(false);
    }

    fn set_unsynced_video(&self, unsynced: bool) {
        self.unsynced_video.set(unsynced);
    }

    fn is_unsynced_video(&self) -> bool {
        self.unsynced_video.get()
    }

    // ProMotion can deliver callbacks every other refresh even when
    // CADisplayLink.duration reports the full rate. Compare timestamps
    // across consecutive ticks on the same range, allowing for jitter.
    fn video_tick(&self, timestamp: f64, hz: f32) {
        let previous = self.last_video_tick.replace(Some((timestamp, hz)));
        self.missed_refresh.set(previous.is_some_and(|(last, rate)| {
            rate == hz && (timestamp - last) * f64::from(hz) >= 1.5
        }));
    }

    fn wake(&self) -> bool {
        self.woken.set(true);
        self.active.get()
    }

    fn can_draw_early(&self) -> bool {
        self.active.get() && !self.presented.get()
    }

    fn begin_frame(&self) {
        self.woken.set(false);
        self.presented.set(false);
    }

    fn end_frame(&self) -> bool {
        let pause = !self.presented.get() && !self.woken.get();
        if pause {
            // Time spent idle is not a gap between active refreshes.
            self.reset_video_cadence();
        }
        pause
    }
}

// The caller can borrow the frame source of the window being drawn, not
// any other window's link. The weak token owns neither a view nor a frame.
struct FrameSource {
    demand: FrameDemand,
    draw: Box<dyn Fn()>,
    /// This window's link, once `DisplayLinkFrames::new` has created it,
    /// so an early-frame token can set its frame-rate range. Weak, so the
    /// source never keeps the link (and its target and callback) alive.
    link: RefCell<Option<Weak<RefCell<DisplayLink>>>>,
}

thread_local! {
    static CURRENT: RefCell<Option<EarlyFrame>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub struct EarlyFrame(Weak<FrameSource>);

/// Owns the video overrides for a single window. Another stream can
/// claim the same window before the old stream finishes tearing down.
pub struct VideoLink {
    frame: EarlyFrame,
    generation: u64,
}

impl VideoLink {
    fn source(&self) -> Option<Rc<FrameSource>> {
        self.frame.0.upgrade().filter(|source| {
            source.demand.video_generation.get() == self.generation
        })
    }

    pub fn frame(&self) -> Option<&EarlyFrame> {
        self.source().map(|_| &self.frame)
    }
}

impl Drop for VideoLink {
    fn drop(&mut self) {
        if let Some(source) = self.source() {
            source.demand.reset_video();
            self.frame.clone().set_frame_rate_range_for_hz(0);
        }
    }
}

impl FrameSource {
    /// The display-link callback entry point. Holds only a weak
    /// reference, so the link, its target and this callback do not form
    /// a reference cycle that outlives the window: once the owner drops
    /// its `FrameSource`, ticks become no-ops and the source is freed.
    fn tick_from_weak(source: &Weak<Self>) {
        if let Some(source) = source.upgrade() {
            source.tick();
        }
    }

    fn tick(self: &Rc<Self>) {
        self.demand.extra_used.set(false);
        if let Some(link) = self.link.borrow().as_ref().and_then(Weak::upgrade) {
            let link = link.borrow();
            if let Some(range) = link.frame_rate_range() {
                self.demand.video_tick(link.link.timestamp(), range.preferred);
            }
        }
        self.run();
    }

    fn run(self: &Rc<Self>) {
        struct Restore(Option<EarlyFrame>);
        impl Drop for Restore {
            fn drop(&mut self) {
                CURRENT.set(self.0.take());
            }
        }
        let _restore = Restore(CURRENT.replace(Some(EarlyFrame(Rc::downgrade(self)))));
        (self.draw)();
    }
}

impl EarlyFrame {
    pub fn current() -> Option<Self> {
        CURRENT.with_borrow(Clone::clone)
    }

    /// Claim before replacing the previous binding. Dropping it cannot
    /// reset the new binding, even during consecutive draws of one window.
    pub fn bind_video(self) -> Option<VideoLink> {
        let source = self.0.upgrade()?;
        let generation = source.demand.video_generation.get().wrapping_add(1);
        source.demand.video_generation.set(generation);
        Some(VideoLink { frame: self, generation })
    }

    /// Whether the last two native video callbacks spanned multiple refreshes.
    pub fn missed_video_refresh(&self) -> bool {
        self.0.upgrade().is_some_and(|source| source.demand.missed_refresh.get())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn current_unsynced_video() -> bool {
        Self::current()
            .and_then(|token| token.0.upgrade())
            .is_some_and(|source| source.demand.is_unsynced_video())
    }

    /// After a GPUI update returns, serve only already-invalidated content
    /// in an unused refresh interval. Never recurse or wake a stopped link.
    pub fn request(self) {
        self.draw(false);
    }

    /// Two video pictures can arrive between native ticks. Draw the second one
    /// too, once per tick, instead of letting a third picture replace it.
    /// With unsynced video, draw every woken picture instead of stopping
    /// after the first present in the tick.
    pub fn request_video(self) {
        self.draw(true);
    }

    /// Toggles unsynced video presentation on the window this token was
    /// captured from. A dead token (its window closed) is a no-op.
    pub fn set_unsynced_video(self, unsynced: bool) {
        if let Some(source) = self.0.upgrade() {
            source.demand.set_unsynced_video(unsynced);
        }
    }

    /// Sets the frame-rate range of this token's window for a display
    /// refreshing at `hz`, or clears it when `hz` is unknown. Other
    /// windows' links are untouched.
    pub fn set_frame_rate_range_for_hz(self, hz: u32) {
        if let Some(source) = self.0.upgrade() {
            // With an unknown rate, ticks no longer call video_tick.
            // Retire the previous display's missed-refresh permission now.
            if hz == 0 || source.demand.last_video_tick.get().is_some_and(|(_, rate)| rate != hz as f32) {
                source.demand.reset_video_cadence();
            }
            if let Some(link) = source.link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                link.borrow().set_frame_rate_range_for_hz(hz);
            }
        }
    }

    fn draw(self, extra: bool) {
        let Some(source) = self.0.upgrade() else {
            return;
        };
        let demand = &source.demand;
        if !demand.active.get() || !demand.woken.get() || CURRENT.with_borrow(Option::is_some) {
            return;
        }
        // Unsynced video bypasses only the presented/extra gate, and only
        // for the video path: `request()` and unwoken draws stay gated, so
        // this cannot spin when no new frame arrived.
        if demand.presented.get()
            && !(extra && demand.unsynced_video.get())
            && (!extra || demand.extra_used.replace(true))
        {
            return;
        }
        source.run();
    }
}

/// Demand-driven `CADisplayLink` frame state shared with GPUI's frame waker so
/// that waking a paused link does not need to acquire a platform window lock.
///
/// The link pauses after any tick in which GPUI neither presented nor asked for
/// another frame, so an idle window receives no callbacks.
pub struct DisplayLinkFrames {
    link: Rc<RefCell<DisplayLink>>,
    source: Rc<FrameSource>,
}

impl DisplayLinkFrames {
    pub fn new(
        main_thread: MainThreadMarker,
        create: impl FnOnce(&AnyObject, Sel) -> Retained<CADisplayLink>,
        callback: impl Fn() + 'static,
    ) -> Self {
        let source = Rc::new(FrameSource {
            demand: FrameDemand::default(),
            draw: Box::new(callback),
            link: RefCell::new(None),
        });
        let tick = Rc::downgrade(&source);
        let link = Rc::new(RefCell::new(DisplayLink::new_paused(
            main_thread,
            create,
            move || FrameSource::tick_from_weak(&tick),
        )));
        *source.link.borrow_mut() = Some(Rc::downgrade(&link));
        Self { link, source }
    }

    pub fn resume(&self) {
        self.source.demand.active.set(true);
        self.link.borrow().set_paused(false);
    }

    pub fn stop(&self) {
        self.source.demand.stop();
        self.link.borrow().set_paused(true);
    }

    pub fn invalidate(&self) {
        self.source.demand.stop();
        self.link.borrow().invalidate();
    }

    /// Replaces the `CADisplayLink` with a new one from `create`, keeping the
    /// frame demand and paused state.
    pub fn rebuild(&self, create: impl FnOnce(&AnyObject, Sel) -> Retained<CADisplayLink>) {
        // A new link starts a new timeline even at the same refresh rate.
        self.source.demand.reset_video_cadence();
        self.link.borrow_mut().recreate(create);
    }

    pub fn wake(&self) {
        if self.source.demand.wake() {
            self.link.borrow().set_paused(false);
        }
    }

    pub fn has_pending_wake(&self) -> bool {
        self.source.demand.woken.get()
    }

    pub fn clear_pending_wake(&self) {
        self.source.demand.woken.set(false);
    }

    pub fn did_present(&self) {
        self.source.demand.presented.set(true);
    }

    /// Whether new video pictures may present between native ticks.
    pub fn set_unsynced_video(&self, unsynced: bool) {
        self.source.demand.set_unsynced_video(unsynced);
    }

    pub fn is_unsynced_video(&self) -> bool {
        self.source.demand.is_unsynced_video()
    }

    /// Whether an input-triggered draw can present immediately without
    /// presenting more than once in the current refresh interval.
    pub fn can_draw_early(&self) -> bool {
        self.source.demand.can_draw_early()
    }

    pub fn begin_frame(&self) {
        self.source.demand.begin_frame();
    }

    /// Ends a tick, pausing the link if GPUI neither presented nor asked for
    /// another frame while it ran. Returns whether it paused.
    pub fn end_frame(&self) -> bool {
        let pause = self.source.demand.end_frame();
        if pause {
            self.link.borrow().set_paused(true);
        }
        pause
    }

    pub fn set_frame_rate_range_for_hz(&self, hz: u32) {
        EarlyFrame(Rc::downgrade(&self.source)).set_frame_rate_range_for_hz(hz);
    }

    pub fn debug_state(&self) -> DisplayLinkDebugState {
        DisplayLinkDebugState {
            attached: !self.link.borrow().is_invalidated(),
            active: self.source.demand.active.get(),
            paused: self.link.borrow().is_paused(),
            woken: self.source.demand.woken.get(),
            unsynced_video: self.source.demand.is_unsynced_video(),
            frame_rate_range: self.link.borrow().frame_rate_range(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_source(count: Rc<Cell<u32>>) -> Rc<FrameSource> {
        Rc::new(FrameSource {
            demand: FrameDemand::default(),
            draw: Box::new(move || {
                count.set(count.get() + 1);
                // A nested game wake during a GPUI update cannot reenter.
                let token = EarlyFrame::current().unwrap();
                let source = token.0.upgrade().unwrap();
                token.request();
                source.demand.begin_frame();
                source.demand.presented.set(true);
            }),
            link: RefCell::new(None),
        })
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_sync_tracks_the_drawing_window_and_returns_when_video_stops() {
        use crate::metal_renderer::update_display_sync;
        use objc2_quartz_core::CAMetalLayer;

        let layer = CAMetalLayer::new();
        let has_video = Rc::new(Cell::new(true));
        let window = Rc::new(FrameSource {
            demand: FrameDemand::default(),
            draw: Box::new({
                let layer = layer.clone();
                let has_video = has_video.clone();
                move || update_display_sync(&layer, has_video.get())
            }),
            link: RefCell::new(None),
        });
        let token = EarlyFrame(Rc::downgrade(&window));
        token.clone().set_unsynced_video(true);
        window.tick();
        assert!(!layer.displaySyncEnabled());
        assert!(!EarlyFrame::current_unsynced_video());
        token.clone().set_unsynced_video(false);
        window.tick();
        assert!(layer.displaySyncEnabled());
        token.set_unsynced_video(true);
        window.tick();
        assert!(!layer.displaySyncEnabled());
        has_video.set(false);
        window.tick();
        assert!(layer.displaySyncEnabled());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn leaving_network_video_restores_the_same_window_without_resetting_a_successor() {
        let observed = Rc::new(Cell::new(false));
        let window = Rc::new(FrameSource {
            demand: FrameDemand::default(),
            draw: Box::new({
                let observed = observed.clone();
                move || observed.set(EarlyFrame::current_unsynced_video())
            }),
            link: RefCell::new(None),
        });
        let other = video_source(Rc::new(Cell::new(0)));
        let token = EarlyFrame(Rc::downgrade(&window));
        let network = token.clone().bind_video().unwrap();
        network.frame().unwrap().clone().set_unsynced_video(true);
        window.tick();
        assert!(observed.get());
        assert!(!other.demand.is_unsynced_video());

        // Switch to a local surface without stopping the window's link.
        drop(network);
        window.tick();
        assert!(!observed.get());
        let old = token.clone().bind_video().unwrap();
        let reconnected = token.bind_video().unwrap();
        reconnected.frame().unwrap().clone().set_unsynced_video(true);
        assert!(old.frame().is_none());
        drop(old);
        window.tick();
        assert!(observed.get());
        drop(reconnected);
        window.tick();
        assert!(!observed.get());
        assert!(!other.demand.is_unsynced_video());
    }

    #[test]
    fn clearing_the_rate_retires_a_missed_refresh_even_without_another_video_tick() {
        let window = video_source(Rc::new(Cell::new(0)));
        let token = EarlyFrame(Rc::downgrade(&window));
        window.demand.video_tick(1.0, 120.0);
        window.demand.video_tick(1.017, 120.0);
        token.clone().set_frame_rate_range_for_hz(120);
        assert!(token.missed_video_refresh());
        token.clone().set_frame_rate_range_for_hz(0);
        assert!(!token.missed_video_refresh());
        window.demand.video_tick(2.0, 120.0);
        assert!(!token.missed_video_refresh());
        window.demand.video_tick(2.017, 120.0);
        assert!(token.missed_video_refresh());
        token.clone().set_frame_rate_range_for_hz(60);
        assert!(!token.missed_video_refresh());
    }

    #[test]
    fn a_skipped_video_refresh_is_local_and_resets_on_rate_change_or_stop() {
        let window = video_source(Rc::new(Cell::new(0)));
        let token = EarlyFrame(Rc::downgrade(&window));
        window.demand.video_tick(1.0, 120.0);
        assert!(!token.missed_video_refresh());
        window.demand.video_tick(1.0 + 1.0 / 60.0, 120.0);
        assert!(token.missed_video_refresh());
        window.demand.video_tick(1.025, 120.0);
        assert!(!token.missed_video_refresh());
        window.demand.video_tick(2.0, 60.0);
        assert!(!token.missed_video_refresh());
        window.demand.video_tick(2.0 + 1.0 / 60.0, 60.0);
        assert!(!token.missed_video_refresh());
        window.demand.video_tick(2.05, 60.0);
        assert!(token.missed_video_refresh());
        window.demand.stop();
        assert!(!token.missed_video_refresh());
    }

    #[test]
    fn game_draw_is_window_scoped_and_requires_active_pending_demand() {
        let count = Rc::new(Cell::new(0));
        let window = video_source(count.clone());
        let token = EarlyFrame(Rc::downgrade(&window));
        assert!(EarlyFrame::current().is_none());
        window.demand.active.set(true);
        token.clone().request();
        assert_eq!(count.get(), 0);
        window.demand.wake();
        token.clone().request();
        assert_eq!(count.get(), 1);
        assert!(EarlyFrame::current().is_none());
        window.demand.wake();
        token.clone().request();
        assert_eq!(count.get(), 1);
        window.demand.begin_frame();
        window.demand.wake();
        token.clone().request();
        assert_eq!(count.get(), 2);
        window.demand.stop();
        window.demand.wake();
        token.clone().request();
        assert_eq!(count.get(), 2);
        drop(window);
        let replacement = video_source(count.clone());
        replacement.demand.active.set(true);
        replacement.demand.wake();
        token.request();
        assert_eq!(count.get(), 2);
    }

    #[test]
    fn video_gets_one_extra_draw_per_native_tick() {
        let count = Rc::new(Cell::new(0));
        let window = video_source(count.clone());
        let token = EarlyFrame(Rc::downgrade(&window));
        window.demand.active.set(true);
        for _ in 0..3 {
            window.demand.wake();
            token.clone().request_video();
        }
        assert_eq!(count.get(), 2);
        // The tick draws the third picture and allows one more extra draw.
        window.tick();
        token.clone().request_video();
        assert_eq!(count.get(), 3);
        // Input keeps its limit of one draw between ticks.
        window.demand.wake();
        token.clone().request();
        assert_eq!(count.get(), 3);
        token.clone().request_video();
        assert_eq!(count.get(), 4);
        window.demand.stop();
        window.demand.wake();
        token.request_video();
        assert_eq!(count.get(), 4);
    }

    #[test]
    fn video_cadence_starts_fresh_after_idle_or_a_same_rate_rebuild() {
        for idle in [true, false] {
            for (gap, missed) in [(1.0 / 120.0, false), (2.0 / 120.0, true)] {
                let demand = FrameDemand::default();
                demand.set_unsynced_video(true);
                demand.video_tick(1.0, 120.0);
                demand.video_tick(1.017, 120.0);
                demand.presented.set(true);
                assert!(!demand.end_frame());
                assert!(demand.missed_refresh.get());
                demand.begin_frame();
                if idle {
                    assert!(demand.end_frame());
                } else {
                    demand.reset_video_cadence();
                }
                assert!(!demand.missed_refresh.get());
                assert!(demand.is_unsynced_video());
                demand.video_tick(3.0, 120.0);
                assert!(!demand.missed_refresh.get());
                demand.video_tick(3.0 + gap, 120.0);
                assert_eq!(demand.missed_refresh.get(), missed);
            }
        }
    }

    #[test]
    fn frames_pause_only_when_gpui_neither_presents_nor_asks_again() {
        let demand = FrameDemand::default();

        demand.begin_frame();
        demand.presented.set(true);
        assert!(
            !demand.end_frame(),
            "a frame that presented keeps the link running"
        );

        demand.begin_frame();
        demand.wake();
        assert!(
            !demand.end_frame(),
            "a wake during the tick, like a throttled frame's retry, keeps it running"
        );

        demand.wake();
        demand.begin_frame();
        assert!(
            demand.end_frame(),
            "a wake before the tick was served by it"
        );

        demand.presented.set(true);
        demand.begin_frame();
        assert!(
            demand.end_frame(),
            "a present before the tick, like an input-driven frame, was not this tick's"
        );

        demand.begin_frame();
        assert!(
            demand.end_frame(),
            "an idle tick pauses the link"
        );
    }

    #[test]
    fn early_draws_cap_at_one_present_until_next_tick() {
        let demand = FrameDemand::default();
        assert!(
            !demand.can_draw_early(),
            "an inactive link does not draw early"
        );

        demand.active.set(true);
        assert!(
            demand.can_draw_early(),
            "idle active window draws the first keypress immediately"
        );

        demand.presented.set(true);
        assert!(
            !demand.can_draw_early(),
            "a second keypress before vsync waits for the display-link tick"
        );

        demand.begin_frame();
        assert!(
            demand.can_draw_early(),
            "the next vsync tick re-allows an early draw once idle"
        );

        demand.presented.set(true);
        demand.stop();
        assert!(!demand.can_draw_early());
        demand.active.set(true);
        assert!(
            demand.can_draw_early(),
            "stopping resets the presented flag"
        );
    }

    #[test]
    fn frame_rate_range_follows_the_current_display_and_keeps_unknown_default() {
        assert_eq!(frame_rate_range_for_hz(0), None);
        for (hz, expected) in [(59, 59.0), (60, 60.0), (120, 120.0), (144, 144.0), (240, 240.0)] {
            let range = frame_rate_range_for_hz(hz).expect("known rate");
            assert_eq!(
                (range.minimum, range.maximum, range.preferred),
                (1.0, expected, expected),
                "hz {hz}"
            );
        }
    }

    #[test]
    fn frame_rate_range_state_tracks_moves_and_unknown_resets_to_default() {
        // Two independent links: one on 60 Hz, one moving 120 -> 144 -> unknown.
        let sixty = FrameRateRangeState::new();
        let moving = FrameRateRangeState::new();
        assert_eq!(sixty.get(), None);
        assert_eq!((sixty.set_for_hz(60).minimum, sixty.set_for_hz(60).maximum, sixty.set_for_hz(60).preferred), (1.0, 60.0, 60.0));
        // What recreate reapplies is the stored value.
        assert_eq!(sixty.get().map(|r| r.maximum), Some(60.0));
        assert_eq!(moving.set_for_hz(120).maximum, 120.0);
        assert_eq!(moving.set_for_hz(144).maximum, 144.0);
        // Unknown is distinct: it clears the stored override and asks
        // the live link for the native default, never reusing 144.
        let cleared = moving.set_for_hz(0);
        assert_eq!((cleared.minimum, cleared.maximum, cleared.preferred), (0.0, 0.0, 0.0));
        assert_eq!(moving.get(), None);
        assert_eq!(sixty.get().map(|r| r.maximum), Some(60.0));
        // A paused recreation reuses the stored range for the last known rate.
        assert_eq!(moving.set_for_hz(120).maximum, 120.0);
        assert_eq!(moving.get().map(|r| r.maximum), Some(120.0));
    }

    #[test]
    fn weak_tick_releases_the_source_once_the_owner_drops_it() {
        let count = Rc::new(Cell::new(0));
        let weak: Weak<FrameSource>;
        {
            let source = video_source(count.clone());
            weak = Rc::downgrade(&source);
            source.demand.active.set(true);
            FrameSource::tick_from_weak(&weak);
            assert_eq!(count.get(), 1);
        }
        // The callback's weak reference cannot keep the source alive.
        assert!(weak.upgrade().is_none());
        FrameSource::tick_from_weak(&weak);
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn unsynced_video_is_scoped_to_one_window() {
        let first = video_source(Rc::new(Cell::new(0)));
        let second = video_source(Rc::new(Cell::new(0)));
        let first_token = EarlyFrame(Rc::downgrade(&first));
        first_token.clone().set_unsynced_video(true);
        assert!(first.demand.is_unsynced_video());
        assert!(!second.demand.is_unsynced_video());
        // Setting a range on a source with no live link is a no-op.
        first_token.set_frame_rate_range_for_hz(144);
    }

    #[test]
    fn ninety_wakes_in_one_tick_submit_once_synced_and_ninety_times_unsynced() {
        // Synthetic 90 fps input on a 60 Hz display: one tick interval,
        // ninety wakes, no tick in between. The draw count is the
        // submission count; actual display rate is decided downstream
        // by the panel and is not asserted here.
        let count = Rc::new(Cell::new(0));
        let window = video_source(count.clone());
        let token = EarlyFrame(Rc::downgrade(&window));
        window.demand.active.set(true);
        for _ in 0..90 {
            window.demand.wake();
            token.clone().request_video();
        }
        assert_eq!(count.get(), 2);
        token.clone().set_unsynced_video(true);
        for _ in 0..90 {
            window.demand.wake();
            token.clone().request_video();
        }
        assert_eq!(count.get(), 92);
    }

    #[test]
    fn unsynced_video_does_not_draw_when_inactive() {
        let count = Rc::new(Cell::new(0));
        let window = video_source(count.clone());
        let token = EarlyFrame(Rc::downgrade(&window));
        token.clone().set_unsynced_video(true);
        window.demand.wake();
        token.request_video();
        assert_eq!(count.get(), 0);
    }

    #[test]
    fn unsynced_video_draws_each_woken_picture_between_ticks() {
        let count = Rc::new(Cell::new(0));
        let window = video_source(count.clone());
        let token = EarlyFrame(Rc::downgrade(&window));
        window.demand.active.set(true);
        // Synced: one present plus one extra draw per tick, then gated.
        for _ in 0..3 {
            window.demand.wake();
            token.clone().request_video();
        }
        assert_eq!(count.get(), 2);
        // Unsynced: every woken picture draws, with no tick in between.
        token.clone().set_unsynced_video(true);
        assert!(window.demand.is_unsynced_video());
        for _ in 0..3 {
            window.demand.wake();
            token.clone().request_video();
        }
        assert_eq!(count.get(), 5);
        // The plain request path keeps its one-draw-per-tick limit.
        window.demand.wake();
        token.clone().request();
        assert_eq!(count.get(), 5);
        // No wake, no draw: unsynced never spins on its own.
        window.demand.begin_frame();
        token.clone().request_video();
        assert_eq!(count.get(), 5);
        window.demand.wake();
        token.clone().request_video();
        assert_eq!(count.get(), 6);
        // A native tick draws once and resets the extra-draw allowance.
        window.tick();
        assert_eq!(count.get(), 7);
        // Turning it off restores the one-extra-draw cap for this tick.
        token.clone().set_unsynced_video(false);
        window.demand.wake();
        token.clone().request_video();
        assert_eq!(count.get(), 8);
        window.demand.wake();
        token.request_video();
        assert_eq!(count.get(), 8);
        window.demand.stop();
        assert!(!window.demand.is_unsynced_video());
    }

    #[test]
    fn unsynced_video_does_not_draw_without_a_wake() {
        let count = Rc::new(Cell::new(0));
        let window = video_source(count.clone());
        let token = EarlyFrame(Rc::downgrade(&window));
        window.demand.active.set(true);
        token.clone().set_unsynced_video(true);
        token.clone().request_video();
        assert_eq!(count.get(), 0);
        window.demand.wake();
        token.request_video();
        assert_eq!(count.get(), 1);
    }
}
