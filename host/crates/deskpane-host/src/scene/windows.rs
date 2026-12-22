use super::{Snapshot, Source};
use std::time::{Duration, Instant};
use windows::{
    core::PWSTR,
    Media::{
        Control::{
            GlobalSystemMediaTransportControlsSessionManager as Manager,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
        },
        MediaPlaybackType,
    },
    Win32::{
        Foundation::{CloseHandle, HWND, RECT},
        Graphics::{
            Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS},
            Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL},
        },
        Storage::Packaging::Appx::GetApplicationUserModelId,
        System::{
            Performance::{
                PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
                PdhGetFormattedCounterArrayW, PdhOpenQueryW, PDH_CSTATUS_NEW_DATA,
                PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA,
            },
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
            WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Input::XboxController::{XInputGetState, XINPUT_STATE},
            Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow, PROPERTYKEY},
            WindowsAndMessaging::*,
        },
    },
};

// No titles, metadata, media properties or command lines are fetched.
fn matches_app(id: &str, aumid: &str, exe: &str) -> bool {
    if !aumid.is_empty() {
        return id == aumid;
    }
    let name = exe.trim_end_matches(".exe");
    id == exe
        || id == name
        || match name {
            "msedge" => id.starts_with("msedge"),
            "chrome" => id.starts_with("chrome"),
            "firefox" => id.contains("firefox"),
            "video.ui" => id.starts_with("microsoft.zunevideo_"),
            "mediaplayer" => id.starts_with("microsoft.zunemusic_"),
            _ => false,
        }
}

fn apply_playback(s: &mut Snapshot, status: Status, kind: Option<MediaPlaybackType>) {
    if status != Status::Playing {
        s.paused = true;
        return;
    }
    s.playing = true;
    s.video |= kind == Some(MediaPlaybackType::Video);
    s.music |= kind == Some(MediaPlaybackType::Music);
}

fn media(manager: &Manager, exe: &str, aumid: &str, s: &mut Snapshot) -> windows::core::Result<()> {
    let list = manager.GetSessions()?;
    for n in 0..list.Size()?.min(32) {
        let Ok(session) = list.GetAt(n) else { continue };
        let Ok(id) = session.SourceAppUserModelId() else {
            continue;
        };
        if !matches_app(&id.to_string().to_lowercase(), aumid, exe) {
            continue;
        }
        let Ok(info) = session.GetPlaybackInfo() else {
            continue;
        };
        let status = info.PlaybackStatus()?;
        let kind = if status == Status::Playing {
            info.PlaybackType().and_then(|k| k.Value()).ok()
        } else {
            None
        };
        apply_playback(s, status, kind);
    }
    if s.video {
        s.music = false;
    }
    Ok(())
}

fn identity(pid: u32) -> Option<(String, String)> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut path = [0u16; 2048];
        let mut len = path.len() as u32;
        let query = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        );
        let mut app = [0u16; 512];
        let mut n = app.len() as u32;
        let result = GetApplicationUserModelId(process, &mut n, PWSTR(app.as_mut_ptr()));
        let _ = CloseHandle(process);
        query.ok()?;
        let path = String::from_utf16_lossy(&path[..len as usize]).to_lowercase();
        let aumid = if result.is_ok() && n > 0 {
            String::from_utf16_lossy(&app[..(n - 1) as usize]).to_lowercase()
        } else {
            String::new()
        };
        Some((path, aumid))
    }
}

// UWP apps such as Media Player draw inside a frame window owned by
// ApplicationFrameHost. In full screen the frame has no child of the app at
// all, but in both modes the frame carries the app's AppUserModelID, which is
// also the id of its media session.
fn framed(
    path: String,
    aumid: String,
    window: impl FnOnce() -> Option<String>,
) -> (String, String) {
    if !aumid.is_empty() || !path.ends_with(r"\applicationframehost.exe") {
        return (path, aumid);
    }
    let aumid = window().unwrap_or_default().to_lowercase();
    (path, aumid)
}

