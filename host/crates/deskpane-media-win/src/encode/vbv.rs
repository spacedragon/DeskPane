//! Optional live CBR buffer control. HEVC MFTs do not declare a common
//! unit. Use one frame in bits as a conservative numeric floor: even a
//! byte-based driver then gets at least a frame. Never enlarge the default.
//! This is not a hard access-unit size guarantee.
#[derive(Default)]
pub(super) struct Buffer {
    last: Option<u32>,
    original: Option<u32>,
    active: Option<u32>,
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
                if write(old) != Some(old) {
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
            if current != value {
                self.original = Some(old);
                if write(value) != Some(value) {
                    return None;
                }
            }
            Some(value)
        });
        if selected.is_none() {
            self.disabled = true;
            if self
                .original
                .take()
                .is_some_and(|old| write(old) != Some(old))
            {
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
