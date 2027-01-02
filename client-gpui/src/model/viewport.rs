use crate::model::state::ScaleMode;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointF {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SizeF {
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl RectF {
    pub const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    pub fn contains(&self, pt: PointF) -> bool {
        self.width > 0.0
            && self.height > 0.0
            && pt.x >= self.x
            && pt.x <= self.x + self.width
            && pt.y >= self.y
            && pt.y <= self.y + self.height
    }
}

/// Computes the effective displayed video rect inside `container` (top-left origin, matching GPUI).
pub fn effective_video_rect(
    container: SizeF,
    video_width: u32,
    video_height: u32,
    scale_mode: ScaleMode,
) -> RectF {
    if container.width <= 0.0
        || container.height <= 0.0
        || video_width == 0
        || video_height == 0
    {
        return RectF::ZERO;
    }

    let vw = video_width as f64;
    let vh = video_height as f64;

    let (target_w, target_h) = match scale_mode {
        ScaleMode::FitWindow => {
            let container_aspect = container.width / container.height;
            let video_aspect = vw / vh;
            if container_aspect > video_aspect {
                let h = container.height;
                let w = h * video_aspect;
                (w, h)
            } else {
                let w = container.width;
                let h = w / video_aspect;
                (w, h)
            }
        }
        ScaleMode::Original1to1 => (vw, vh),
    };

    RectF {
        x: (container.width - target_w) * 0.5,
        y: (container.height - target_h) * 0.5,
        width: target_w,
        height: target_h,
    }
}

/// Whether a window point is inside the displayed video rect, after
/// subtracting the title bar. Points in the title bar, HUD area, or
/// letterbox bars are outside, which is what restores the local cursor.
/// `window_pt` uses GPUI window coordinates (top-left origin).
pub fn window_point_in_video_rect(
    window_pt: PointF,
    titlebar_height: f64,
    container: SizeF,
    video_width: u32,
    video_height: u32,
    scale_mode: ScaleMode,
) -> bool {
    let canvas_pt = PointF {
        x: window_pt.x,
        y: window_pt.y - titlebar_height,
    };
    canvas_pt.y >= 0.0
        && effective_video_rect(container, video_width, video_height, scale_mode).contains(canvas_pt)
}

/// Maps a point in GPUI canvas coordinates (top-left origin) to normalized Windows desktop
/// coordinates `(x, y)` in `[0.0, 1.0]`.
///
/// Returns `None` when the point falls inside letterbox/pillarbox black bars (unless `clamp_to_edge`
/// is true, e.g. while dragging).
pub fn normalized_video_point(
    canvas_pt: PointF,
    container: SizeF,
    video_width: u32,
    video_height: u32,
    scale_mode: ScaleMode,
    clamp_to_edge: bool,
) -> Option<PointF> {
    let rect = effective_video_rect(container, video_width, video_height, scale_mode);
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    if !clamp_to_edge && !rect.contains(canvas_pt) {
        return None;
    }
    let nx = ((canvas_pt.x - rect.x) / rect.width).clamp(0.0, 1.0);
    let ny = ((canvas_pt.y - rect.y) / rect.height).clamp(0.0, 1.0);
    Some(PointF { x: nx, y: ny })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titlebar_and_letterbox_are_outside_the_video_rect() {
        // 16:9 frame in a 1000x800 canvas letterboxes top and bottom:
        // video rect is y in [118.75, 681.25].
        let container = SizeF { width: 1000.0, height: 800.0 };
        let args = (container, 1920, 1080, ScaleMode::FitWindow);
        assert!(window_point_in_video_rect(PointF { x: 500.0, y: 44.0 + 200.0 }, 44.0, args.0, args.1, args.2, args.3));
        // Title bar (window y < 44) is outside even above the video.
        assert!(!window_point_in_video_rect(PointF { x: 500.0, y: 20.0 }, 44.0, args.0, args.1, args.2, args.3));
        // Letterbox bar inside the canvas is outside.
        assert!(!window_point_in_video_rect(PointF { x: 500.0, y: 44.0 + 50.0 }, 44.0, args.0, args.1, args.2, args.3));
        // No frame yet: nothing is inside.
        assert!(!window_point_in_video_rect(PointF { x: 500.0, y: 200.0 }, 44.0, container, 0, 0, ScaleMode::FitWindow));
        // Fullscreen has no title bar offset.
        assert!(window_point_in_video_rect(PointF { x: 500.0, y: 200.0 }, 0.0, args.0, args.1, args.2, args.3));
    }
}
