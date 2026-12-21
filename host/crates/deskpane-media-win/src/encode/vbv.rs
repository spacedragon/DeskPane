//! Optional live CBR buffer control. HEVC MFTs do not declare a common
//! unit. Use one frame in bits as a conservative numeric floor: even a
//! byte-based driver then gets at least a frame. Never enlarge the default.
//! This is not a hard access-unit size guarantee.
#[derive(Default)]
pub(super) struct Buffer {
    last: Option<u32>,
    original: Option<u32>,
    active: Option<u32>,
    writes_bytes: bool,
    disabled: bool,
}

impl Buffer {
    pub(super) fn update(
        &mut self,
        target: Option<u32>,
        limits: impl FnOnce() -> Option<(u32, u32, u32, u32)>,
        mut write: impl FnMut(u32) -> Option<u32>,
    ) -> Option<u32> {
        if target == self.last || self.disabled {
            return target.map(|_| self.active.unwrap_or(0));
        }
        self.last = target;
        let Some(goal) = target else {
            if let Some(old) = self.original.take() {
                let restore = if self.writes_bytes { old / 8 } else { old };
                if write(restore) != Some(old) {
                    self.disabled = true;
                    tracing::warn!("could not restore AMD CBR buffer");
                }
            }
            self.active = None;
            return None;
        };
        let selected = limits().and_then(|(current, lo, hi, step)| {
            if current == 0
                || !(lo..=hi).contains(&current)
                || step == 0
                || !(current - lo).is_multiple_of(step)
            {
                return None;
            }
            let old = self.original.unwrap_or(current);
            let steps = goal.saturating_sub(lo).div_ceil(step);
            let value = lo.saturating_add(steps.saturating_mul(step)).min(old);
            if !self.writes_bytes {
                if current == value {
                    return Some(value);
                }
                self.original = Some(old);
                let actual = write(value)?;
                if actual == value {
                    return Some(value);
                }
                // AMD MFT can take bytes on SetValue and return bits on
                // GetValue. Require an exact 8:1 echo before converting.
                if value.checked_mul(8) != Some(actual) || !old.is_multiple_of(8) {
                    return None;
                }
                self.writes_bytes = true;
            }
            let bytes = value.div_ceil(8);
            let expected = bytes.checked_mul(8)?;
            if bytes < lo || !(bytes - lo).is_multiple_of(step) || expected > old {
                return None;
            }
            self.original = Some(old);
            (write(bytes) == Some(expected)).then_some(expected)
        });
        if selected.is_none() {
            self.disabled = true;
            if self.original.take().is_some_and(|old| {
                write(if self.writes_bytes { old / 8 } else { old }) != Some(old)
            }) {
                tracing::warn!("could not roll back AMD CBR buffer");
            }
        }
        self.active = selected;
        tracing::info!(goal, ?selected, "AMD CBR buffer readback");
        Some(selected.unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amd_byte_write_bit_readback_and_restore() {
        let mut b = Buffer::default();
        let mut writes = vec![];
        let mut write = |v: u32| {
            writes.push(v);
            v.checked_mul(8)
        };
        let limits = |current| move || Some((current, 0, 500_000_000, 1));
        assert_eq!(
            b.update(Some(2_666_667), limits(480_000_000), &mut write),
            Some(2_666_672)
        );
        assert_eq!(
            b.update(Some(2_133_334), limits(2_666_672), &mut write),
            Some(2_133_336)
        );
        assert_eq!(b.update(None, || panic!(), &mut write), None);
        assert_eq!(writes, [2_666_667, 333_334, 266_667, 60_000_000]);
    }

    #[test]
    fn changes_only_on_transitions_and_restores() {
        let mut b = Buffer::default();
        let range = || Some((8_000_000, 0, 16_000_000, 1000));
        assert_eq!(b.update(Some(2_666_667), range, Some), Some(2_667_000));
        assert_eq!(
            b.update(Some(2_666_667), || panic!(), |_| panic!()),
            Some(2_667_000)
        );
        assert_eq!(
            b.update(
                None,
                || panic!(),
                |n| {
                    assert_eq!(n, 8_000_000);
                    Some(n)
                }
            ),
            None
        );
        assert_eq!(
            b.update(Some(9_000_000), range, |_| panic!()),
            Some(8_000_000)
        );
    }

    #[test]
    fn reject_ambiguous_ranges_and_roll_back_mismatched_readback() {
        for range in [
            None,
            Some((0, 0, 99, 1)),
            Some((50, 1, 99, 0)),
            Some((50, 1, 99, 2)),
        ] {
            assert_eq!(
                Buffer::default().update(Some(20), || range, |_| panic!()),
                Some(0)
            );
        }
        let mut b = Buffer::default();
        let mut writes = vec![];
        assert_eq!(
            b.update(
                Some(20),
                || Some((50, 0, 99, 1)),
                |n| {
                    writes.push(n);
                    Some(50)
                }
            ),
            Some(0)
        );
        assert_eq!(writes, [20, 50]);
        assert_eq!(b.update(Some(30), || panic!(), |_| panic!()), Some(0));
    }
}
