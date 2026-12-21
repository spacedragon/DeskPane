//! Event-driven async completion waiter for Windows Media Foundation MFTs.
//!
//! Keeps at most one `BeginGetEvent` in flight per generator and wakes the
//! capture thread via a condition variable instead of polling with `sleep`.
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
    item: Option<T>,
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
                item: None,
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
        let previous = slot.item.replace(item);
        self.ready.notify_one();
        drop(slot);
        drop(previous);
    }

    /// Marks the waiter closed, discards any buffered item, and wakes any
    /// waiting thread immediately.
    pub(crate) fn close(&self) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        slot.closed = true;
        let discarded = slot.item.take();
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
        (Self { state: Arc::clone(&state) }, state)
    }

    /// Returns the next completed item. When `wait` is false, leaves a single
    /// pending `arm` active and returns `Ok(None)` if nothing is ready yet.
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
            if let Some(item) = slot.item.take() {
                slot.armed = false;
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
            if let Some(item) = slot.item.take() {
                slot.armed = false;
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
        let got = waiter.next::<()>(true, deadline, || {
            state.deliver(42u32);
            Ok(())
        });
        assert_eq!(got, Ok(Some(42)));
    }

    #[test]
    fn background_delivery_wakes_without_polling() {
        let (waiter, state) = AsyncWaiter::new();
        let started = Instant::now();
        let got = waiter.next::<()>(true, started + Duration::from_secs(1), || {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(5));
                state.deliver(7u32);
            });
            Ok(())
        });
        assert_eq!(got, Ok(Some(7)));
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn non_blocking_checks_keep_single_arm_until_delivery() {
        let (waiter, state) = AsyncWaiter::new();
        let arms = AtomicUsize::new(0);
        let deadline = Instant::now() + Duration::from_secs(1);
        let arm = || {
            arms.fetch_add(1, Ordering::SeqCst);
            Ok::<(), ()>(())
        };
        assert_eq!(waiter.next(false, deadline, arm), Ok(None));
        assert_eq!(waiter.next(false, deadline, arm), Ok(None));
        assert_eq!(arms.load(Ordering::SeqCst), 1);

        state.deliver(99u32);
        assert_eq!(waiter.next(false, deadline, arm), Ok(Some(99)));
        assert_eq!(arms.load(Ordering::SeqCst), 1);

        assert_eq!(waiter.next(false, deadline, arm), Ok(None));
        assert_eq!(arms.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn timeout_leaves_pending_arm_safe_for_close_and_late_delivery() {
        let (waiter, state) = AsyncWaiter::new();
        let dropped = Arc::new(AtomicUsize::new(0));
        let deadline = Instant::now() + Duration::from_millis(15);
        assert!(matches!(
            waiter.next::<()>(true, deadline, || Ok(())),
            Err(WaitError::Timeout)
        ));
        waiter.close();
        state.deliver(DropCounter(Arc::clone(&dropped)));
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn close_wakes_blocked_waiter_immediately() {
        let (waiter, state) = AsyncWaiter::<u32>::new();
        let closer = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            closer.close();
        });
        let started = Instant::now();
        let res = waiter.next::<()>(true, started + Duration::from_secs(5), || Ok(()));
        handle.join().unwrap();
        assert_eq!(res, Err(WaitError::Closed));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn late_delivery_after_waiter_drop_releases_item_immediately() {
        let (waiter, state) = AsyncWaiter::new();
        let dropped = Arc::new(AtomicUsize::new(0));
        assert!(matches!(
            waiter.next::<()>(false, Instant::now() + Duration::from_secs(1), || Ok(())),
            Ok(None)
        ));
        drop(waiter);
        state.deliver(DropCounter(Arc::clone(&dropped)));
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn arm_failure_rolls_back_armed_state() {
        let (waiter, state) = AsyncWaiter::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            waiter.next(true, deadline, || Err("boom")),
            Err(WaitError::Arm("boom"))
        );
        let got = waiter.next::<&str>(true, deadline, || {
            state.deliver(123u32);
            Ok(())
        });
        assert_eq!(got, Ok(Some(123)));
    }
}
