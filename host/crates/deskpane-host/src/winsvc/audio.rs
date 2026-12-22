//! Resolve the default in an ordinary user process. No SYSTEM fallback,
//! registry heuristics, or dependency on an open tray window.
use super::*;
use crate::scene::{Snapshot, Source};
use deskpane_media_win::audio::{pipeline::EndpointSource, wasapi::default_render_id};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::Arc,
    time::Instant,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
    time::{sleep, timeout},
};
use windows_sys::Win32::{
    Storage::FileSystem::SYNCHRONIZE, System::Pipes::GetNamedPipeClientProcessId,
};

const PERIOD: Duration = Duration::from_millis(125);
const LEASE: Duration = Duration::from_secs(2);
const MAX_ID: usize = 2048;
const MAX_SCENE: usize = 1024;
type Sample = Option<(Instant, Option<Arc<str>>, Snapshot)>;
type Shared = dyn Fn() -> Sample + Send + Sync;

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

/// Opens the scene source, and tries again later while that fails. The probe can
/// live as long as a whole session, so one failure must not disable detection.
struct SceneReader<F> {
    open: F,
    read: Option<Source>,
    retry: Instant,
}

impl<F: FnMut() -> std::result::Result<Source, String>> SceneReader<F> {
    const RETRY: Duration = Duration::from_secs(1);

    fn new(open: F, now: Instant) -> Self {
        Self {
            open,
            read: None,
            retry: now,
        }
    }

    fn sample(&mut self, now: Instant) -> Snapshot {
        if self.read.is_none() && now >= self.retry {
            self.retry = now + Self::RETRY;
            self.read = (self.open)()
                .inspect_err(|e| tracing::debug!("scene source is unavailable: {e}"))
                .ok();
        }
        self.read.as_ref().map(|read| read()).unwrap_or_default()
    }
}

// This role has no access to HostRuntime. A request/response heartbeat
// prevents queued old defaults from renewing the lease after a stall.
pub(super) fn report_default() -> Result<()> {
    let id = session()?;
    let mut scene = SceneReader::new(crate::scene::source, Instant::now());
    runtime()?.block_on(async {
        let mut pipe = connect(Channel::Audio)?;
        while timeout(LEASE * 2, pipe.read_u8()).await?? == 1
            && unsafe { WTSGetActiveConsoleSessionId() } == id
        {
            let device = default_render_id()
                .filter(|s| s.len() <= MAX_ID)
                .unwrap_or_default();
            pipe.write_u16(device.len() as u16).await?;
            pipe.write_all(device.as_bytes()).await?;
            let snapshot = scene.sample(Instant::now());
            let payload = serde_json::to_vec(&snapshot).map_err(io::Error::other)?;
            pipe.write_u16(payload.len() as u16).await?;
            pipe.write_all(&payload).await?;
        }
        Ok(())
    })
}

// Endpoint loopback mixes all Terminal Services sessions. Even a disconnected
// user can keep rendering. Suspend until only the active console remains.
fn sole_console(id: u32) -> bool {
    unsafe {
        if id == 0 || id == u32::MAX || WTSGetActiveConsoleSessionId() != id {
            return false;
        }
        let mut sessions = null_mut();
        let mut count = 0;
        if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut sessions, &mut count) == 0
            || sessions.is_null()
        {
            return false;
        }
        let all = std::slice::from_raw_parts(sessions, count as usize);
        let allowed = sole_audio_session(
            id,
            all.iter()
                .filter(|s| s.State != WTSListen)
                .map(|s| (s.SessionId, s.State == WTSActive)),
        );
        WTSFreeMemory(sessions.cast());
        allowed
    }
}

// A blocked MMDevice call must not leave a new orphan on every retry.
// This handle is only the unprivileged child we launched for this stream.
struct Probe<'a> {
    process: Handle,
    tx: &'a watch::Sender<Sample>,
}
impl Drop for Probe<'_> {
    fn drop(&mut self) {
        self.tx.send_replace(None);
        unsafe {
            let process = self.process.0;
            if WaitForSingleObject(process, 250) == WAIT_TIMEOUT {
                TerminateProcess(process, 1);
            }
        }
    }
}

