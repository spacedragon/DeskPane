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

#[cfg(windows)]
use crate::desktop::windows::selection::{Kind, Order, Selection};
#[cfg(windows)]
mod native;
#[cfg(windows)]
use native::{NativeSource, TextRetry, Windows};
#[cfg(not(windows))]
type Selection = ();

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
    stopped: std_mpsc::Receiver<()>,
    pub address: SocketAddr,
}

impl ForegroundHost {
    /// Returns once the Host accepts connections, or with the reason it cannot.
    pub fn start(options: ForegroundOptions) -> io::Result<Self> {
        let (requests, inbox) = mpsc::unbounded_channel();
        let (ready, started) = std_mpsc::channel();
        let (done, stopped) = std_mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("deskpane-host".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => {
                        runtime.block_on(run(options, inbox, ready));
                        runtime.shutdown_timeout(Duration::from_secs(1));
                    }
                    Err(error) => drop(ready.send(Err(error))),
                }
                let _ = done.send(());
            })?;
        let address = started
            .recv()
            .map_err(|_| io::Error::other(tr::local_start_failed()))??;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
            stopped,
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
            if self.stopped.recv_timeout(Duration::from_secs(5)).is_ok() {
                let _ = thread.join();
            } else {
                tracing::warn!("foreground Host did not stop cleanly");
            }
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
        let relay = ServiceClipboard::new(!state.clipboard_blocked, options.ordinary)
            .with_foreground(desktop.clone());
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
    let mut panel = host.runtime.panel_closed.clone();
    tokio::select! {
        // The caller can be waiting for a save while holding the application
        // slot. Closing the panel must also release that caller.
        _ = async {
            match &mut panel {
                Some(closed) => { let _ = closed.wait_for(|v| *v).await; }
                None => std::future::pending::<()>().await,
            }
        } => (),
        _ = host.approvals(approvals) => (),
        () = relay_clipboard(&host.runtime, &desktop) => (),
        () = publish_route(&host, server.local_addr) => (),
        () = async {
            while let Some((request, reply)) = inbox.recv().await {
                let mut result = host.apply_request(request, false).await;
                if let Ok(status) = &mut result {
                    let quic = host.live_quic();
                    if server.listening() && (status.iroh.is_none() || quic.is_some()) {
                        status.foreground = Some(ForegroundBinding {
                            host_id: host.runtime.state.lock().await.host_id.clone(),
                            fingerprint: status.fingerprint.clone(),
                            endpoint: status.iroh.as_ref().map(|i| i.endpoint_id.clone()),
                            // A loopback default of zero can also be a dynamic
                            // TCP port reused by QUIC. Honor explicit overrides.
                            fixed_quic_port: quic.and_then(|q| q.fixed_port(options.listen.port())),
                        });
                    }
                }
                let _ = reply.send(result);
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

async fn write_pending_text(
    relay: &ServiceClipboard,
    desktop: &dyn DesktopBackend,
    writer: &mut ImageWriter,
    writing: &mut Option<ImageReply>,
) {
    if let Some(write) = relay.take_foreground_write() {
        if let Some(done) = writer.give_way().await {
            reply(writing, done.is_ok());
        }
        write(desktop);
    }
}

/// The service needs a helper process for this. Here both sides are local.
async fn relay_clipboard(runtime: &Arc<HostRuntime>, desktop: &Arc<dyn DesktopBackend>) {
    let relay = runtime.service_clipboard.as_ref().expect("set at start");
    #[cfg(windows)]
    let windows = Windows(Arc::downgrade(runtime));
    relay_loop(relay, desktop, #[cfg(windows)] Some(&windows)).await
}

struct Reading {
    grant: u64,
    selection: Option<Selection>,
    result: oneshot::Receiver<Option<EncodedImage>>,
    #[cfg(windows)]
    // None while consuming the one coalesced retry.
    retry: Option<bool>,
}

async fn relay_loop(
    relay: &ServiceClipboard,
    desktop: &Arc<dyn DesktopBackend>,
    #[cfg(windows)] source: Option<&dyn NativeSource>,
) {
    let mut generation = 0;
    let mut changes = desktop.subscribe_clipboard_changes();
    let mut images = desktop.subscribe_clipboard_image_changes();
    #[cfg(windows)]
    let source = source.filter(|s| s.recognizes(&changes, images.as_ref()));
    #[cfg(windows)]
    let mut order = Order::default();
    #[cfg(windows)]
    let mut retry_text = TextRetry::default();
    let mut reading: Option<Reading> = None;
    let read = |grant: u64, selection: Option<Selection>| {
        #[cfg(windows)]
        if let (Some(source), Some(stamp)) = (source, selection) {
            return source.read_image(grant, stamp);
        }
        #[cfg(not(windows))]
        let _ = (grant, selection);
        let desktop = desktop.clone();
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let image = desktop.read_clipboard_image().ok().flatten()
                .and_then(|image| EncodedImage::encode(&image).ok());
            let _ = tx.send(image);
        });
        rx
    };
    let mut writer = ImageWriter::default();
    let mut writing = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        #[cfg(windows)]
        let was_active = generation != 0;
        let _busy = relay.refresh_foreground(&mut generation, &mut changes);
        #[cfg(windows)]
        if was_active && generation == 0 {
            // Close the old worker before rearming, even for the same grant.
            // A still-closed desktop waits normally on the next iteration.
            retry_text = TextRetry::default();
            continue;
        }
        let image_generation = relay.refresh_foreground_images(&mut images);
        #[cfg(windows)]
        {
            retry_text.refresh(generation, source, &changes, _busy);
            if source.is_some() && reading.as_ref().is_some_and(|r| r.grant != image_generation) {
                reading = None;
            }
        }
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
                if image_generation == 0 || image_generation != relay.image_generation() {
                    reading = None;
                } else {
                    #[cfg(windows)]
                    let selection = if let Some(source) = source {
                        // Lagged is not a notice. Wait for a retained item.
                        let Some(stamp) = copied.ok().and_then(|_| source.image(images.as_ref()?))
                            else { continue };
                        if !relay.fresh_foreground_image(image_generation, stamp)
                            || Some(stamp) != Selection::new(source.current(Kind::Image))
                            || order.published(image_generation, stamp)
                        {
                            continue;
                        }
                        if let Some(active) = &mut reading {
                            if (active.grant, active.selection) == (image_generation, Some(stamp)) {
                                if let Some(retry) = &mut active.retry {
                                    *retry = true;
                                }
                                continue;
                            }
                        }
                        Some(stamp)
                    } else { None };
                    #[cfg(not(windows))]
                    let selection = None;
                    reading = Some(Reading {
                        grant: image_generation, selection, result: read(image_generation, selection),
                        #[cfg(windows)]
                        retry: Some(false),
                    });
                }
            }
            image = async {
                match &mut reading {
                    Some(active) => (&mut active.result).await.ok().flatten(),
                    None => std::future::pending().await,
                }
            } => {
                let active = reading.take().unwrap();
                let grant = active.grant;
                #[cfg(windows)]
                if let Some(source) = source {
                    let Some(stamp) = active.selection else { continue };
                    if !relay.fresh_foreground_image(grant, stamp) {
                        continue;
                    }
                    let current = source.current(Kind::Image);
                    if Some(stamp) != Selection::new(current) {
                        continue;
                    }
                    if image.is_none() && active.retry == Some(true) && !order.published(grant, stamp) {
                        reading = Some(Reading {
                            result: read(grant, Some(stamp)), retry: None, ..active
                        });
                        continue;
                    }
                    if image.is_none() || !order.accept(grant, stamp, current) {
                        continue;
                    }
                    retry_text.cancel();
                }
                if let Some(image) = image {
                    relay.publish_image(grant, image);
                }
            }
            result = writer.finished() => reply(&mut writing, result.is_ok()),
            event = async {
                #[cfg(windows)]
                { retry_text.next(relay, &mut changes, source, &order).await }
                #[cfg(not(windows))]
                { Some((changes.recv().await, None::<Selection>)) }
            } => match event {
                None => continue,
                Some((Ok(text), _stamp)) => {
                    #[cfg(windows)]
                    if let Some(source) = source {
                        if generation != relay.text_generation() { continue; }
                        let Some(stamp) = _stamp else { continue };
                        let current = source.current(Kind::Text);
                        // The final publish check can itself see desktop loss.
                        if !relay.publish_foreground_text(generation, text, &mut order, stamp, current) {
                            continue;
                        }
                        retry_text.cancel();
                        reading = None;
                    } else {
                        relay.publish(generation, text);
                    }
                    #[cfg(not(windows))]
                    relay.publish(generation, text);
                    // Only unsequenced backends need to sample again.
                    if let Some(active) = &mut reading {
                        if active.selection.is_none() && active.grant == relay.image_generation() {
                            active.result = read(active.grant, None);
                        }
                    }
                }
                Some((Err(tokio::sync::broadcast::error::RecvError::Closed), _)) => {
                    // This backend cannot watch the clipboard. Writes still work.
                    changes = changes.resubscribe();
                    tick.tick().await;
                }
                Some((Err(_), _)) => (),
            },
            _ = tick.tick() => (),
        }
        // Writing text withdraws a waiting image, so if both wait here, the
        // image is the newer one.
        write_pending_text(relay, desktop.as_ref(), &mut writer, &mut writing).await;
        if let Some(ImageWrite { image, result, grant, .. }) = relay.take_image_write() {
            if let Some(done) = writer.give_way().await {
                reply(&mut writing, done.is_ok());
            }
            let result = Arc::new(Mutex::new(Some(result)));
            writing = Some(result.clone());
            let desktop = desktop.clone();
            writer.start(move |current| {
                let wanted = || {
                    result.lock().unwrap().as_ref().is_some_and(|r| !r.is_closed())
                        && grant.holds()
                        && current()
                };
                desktop.set_clipboard_image(&image, &wanted)
            });
        }
    }
}

