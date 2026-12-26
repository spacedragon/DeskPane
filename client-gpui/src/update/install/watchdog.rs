//! A foreground Host owns both the listening port and the application instance.
//! Keep the previous executable running without a GUI until its successor can
//! answer a Host request using the same identity.
use super::{READY, STAGING, exchange, quiet};
use crate::{model::local_host::HostOwner, platform::local_host::LocalHostControl};
use std::{
    fs::{self, File},
    io,
    path::Path,
    process::Child,
    sync::{Arc, OnceLock, Weak},
    thread,
    time::{Duration, Instant},
};

pub const WATCH: &str = "--watch-host-update";
pub(super) const UPDATED_HOST: &str = "--updated-host";
const POLL: Duration = Duration::from_millis(100);
static CONTROL: OnceLock<Weak<LocalHostControl>> = OnceLock::new();

pub fn attach(control: &Arc<LocalHostControl>) {
    let _ = CONTROL.set(Arc::downgrade(control));
}

// ForegroundHost is published only after binding TLS and starting QUIC.
// A tray talking to a service or a panel still retrying a bind cannot pass.
fn identity() -> Option<String> {
    let status = CONTROL.get()?.upgrade()?.status();
    let snapshot = status.snapshot?;
    if status.owner != HostOwner::Application(true)
        || !snapshot.enabled
        || snapshot.fingerprint.is_empty()
    {
        return None;
    }
    let endpoint = snapshot.iroh.map(|i| i.endpoint_id).unwrap_or_default();
    Some(format!("{}\n{endpoint}", snapshot.fingerprint))
}

pub(super) fn prepare(directory: &Path) -> io::Result<File> {
    let expected = identity().ok_or(io::ErrorKind::NotConnected)?;
    fs::write(directory.join("identity"), expected)?;
    let lease = File::create_new(directory.join("owner"))?;
    lease.lock()?;
    Ok(lease)
}

pub(super) fn handoff(previous: &Path, directory: &Path, lease: File) -> io::Result<()> {
    let mut watcher = quiet(previous).arg(WATCH).spawn()?;
    if let Err(error) = wait(
        &mut watcher,
        &directory.join("watching"),
        Duration::from_secs(10),
    ) {
        stop(&mut watcher);
        return Err(error);
    }
    // The OS releases the lock on process exit, even on an abnormal shutdown.
    // The new instance can then acquire the tray and both listening sockets.
    std::mem::forget(lease);
    Ok(())
}

fn wait(child: &mut Child, marker: &Path, timeout: Duration) -> io::Result<()> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!("ended with {status}")));
        }
        if marker.is_file() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(POLL);
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// No path arguments. Run only from our own rollback copy beside a released
/// application while the original process still holds the handoff lock.
pub fn run() -> io::Result<()> {
    let previous = std::env::current_exe()?;
    let directory = previous.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if deskpane_host::released().is_none()
        || !cfg!(any(windows, target_os = "linux"))
        || !directory
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(STAGING))
        || previous.file_name()
            != Some(std::ffi::OsStr::new(if cfg!(windows) {
                "deskpane.exe"
            } else {
                "deskpane"
            }))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(windows)]
    if deskpane_host::local::windows::is_system()? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let target = directory
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .join(previous.file_name().unwrap());
    let lease = File::options()
        .read(true)
        .write(true)
        .open(directory.join("owner"))?;
    if !matches!(lease.try_lock(), Err(fs::TryLockError::WouldBlock)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    File::create_new(directory.join("watching"))?;
    lease.lock()?;
    drop(lease);
    let _running = supervise(&target, &previous, directory, READY)?;
    if !directory.join("committed").is_file() {
        // The original is running in place again. Only the failed image
        // remains in staging. A failed exchange or relaunch keeps both files.
        let _ = fs::remove_dir_all(directory);
    }
    Ok(())
}

