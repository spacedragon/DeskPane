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

async fn wait_for_stop(id: u32, stop: &Handle, port: u16, host: &LocalHost) {
    let mut next = Instant::now();
    while unsafe {
        WaitForSingleObject(stop.0, 0) == WAIT_TIMEOUT && WTSGetActiveConsoleSessionId() == id
    } {
        if Instant::now() >= next {
            host.publish_addresses(lan_route(port));
            next = Instant::now() + Duration::from_secs(10);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// An installer start has a fresh SYSTEM-only event. Exercise our actual
/// authenticated status handler after TLS, transport and IPC initialization.
async fn confirm_ready(id: u32) {
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, service::ready_event(id).as_ptr()) };
    if let Ok(event) = Handle::new(event) {
        loop {
            if call_async(Request::Status {}, Some(std::process::id()))
                .await
                .is_ok()
            {
                unsafe { SetEvent(event.0) };
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    std::future::pending().await
}

pub fn run(id: u32) -> Result<()> {
    let stop =
        Handle::new(unsafe { OpenEventW(SYNCHRONIZE, 0, service::stop_event(id).as_ptr()) })?;
    let store = HostStore::new(root()?.join("state")).map_err(io::Error::other)?;
    let state = store.load_state().map_err(io::Error::other)?;
    let identity = store
        .load_or_generate_tls(&state.host_name)
        .map_err(io::Error::other)?;
    let (tx, rx) = mpsc::channel(1);
    let gate = watch::channel(state.control_enabled).0;
    let desktop = Arc::new(WindowsDesktopBackend::for_console(id));
    let relay =
        crate::service_clipboard::ServiceClipboard::new(!state.clipboard_blocked, ordinary);
    let mut rt = HostRuntime::new(store, state, desktop.clone(), false, Some(tx));
    // The service, which outlives its agents, notes when the Host came online.
    rt.snapshots.resume(rt.store.dir(), Instant::now());
    rt.audio_stream_provider = Some(Arc::new(
        crate::audio_stream::WindowsAudioStreamProvider(audio::source),
    ));
    rt.scene_source = Some(audio::scene);
    rt.service_clipboard = Some(relay);
    rt.service_file_user = true;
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
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(async {
            let ticker = virtual_display.spawn_ticker();
            let server = start_tls_server(
                &format!("0.0.0.0:{SERVICE_PORT}"),
                &identity,
                runtime.clone(),
            )
            .await
            .map_err(io::Error::other)?;
            let iroh = start_iroh(&runtime, server.local_addr.port()).await;
            let mut host = LocalHost::new(
                runtime,
                identity.fingerprint_sha256.clone(),
                iroh,
                move || desktop.input_error(),
            );
            host.publish_addresses(None);
            let result = tokio::select! {
                res = ipc::serve(id, Channel::Status, &host) => res,
                res = ipc::serve(id, Channel::Operator, &host) => res,
                res = ipc::serve(id, Channel::Admin, &host) => res,
                res = ipc::serve(id, Channel::Clipboard, &host) => res,
                res = host.approvals(rx) => res,
                () = confirm_ready(id) => unreachable!(),
                () = wait_for_stop(id, &stop, server.local_addr.port(), &host) => Ok(()),
            };
            host.stop().await;
            server.shutdown().await;
            host.wait_until_released().await;
            ticker.abort();
            // Only the display this application added, never the driver.
            virtual_display.shutdown().await;
            result
        })
}
