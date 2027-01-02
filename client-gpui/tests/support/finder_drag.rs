use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, thread};

use deskpane_gpui::model::store::PairedHostRecord;
use deskpane_gpui::transport::{FileTransferConnection, TlsTcpTransport};
use deskpane_gpui::ui::file_transfer::FileTransferWorkspaceView;
use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::file_transfer::pacer::VideoQueuePressure;
use deskpane_host::server::start_tls_server;
use deskpane_host::session::HostRuntime;
use gpui_kit::{AppContext as _, Bounds, WindowBounds, WindowOptions, point, px, size};

const NAME: &str = "deskpane-synthetic-drag.bin";
const ORIGIN: f64 = 60.0;
/// Narrow enough to leave the desktop icons on the right uncovered at 1024x768.
const SIZE: (f64, f64) = (780.0, 600.0);
/// The empty lower part of the remote list, from the window's corner.
const LIST: (f64, f64) = (200.0, 500.0);

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateMouseEvent(
        source: *const c_void,
        kind: u32,
        at: CGPoint,
        button: u32,
    ) -> *mut c_void;
    fn CGEventPost(tap: u32, event: *mut c_void);
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayPixelsWide(display: u32) -> usize;
    fn CGDisplayPixelsHigh(display: u32) -> usize;
    fn CFRelease(object: *mut c_void);
}

fn mouse(kind: u32, at: CGPoint) {
    // SAFETY: Plain CoreGraphics calls. The created event is released once.
    unsafe {
        let event = CGEventCreateMouseEvent(std::ptr::null(), kind, at, 0);
        assert!(!event.is_null());
        CGEventPost(0, event);
        CFRelease(event);
    }
    thread::sleep(Duration::from_millis(30));
}

fn pointer() -> CGPoint {
    // SAFETY: Reads the pointer position from an event that is released once.
    unsafe {
        let event = CGEventCreate(std::ptr::null());
        assert!(!event.is_null());
        let at = CGEventGetLocation(event);
        CFRelease(event);
        at
    }
}

/// Saves the screen when DESKPANE_DRAG_SCREENSHOTS names a folder.
fn screenshot(name: &str) {
    if let Some(folder) = std::env::var_os("DESKPANE_DRAG_SCREENSHOTS") {
        let _ = fs::create_dir_all(&folder);
        let _ = Command::new("screencapture")
            .arg("-x")
            .arg(Path::new(&folder).join(name))
            .status();
    }
}

fn drag(from: CGPoint, to: CGPoint) {
    const DOWN: u32 = 1;
    const UP: u32 = 2;
    const MOVED: u32 = 5;
    const DRAGGED: u32 = 6;
    screenshot("before.png");
    mouse(MOVED, from);
    thread::sleep(Duration::from_millis(300));
    println!("pointer at {:?} before the press", pointer());
    mouse(DOWN, from);
    thread::sleep(Duration::from_millis(300));
    for step in 1..=40 {
        let t = f64::from(step) / 40.0;
        mouse(
            DRAGGED,
            CGPoint {
                x: from.x + (to.x - from.x) * t,
                y: from.y + (to.y - from.y) * t,
            },
        );
    }
    // Let the destination accept the item before the button goes up.
    thread::sleep(Duration::from_millis(800));
    println!("pointer at {:?} before the release", pointer());
    screenshot("over-list.png");
    mouse(DRAGGED, to);
    mouse(UP, to);
}

fn wait_for(path: &Path, content: &[u8]) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if fs::read(path).is_ok_and(|found| found == content) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

fn icon_position() -> Result<CGPoint, String> {
    let script = format!(
        "tell application \"Finder\" to get desktop position of file \"{NAME}\" of desktop"
    );
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let numbers: Vec<f64> = text
        .split(',')
        .filter_map(|n| n.trim().parse().ok())
        .collect();
    match numbers[..] {
        [x, y] => Ok(CGPoint { x, y }),
        _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
    }
}

fn drag_in(remote: &Path, local: &Path, content: &[u8]) -> Result<(), String> {
    let icon = icon_position()?;
    let list = CGPoint {
        x: ORIGIN + LIST.0,
        y: ORIGIN + LIST.1,
    };
    // SAFETY: Plain queries about the main display.
    let (wide, high) = unsafe {
        let display = CGMainDisplayID();
        (CGDisplayPixelsWide(display), CGDisplayPixelsHigh(display))
    };
    println!("dragging from {icon:?} to {list:?} on a {wide}x{high} display");
    let covered = |at: f64, length: f64| (ORIGIN..=ORIGIN + length).contains(&at);
    if covered(icon.x, SIZE.0) && covered(icon.y, SIZE.1) {
        return Err("the transfer window covers the desktop icon".into());
    }
    drag(icon, list);
    if !wait_for(remote, content) {
        return Err("the Finder file did not reach the remote folder".into());
    }
    if fs::read(local).ok().as_deref() != Some(content) {
        return Err("dragging changed the local file".into());
    }
    println!("ok: Finder to remote list");
    Ok(())
}

pub fn run() {
    let state_dir = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let content: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
    let remote = files.path().join(NAME);
    let local = PathBuf::from(std::env::var_os("HOME").unwrap())
        .join("Desktop")
        .join(NAME);
    assert!(!local.exists(), "{} already exists", local.display());
    fs::write(&local, &content).unwrap();

    let store = HostStore::new(state_dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    let identity = store.load_or_generate_tls("Host").unwrap();
    state.paired_clients = vec![PairedClient {
        kind: Default::default(),
        client_id: "mac".into(),
        client_name: "mac".into(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        file_transfer_enabled: true,
        paired_at_unix: 1,
    }];
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut runtime = HostRuntime::new(store, state, desktop, None);
    runtime.file_transfer_root = Some(files.path().to_path_buf());
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let server = tokio
        .block_on(start_tls_server(
            "127.0.0.1:0",
            &identity,
            Arc::new(runtime),
        ))
        .unwrap();
    let record = PairedHostRecord {
        host_id: "host".into(),
        host_name: "Host".into(),
        address: server.local_addr.ip().to_string(),
        port: server.local_addr.port(),
        cert_fingerprint: identity.fingerprint_sha256,
        auth_token: "token".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };

    // AppKit keeps the main thread, so the pointer moves from another one.
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(5));
        let result = drag_in(&remote, &local, &content);
        screenshot("after.png");
        let _ = fs::remove_file(&local);
        if let Err(error) = &result {
            println!("FAILED: {error}");
        }
        exit(i32::from(result.is_err()));
    });

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let bounds = Bounds::new(
                point(px(ORIGIN as f32), px(ORIGIN as f32)),
                size(px(SIZE.0 as f32), px(SIZE.1 as f32)),
            );
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: None,
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |_, cx| {
                cx.new(|cx| {
                    let (connection, events) = FileTransferConnection::new(
                        record.clone(),
                        "mac".into(),
                        "Mac".into(),
                        Arc::new(TlsTcpTransport),
                        VideoQueuePressure::new(),
                    );
                    connection.connect(None);
                    FileTransferWorkspaceView::with_connection(record, connection, events, cx)
                })
            })
            .detach();
            cx.activate(true);
        });
}