async fn observe(
    id: u32,
    initial: &mut Option<(i32, u32)>,
    tx: &watch::Sender<Sample>,
) -> Result<()> {
    if !sole_console(id) {
        return Err(denied());
    }
    let listener = ipc::listen(id, Channel::Audio, true)?;
    let probe = unsafe {
        let mut user = null_mut();
        checked(WTSQueryUserToken(id, &mut user))?;
        let user = Handle(user);
        let logon = ipc::logon(user.0)?;
        if !pin_audio_logon(initial, logon) {
            return Err(denied());
        }
        Probe {
            process: service::launch(&user, &Role::AudioDefault.argument(), None)?,
            tx,
        }
    };
    // Drop the pipe first so the probe normally exits by itself.
    let mut pipe = listener;
    let process = &probe.process;
    timeout(Duration::from_secs(5), pipe.connect()).await??;
    let raw = pipe.as_raw_handle();
    let mut peer = 0;
    unsafe {
        checked(GetNamedPipeClientProcessId(raw, &mut peer))?;
    }
    loop {
        let sent = Instant::now();
        let (bytes, scene) = timeout(LEASE, async {
            pipe.write_u8(1).await?;
            let len = usize::from(pipe.read_u16().await?);
            if len > MAX_ID {
                return Err(denied());
            }
            let mut buf = vec![0; len];
            pipe.read_exact(&mut buf).await?;
            let size = usize::from(pipe.read_u16().await?);
            if size > MAX_SCENE {
                return Err(denied());
            }
            let mut scene = vec![0; size];
            pipe.read_exact(&mut scene).await?;
            Ok((buf, scene))
        })
        .await??;
        // Check the live, retained child handle, not just the pipe ACL.
        // Even admin clients must match the current WTS authentication ID.
        if !sole_console(id)
            || ipc::caller(raw, true)?.0 != id
            || !unsafe {
                valid_audio_source(
                    id,
                    WTSGetActiveConsoleSessionId(),
                    GetProcessId(process.0),
                    peer,
                    WaitForSingleObject(process.0, 0) == WAIT_TIMEOUT,
                )
            }
        {
            return Err(denied());
        }
        let device = std::str::from_utf8(&bytes).map_err(|_| denied())?;
        if device.contains('\0') {
            return Err(denied());
        }
        let scene = serde_json::from_slice(&scene).map_err(|_| denied())?;
        tx.send_replace(Some((
            sent,
            (!device.is_empty()).then(|| Arc::from(device)),
            scene,
        )));
        sleep(PERIOD).await;
    }
}

// Share one authenticated user probe between video and audio. Its lease
// survives codec changes and ends when the last stream is dropped.
fn shared() -> std::result::Result<Arc<Shared>, String> {
    static CURRENT: std::sync::Mutex<Option<std::sync::Weak<Shared>>> = std::sync::Mutex::new(None);
    let mut slot = CURRENT.lock().map_err(|_| "probe lock")?;
    if let Some(read) = slot.as_ref().and_then(|s| s.upgrade()) {
        return Ok(read);
    }
    let read = launch()?;
    *slot = Some(Arc::downgrade(&read));
    Ok(read)
}

pub(super) fn scene() -> std::result::Result<Source, String> {
    let read = shared()?;
    Ok(Box::new(move || scene_sample(read(), Instant::now())))
}

fn scene_sample(sample: Sample, now: Instant) -> Snapshot {
    sample
        .filter(|(t, _, _)| now.duration_since(*t) < Duration::from_millis(500))
        .map(|(_, _, s)| s)
        .unwrap_or_default()
}

