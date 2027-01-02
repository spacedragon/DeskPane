//! How GPUI shows a `PixelBuffer` and reports that it reached the screen.

use std::{cell::RefCell, sync::Arc};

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

/// The image identity for this frame's size. It changes only with resolution.
fn identity(frame: &PixelBuffer) -> (Arc<RenderImage>, Arc<VideoSurface>) {
    type Identity = (Arc<RenderImage>, Arc<VideoSurface>);
    thread_local!(static CURRENT: RefCell<Option<Identity>> = const { RefCell::new(None) });
    CURRENT.with_borrow_mut(|current| {
        let size = (frame.width, frame.height);
        if let Some(found) = current.as_ref().filter(|c| c.1.size() == size) {
            return found.clone();
        }
        // The atlas takes its size from the surface. This pixel is never drawn.
        let pixel = image::Frame::new(image::RgbaImage::new(1, 1));
        let image = Arc::new(RenderImage::new(vec![pixel]));
        let surface = VideoSurface::new(image.id, size.0, size.1);
        current.insert((image, surface)).clone()
    })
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
                let (image, surface) = identity(&frame);
                surface.show(&frame);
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
