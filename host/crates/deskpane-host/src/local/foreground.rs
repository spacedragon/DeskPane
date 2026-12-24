//! A Host that lives inside the user's own application.
//!
//! It has exactly the rights of the user who started it: it cannot show or
//! control elevated windows, the secure desktop or the sign-in screen, and it
//! ends with the application. The installed service covers those cases.

use deskpane_i18n as tr;
use super::*;
use crate::{
    clipboard_image::EncodedImage, config::HostStore, desktop::DesktopBackend, image_writer::ImageWriter, pairing::PendingPairingApproval,
    server::start_tls_server, service_clipboard::{ImageWrite, ServiceClipboard}, session::HostRuntime,
};
use std::{
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::{mpsc as std_mpsc, Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, watch};

type Reply = oneshot::Sender<io::Result<Snapshot>>;

pub struct ForegroundOptions {
    pub dir: PathBuf,
    /// TCP address. QUIC uses the same port number.
    pub listen: SocketAddr,
    pub desktop: Arc<dyn DesktopBackend>,
    pub input_error: Box<dyn Fn() -> Option<String> + Send + Sync>,
    /// Whether the desktop in front of the user is their ordinary one.
    pub ordinary: fn() -> bool,
    /// Last change before the Host starts, for tests that replace media.
    pub configure: Box<dyn FnOnce(&mut HostRuntime) + Send>,
}

/// Stops the Host, all sessions and all terminals when dropped.
pub struct ForegroundHost {
    requests: Option<mpsc::UnboundedSender<(Request, Reply)>>,
    thread: Option<JoinHandle<()>>,
    pub address: SocketAddr,
}

impl ForegroundHost {
    /// Returns once the Host accepts connections, or with the reason it cannot.
    pub fn start(options: ForegroundOptions) -> io::Result<Self> {
        let (requests, inbox) = mpsc::unbounded_channel();
        let (ready, started) = std_mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("deskpane-host".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(run(options, inbox, ready)),
                    Err(error) => drop(ready.send(Err(error))),
                }
            })?;
        let address = started
            .recv()
            .map_err(|_| io::Error::other(tr::local_start_failed()))??;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
            address,
        })
    }

    /// Serves the local user. Remote peers have no way to reach this.
    pub fn call(&self, request: Request) -> io::Result<Snapshot> {
        let (reply, answer) = oneshot::channel();
        self.requests
            .as_ref()
            .and_then(|requests| requests.send((request, reply)).ok())
            .ok_or(io::ErrorKind::BrokenPipe)?;
        answer
            .blocking_recv()
            .map_err(|_| io::ErrorKind::BrokenPipe)?
    }
}

impl Drop for ForegroundHost {
    fn drop(&mut self) {
        self.requests = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn run(
    options: ForegroundOptions,
    mut inbox: mpsc::UnboundedReceiver<(Request, Reply)>,
    ready: std_mpsc::Sender<io::Result<SocketAddr>>,
) {
    let (approval_tx, approvals) = mpsc::channel::<PendingPairingApproval>(1);
    let desktop = options.desktop.clone();
    let started = async {
        let store = HostStore::new(&options.dir).map_err(io::Error::other)?;
        let state = store.load_state().map_err(io::Error::other)?;
        let identity = store
            .load_or_generate_tls(&state.host_name)
            .map_err(io::Error::other)?;
        let gate = watch::channel(state.control_enabled).0;
        let relay = ServiceClipboard::new(!state.clipboard_blocked, options.ordinary);
        let mut runtime = HostRuntime::new(store, state, options.desktop, false, Some(approval_tx));
        runtime.service_gate = Some(gate);
        runtime.service_clipboard = Some(relay);
        (options.configure)(&mut runtime);
        if runtime.panel_closed.as_ref().is_some_and(|closed| *closed.borrow()) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, tr::panel_closed()));
        }
        let runtime = Arc::new(runtime);
        let server = start_tls_server(&options.listen.to_string(), &identity, runtime.clone())
            .await
            .map_err(io::Error::other)?;
        let iroh = start_iroh(&runtime, server.local_addr.port()).await;
        let host = LocalHost::new(
            runtime,
            identity.fingerprint_sha256.clone(),
            iroh,
            options.input_error,
        );
        io::Result::Ok((host, server))
    }
    .await;
    let (mut host, server) = match started {
        Ok(started) => started,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(Ok(server.local_addr));
    tokio::select! {
        _ = host.approvals(approvals) => (),
        () = relay_clipboard(&host.runtime, &desktop) => (),
        () = publish_route(&host, server.local_addr) => (),
        () = async {
            while let Some((request, reply)) = inbox.recv().await {
                let _ = reply.send(host.apply(request).await);
            }
        } => (),
    }
    host.stop().await;
    server.shutdown().await;
    host.wait_until_released().await;
}

type ImageReply = Arc<Mutex<Option<tokio::sync::oneshot::Sender<bool>>>>;

fn reply(to: &mut Option<ImageReply>, applied: bool) {
    if let Some(result) = to.take().and_then(|to| to.lock().unwrap().take()) {
        let _ = result.send(applied);
    }
}

