//! How GPUI shows a decoded frame on Linux and reports that it was drawn.
//!
//! GPUI's wgpu renderer has no video surface. Each frame is therefore an
//! ordinary BGRA image: the decoder thread builds it, the paint step draws it
//! and the window's atlas forgets the previous frame. Layout, clipping and
//! scaling stay GPUI's own, and the renderer confirms submission.

use std::{cell::RefCell, collections::HashMap, sync::Arc};

use gpui_kit::*;

use super::PixelBuffer;

/// macOS can draw early inside a display-link interval. Nothing to request here.
#[derive(Clone)]
pub enum EarlyFrame {}

impl EarlyFrame {
    pub fn current() -> Option<Self> {
        None
    }
    pub fn request(self) {
        match self {}
    }
    pub fn set_unsynced_video(self, _unsynced: bool) {}
    pub fn set_frame_rate_range_for_hz(self, _hz: u32) {}
}

#[derive(Clone, Copy, Debug)]
pub enum SurfaceEvent {
    Committed,
    /// Seconds on the monotonic clock of `NativeBridge::mach_now_ns`.
    Presented(f64),
}
pub type SurfaceTrace = Arc<dyn Fn(SurfaceEvent) + Send + Sync>;

pub fn trace_surface(observer: Option<(usize, SurfaceTrace)>) {
    gpui_wgpu::observe_image(observer.map(|(id, trace)| {
        let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            trace(SurfaceEvent::Committed);
            trace(SurfaceEvent::Presented(super::now_ns() as f64 / 1e9));
        });
        (id, callback)
    }));
}

pub fn frame_id(frame: &PixelBuffer) -> usize {
    frame.id.0
}

pub fn watch_windows(cx: &App) {
    cx.on_window_closed(|_, id| forget(id)).detach();
}

fn forget(id: WindowId) {
    SHOWN.with_borrow_mut(|shown| shown.remove(&id));
}

thread_local! {
    /// The frame each window drew last, to release it from that window's atlas.
    static SHOWN: RefCell<HashMap<WindowId, PixelBuffer>> = RefCell::default();
}

/// Draws the frame and lets the window's atlas drop the one before it.
fn paint(frame: &PixelBuffer, target: Bounds<Pixels>, window: &mut Window) {
    if let Err(error) =
        window.paint_image(target, target, Corners::default(), frame.clone(), 0, false)
    {
        tracing::warn!(%error, "video frame was not drawn");
        return;
    }
    let previous = SHOWN
        .with_borrow_mut(|shown| shown.insert(window.window_handle().window_id(), frame.clone()));
    if let Some(previous) = previous.filter(|p| !Arc::ptr_eq(p, frame)) {
        // Deferred by GPUI until no drawn frame uses it.
        let _ = window.drop_image(previous);
    }
}

pub struct VideoElement {
    frame: PixelBuffer,
    fit: ObjectFit,
    style: StyleRefinement,
}

/// Counterpart of `gpui::surface` for a Linux `PixelBuffer`.
pub fn video_surface(frame: PixelBuffer) -> VideoElement {
    VideoElement {
        frame,
        fit: ObjectFit::Contain,
        style: StyleRefinement::default(),
    }
}

impl VideoElement {
    pub fn object_fit(mut self, fit: ObjectFit) -> Self {
        self.fit = fit;
        self
    }
}

impl Styled for VideoElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for VideoElement {
    type Element = AnyElement;

    fn into_element(self) -> AnyElement {
        let Self { frame, fit, style } = self;
        let mut element = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let size = frame.size(0);
                paint(&frame, fit.get_bounds(bounds, size), window);
            },
        );
        *element.style() = style;
        element.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, RenderImage, WindowId, SHOWN, forget};
    #[test]
    fn closing_windows_releases_the_last_image() {
        for n in 1u64..=32 {
            let id = WindowId::from(n);
            let image = Arc::new(RenderImage::new([image::Frame::new(
                image::RgbaImage::new(1, 1),
            )]));
            let weak = Arc::downgrade(&image);
            SHOWN.with_borrow_mut(|shown| shown.insert(id, image));
            forget(id);
            assert!(weak.upgrade().is_none());
        }
    }
}
