//! Which of several overlapping connection attempts may still go on.

/// Holds what the newest attempt has opened. An earlier one that ends later
/// can neither take it nor close it.
pub struct Slot<T> {
    newest: u32,
    held: Option<T>,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self { newest: 0, held: None }
    }
}

impl<T> Slot<T> {
    /// Ends the current attempt. Returns what it had opened.
    pub fn abort(&mut self) -> Option<T> {
        self.newest = self.newest.wrapping_add(1);
        self.held.take()
    }

    /// The attempt that began with the last `abort`.
    pub fn newest(&self) -> u32 {
        self.newest
    }

    /// Keeps what `attempt` has opened, or gives it back if it is outdated.
    pub fn hold(&mut self, attempt: u32, opened: T) -> Result<(), T> {
        if attempt != self.newest {
            return Err(opened);
        }
        self.held = Some(opened);
        Ok(())
    }

    /// Hands over what `attempt` had opened, or nothing if it is outdated.
    pub fn finish(&mut self, attempt: u32) -> Option<T> {
        if attempt == self.newest { self.held.take() } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outdated_attempt_leaves_the_newer_one_alone() {
        let mut slot = Slot::default();
        assert_eq!(slot.abort(), None);
        let first = slot.newest();
        assert_eq!(slot.hold(first, "first"), Ok(()));
        assert_eq!(slot.abort(), Some("first"));
        let second = slot.newest();
        assert_eq!(slot.hold(second, "second"), Ok(()));
        // The first one ends only now, well or not.
        assert_eq!(slot.finish(first), None);
        assert_eq!(slot.finish(second), Some("second"));
    }

    #[test]
    fn an_attempt_that_opens_too_late_gets_its_endpoint_back() {
        let mut slot = Slot::default();
        slot.abort();
        let first = slot.newest();
        slot.abort();
        let second = slot.newest();
        assert_eq!(slot.hold(second, "second"), Ok(()));
        assert_eq!(slot.hold(first, "first"), Err("first"));
        assert_eq!(slot.abort(), Some("second"));
        assert_eq!(slot.finish(second), None, "someone gave up");
    }
}