fn window_aumid(hwnd: HWND) -> Option<String> {
    // System.AppUserModel.ID
    const KEY: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd) }.ok()?;
    let id = unsafe { store.GetValue(&KEY) }.ok()?.to_string();
    (!id.is_empty() && id.len() < 512).then_some(id)
}

// A query and all its counters stay on one background thread. PDH can
// stall while loading a provider, so neither capture nor foreground waits.
struct GpuQuery {
    query: isize,
    counter: isize,
}

impl Drop for GpuQuery {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

impl GpuQuery {
    fn open() -> Option<Self> {
        unsafe {
            let mut query = 0;
            if PdhOpenQueryW(None, 0, &mut query) != 0 {
                return None;
            }
            let mut gpu = Self { query, counter: 0 };
            let path = windows::core::w!(r"\GPU Engine(*)\Utilization Percentage");
            // Rate counters need a baseline before the first reading.
            if PdhAddEnglishCounterW(query, path, 0, &mut gpu.counter) != 0
                || PdhCollectQueryData(query) != 0
            {
                return None;
            }
            Some(gpu)
        }
    }

    fn sample(&self, pid: u32) -> Option<u8> {
        unsafe {
            let mut bytes = 0;
            let mut count = 0;
            if PdhCollectQueryData(self.query) != 0
                || PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut count,
                    None,
                ) != PDH_MORE_DATA
                || !(1..=8 * 1024 * 1024).contains(&bytes)
            {
                return None;
            }
            // The buffer contains aligned records followed by their UTF-16
            // names. A size change between calls just skips this sample.
            let len = (bytes as usize).div_ceil(std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>());
            let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); len];
            if PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                Some(items.as_mut_ptr()),
            ) != 0
            {
                return None;
            }
            let prefix = format!("pid_{pid}_");
            items
                .get(..count as usize)?
                .iter()
                .filter_map(|item| {
                    if !matches!(
                        item.FmtValue.CStatus,
                        PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
                    ) || item.szName.is_null()
                    {
                        return None;
                    }
                    let value = item.FmtValue.Anonymous.doubleValue;
                    let name = item.szName.to_string().ok()?;
                    // Never combine other processes, video/compute engines or
                    // percentages across adapters.
                    super::engine_load(&name, &prefix, value)
                })
                .max()
        }
    }
}

fn gpu_probe() -> impl Fn(u32, u64) -> Option<u8> {
    let (target, requested) = tokio::sync::watch::channel((0, 0));
    let (tx, rx) = tokio::sync::watch::channel((0, 0, Instant::now(), None));
    // A failed thread start leaves the default (unknown) result.
    let _ = std::thread::Builder::new()
        .name("deskpane-scene-gpu".into())
        .spawn(move || {
            let mut query: Option<GpuQuery> = None;
            while !tx.is_closed() {
                let (pid, focus) = *requested.borrow();
                let now = Instant::now();
                let load = if pid == 0 {
                    query = None;
                    None
                } else if let Some(q) = &query {
                    q.sample(pid)
                } else {
                    query = GpuQuery::open();
                    None
                };
                tx.send_replace((pid, focus, now, load));
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    move |pid, focus| {
        target.send_replace((pid, focus));
        let (sampled, window, at, load) = *rx.borrow();
        if focus != window {
            return None;
        }
        super::fresh_load(pid, sampled, at.elapsed(), load)
    }
}

fn foreground(manager: Option<&Manager>) -> Option<(HWND, u32, Snapshot)> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid()
            || hwnd == GetDesktopWindow()
            || hwnd == GetShellWindow()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
        {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }

        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL), &mut info).as_bool() {
            return None;
        }
        let mon = info.rcMonitor;
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut class = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut class);
        let class = String::from_utf16_lossy(&class[..n as usize]).to_lowercase();
        if matches!(
            class.as_str(),
            "progman" | "workerw" | "shell_traywnd" | "shell_secondarytraywnd"
        ) {
            return None;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let borderless = style != 0 && style & WS_CAPTION.0 == 0;
        let bounds = |r: RECT| [r.left, r.top, r.right, r.bottom];
        // Prefer physical DWM bounds, but exclusive windows can lack them.
        let mut frame = RECT::default();
        let mut rect = RECT::default();
        let has_frame = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut frame as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && frame.right > frame.left
            && frame.bottom > frame.top;
        let has_rect = GetWindowRect(hwnd, &mut rect).is_ok();
        let covers = |r| super::covers_monitor(bounds(r), bounds(mon), borderless);
        let mut s = Snapshot {
            monitor: (mon.left, mon.top),
            borderless,
            fullscreen: (has_frame && covers(frame)) || (has_rect && covers(rect)),
            window: bounds(if has_frame { frame } else { rect }),
            dpi: GetDpiForWindow(hwnd) as u16,
            ..Default::default()
        };
        if let Some((path, aumid)) = identity(pid) {
            let (path, aumid) = framed(path, aumid, || window_aumid(hwnd));
            s.app = super::app_key(&path, &aumid);
            s.identify(&path, &class);
            if let Some(m) = manager {
                let _ = media(
                    m,
                    path.rsplit('\\').next().unwrap_or_default(),
                    &aumid,
                    &mut s,
                );
            }
        }
        s.pad = (0..4).any(|i| {
            let mut state = XINPUT_STATE::default();
            if XInputGetState(i, &mut state) != 0 {
                return false;
            }
            let p = state.Gamepad;
            p.wButtons.0 != 0
                || p.bLeftTrigger > 35
                || p.bRightTrigger > 35
                || [p.sThumbLX, p.sThumbLY, p.sThumbRX, p.sThumbRY]
                    .iter()
                    .any(|x| x.unsigned_abs() > 9000)
        });
        (GetForegroundWindow() == hwnd).then_some((hwnd, pid, s))
    }
}

