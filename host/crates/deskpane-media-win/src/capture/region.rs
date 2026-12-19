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

/// Changed pixels inside the visible part of a window on one output.
///
/// Move and dirty rectangles often overlap, repeat, or split one change into
/// strips, so their areas cannot simply be added. The result is the exact
/// area of their union, found with a sweep over the rectangles' edges. The
/// buffers are kept between images; with at most `n` rectangles they hold a
/// few times `n` entries.
#[derive(Default)]
pub struct Changed {
    placement: Placement,
    window: [i32; 4],
    rects: Vec<[i32; 4]>,
    xs: Vec<i32>,
    // (y, left, right, +1 at a top edge or -1 at a bottom edge)
    edges: Vec<(i32, i32, i32, i32)>,
    count: Vec<i32>,
    covered: Vec<u64>,
}

impl Changed {
    /// Starts a new image.
    pub fn start(&mut self, placement: Placement, window: [i32; 4]) {
        self.placement = placement;
        self.window = clip(window, placement.bounds());
        self.rects.clear();
    }

    /// Adds a dirty rectangle or the destination of a moved one, in surface coordinates.
    pub fn add(&mut self, surface: [i32; 4]) {
        let r = clip(self.placement.to_desktop(surface), self.window);
        if area(r) > 0 {
            self.rects.push(r);
        }
    }

    /// Changed pixels and window pixels on this output.
    pub fn result(&mut self) -> (u32, u32) {
        let window = area(self.window).min(u32::MAX as u64);
        (self.union().min(window) as u32, window as u32)
    }

    fn union(&mut self) -> u64 {
        if self.rects.is_empty() {
            return 0;
        }
        self.xs.clear();
        self.edges.clear();
        for &[l, t, r, b] in &self.rects {
            self.xs.extend([l, r]);
            self.edges.extend([(t, l, r, 1), (b, l, r, -1)]);
        }
        self.xs.sort_unstable();
        self.xs.dedup();
        self.edges.sort_unstable_by_key(|e| e.0);
        // Every rectangle has width, so there are at least two x values.
        let spans = self.xs.len() - 1;
        self.count.clear();
        self.count.resize(4 * spans, 0);
        self.covered.clear();
        self.covered.resize(4 * spans, 0);
        let (mut total, mut last) = (0, self.edges[0].0);
        for i in 0..self.edges.len() {
            let (y, l, r, delta) = self.edges[i];
            total += self.covered[1] * (y - last) as u64;
            last = y;
            let from = self.xs.partition_point(|&x| x < l);
            let to = self.xs.partition_point(|&x| x < r);
            self.update(1, 0, spans, from, to, delta);
        }
        total
    }

    // Segment tree over the spans between sorted x values: node `node`
    // covers spans [lo, hi) and knows how much of that width is covered.
    fn update(&mut self, node: usize, lo: usize, hi: usize, from: usize, to: usize, delta: i32) {
        if to <= lo || hi <= from {
            return;
        }
        if from <= lo && hi <= to {
            self.count[node] += delta;
        } else {
            let mid = (lo + hi) / 2;
            self.update(2 * node, lo, mid, from, to, delta);
            self.update(2 * node + 1, mid, hi, from, to, delta);
        }
        self.covered[node] = if self.count[node] > 0 {
            (self.xs[hi] - self.xs[lo]) as u64
        } else if hi - lo == 1 {
            0
        } else {
            self.covered[2 * node] + self.covered[2 * node + 1]
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(placement: Placement, window: [i32; 4]) -> Changed {
        let mut c = Changed::default();
        c.start(placement, window);
        c
    }

    fn display(w: i32, h: i32) -> Placement {
        Placement {
            origin: (0, 0),
            size: (w, h),
            turns: 0,
        }
    }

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
        let mut c = changed(p, [1000, 100, 2020, 300]);
        c.add([0, 0, 50, 1080]);
        c.add([500, 500, 600, 600]);
        assert_eq!(c.result(), (50 * 200, 100 * 200));
        // Repeats and overlaps count once.
        c.add([0, 0, 50, 1080]);
        assert_eq!(c.result(), (50 * 200, 100 * 200));
        c.add([0, 0, 100, 1080]);
        assert_eq!(c.result(), (100 * 200, 100 * 200));
        // A window entirely on another display.
        let mut c = changed(p, [0, 0, 800, 600]);
        assert_eq!(c.result(), (0, 0));
        // The next image starts empty.
        let mut c = changed(p, [1000, 100, 2020, 300]);
        c.add([0, 0, 50, 1080]);
        c.result();
        c.start(p, [1000, 100, 2020, 300]);
        assert_eq!(c.result(), (0, 100 * 200));
    }

    #[test]
    fn overlapping_rectangles_count_once() {
        let window = [0, 0, 1920, 1080];
        // A move and a dirty rectangle one pixel apart.
        let mut c = changed(display(1920, 1080), window);
        c.add([100, 100, 350, 280]);
        c.add([101, 100, 351, 280]);
        assert_eq!(c.result().0, 251 * 180);
        for _ in 0..50 {
            c.add([100, 100, 350, 280]);
            c.add([120, 110, 330, 270]);
        }
        assert_eq!(c.result().0, 251 * 180);
        // Two separate regions add up.
        let mut c = changed(display(1920, 1080), window);
        c.add([100, 100, 350, 280]);
        c.add([600, 400, 850, 580]);
        assert_eq!(c.result().0, 2 * 250 * 180);
    }

    #[test]
    fn a_change_split_into_strips_keeps_its_area() {
        // 426 x 240 at 200 % scaling in a 1600 x 1000 window.
        let (x, y, w, h) = (413, 611, 852, 480);
        let mut whole = changed(display(3840, 2160), [7, 3, 3207, 2003]);
        whole.add([x, y, x + w, y + h]);
        let mut strips = changed(display(3840, 2160), [7, 3, 3207, 2003]);
        let mut gaps = changed(display(3840, 2160), [7, 3, 3207, 2003]);
        for i in 0..8 {
            let (l, r) = (x + i * w / 8, x + (i + 1) * w / 8);
            strips.add([l, y, r, y + h]);
            strips.add([x, y + i * h / 8, x + w, y + (i + 1) * h / 8]);
            gaps.add([l + 1, y, r, y + h]);
        }
        assert_eq!(whole.result(), (852 * 480, 3200 * 2000));
        assert_eq!(strips.result(), whole.result());
        assert_eq!(gaps.result().0, (852 - 8) * 480);
    }

    #[test]
    fn union_matches_a_pixel_count() {
        // Deterministic pseudo-random rectangles in a small window,
        // checked against a bitmap.
        let mut seed = 7u32;
        let mut next = |n: i32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as i32 % n
        };
        for _ in 0..200 {
            let mut c = changed(display(64, 48), [3, 2, 60, 45]);
            let mut bitmap = [[false; 64]; 48];
            for _ in 0..next(12) {
                let (l, t) = (next(70) - 3, next(54) - 3);
                let r = [l, t, l + next(30), t + next(30)];
                c.add(r);
                for row in bitmap.iter_mut().take(r[3].clamp(2, 45) as usize).skip(r[1].clamp(2, 45) as usize) {
                    for px in row.iter_mut().take(r[2].clamp(3, 60) as usize).skip(r[0].clamp(3, 60) as usize) {
                        *px = true;
                    }
                }
            }
            let expected = bitmap.iter().flatten().filter(|p| **p).count() as u32;
            assert_eq!(c.result(), (expected, 57 * 43));
        }
    }
}