#[tokio::test]
async fn clipboard_notifications_queued_while_blocked_do_not_cross_a_reopen() {
    use crate::service_clipboard::LocalCopy;
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let state = store.load_state().unwrap();
    let desktop = Arc::new(crate::desktop::mock::MockDesktopBackend::default());
    let mut runtime = HostRuntime::new(store, state, desktop.clone(), false, None);
    runtime.service_clipboard = Some(
        ServiceClipboard::new(true, || true).with_foreground(desktop.clone()),
    );
    let runtime = Arc::new(runtime);
    let relay = runtime.service_clipboard.as_ref().unwrap();
    relay.requested(true);
    let mut published = relay.subscribe();
    let backend: Arc<dyn DesktopBackend> = desktop.clone();
    let forward = relay_clipboard(&runtime, &backend);
    tokio::pin!(forward);
    // Only poll the relay when the test explicitly permits it.
    for step in 0..2 {
        if step == 1 {
            desktop.simulate_local_clipboard_copy("old grant");
            runtime.set_clipboard_allowed(false).await.unwrap();
            desktop.simulate_local_clipboard_copy("private A");
            desktop.simulate_local_clipboard_copy("private B");
            runtime.set_clipboard_allowed(true).await.unwrap();
            desktop.simulate_local_clipboard_copy("fresh");
            desktop.simulate_local_clipboard_copy("also fresh");
        }
        tokio::select! {
            biased;
            _ = &mut forward => panic!("relay ended"),
            _ = std::future::ready(()) => {}
        }
    }
    assert_eq!(published.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("fresh".into())));
    assert_eq!(published.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("also fresh".into())));
    assert!(published.try_recv().is_err());
}

