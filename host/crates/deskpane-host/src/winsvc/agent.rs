use super::*;
use crate::{
    config::HostStore,
    desktop::windows::WindowsDesktopBackend,
    local::{lan_route, start_iroh, LocalHost},
    server::start_tls_server,
    session::HostRuntime,
};
use std::{sync::Arc, time::Instant};
use tokio::sync::{mpsc, watch};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;

async fn wait_for_stop(id: u32, stop: &Handle, port: u16, host: &LocalHost) -> bool {
    let mut next = Instant::now();
    while unsafe {
        WaitForSingleObject(stop.0, 0) == WAIT_TIMEOUT && WTSGetActiveConsoleSessionId() == id
    } {
        if host.retire_stalled_agent().await {
            tracing::warn!("Desktop cleanup stalled. Returning the agent to the service supervisor.");
            return true;
        }
        if Instant::now() >= next {
            host.publish_addresses(lan_route(port));
            next = Instant::now() + Duration::from_secs(10);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// An installer start has a fresh SYSTEM-only event. Exercise our actual
/// authenticated status handler after TLS, transport and IPC initialization.
async fn confirm_ready(
    id: u32,
    pending: Option<&update::Pending>,
    host: &LocalHost,
    server: &crate::server::RunningHostServer,
) {
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, service::ready_event(id).as_ptr()) };
    if let Ok(event) = Handle::new(event) {
        loop {
            if let Ok(status) = call_async(Request::Status {}, Some(std::process::id())).await {
                if let Some(check) = pending {
                    let quic = host.live_quic();
                    let actual = ServiceIdentity {
                        console: id,
                        host: host.runtime.state.lock().await.host_id.clone(),
                        fingerprint: status.fingerprint,
                        tls_port: server.local_addr.port(),
                        endpoint: status
                            .iroh
                            .filter(|_| quic.is_some())
                            .map(|i| i.endpoint_id),
                        fixed_quic_port: quic.and_then(|listener| listener.fixed_port(server.local_addr.port())),
                    };
                    if !status.enabled || !server.listening() || !check.expected.accepts(&actual) {
                        // Keep the installer's existing bounded readiness
                        // window. An IPC response alone cannot release it.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    if unsafe { SetEvent(check.checked.0) } == 0 {
                        break;
                    }
                }
                unsafe { SetEvent(event.0) };
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    // A new child may also start after supervisor readiness but before
    // installer commit. It must wait even without its own ready event.
    if let Some(check) = pending {
        loop {
            match unsafe { WaitForSingleObject(check.committed.0, 0) } {
                WAIT_TIMEOUT => tokio::time::sleep(Duration::from_millis(100)).await,
                WAIT_OBJECT_0 => {
                    crate::update::installation().send_replace(true);
                    break;
                }
                _ => break,
            }
        }
    }
    std::future::pending().await
}

pub fn run(id: u32) -> Result<()> {
    let stop =
        Handle::new(unsafe { OpenEventW(SYNCHRONIZE, 0, service::stop_event(id).as_ptr()) })?;
    let pending = update::pending()?;
    if pending.is_some() {
        crate::update::installation().send_replace(false);
    }
    let store = HostStore::new(root()?.join("state")).map_err(io::Error::other)?;
    let state = store.load_state().map_err(io::Error::other)?;
    let identity = store
        .load_or_generate_tls(&state.host_name)
        .map_err(io::Error::other)?;
    let (tx, rx) = mpsc::channel(1);
    let gate = watch::channel(state.control_enabled).0;
    let desktop = Arc::new(WindowsDesktopBackend::for_console(id));
    // Pairing grants access. The session still requires the client's opt-in.
    let relay = crate::service_clipboard::ServiceClipboard::new(true, ordinary);
    let mut rt = HostRuntime::new(store, state, desktop.clone(), false, Some(tx));
    rt.audio_stream_provider = Some(Arc::new(
        crate::audio_stream::WindowsAudioStreamProvider(audio::source),
    ));
    rt.scene_source = Some(audio::scene);
    rt.service_clipboard = Some(relay);
    rt.system_service = true;
    rt.remote_app_backend = crate::remote_app::create_default_remote_app_backend(false, true);
    rt.service_gate = Some(gate.clone());
    let state_dir = root()?.join("state");
    // Earlier versions marked the adapter only by its friendly name, which
    // Windows clears when it installs the driver.
    if let Err(e) = crate::display_driver::windows::repair_mark(&state_dir) {
        tracing::warn!("cannot mark the display adapter: {e}");
    }
    // Also removes a display that an earlier agent left behind.
    let virtual_display = crate::virtual_display::VirtualDisplays::new(crate::virtual_display::Manager::new(
        Box::new(crate::virtual_display::windows::WindowsBackend::new(state_dir.clone())),
        Box::new(crate::virtual_display::FileLedger(state_dir.join("virtual_display.json"))),
    ));
    rt.virtual_display = Some(virtual_display.clone());
    let runtime = Arc::new(rt);
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = executor.block_on(async {
            let ticker = virtual_display.spawn_ticker();
            let server = start_tls_server(
                &format!("0.0.0.0:{SERVICE_PORT}"),
                &identity,
                runtime.clone(),
            )
            .await
            .map_err(io::Error::other)?;
            let iroh = start_iroh(&runtime, server.local_addr.port()).await;
            update::remember(ServiceIdentity {
                console: id,
                host: runtime.state.lock().await.host_id.clone(),
                fingerprint: identity.fingerprint_sha256.clone(),
                tls_port: server.local_addr.port(),
                endpoint: iroh.as_ref().map(|listener| listener.status().endpoint_id),
                fixed_quic_port: iroh.as_ref().and_then(|listener| listener.fixed_port(server.local_addr.port())),
            });
            let mut host = LocalHost::new(
                runtime,
                identity.fingerprint_sha256.clone(),
                iroh,
                move || desktop.input_error(),
            );
            host.publish_addresses(None);
            let mut retiring = false;
            let result = tokio::select! {
                res = ipc::serve(id, Channel::Status, &host) => res,
                res = ipc::serve(id, Channel::Operator, &host) => res,
                res = ipc::serve(id, Channel::Admin, &host) => res,
                res = ipc::serve(id, Channel::Clipboard, &host) => res,
                res = ipc::serve(id, Channel::ClipboardImage, &host) => res,
                res = host.approvals(rx) => res,
                () = confirm_ready(id, pending.as_ref(), &host, &server) => unreachable!(),
                stalled = wait_for_stop(id, &stop, server.local_addr.port(), &host) => {
                    retiring = stalled;
                    Ok(())
                },
            };
            // Retirement has already closed admission. A listener task may
            // still be waiting for a blocked capture thread. Only bound the
            // listener shutdown, never the durable withdrawal barrier.
            let listeners = async {
                host.stop().await;
                server.shutdown().await;
            };
            close_listeners(retiring, listeners).await;
            host.wait_until_released().await;
            host.runtime.finish_saves().await;
            if retiring {
                // A withdrawal could arrive between the retirement check
                // and shutting down the last pipe. Never announce early.
                while !host.runtime.unsaved.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    host.runtime.finish_saves().await;
                }
                if let Ok(event) = Handle::new(unsafe {
                    OpenEventW(EVENT_MODIFY_STATE, 0, service::retiring_event(id).as_ptr())
                }) {
                    unsafe { SetEvent(event.0) };
                }
            }
            ticker.abort();
            // Only the display this application added, never the driver.
            virtual_display.shutdown().await;
            result
        });
    exit_agent(executor, result.is_ok())
}