pub(super) fn source() -> std::result::Result<EndpointSource, String> {
    let read = shared()?;
    Ok(Box::new(move || read().and_then(|(_, device, _)| device)))
}

fn launch() -> std::result::Result<Arc<Shared>, String> {
    let id = session().map_err(|e| e.to_string())?;
    // The service signals this on logoff/relogon even if Windows reuses
    // the console number. Fence each read before the next heartbeat.
    let stop = unsafe {
        let event = OpenEventW(SYNCHRONIZE, 0, service::stop_event(id).as_ptr());
        if event.is_null() {
            return Err(io::Error::last_os_error().to_string());
        }
        OwnedHandle::from_raw_handle(event)
    };
    let (tx, rx) = watch::channel::<Sample>(None);
    // Keep process creation, WTS calls and IPC off both capture and control
    // threads. Dropping the last receiver cancels even a pending pipe read.
    std::thread::Builder::new()
        .name("deskpane-audio-default".into())
        .spawn(move || {
            let Ok(rt) = runtime() else {
                tracing::error!("failed to start the audio endpoint monitor");
                return;
            };
            rt.block_on(async {
                let mut initial = None;
                loop {
                    tokio::select! {
                        _ = tx.closed() => break,
                        result = observe(id, &mut initial, &tx) => {
                            tracing::debug!(?result, "user audio endpoint unavailable, waiting for the console");
                            sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
            });
        })
        .map_err(|e| e.to_string())?;
    Ok(Arc::new(move || {
        if unsafe { WTSGetActiveConsoleSessionId() } != id
            || unsafe { WaitForSingleObject(stop.as_raw_handle(), 0) } != WAIT_TIMEOUT
            || rx.has_changed().is_err()
        {
            return None;
        }
        let sample = rx.borrow();
        sample.clone().filter(|(sent, _, _)| sent.elapsed() < LEASE)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_without_a_path_or_audio_endpoint_survives_the_service_heartbeat() {
        let now = Instant::now();
        let live: Snapshot = serde_json::from_str(
            r#"{"focus":7,"window":[0,0,3840,2160],"borderless":true,"fullscreen":true}"#,
        )
        .unwrap();
        let mut reader = SceneReader::new(|| Ok(Box::new(move || live) as Source), now);
        let payload = serde_json::to_vec(&reader.sample(now)).unwrap();
        assert!(payload.len() <= MAX_SCENE);
        let received = serde_json::from_slice(&payload).unwrap();
        let mut detector = crate::scene::Detector::default();
        for ms in [0, 100, 200, 300, 400, 500] {
            let t = now + Duration::from_millis(ms);
            let sample = scene_sample(Some((now, None, received)), t);
            assert_eq!(sample.window().is_some(), ms < 500);
            if ms < 500 {
                assert_eq!(
                    detector.tick(t, sample, true) == deskpane_protocol::Scene::Game,
                    ms >= 300
                );
            }
        }
    }

    #[test]
    fn a_failed_scene_source_is_opened_again_and_then_kept() {
        let live: Snapshot = serde_json::from_str(r#"{"app":7}"#).unwrap();
        let json = |s: Snapshot| serde_json::to_string(&s).unwrap();
        let mut attempts = 0;
        let start = Instant::now();
        let mut reader = SceneReader::new(
            || {
                attempts += 1;
                if attempts < 3 {
                    return Err("no thread".into());
                }
                Ok(Box::new(move || live) as Source)
            },
            start,
        );
        let mut app_at = |ms| json(reader.sample(start + Duration::from_millis(ms)));
        let empty = json(Snapshot::default());
        // Heartbeats between attempts do not hammer a failing system.
        for ms in [0, 125, 999, 1000, 1125] {
            assert_eq!(app_at(ms), empty, "{ms} ms");
        }
        for ms in [2000, 2125, 5000] {
            assert_eq!(app_at(ms), json(live), "{ms} ms");
        }
        assert_eq!(attempts, 3, "a working source is never replaced");
    }
}