/// The service needs a helper process for this. Here both sides are local.
async fn relay_clipboard(runtime: &HostRuntime, desktop: &Arc<dyn DesktopBackend>) {
    let relay = runtime.service_clipboard.as_ref().expect("set at start");
    let mut changes = desktop.subscribe_clipboard_changes();
    let mut images = desktop.subscribe_clipboard_image_changes();
    let mut reading: Option<(u64, tokio::task::JoinHandle<Option<EncodedImage>>)> = None;
    let read = || {
        let desktop = desktop.clone();
        tokio::task::spawn_blocking(move || {
            let image = desktop.read_clipboard_image().ok()??;
            EncodedImage::encode(&image).ok()
        })
    };
    let mut writer = ImageWriter::default();
    let mut writing = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            biased;
            copied = async {
                match &mut images {
                    Some(images) => images.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Err(tokio::sync::broadcast::error::RecvError::Closed) = copied {
                    images = None;
                    continue;
                }
                let generation = relay.image_generation();
                reading = (generation != 0).then(|| (generation, read()));
            }
            (generation, image) = async {
                match &mut reading {
                    Some((generation, read)) => (*generation, read.await.ok().flatten()),
                    None => std::future::pending().await,
                }
            } => {
                reading = None;
                if let Some(image) = image {
                    relay.publish_image(generation, image);
                }
            }
            result = writer.finished() => reply(&mut writing, result.is_ok()),
            change = changes.recv() => match change {
                Ok(text) => {
                    relay.publish(relay.generation(), text);
                    // The image being read may be older or newer than this
                    // text. Only the clipboard itself knows.
                    if let Some((_, reading)) = &mut reading {
                        *reading = read();
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    // This backend cannot watch the clipboard. Writes still work.
                    changes = changes.resubscribe();
                    tick.tick().await;
                }
                Err(_) => (),
            },
            _ = tick.tick() => (),
        }
        // Writing text withdraws a waiting image, so if both wait here, the
        // image is the newer one.
        if let Some(write) = relay.take_write() {
            if let Some(done) = writer.give_way().await {
                reply(&mut writing, done.is_ok());
            }
            let applied = desktop.set_clipboard_text(&write.text).is_ok();
            let _ = write.result.send(applied);
        }
        if let Some(ImageWrite { image, result }) = relay.take_image_write() {
            if let Some(done) = writer.give_way().await {
                reply(&mut writing, done.is_ok());
            }
            let result = Arc::new(Mutex::new(Some(result)));
            writing = Some(result.clone());
            let desktop = desktop.clone();
            writer.start(move |current| {
                let wanted = || {
                    result.lock().unwrap().as_ref().is_some_and(|r| !r.is_closed()) && current()
                };
                desktop.set_clipboard_image(&image, &wanted)
            });
        }
    }
}

async fn publish_route(host: &LocalHost, listen: SocketAddr) {
    let mut next = Instant::now();
    loop {
        if Instant::now() >= next {
            next = Instant::now() + Duration::from_secs(10);
            host.publish_addresses(if listen.ip().is_unspecified() {
                lan_route(listen.port())
            } else {
                Some(listen.to_string())
            });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{clipboard_image::ClipboardImage, desktop::mock::MockDesktopBackend, service_clipboard::LocalCopy};

    #[tokio::test]
    async fn the_relay_reads_and_writes_images_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        let mock = Arc::new(MockDesktopBackend::default());
        let desktop: Arc<dyn DesktopBackend> = mock.clone();
        let mut runtime = HostRuntime::new(store, state, desktop.clone(), false, None);
        runtime.service_clipboard = Some(ServiceClipboard::new(true, || true));
        let relay = runtime.service_clipboard.as_ref().unwrap();
        relay.requested(true);
        let mut copies = relay.subscribe();
        let picture = |shade| ClipboardImage::new(1, 1, vec![shade, 0, 0, 255]).unwrap();
        let test = async {
            // Let the relay subscribe first.
            tokio::time::sleep(Duration::from_millis(50)).await;
            mock.simulate_local_clipboard_image_copy(picture(1));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(copies.try_recv().is_err(), "nobody asked for images");

            relay.want_images(true);
            mock.simulate_local_clipboard_image_copy(picture(2));
            let (generation, copy) = copies.recv().await.unwrap();
            assert_eq!(generation, relay.image_generation());
            let LocalCopy::Image(image) = copy else { panic!("{copy:?}") };
            assert!(image.decode().unwrap() == picture(2));

            // Text right after an image: whatever arrives last is on the
            // clipboard, so the image does not follow the text.
            mock.simulate_local_clipboard_image_copy(picture(3));
            mock.simulate_local_clipboard_copy("newer");
            let mut last = None;
            while let Ok(copy) = tokio::time::timeout(Duration::from_millis(200), copies.recv()).await {
                last = Some(copy.unwrap().1);
            }
            assert_eq!(last, Some(LocalCopy::Text("newer".into())));

            relay.write_image(image.clone()).await.unwrap();
            assert!(mock.clipboard_image().unwrap() == picture(2));
            mock.clipboard_busy.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(relay.write_image(image).await.is_err());
        };
        tokio::select! {
            () = relay_clipboard(&runtime, &desktop) => unreachable!(),
            done = tokio::time::timeout(Duration::from_secs(5), test) => done.unwrap(),
        }
    }
}
