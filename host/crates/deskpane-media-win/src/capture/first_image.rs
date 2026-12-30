//! One instance per successful desktop duplication bind. There is no image
//! shared across binds, including a return to the same desktop name.
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Acquired {
    Empty,
    PointerOnly,
    NoTexture,
    Image,
}

pub(super) fn classify(present: i64, mouse: i64, shape_bytes: u32, surface: bool) -> Acquired {
    if present != 0 {
        if surface { Acquired::Image } else { Acquired::NoTexture }
    } else if mouse != 0 || shape_bytes != 0 {
        Acquired::PointerOnly
    } else {
        Acquired::Empty
    }
}

#[derive(Debug, Default)]
pub(super) struct FirstImage {
    ready: bool,
    masked: bool,
    attempts: u8,
    next: Option<Duration>,
}

impl FirstImage {
    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn desktop(&mut self) {
        self.ready = true;
    }

    pub fn observe_mask(&mut self, masked: bool) {
        self.masked |= masked;
    }

    /// Only called for a healthy duplication's idle/metadata-only result.
    /// Errors (including access loss) never enter the snapshot path.
    pub fn try_snapshot(&mut self, elapsed: Duration, ordinary_desktop: bool) -> bool {
        if self.ready
            || self.masked
            || !ordinary_desktop
            || elapsed < self.next.unwrap_or(Duration::from_millis(120))
        {
            return false;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.next = Some(
            elapsed
                + match self.attempts {
                    1 => Duration::from_millis(400),
                    2 => Duration::from_millis(1200),
                    _ => Duration::from_secs(5),
                },
        );
        true
    }
}

/// Check the original resolution before GDI can enlarge a tiny source or
/// shrink an oversized one into an otherwise acceptable intermediate bitmap.
pub(super) fn prepare_scaling(width: i32, height: i32, set_halftone: impl FnOnce() -> bool) -> bool {
    deskpane_protocol::FrostedPreview::supports_source(width as u32, height as u32)
        && set_halftone()
}

/// Fail closed if access disappears before or during a potentially slow copy.
pub(super) fn checked_snapshot<T>(
    mut current: impl FnMut() -> bool,
    copy: impl FnOnce() -> T,
) -> Option<T> {
    if !current() {
        return None;
    }
    let result = copy();
    current().then_some(result)
}

// A blank or masked screen is not evidence for authorizing control.
// Ignore alpha, which is unspecified for 32-bit BI_RGB.
pub(super) fn usable_bitmap(pixels: &[u32]) -> bool {
    pixels
        .first()
        .is_some_and(|p| pixels.iter().any(|x| (x ^ p) & 0x00ff_ffff != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_checks_the_original_source_and_requires_halftone() {
        for (w, h) in [(-1, 80), (128, 0), (127, 80), (128, 79), (16385, 80), (128, 16385)] {
            assert!(!prepare_scaling(w, h, || panic!("invalid source reached GDI")));
        }
        for (w, h) in [(128, 80), (1920, 1080), (16384, 16384)] {
            assert!(prepare_scaling(w, h, || true));
            assert!(!prepare_scaling(w, h, || false));
        }
    }

    #[test]
    fn pointer_only_and_missing_texture_never_prime_a_new_binding() {
        let first = FirstImage::default();
        assert_eq!(classify(0, 0, 0, true), Acquired::Empty);
        assert_eq!(classify(0, 0, 0, false), Acquired::Empty);
        assert_eq!(classify(0, 7, 0, true), Acquired::PointerOnly);
        assert_eq!(classify(0, 0, 64, false), Acquired::PointerOnly);
        assert_eq!(classify(17, 9, 8, false), Acquired::NoTexture);
        assert!(!first.ready());
        assert_eq!(classify(17, 9, 8, true), Acquired::Image);
        assert_eq!(classify(91, 0, 0, true), Acquired::Image);
    }

    #[test]
    fn static_initial_snapshot_is_bounded_and_stops_after_one_valid_image() {
        let mut first = FirstImage::default();
        let mut tries = Vec::new();
        for ms in (0..20_000).step_by(10) {
            if first.try_snapshot(Duration::from_millis(ms), true) {
                tries.push(ms);
            }
        }
        assert_eq!(tries, [120, 520, 1720, 6720, 11720, 16720]);
        assert!(!first.ready());
        first.desktop();
        assert!(first.ready());
        assert!(!first.try_snapshot(Duration::from_secs(3600), true));
    }

    #[test]
    fn rejects_a_desktop_switch_while_the_first_image_is_being_copied() {
        assert_eq!(
            checked_snapshot(|| false, || panic!("must not copy")),
            None::<u32>
        );
        let mut sequence = [true, false].into_iter();
        assert_eq!(checked_snapshot(|| sequence.next().unwrap(), || 7), None);
        assert_eq!(checked_snapshot(|| true, || 9), Some(9));
    }

    #[test]
    fn no_bootstrap_on_protected_or_masked_desktops_and_no_cross_bind_image() {
        let mut ordinary = FirstImage::default();
        ordinary.desktop();
        let mut switched = FirstImage::default();
        assert!(!switched.ready());
        assert!(!switched.try_snapshot(Duration::from_secs(1), false));
        switched.observe_mask(true);
        switched.observe_mask(false);
        assert!(!switched.try_snapshot(Duration::from_secs(2), true));
        assert!(!switched.ready());
        assert!(!usable_bitmap(&[]));
        assert!(!usable_bitmap(&[0, 0xff00_0000]));
        assert!(!usable_bitmap(&[0x33_33_33; 100]));
        assert!(usable_bitmap(&[0, 0x01_00_00]));
    }
}
