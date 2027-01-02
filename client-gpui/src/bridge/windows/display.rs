//! How GPUI shows a `PixelBuffer` and reports that it reached the screen.

use std::sync::Arc;

use super::PixelBuffer;
use gpui_d3d11::video::VideoSurface;
pub use gpui_d3d11::video::{SurfaceEvent, frame_id, trace_surface};
use gpui_kit::*;

/// macOS can draw early inside a display-link interval. The Windows renderer
/// already draws on the next vertical blank, so there is nothing to request.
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

/// Equal-sized videos in different windows must not share mutable pixels.
fn identity(frame: &PixelBuffer, window: &mut Window) -> (Arc<RenderImage>, Arc<VideoSurface>) {
    type Identity = (Arc<RenderImage>, Arc<VideoSurface>);
    window.with_global_id("deskpane-video".into(), |id, window| {
        window.with_element_state(id, |previous: Option<Identity>, _| {
            let size = (frame.width, frame.height);
            let current = previous.filter(|c| c.1.size() == size).unwrap_or_else(|| {
                // The atlas takes its size from the surface. This pixel is never drawn.
                let pixel = image::Frame::new(image::RgbaImage::new(1, 1));
                let image = Arc::new(RenderImage::new(vec![pixel]));
                let surface = VideoSurface::new(image.id, size.0, size.1);
                (image, surface)
            });
            (current.clone(), current)
        })
    })
}

// GPUI runs these on the swap chain's UI thread, even if the decoder
// never produces another frame. A closed window drops the callback.
fn poll_display(window: &Window, surface: std::sync::Weak<VideoSurface>) {
    window.on_next_frame(move |window, cx| {
        let Some(delay) = surface.upgrade().and_then(|s| s.poll()) else { return };
        if delay.is_zero() {
            poll_display(window, surface);
            return;
        }
        window.spawn(cx, async move |cx| {
            cx.background_executor().timer(delay).await;
            let _ = cx.update(|window, _| {
                let Some(current) = surface.upgrade() else { return };
                // A missing submission ID requires a fresh Present. When
                // only statistics are late, leave the original flip intact.
                if current.needs_redraw() {
                    window.refresh();
                }
                poll_display(window, surface);
            });
        }).detach();
    });
}

pub struct VideoElement {
    frame: PixelBuffer,
    fit: ObjectFit,
    style: StyleRefinement,
}

/// Counterpart of `gpui::surface` for a Windows `PixelBuffer`.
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
                let (image, surface) = identity(&frame, window);
                surface.show(&frame);
                if surface.begin_poll() {
                    poll_display(window, Arc::downgrade(&surface));
                }
                let size = size(
                    DevicePixels(frame.width as i32),
                    DevicePixels(frame.height as i32),
                );
                let target = fit.get_bounds(bounds, size);
                if let Err(error) =
                    window.paint_image(target, target, Corners::default(), image, 0, false)
                {
                    tracing::warn!(%error, "video frame was not drawn");
                }
            },
        );
        *element.style() = style;
        element.into_any_element()
    }
}