pub fn source() -> Result<Source, String> {
    let (tx, rx) = tokio::sync::watch::channel((Instant::now(), Snapshot::default()));
    std::thread::Builder::new()
        .name("deskpane-scene".into())
        .spawn(move || {
            let initialized = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
            // RequestAsync can be slow or denied. Keep foreground/game
            // sampling alive while the media broker starts, and retry later.
            let gpu = gpu_probe();
            let mut focus = super::Foreground::default();
            let mut manager = None;
            let mut request = None;
            let mut retry = Instant::now();
            while !tx.is_closed() {
                let t = Instant::now();
                if initialized && manager.is_none() && t >= retry {
                    request = Manager::RequestAsync().ok();
                    retry = t + Duration::from_secs(10);
                }
                if let Some(op) = request.as_ref() {
                    if op.Status().ok() != Some(windows::Foundation::AsyncStatus::Started) {
                        manager = op.GetResults().ok();
                        request = None;
                    }
                }
                let (hwnd, pid, mut s) = foreground(manager.as_ref()).unwrap_or_default();
                if !hwnd.is_invalid() {
                    focus.tag(hwnd.0 as usize, pid, &mut s);
                }
                s.gpu_3d = gpu(pid, s.focus);
                tx.send_replace((t, s));
                std::thread::sleep(Duration::from_millis(100));
            }
            drop(request);
            drop(manager);
            if initialized {
                unsafe { RoUninitialize() };
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Box::new(move || {
        let (t, s) = *rx.borrow();
        if t.elapsed() < Duration::from_millis(500) {
            s
        } else {
            Snapshot::default()
        }
    }))
}

#[test]
#[ignore = "requires an interactive Windows user session"]
fn interactive_api_smoke() -> windows::core::Result<()> {
    // Query our test process only. No desktop, input, audio or session metadata.
    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
    }
    let result = (|| {
        let manager = Manager::RequestAsync()?.get()?;
        let _ = manager.GetSessions()?.Size()?;
        let (path, id) = identity(std::process::id()).expect("query self");
        assert!(!path.is_empty());
        let mut sample = Snapshot {
            app: super::app_key(&path, &id),
            ..Default::default()
        };
        sample.identify(&path, "");
        let mut detector = super::Detector::default();
        let now = Instant::now();
        assert_eq!(
            detector.tick(now, sample, false),
            deskpane_protocol::Scene::Office
        );
        // Wall-clock the production detector with synthetic evidence only.
        use deskpane_protocol::Scene::*;
        let rendering = Snapshot {
            app: 1,
            fullscreen: true,
            gpu_3d: Some(97),
            ..Default::default()
        };
        let mut movie = Snapshot {
            app: 2,
            ..Default::default()
        };
        movie.identify("msedge.exe", "");
        assert!(matches_app("msedge.test", "", "msedge.exe"));
        apply_playback(&mut movie, Status::Playing, Some(MediaPlaybackType::Video));
        let unknown = Snapshot {
            app: 3,
            pad: true,
            fullscreen: true,
            ..Default::default()
        };
        for (evidence, motion, target) in [
            (rendering, true, Game),
            (movie, true, Media),
            (unknown, true, Game),
            (sample, false, Office),
        ] {
            let start = Instant::now();
            while detector.tick(Instant::now(), evidence, motion) != target {
                assert!(start.elapsed() < Duration::from_secs(4));
                std::thread::sleep(Duration::from_millis(100));
            }
            println!("synthetic {target:?} {} ms", start.elapsed().as_millis());
        }
        Ok(())
    })();
    unsafe {
        RoUninitialize();
    }
    result
}

#[test]
fn framed_uwp_app_is_matched_to_its_media_session() {
    let frame = r"c:\windows\system32\applicationframehost.exe".to_string();
    let session = "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic";
    let (path, aumid) = framed(frame.clone(), String::new(), || Some(session.into()));
    assert_eq!(path, frame);
    let mut s = Snapshot::default();
    s.identify(&path, "applicationframewindow");
    let exe = path.rsplit('\\').next().unwrap();
    assert!(matches_app(&session.to_lowercase(), &aumid, exe));
    apply_playback(&mut s, Status::Playing, Some(MediaPlaybackType::Video));
    assert!(s.playing && s.video);
    // Another framed app keeps its own key and does not match that session.
    let (_, other) = framed(frame.clone(), String::new(), || {
        Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into())
    });
    assert_ne!(super::app_key(&path, &aumid), super::app_key(&path, &other));
    assert!(!matches_app(&session.to_lowercase(), &other, exe));
    // Ordinary processes keep their own identity.
    let edge = (r"c:\edge\msedge.exe".to_string(), String::new());
    assert_eq!(
        framed(edge.0.clone(), edge.1.clone(), || unreachable!()),
        edge
    );
}

