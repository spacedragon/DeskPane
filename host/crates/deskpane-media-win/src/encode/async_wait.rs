//! Event-driven async completion waiter for Windows Media Foundation MFTs.
//!
//! Keeps at most one `BeginGetEvent` in flight per generator and wakes the
//! capture thread via a condition variable instead of polling with `sleep`.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WaitError<E> {
    Arm(E),
    Timeout,
    Closed,
}

struct Slot<T> {
    armed: bool,
    closed: bool,
    queue: VecDeque<T>,
}

pub(crate) struct AsyncWaitState<T> {
    inner: Mutex<Slot<T>>,
    ready: Condvar,
}

impl<T> AsyncWaitState<T> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Slot {
                armed: false,
                closed: false,
                queue: VecDeque::with_capacity(2),
            }),
            ready: Condvar::new(),
        })
    }

    /// Delivers a completion from a callback thread. Never blocks on encoder
    /// state and drops late items outside the lock once closed.
    pub(crate) fn deliver(&self, item: T) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if slot.closed {
            drop(slot);
            drop(item);
            return;
        }
        slot.armed = false;
        slot.queue.push_back(item);
        self.ready.notify_one();
    }

    /// Marks the waiter closed, discards any buffered items outside the lock,
    /// and wakes any waiting thread immediately.
    pub(crate) fn close(&self) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        slot.closed = true;
        let discarded = std::mem::take(&mut slot.queue);
        self.ready.notify_all();
        drop(slot);
        drop(discarded);
    }
}

pub(crate) struct AsyncWaiter<T> {
    state: Arc<AsyncWaitState<T>>,
}

impl<T> AsyncWaiter<T> {
    pub(crate) fn new() -> (Self, Arc<AsyncWaitState<T>>) {
        let state = AsyncWaitState::new();
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }

    /// Returns the next completed item in strict FIFO order. When `wait` is
    /// false, leaves at most one pending `arm` active and returns `Ok(None)`
    /// immediately if nothing is ready yet.
    pub(crate) fn next<E>(
        &self,
        wait: bool,
        deadline: Instant,
        arm: impl FnOnce() -> Result<(), E>,
    ) -> Result<Option<T>, WaitError<E>> {
        let need_arm = {
            let mut slot = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if slot.closed {
                return Err(WaitError::Closed);
            }
            if let Some(item) = slot.queue.pop_front() {
                return Ok(Some(item));
            }
            if !slot.armed {
                slot.armed = true;
                true
            } else {
                false
            }
        };
        // Call `arm` without holding the mutex so synchronous callback
        // invocations inside `BeginGetEvent` cannot self-deadlock.
        if need_arm {
            if let Err(err) = arm() {
                let mut slot = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
                slot.armed = false;
                return Err(WaitError::Arm(err));
            }
        }
        let mut slot = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if slot.closed {
                return Err(WaitError::Closed);
            }
            if let Some(item) = slot.queue.pop_front() {
                return Ok(Some(item));
            }
            if !wait {
                return Ok(None);
            }
            let Some(remain) = deadline.checked_duration_since(Instant::now()) else {
                return Err(WaitError::Timeout);
            };
            if remain.is_zero() {
                return Err(WaitError::Timeout);
            }
            let (next_slot, _) = self
                .state
                .ready
                .wait_timeout(slot, remain)
                .unwrap_or_else(|e| e.into_inner());
            slot = next_slot;
        }
    }

    pub(crate) fn close(&self) {
        self.state.close();
    }
}

impl<T> Drop for AsyncWaiter<T> {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn synchronous_delivery_during_arm_does_not_deadlock() {
        let (waiter, state) = AsyncWaiter::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        let got = waiter.next::<&str>(true, deadline, || {
            state.deliver(123u32);
            Ok(())
        });
        assert_eq!(got, Ok(Some(123)));
    }

    #[test]
    fn non_blocking_idle_polls_arm_once_without_spinning() {
        let (waiter, state) = AsyncWaiter::new();
        let arms = AtomicUsize::new(0);
        let deadline = Instant::now() + Duration::from_secs(1);
        for _ in 0..10 {
            let got = waiter.next::<&str>(false, deadline, || {
                arms.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            assert_eq!(got, Ok(None));
        }
        assert_eq!(arms.load(Ordering::SeqCst), 1);

        state.deliver(7u32);
        let got = waiter.next::<&str>(false, deadline, || {
            arms.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(got, Ok(Some(7)));
        assert_eq!(arms.load(Ordering::SeqCst), 1);

        // After consuming the delivered item, the next poll arms again once.
        let got = waiter.next::<&str>(false, deadline, || {
            arms.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(got, Ok(None));
        assert_eq!(arms.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn fifo_order_preserved_across_multiple_deliveries() {
        let (waiter, state) = AsyncWaiter::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        state.deliver(1u32);
        state.deliver(2u32);
        state.deliver(3u32);
        assert_eq!(waiter.next::<&str>(false, deadline, || Ok(())), Ok(Some(1)));
        assert_eq!(waiter.next::<&str>(false, deadline, || Ok(())), Ok(Some(2)));
        assert_eq!(waiter.next::<&str>(false, deadline, || Ok(())), Ok(Some(3)));
    }

    #[test]
    fn timeout_keeps_single_arm_active_and_delivers_late_event() {
        let (waiter, state) = AsyncWaiter::new();
        let arms = AtomicUsize::new(0);
        let expired = Instant::now() + Duration::from_millis(5);
        let err = waiter.next::<&str>(true, expired, || {
            arms.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(err, Err(WaitError::Timeout));
        assert_eq!(arms.load(Ordering::SeqCst), 1);

        // Subsequent poll must not double-arm while the prior request is pending.
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            waiter.next::<&str>(false, deadline, || {
                arms.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            Ok(None)
        );
        assert_eq!(arms.load(Ordering::SeqCst), 1);

        state.deliver(42u32);
        assert_eq!(
            waiter.next::<&str>(false, deadline, || {
                arms.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            Ok(Some(42))
        );
        assert_eq!(arms.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn arm_error_clears_armed_flag_for_retry() {
        let (waiter, state) = AsyncWaiter::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        let err = waiter.next(true, deadline, || Err("boom"));
        assert_eq!(err, Err(WaitError::Arm("boom")));

        let got = waiter.next::<&str>(true, deadline, || {
            state.deliver(99u32);
            Ok(())
        });
        assert_eq!(got, Ok(Some(99)));
    }

    #[test]
    fn close_wakes_waiter_and_drops_buffered_and_late_items() {
        let (waiter, state) = AsyncWaiter::new();
        let drops = Arc::new(AtomicUsize::new(0));
        let state_bg = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            state_bg.close();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let res = waiter.next::<&str>(true, deadline, || Ok(()));
        assert!(matches!(res, Err(WaitError::Closed)));
        handle.join().unwrap();

        // Late delivery after close must drop the payload immediately.
        state.deliver(DropCounter(Arc::clone(&drops)));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn drop_closes_state_and_releases_buffered_items() {
        let drops = Arc::new(AtomicUsize::new(0));
        let (waiter, state) = AsyncWaiter::new();
        state.deliver(DropCounter(Arc::clone(&drops)));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(waiter);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        state.deliver(DropCounter(Arc::clone(&drops)));
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }
}
