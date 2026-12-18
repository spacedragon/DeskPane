//! Changed area inside the foreground window, used only for scene detection.
//! Rectangles are `[left, top, right, bottom]` in desktop pixels.

/// Where one duplicated output sits on the desktop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Placement {
    pub origin: (i32, i32),
    /// Width and height on the desktop, after rotation.
    pub size: (i32, i32),
    /// Clockwise quarter turns from the duplicated surface to the desktop.
    pub turns: u8,
}

impl Placement {
    /// Maps a rectangle of the unrotated duplication surface to the desktop.
    pub fn to_desktop(&self, [l, t, r, b]: [i32; 4]) -> [i32; 4] {
        let (w, h) = self.size;
        let [l, t, r, b] = match self.turns {
            1 => [w - b, l, w - t, r],
            2 => [w - r, h - b, w - l, h - t],
            3 => [t, h - r, b, h - l],
            _ => [l, t, r, b],
        };
        let (x, y) = self.origin;
        [l + x, t + y, r + x, b + y]
    }

    fn bounds(&self) -> [i32; 4] {
        let (x, y) = self.origin;
        [x, y, x + self.size.0, y + self.size.1]
    }
}

fn clip(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ]
}

fn area(r: [i32; 4]) -> u64 {
    if r[2] <= r[0] || r[3] <= r[1] {
        return 0;
    }
    (r[2] - r[0]) as u64 * (r[3] - r[1]) as u64
}

/// Sums changed pixels inside the visible part of a window on one output.
pub struct Changed {
    placement: Placement,
    window: [i32; 4],
    changed: u64,
    // One frame often repeats the same rectangle for several presents.
    recent: [[i32; 4]; 8],
    next: usize,
}

impl Changed {
    pub fn new(placement: Placement, window: [i32; 4]) -> Self {
        Self {
            placement,
            window: clip(window, placement.bounds()),
            changed: 0,
            recent: [[0; 4]; 8],
            next: 0,
        }
    }

    /// Adds a dirty rectangle or the destination of a moved one, in surface coordinates.
    pub fn add(&mut self, surface: [i32; 4]) {
        let r = clip(self.placement.to_desktop(surface), self.window);
        let a = area(r);
        if a == 0 || self.recent.contains(&r) {
            return;
        }
        self.recent[self.next % self.recent.len()] = r;
        self.next += 1;
        self.changed += a;
    }

    /// Changed pixels and window pixels on this output. Overlapping
    /// rectangles may count twice, so the first is capped by the second.
    pub fn result(&self) -> (u32, u32) {
        let window = area(self.window).min(u32::MAX as u64);
        (self.changed.min(window) as u32, window as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_maps_surface_corners_to_desktop_corners() {
        // A 1920 x 1080 panel shown in portrait on a display left of the primary.
        let origin = (-1080, -200);
        for (turns, corner) in [
            (0, [-1080, -200, -1070, -190]),
            (1, [-10, -200, 0, -190]),
            (2, [830, 870, 840, 880]),
            (3, [-1080, 1710, -1070, 1720]),
        ] {
            let size = if turns % 2 == 1 {
                (1080, 1920)
            } else {
                (1920, 1080)
            };
            let p = Placement {
                origin,
                size,
                turns,
            };
            // Top-left 10 x 10 pixels of the surface.
            assert_eq!(p.to_desktop([0, 0, 10, 10]), corner, "turns {turns}");
        }
    }

    #[test]
    fn counts_only_the_visible_part_of_the_window() {
        let p = Placement {
            origin: (1920, 0),
            size: (1920, 1080),
            turns: 0,
        };
        // Window spans the primary and this display; 100 px are on this one.
        let mut c = Changed::new(p, [1000, 100, 2020, 300]);
        c.add([0, 0, 50, 1080]);
        c.add([500, 500, 600, 600]);
        assert_eq!(c.result(), (50 * 200, 100 * 200));
        // Repeats count once, and overlaps never exceed the window.
        c.add([0, 0, 50, 1080]);
        assert_eq!(c.result(), (50 * 200, 100 * 200));
        c.add([0, 0, 100, 1080]);
        assert_eq!(c.result(), (100 * 200, 100 * 200));
        // A window entirely on another display.
        let c = Changed::new(p, [0, 0, 800, 600]);
        assert_eq!(c.result(), (0, 0));
    }
}
