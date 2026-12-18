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

#[test]
fn zed_headless_with_a_display_configured() {
    let runtime = tempfile::tempdir().unwrap();
    let dir = runtime.path().to_str().unwrap();
    for value in ["", "1"] {
        assert_refused(
            &[
                ("ZED_HEADLESS", value),
                ("XDG_RUNTIME_DIR", dir),
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("DISPLAY", ":0"),
            ],
            "ZED_HEADLESS",
        );
    }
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
