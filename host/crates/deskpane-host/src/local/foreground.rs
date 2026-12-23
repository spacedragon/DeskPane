//! A Host that lives inside the user's own application.
//!
//! It has exactly the rights of the user who started it: it cannot show or
//! control elevated windows, the secure desktop or the sign-in screen, and it
//! ends with the application. The installed service covers those cases.

use deskpane_i18n as tr;
use super::*;
use crate::{
    config::HostStore, desktop::DesktopBackend, pairing::PendingPairingApproval,
    server::start_tls_server, service_clipboard::ServiceClipboard, session::HostRuntime,
};
use std::{
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::{mpsc as std_mpsc, Arc},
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
        let relay = ServiceClipboard::new(!state.clipboard_blocked, options.ordinary)
            .with_self_write_filter(options.desktop.clipboard_filters_self_writes());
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
        () = relay_clipboard(&host.runtime, desktop.as_ref()) => (),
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

/// The service needs a helper process for this. Here both sides are local.
async fn relay_clipboard(runtime: &HostRuntime, desktop: &dyn DesktopBackend) {
    let relay = runtime.service_clipboard.as_ref().expect("set at start");
    // Sample before subscribing. A queued event belongs to this subscription,
    // even if permission has already been restored by the time we receive it.
    let mut generation = relay.generation();
    let mut changes = desktop.subscribe_clipboard_changes();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        let live = relay.generation();
        if live != generation {
            generation = live;
            // A fresh Windows subscription also samples the native sequence.
            changes = desktop.subscribe_clipboard_changes();
        }
        while let Some(write) = relay.take_write() {
            let applied = desktop.set_clipboard_text(&write.text).is_ok();
            let _ = write.result.send(applied);
        }
        tokio::select! {
            change = changes.recv() => match change {
                Ok(text) => relay.publish(generation, text),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => (),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    // This backend cannot watch the clipboard. Writes still work.
                    changes = changes.resubscribe();
                    tick.tick().await;
                }
            },
            () = relay.wait_for_write_signal() => (),
            _ = tick.tick() => (),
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
    use crate::desktop::mock::MockDesktopBackend;

    #[tokio::test]
    async fn foreground_relay_discards_desktop_backlog_across_reauthorization() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let mut runtime = HostRuntime::new(store, state, desktop.clone(), false, None);
        runtime.service_clipboard = Some(ServiceClipboard::new(true, || true));
        let relay = runtime.service_clipboard.as_ref().unwrap();
        relay.requested(true);
        let mut received = relay.subscribe();
        let mut worker = std::pin::pin!(relay_clipboard(&runtime, desktop.as_ref()));

        // Drive the actual relay to its next wait, leaving it unpolled while
        // the desktop queues events and the Host changes policy.
        let mut pump = || {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(std::future::Future::poll(worker.as_mut(), &mut cx).is_pending());
        };
        pump();
        desktop.simulate_local_clipboard_copy("baseline");
        pump();
        assert_eq!(received.try_recv().unwrap().1, "baseline");

        for pause in [false, true] {
            desktop.simulate_local_clipboard_copy("queued before");
            if pause {
                runtime.set_control_enabled(false).await.unwrap();
            } else {
                runtime.set_clipboard_allowed(false).await.unwrap();
            }
            desktop.simulate_local_clipboard_copy("private");
            if pause {
                runtime.set_control_enabled(true).await.unwrap();
            } else {
                runtime.set_clipboard_allowed(true).await.unwrap();
            }
            pump();
            assert!(matches!(
                received.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
            for _ in 0..2 {
                desktop.simulate_local_clipboard_copy("private");
                pump();
                assert_eq!(received.try_recv().unwrap(), (relay.generation(), "private".into()));
            }
        }
    }
}
