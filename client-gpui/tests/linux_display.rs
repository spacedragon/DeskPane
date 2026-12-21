//! The application must end with a reason, promptly and without a panic,
//! whenever it cannot show a window.
#![cfg(target_os = "linux")]

use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Runs the application with only the given environment and returns its exit
/// status and standard error. Fails if it is still running after 20 seconds.
fn run(vars: &[(&str, &str)]) -> (Option<i32>, String) {
    let profile = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_deskpane-gpui"))
        .env_clear()
        .env("DESKPANE_PROFILE_DIR", profile.path())
        .env("DESKPANE_LOOPBACK_ONLY", "1")
        .envs(vars.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            panic!("still running after 20 s with {vars:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    use std::io::Read;
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status.code(), stderr)
}

fn assert_refused(vars: &[(&str, &str)], reason: &str) {
    let (code, stderr) = run(vars);
    assert_eq!(code, Some(1), "{vars:?}: {stderr}");
    assert!(
        stderr.contains("cannot open a window"),
        "{vars:?}: {stderr}"
    );
    assert!(stderr.contains(reason), "{vars:?}: {stderr}");
    assert!(!stderr.contains("panicked"), "{vars:?}: {stderr}");
}

#[test]
fn no_display_at_all() {
    assert_refused(&[], "neither WAYLAND_DISPLAY nor DISPLAY");
}

fn assert_headless_refused(name: &str) {
    let runtime = tempfile::tempdir().unwrap();
    let dir = runtime.path().to_str().unwrap();
    for value in ["", "1"] {
        assert_refused(
            &[
                (name, value),
                ("XDG_RUNTIME_DIR", dir),
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("DISPLAY", ":0"),
            ],
            name,
        );
    }
}

#[test]
fn gpui_headless_with_a_display_configured() {
    assert_headless_refused("GPUI_HEADLESS");
}

/// The name before GPUI 0.3.0, which only DeskPane still reads.
#[test]
fn zed_headless_with_a_display_configured() {
    assert_headless_refused("ZED_HEADLESS");
}

/// A socket name that nothing listens on, or a library that is missing on
/// this computer: either way a reason and status 1.
#[test]
fn unreachable_wayland_display() {
    let runtime = tempfile::tempdir().unwrap();
    assert_refused(
        &[
            ("XDG_RUNTIME_DIR", runtime.path().to_str().unwrap()),
            ("WAYLAND_DISPLAY", "wayland-deskpane-test"),
        ],
        "Wayland display initialization failed",
    );
}

#[test]
fn unreachable_x11_display() {
    // Display 87 on a host name that does not resolve.
    assert_refused(
        &[("DISPLAY", "deskpane-no-such-host.invalid:87")],
        "X11 display initialization failed",
    );
}

#[test]
fn invalid_inherited_socket_does_not_hide_connection_failure() {
    for fd in ["", "invalid", "2147483647"] {
        assert_refused(
            &[
                ("WAYLAND_DISPLAY", "/no/such/socket"),
                ("WAYLAND_SOCKET", fd),
            ],
            "Wayland display initialization failed",
        );
    }
}

#[test]
fn compositor_disconnects_during_registry_setup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("display");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || drop(listener.accept()));
    assert_refused(
        &[("WAYLAND_DISPLAY", path.to_str().unwrap())],
        "Wayland display initialization failed",
    );
}

#[test]
fn silent_x11_server() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let display = format!("127.0.0.1:{}", listener.local_addr().unwrap().port() - 6000);
    let start = Instant::now();
    assert_refused(
        &[("DISPLAY", &display)],
        "X11 display initialization timed out",
    );
    assert!(start.elapsed() >= Duration::from_secs(12));
}

/// Whether the X server shows a window of this process.
fn shows_window(connection: &impl x11rb::connection::Connection, root: u32, pid: u32) -> bool {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState};
    let property = connection
        .intern_atom(false, b"_NET_WM_PID")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    // A window manager may put the window inside its own frame.
    let mut windows = vec![root];
    while let Some(window) = windows.pop() {
        // Windows can disappear between two requests.
        if let Ok(tree) = connection.query_tree(window).unwrap().reply() {
            windows.extend(tree.children);
        }
        let owner = connection
            .get_property(false, window, property, AtomEnum::CARDINAL, 0, 1)
            .unwrap()
            .reply();
        let attributes = connection.get_window_attributes(window).unwrap().reply();
        if let (Ok(owner), Ok(attributes)) = (owner, attributes)
            && owner.value32().and_then(|mut value| value.next()) == Some(pid)
            && attributes.map_state == MapState::VIEWABLE
        {
            return true;
        }
    }
    false
}

/// Without a headless variable the application must show a window, and with
/// one it must still refuse although this display works.
#[test]
#[ignore = "requires an X server in DISPLAY"]
fn headless_variables_decide_whether_a_window_appears() {
    let display = std::env::var("DISPLAY").expect("DISPLAY names an X server");
    let authority = std::env::var("XAUTHORITY").unwrap_or_default();
    let mut vars = vec![("DISPLAY", display.as_str())];
    if !authority.is_empty() {
        vars.push(("XAUTHORITY", &authority));
    }

    let (connection, screen) = x11rb::connect(None).unwrap();
    let root = x11rb::connection::Connection::setup(&connection).roots[screen].root;
    let profile = tempfile::tempdir().unwrap();
    let mut app = Command::new(env!("CARGO_BIN_EXE_deskpane-gpui"))
        .env_clear()
        .env("DESKPANE_PROFILE_DIR", profile.path())
        .env("DESKPANE_LOOPBACK_ONLY", "1")
        .envs(vars.iter().copied())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let mut shown = false;
    let mut exited = None;
    while !shown && exited.is_none() && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(100));
        shown = shows_window(&connection, root, app.id());
        exited = app.try_wait().unwrap();
    }
    let _ = app.kill();
    let _ = app.wait();
    assert!(shown, "no visible window, exit status {exited:?}");

    for name in ["GPUI_HEADLESS", "ZED_HEADLESS"] {
        let mut vars = vars.clone();
        vars.push((name, "1"));
        assert_refused(&vars, name);
    }
}

#[test]
#[ignore = "requires a running desktop"]
fn slow_profile_after_handshake_is_outside_the_deadline() {
    use std::os::unix::fs::OpenOptionsExt;
    let profile = tempfile::tempdir().unwrap();
    let fifo = profile.path().join("client_hosts.json");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut app = Command::new("timeout")
        .arg("30")
        .arg(env!("CARGO_BIN_EXE_deskpane-gpui"))
        .args(["--auto-exit-secs", "1"])
        .env("DESKPANE_PROFILE_DIR", profile.path())
        .env("DESKPANE_LOOPBACK_ONLY", "1")
        .spawn()
        .unwrap();
    let writer = loop {
        if let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
        {
            break file;
        }
        assert!(app.try_wait().unwrap().is_none(), "profile was never read");
        std::thread::sleep(Duration::from_millis(50));
    };
    std::fs::remove_file(fifo).unwrap();
    std::thread::sleep(Duration::from_secs(13));
    drop(writer);
    assert!(app.wait().unwrap().success());
}