#[test]
fn test_executable_preference_survives_restart() {
    use super::Preferences;
    use crate::config::HostStore;
    use deskpane_protocol::Scene;
    // Relaunch this test executable, with the same image but a fresh PID.
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let (path, id) = identity(std::process::id()).unwrap();
    let sample = Snapshot {
        app: super::app_key(&path, &id),
        ..Default::default()
    };
    let mut p = Preferences::load(&store, "test").unwrap();
    let mut state = p.focus(sample);
    state.mode = Some(Scene::Game);
    p.update(state, sample).unwrap();
    drop(p);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .env("DESKPANE_TEST_REOPEN", dir.path())
        .args(["--ignored", "--exact", "scene::windows::reopen_child"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(Preferences::load(&store, "test")
        .unwrap()
        .focus(sample)
        .mode
        .is_none());
}

#[test]
#[ignore = "child of test_executable_preference_survives_restart"]
fn reopen_child() {
    let store =
        crate::config::HostStore::new(std::env::var_os("DESKPANE_TEST_REOPEN").unwrap()).unwrap();
    let (path, id) = identity(std::process::id()).unwrap();
    let sample = Snapshot {
        app: super::app_key(&path, &id),
        ..Default::default()
    };
    let mut p = super::Preferences::load(&store, "test").unwrap();
    let mut state = p.focus(sample);
    assert_eq!(state.mode, Some(deskpane_protocol::Scene::Game));
    state.mode = None;
    p.update(state, sample).unwrap();
}
