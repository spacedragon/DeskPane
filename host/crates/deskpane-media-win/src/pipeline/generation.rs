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