fn supervise(
    target: &Path,
    previous: &Path,
    directory: &Path,
    timeout: Duration,
) -> io::Result<Child> {
    if let Ok(mut replacement) = quiet(target).arg(UPDATED_HOST).arg(directory).spawn() {
        if wait(&mut replacement, &directory.join("host-ready"), timeout).is_ok()
            && fs::write(directory.join("committed"), b"").is_ok()
        {
            return Ok(replacement);
        }
        // Only ever stop our own child. A PID read from disk could be stale.
        stop(&mut replacement);
    }
    exchange(target, previous)?;
    quiet(target).spawn()
}

/// Called after the first frame. Only the watchdog decides when the rollback
/// image can be removed, including when a status request stalls at the deadline.
pub(super) fn confirm(directory: &Path) -> bool {
    confirm_with(directory, identity)
}

fn confirm_with(directory: &Path, mut probe: impl FnMut() -> Option<String>) -> bool {
    let Ok(expected) = fs::read_to_string(directory.join("identity")) else {
        return false;
    };
    let start = Instant::now();
    while start.elapsed() < READY {
        if probe().as_ref() == Some(&expected) {
            if fs::write(directory.join("host-ready"), b"").is_err() {
                return false;
            }
            while start.elapsed() < READY + Duration::from_secs(5) {
                if directory.join("committed").is_file() {
                    return true;
                }
                thread::sleep(POLL);
            }
            return false;
        }
        thread::sleep(POLL);
    }
    false
}

// Exercise the real exchange, timeout, termination and relaunch in a scratch
// installation. Only the two application processes are stand-ins.
#[cfg(all(test, unix))]
pub(crate) fn exercise_replacement(healthy: bool) {
    use std::os::unix::fs::PermissionsExt as _;
    let install = tempfile::tempdir().unwrap();
    let staging = tempfile::Builder::new()
        .prefix(STAGING)
        .tempdir_in(install.path())
        .unwrap();
    let directory = staging.path();
    let target = install.path().join("deskpane");
    let previous = directory.join("deskpane");
    let program = |path: &Path, body: &str| {
        fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    program(&target, r##"[ "$#" = 0 ] && echo restored > "$0.running""##);
    let start = if healthy {
        r#"while [ ! -e "$2/committed" ]; do /bin/sleep 0.05; done
echo updated > "$0.running""#
    } else {
        "exec /bin/sleep 10"
    };
    program(
        &previous,
        &format!(
            r#"[ "$1" = "--updated-host" ]
: > "$2/ready"
{start}"#
        ),
    );
    let original = fs::read(&target).unwrap();
    exchange(&target, &previous).unwrap();
    let mut child = thread::scope(|scope| {
        if healthy {
            fs::write(directory.join("identity"), "original").unwrap();
            scope.spawn(|| {
                // The first frame precedes a successful retry after a busy
                // port. Neither an absent Host nor another identity suffices.
                let mut attempts = 0;
                assert!(confirm_with(directory, || {
                    assert!(!directory.join("committed").exists());
                    assert!(previous.is_file());
                    if !directory.join("ready").exists() {
                        return None;
                    }
                    attempts += 1;
                    match attempts {
                        1 => None,
                        2 => Some("other".into()),
                        _ => Some("original".into()),
                    }
                }));
                assert_eq!(attempts, 3);
            });
        }
        supervise(&target, &previous, directory, Duration::from_secs(2)).unwrap()
    });
    assert!(child.wait().unwrap().success());
    assert!(directory.join("ready").is_file());
    assert_eq!(directory.join("committed").exists(), healthy);
    assert_eq!(fs::read(&target).unwrap() == original, !healthy);
    assert_eq!(
        fs::read_to_string(target.with_extension("running"))
            .unwrap()
            .trim(),
        if healthy { "updated" } else { "restored" }
    );
}

#[cfg(all(test, unix))]
#[test]
fn only_host_readiness_commits_the_replacement() {
    exercise_replacement(true);
    exercise_replacement(false);
}
