//! The user's changes of the saved pairings, while new routes are written.
//!
//! Routes are saved in the background, and a slow disk can take its time over
//! that. A change that the user makes meanwhile waits in line and follows in
//! the background too, so the window never waits for the file. Every change
//! starts from the result of the one before it. Without a write in progress a
//! change is saved at once.
use super::*;
use std::{collections::VecDeque, io};

pub(super) type Pairings = io::Result<ClientStoreData>;
type Edit = Box<dyn FnOnce(&PairingStore, &ClientStoreData) -> Pairings + Send>;
type Done = Box<dyn FnOnce(&mut AppController, Pairings, &mut Context<AppController>)>;

pub(super) struct Waiting {
    edit: Edit,
    done: Done,
    /// The device whose clipboard this turns off, which counts from the click.
    turns_off: Option<PairedHostRecord>,
}

#[derive(Default)]
pub(super) struct PairingWrites {
    /// From the start of a write until nothing is left in line.
    pub(super) running: bool,
    pub(super) waiting: VecDeque<Waiting>,
    turn: Arc<tokio::sync::Mutex<()>>,
    /// A slow disk: each write takes one permit.
    #[cfg(test)]
    pub(super) slow: Option<Arc<tokio::sync::Semaphore>>,
}

/// One write in the background.
pub(super) struct Write {
    turn: tokio::sync::OwnedMutexGuard<()>,
    #[cfg(test)]
    slow: Option<Arc<tokio::sync::Semaphore>>,
}

impl Write {
    pub(super) async fn run<T>(self, work: impl FnOnce() -> T) -> T {
        #[cfg(test)]
        if let Some(slow) = &self.slow {
            slow.acquire().await.unwrap().forget();
        }
        let result = work();
        drop(self.turn);
        result
    }
}

impl AppController {
    /// Changes the saved pairings and hands the new list to `done`.
    pub(super) fn edit_pairings(
        &mut self,
        edit: impl FnOnce(&PairingStore, &ClientStoreData) -> Pairings + Send + 'static,
        done: impl FnOnce(&mut Self, Pairings, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.pairing_writes.running {
            self.wait_in_line(None, edit, done);
        } else {
            let result = edit(&self.pairing_store, &self.store_data);
            done(self, result, cx);
        }
    }

    /// Like `edit_pairings`, for what needs no context afterwards.
    pub(super) fn edit_preference(
        &mut self,
        edit: impl FnOnce(&PairingStore, &ClientStoreData) -> Pairings + Send + 'static,
        done: impl FnOnce(&mut Self, Pairings) + 'static,
    ) {
        if self.pairing_writes.running {
            self.wait_in_line(None, edit, |ctrl, result, _| done(ctrl, result));
        } else {
            let result = edit(&self.pairing_store, &self.store_data);
            done(self, result);
        }
    }

    /// The clipboard switch of a device. Off holds at once, also while the
    /// change waits in line.
    pub(super) fn edit_clipboard(
        &mut self,
        host: PairedHostRecord,
        enabled: bool,
        done: impl FnOnce(&mut Self, Pairings) + 'static,
    ) {
        let turned = host.clone();
        let edit =
            move |store: &PairingStore, _: &ClientStoreData| store.set_clipboard(&turned, enabled);
        if !self.pairing_writes.running {
            return self.edit_preference(edit, done);
        }
        if !enabled {
            self.pairing_store.hold_clipboard_off(&host, &mut self.store_data);
        }
        self.wait_in_line((!enabled).then_some(host), edit, |ctrl, result, _| done(ctrl, result));
    }

    fn wait_in_line(
        &mut self,
        turns_off: Option<PairedHostRecord>,
        edit: impl FnOnce(&PairingStore, &ClientStoreData) -> Pairings + Send + 'static,
        done: impl FnOnce(&mut Self, Pairings, &mut Context<Self>) + 'static,
    ) {
        let next = Waiting { edit: Box::new(edit), done: Box::new(done), turns_off };
        self.pairing_writes.waiting.push_back(next);
    }

    /// From here on changes wait in line, until `write_waiting` has returned.
    /// `None` while the app ends.
    pub(super) fn begin_write(&mut self) -> Option<Write> {
        let writes = &mut self.pairing_writes;
        let turn = writes.turn.clone().try_lock_owned().ok();
        writes.running = turn.is_some();
        Some(Write {
            turn: turn?,
            #[cfg(test)]
            slow: writes.slow.clone(),
        })
    }

    /// Whether the app must not end yet.
    pub fn is_writing_pairings(&self) -> impl Fn() -> bool + use<> {
        let turn = self.pairing_writes.turn.clone();
        move || turn.try_lock().is_err()
    }

    /// The app ends. What is in line is still saved, in the same order.
    pub(super) fn finish_writes(&mut self) -> impl Future<Output = ()> + use<> {
        let waiting = std::mem::take(&mut self.pairing_writes.waiting);
        let edits: Vec<_> = waiting.into_iter().map(|next| next.edit).collect();
        let (turn, store) = (self.pairing_writes.turn.clone(), self.pairing_store.clone());
        let work = self.pairing_writes.running.then(|| {
            crate::transport::client::shared_runtime().spawn(async move {
                let turn = tokio::time::timeout(Duration::from_secs(5), turn.lock_owned()).await;
                let Ok(turn) = turn else {
                    tracing::warn!("the saved pairings are still being written");
                    return;
                };
                let work = tokio::task::spawn_blocking(move || {
                    for edit in edits {
                        // Nobody is left to hand on the result of the last one.
                        let result = store.reload().and_then(|shown| edit(&store, &shown));
                        if let Err(err) = result {
                            tracing::warn!(?err, "could not save a pairing change while quitting");
                        }
                    }
                    drop(turn);
                });
                let _ = work.await;
            })
        });
        async move {
            if let Some(work) = work {
                let _ = work.await;
            }
        }
    }
}

/// Saves what the user has changed since `begin_write`.
pub(super) async fn write_waiting(this: &WeakEntity<AppController>, cx: &mut AsyncApp) {
    loop {
        let next = this.update(cx, |ctrl, _| {
            if ctrl.pairing_writes.waiting.is_empty() {
                ctrl.pairing_writes.running = false;
                return None;
            }
            let write = ctrl.begin_write()?;
            let next = ctrl.pairing_writes.waiting.pop_front()?;
            Some((write, next, ctrl.pairing_store.clone(), ctrl.store_data.clone()))
        });
        let Ok(Some((write, next, store, shown))) = next else { return };
        let Waiting { edit, done, .. } = next;
        let work = write.run(move || edit(&store, &shown));
        let mut result = cx.background_spawn(work).await;
        let taken = this.update(cx, |ctrl, cx| {
            // This list may be from before a later click.
            if let Ok(data) = &mut result {
                for off in ctrl.pairing_writes.waiting.iter().filter_map(|w| w.turns_off.as_ref()) {
                    ctrl.pairing_store.hold_clipboard_off(off, data);
                }
            }
            done(ctrl, result, cx);
            cx.notify();
        });
        if taken.is_err() {
            return;
        }
    }
}
