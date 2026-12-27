//! Run blocking state transactions in submission order. A stalled filesystem
//! must not occupy a network worker or make Tokio wait forever on shutdown.
use std::sync::{Mutex, mpsc};
use tokio::sync::oneshot;

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub(crate) struct Disk(Mutex<Option<mpsc::Sender<Job>>>);

impl Disk {
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, String> {
        self.submit(work)?.await.map_err(|e| e.to_string())
    }

    pub(crate) fn submit<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<oneshot::Receiver<T>, String> {
        let (reply, result) = oneshot::channel();
        {
            let mut writer = self.0.lock().unwrap();
            if writer.is_none() {
                let (tx, rx) = mpsc::channel::<Job>();
                std::thread::Builder::new()
                    .name("deskpane-state".into())
                    .spawn(move || {
                        for job in rx {
                            job();
                        }
                    })
                    .map_err(|e| e.to_string())?;
                *writer = Some(tx);
            }
            writer.as_ref().unwrap().send(Box::new(move || {
                let _ = reply.send(work());
            })).map_err(|e| e.to_string())?;
        }
        Ok(result)
    }
}