#[tokio::test]
async fn text_queued_for_an_image_source_does_not_cross_its_confirmation() {
    use crate::service_clipboard::LocalCopy;
    let desktop = Arc::new(crate::desktop::mock::MockDesktopBackend::default());
    let relay = ServiceClipboard::new(true, || true).with_foreground(desktop.clone());
    relay.requested(true);
    relay.want_images(true);
    let images = relay.image_generation();
    let mut published = relay.subscribe();
    let backend: Arc<dyn DesktopBackend> = desktop.clone();
    let forward = relay_loop(&relay, &backend, #[cfg(windows)] None);
    tokio::pin!(forward);
    for step in 0..2 {
        if step == 1 {
            desktop.simulate_local_clipboard_copy("private");
            relay.renew_text();
            desktop.simulate_local_clipboard_copy("fresh");
        }
        tokio::select! {
            biased;
            _ = &mut forward => panic!("relay ended"),
            _ = std::future::ready(()) => {}
        }
    }
    assert_eq!(relay.image_generation(), images);
    assert_eq!(published.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("fresh".into())));
    assert!(published.try_recv().is_err());
}

async fn publish_route(host: &LocalHost, listen: SocketAddr) {
    let mut next = Instant::now();
    loop {
        if Instant::now() >= next {
            next = Instant::now() + Duration::from_secs(10);
            host.publish_addresses(deskpane_iroh::lan_address(listen));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{clipboard_image::ClipboardImage, desktop::mock::MockDesktopBackend, service_clipboard::LocalCopy};

    async fn poll_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
        tokio::select! {
            biased;
            _ = future => panic!("unexpected completion"),
            _ = std::future::ready(()) => (),
        }
    }

    #[tokio::test]
    async fn text_waiting_for_an_image_still_needs_its_original_grant_and_caller() {
        #[derive(Clone, Copy, Debug)]
        enum Action { Keep, ImagesOff, Close, Reopen, Resubscribe, Cancel, Stop }
        use Action::*;

        for action in [Keep, ImagesOff, Close, Reopen, Resubscribe, Cancel, Stop] {
            let board = Arc::new(MockDesktopBackend::default());
            let mut writes = board.subscribe_clipboard_changes();
            let relay = ServiceClipboard::new(true, || true).with_foreground(board.clone());
            relay.requested(true);
            relay.want_images(true);
            let original = relay.generation();
            let mut writer = ImageWriter::default();
            let (started, ready) = oneshot::channel();
            let (release, wait) = std_mpsc::channel();
            let (result, applied) = oneshot::channel();
            let mut writing = Some(Arc::new(Mutex::new(Some(result))));
            let target = board.clone();
            writer.start(move |current| {
                assert!(current());
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                let image = ClipboardImage::new(1, 1, vec![0, 0, 0, 255]).unwrap();
                target.set_clipboard_image(&EncodedImage::encode(&image).unwrap(), &|| true)
            });
            ready.await.unwrap();

            let mut old = Box::pin(relay.write_at(original, "old"));
            poll_pending(old.as_mut()).await;
            let mut forward = Box::pin(write_pending_text(
                &relay, board.as_ref(), &mut writer, &mut writing,
            ));
            poll_pending(forward.as_mut()).await;
            assert!(relay.take_write().is_none());
            poll_pending(old.as_mut()).await;
            assert!(writes.try_recv().is_err());

            let mut old = Some(old);
            match action {
                Keep => (),
                ImagesOff => relay.want_images(false),
                Close => relay.allow(false),
                Reopen => {
                    relay.allow(false);
                    relay.allow(true);
                }
                Resubscribe => {
                    relay.requested(false);
                    relay.requested(true);
                }
                Cancel => drop(old.take()),
                Stop => {
                    drop(forward);
                    assert!(old.unwrap().await.is_err());
                    release.send(()).unwrap();
                    writer.finished().await.unwrap();
                    assert!(board.clipboard_image().is_some());
                    assert!(writes.try_recv().is_err());
                    continue;
                }
            }
            // A new request can be queued before the old one resumes.
            let fresh = matches!(action, Reopen | Resubscribe | Cancel);
            let mut new = Box::pin(relay.write("new"));
            if fresh {
                poll_pending(new.as_mut()).await;
            }
            release.send(()).unwrap();
            forward.await;
            assert!(applied.await.unwrap());
            let valid = matches!(action, Keep | ImagesOff);
            if let Some(old) = old {
                assert_eq!(old.await.is_ok(), valid, "{action:?}");
            }
            if valid {
                assert_eq!(writes.try_recv().unwrap(), "old");
            } else {
                assert!(board.clipboard_image().is_some());
            }
            assert!(writes.try_recv().is_err(), "{action:?}");
            if fresh {
                write_pending_text(&relay, board.as_ref(), &mut writer, &mut writing).await;
                new.await.unwrap();
                assert_eq!(writes.try_recv().unwrap(), "new");
                assert!(writes.try_recv().is_err());
            }
        }
    }

    #[tokio::test]
    async fn the_relay_reads_and_writes_images_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        let mock = Arc::new(MockDesktopBackend::default());
        let desktop: Arc<dyn DesktopBackend> = mock.clone();
        let mut runtime = HostRuntime::new(store, state, desktop.clone(), false, None);
        runtime.service_clipboard = Some(ServiceClipboard::new(true, || true).with_foreground(desktop.clone()));
        let runtime = Arc::new(runtime);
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

#[cfg(all(test, windows))]
mod selection_tests;
