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

const CELLS: usize = 128;

/// Changed pixels inside the visible part of a window on one output.
///
/// Move and dirty rectangles often overlap, so their areas cannot simply be
/// added. The window is divided into at most 128 x 128 cells and a cell
/// counts only when one rectangle covers it completely. No pixel counts
/// twice, so the result never exceeds the union of the rectangles; it is
/// exact for windows up to 128 pixels in each direction and otherwise misses
/// at most one cell along each edge of a changed region. Fixed size, no
/// allocation.
pub struct Changed {
    placement: Placement,
    window: [i32; 4],
    cell: (i32, i32),
    rows: [u128; CELLS],
}

impl Changed {
    pub fn new(placement: Placement, window: [i32; 4]) -> Self {
        let window = clip(window, placement.bounds());
        let (w, h) = (window[2] - window[0], window[3] - window[1]);
        let size = |px: i32| ((px.max(1) + CELLS as i32 - 1) / CELLS as i32).max(1);
        Self {
            placement,
            window,
            cell: (size(w), size(h)),
            rows: [0; CELLS],
        }
    }

    // Cells of one axis that [from, to) covers completely, as a range.
    fn span(from: i32, to: i32, cell: i32, len: i32) -> (usize, usize) {
        let count = (len + cell - 1) / cell;
        let first = (from + cell - 1) / cell;
        let end = if to >= len { count } else { to / cell };
        (first as usize, end.max(first) as usize)
    }

    /// Adds a dirty rectangle or the destination of a moved one, in surface coordinates.
    pub fn add(&mut self, surface: [i32; 4]) {
        let r = clip(self.placement.to_desktop(surface), self.window);
        if area(r) == 0 {
            return;
        }
        let [x, y, right, bottom] = self.window;
        let (cw, ch) = self.cell;
        let (c0, c1) = Self::span(r[0] - x, r[2] - x, cw, right - x);
        let (r0, r1) = Self::span(r[1] - y, r[3] - y, ch, bottom - y);
        if c0 >= c1 {
            return;
        }
        let mask = (u128::MAX >> (CELLS - (c1 - c0))) << c0;
        for row in &mut self.rows[r0..r1] {
            *row |= mask;
        }
    }

    /// Changed pixels and window pixels on this output.
    pub fn result(&self) -> (u32, u32) {
        let [x, y, right, bottom] = self.window;
        let window = area(self.window).min(u32::MAX as u64);
        if window == 0 {
            return (0, 0);
        }
        let (cw, ch) = self.cell;
        let (w, h) = (right - x, bottom - y);
        // Pixels in cell `i` of an axis; the last cell may be cut short.
        let extent = |i: i32, cell: i32, len: i32| (len.min((i + 1) * cell) - i * cell).max(0) as u64;
        let mut changed = 0;
        for (i, row) in self.rows.iter().enumerate().filter(|(_, row)| **row != 0) {
            let height = extent(i as i32, ch, h);
            let mut bits = *row;
            while bits != 0 {
                let c = bits.trailing_zeros() as i32;
                bits &= bits - 1;
                changed += extent(c, cw, w) * height;
            }
        }
        (changed.min(window) as u32, window as u32)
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
        // Repeats and overlaps count once.
        c.add([0, 0, 50, 1080]);
        assert_eq!(c.result(), (50 * 200, 100 * 200));
        c.add([0, 0, 100, 1080]);
        assert_eq!(c.result(), (100 * 200, 100 * 200));
        // A window entirely on another display.
        let c = Changed::new(p, [0, 0, 800, 600]);
        assert_eq!(c.result(), (0, 0));
    }

    #[test]
    fn overlapping_rectangles_count_once() {
        let p = Placement {
            origin: (0, 0),
            size: (1920, 1080),
            turns: 0,
        };
        let window = [0, 0, 1920, 1080];
        // A move and a dirty rectangle one pixel apart: 45,180 distinct
        // pixels, although their areas add up to 90,000.
        let mut c = Changed::new(p, window);
        c.add([100, 100, 350, 280]);
        c.add([101, 100, 351, 280]);
        let (changed, _) = c.result();
        assert!((40_000..=45_180).contains(&changed), "{changed}");
        // The same changes repeated many times in one image.
        for _ in 0..50 {
            c.add([100, 100, 350, 280]);
            c.add([120, 110, 330, 270]);
        }
        assert_eq!(c.result().0, changed);
        // Two separate regions of the same size do add up.
        let mut c = Changed::new(p, window);
        c.add([100, 100, 350, 280]);
        c.add([600, 400, 850, 580]);
        let (changed, _) = c.result();
        assert!((80_000..=90_000).contains(&changed), "{changed}");
    }

    #[test]
    fn a_small_video_in_a_large_window_keeps_most_of_its_area() {
        // 426 x 240 at 200 % scaling in a 1600 x 1000 window, off the grid.
        let p = Placement {
            origin: (0, 0),
            size: (3840, 2160),
            turns: 0,
        };
        let mut c = Changed::new(p, [7, 3, 3207, 2003]);
        c.add([413, 611, 413 + 852, 611 + 480]);
        let (changed, window) = c.result();
        assert_eq!(window, 3200 * 2000);
        // At least 80,000 logical pixels survive.
        assert!((4 * 80_000..=852 * 480).contains(&changed), "{changed}");
    }
}
