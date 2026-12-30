//! A capture generation ends before the producer reports a lost picture.
//! The producer never waits for the Host gate, a codec or a network write.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Poll, Waker},
};

#[derive(Debug, Default)]
struct State {
    retired: AtomicBool,
    sender: Mutex<Option<Waker>>,
}

/// Clones identify one uninterrupted run of usable capture surfaces.
/// Each stream has one serial transport task, hence at most one waiter.
#[derive(Clone, Debug, Default)]
pub struct CaptureGeneration(Arc<State>);

impl CaptureGeneration {
    pub fn same_run(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn current(&self) -> bool {
        !self.0.retired.load(Ordering::Acquire)
    }

    pub fn retire(&self) {
        self.0.retired.store(true, Ordering::Release);
        let sender = self.0.sender.lock().unwrap().take();
        if let Some(sender) = sender {
            sender.wake();
        }
    }

    /// Wake a paced or flow-controlled write even if no new image arrives.
    pub async fn retired(&self) {
        std::future::poll_fn(|cx| {
            let mut sender = self.0.sender.lock().unwrap();
            if self.current() {
                if !sender.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                    *sender = Some(cx.waker().clone());
                }
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await
    }
}

/// The Host owns the lifetime of each WGC pool and encoder. A paused
/// window has no capture permit. Old samples can never acquire a new one.
#[derive(Clone, Debug)]
pub struct WindowCapture(Arc<Mutex<Option<CaptureGeneration>>>);

impl Default for WindowCapture {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(CaptureGeneration::default()))))
    }
}

impl WindowCapture {
    pub fn snapshot(&self) -> Option<CaptureGeneration> {
        self.0.lock().unwrap().clone()
    }

    pub fn reset(&self, active: bool) {
        let mut permit = self.0.lock().unwrap();
        if let Some(old) = permit.take() {
            old.retire();
        }
        if active {
            *permit = Some(CaptureGeneration::default());
        }
    }
}
