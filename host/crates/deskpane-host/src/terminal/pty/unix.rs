#[cfg(not(target_os = "macos"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize as PortablePtySize};

use super::{pump_input, pump_output, watch_exit, PtySize, SpawnedPty, TerminalPty};

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
fn kill_session(session_id: i32) {
    // An interactive shell puts each background job in its own process group,
    // but all of those groups remain in the shell's session. kill(-pid) alone
    // therefore leaves `sleep 300 &` alive after the shell exits. Walk /proc
    // and signal every process whose session ID is the PTY child's PID. Never
    // signal the Host's own session or an unrelated process group.
    for _ in 0..2 {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            // The old process-group fallback is better than no cleanup on a
            // kernel where /proc is unavailable.
            unsafe {
                let _ = libc::kill(-session_id, libc::SIGKILL);
            }
            return;
        };
        let mut signalled = 0usize;
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<libc::pid_t>().ok())
            else {
                continue;
            };
            // SAFETY: getsid only queries a process and returns an error for
            // absent or inaccessible processes.
            if unsafe { libc::getsid(pid) } != session_id {
                continue;
            }
            // Pin the PID and recheck membership before signalling, so PID reuse
            // between enumeration and delivery cannot target an unrelated job.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if fd >= 0 {
                unsafe {
                    if libc::getsid(pid) == session_id
                        && libc::syscall(
                            libc::SYS_pidfd_send_signal,
                            fd,
                            libc::SIGKILL,
                            std::ptr::null::<libc::siginfo_t>(),
                            0,
                        ) == 0
                    {
                        signalled += 1;
                    }
                    libc::close(fd as libc::c_int);
                }
            } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS)
                && unsafe { libc::getsid(pid) == session_id && libc::kill(pid, libc::SIGKILL) == 0 }
            {
                // Linux before 5.3 has no pidfd_open.
                signalled += 1;
            }
        }
        if signalled == 0 {
            return;
        }
    }
}

struct UnixPty {
    master: Mutex<Box<dyn MasterPty + Send>>,
    #[cfg(target_os = "macos")]
    session: Arc<macos::Session>,
    #[cfg(not(target_os = "macos"))]
    pid: i32,
    #[cfg(not(target_os = "macos"))]
    killed: AtomicBool,
}

impl TerminalPty for UnixPty {
    fn resize(&self, size: PtySize) -> Result<(), String> {
        self.master
            .lock()
            .map_err(|_| "pty master poisoned")?
            .resize(portable(size))
            .map_err(|e| e.to_string())
    }

    fn kill(&self) {
        #[cfg(target_os = "macos")]
        self.session.kill();
        #[cfg(target_os = "linux")]
        {
            if self.killed.swap(true, Ordering::SeqCst) || self.pid <= 0 {
                return;
            }
            kill_session(self.pid);
        }
        #[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
        {
            if self.killed.swap(true, Ordering::SeqCst) || self.pid <= 0 {
                return;
            }
            unsafe {
                // portable-pty starts the child in its own session/process group.
                let _ = libc::kill(-self.pid, libc::SIGKILL);
                let _ = libc::kill(self.pid, libc::SIGKILL);
            }
        }
    }
}

impl Drop for UnixPty {
    fn drop(&mut self) {
        self.kill();
    }
}

fn portable(size: PtySize) -> PortablePtySize {
    PortablePtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn ensure_unprivileged_uid(uid: u32) -> Result<(), String> {
    if uid == 0 {
        return Err(
            "refusing to run an independent terminal as root; start DeskPane as the ordinary desktop user instead"
                .into(),
        );
    }
    Ok(())
}

pub(super) fn spawn(size: PtySize) -> Result<SpawnedPty, String> {
    // Never silently drop privileges: a root Host must not expose root shells.
    ensure_unprivileged_uid(unsafe { libc::geteuid() })?;

    let pair = native_pty_system()
        .openpty(portable(size))
        .map_err(|e| format!("openpty failed: {e}"))?;

    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.trim().is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/bin/zsh".to_string()
            } else {
                "/bin/sh".to_string()
            }
        });
    let mut command = CommandBuilder::new(shell);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");

    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|e| format!("failed to spawn user shell: {e}"))?;
    #[cfg(target_os = "macos")]
    let session = Arc::new(macos::Session::new(child)?);
    #[cfg(not(target_os = "macos"))]
    let pid = child.process_id().unwrap_or(0) as i32;
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("failed to clone pty reader: {e}"));
    let writer = pair
        .master
        .take_writer()
        .map_err(|e| format!("failed to take pty writer: {e}"));
    // Owns the child from here on, so every early return below kills it.
    let handle = Arc::new(UnixPty {
        master: Mutex::new(pair.master),
        #[cfg(target_os = "macos")]
        session: session.clone(),
        #[cfg(not(target_os = "macos"))]
        pid,
        #[cfg(not(target_os = "macos"))]
        killed: AtomicBool::new(false),
    });

    let output_rx = pump_output(reader?)?;
    let input_tx = pump_input(writer?)?;
    #[cfg(target_os = "macos")]
    let exit_rx = watch_exit(move || session.wait())?;
    #[cfg(not(target_os = "macos"))]
    let exit_rx = watch_exit(move || {
        let mut child = child;
        child.wait().ok().map(|status| status.exit_code() as i32)
    })?;
    Ok(SpawnedPty {
        handle,
        input_tx,
        output_rx,
        exit_rx,
    })
}

#[cfg(test)]
mod tests {
    use super::ensure_unprivileged_uid;

    #[test]
    fn root_shells_are_refused_without_privilege_downgrade() {
        assert!(ensure_unprivileged_uid(0).is_err());
        assert!(ensure_unprivileged_uid(1000).is_ok());
    }
}
