//! portable-pty calls setsid before exec. Job control changes process groups,
//! and shell exit loses the controlling tty and reparents jobs. Only the SID
//! still identifies all jobs of this PTY at that point.

use std::io;
use std::mem::{size_of, MaybeUninit};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use libc::{mach_port_t, pid_t};
use portable_pty::Child;

type Shell = Box<dyn Child + Send + Sync>;

pub(super) struct Session {
    sid: pid_t,
    // Only the owner of this child may reap it. No late close/drop can send
    // a signal once the waiter takes the child out of the slot.
    shell: Mutex<Option<Shell>>,
}

impl Session {
    pub(super) fn new(child: Shell) -> Result<Self, String> {
        let sid = child
            .process_id()
            .and_then(|id| pid_t::try_from(id).ok())
            .filter(|&id| id > 1)
            .ok_or("missing PTY session leader")?;
        Ok(Self {
            sid,
            shell: Mutex::new(Some(child)),
        })
    }

    pub(super) fn kill(&self) {
        let shell = self.shell.lock().unwrap();
        if shell.is_some() {
            // The direct child is still unreaped, so its PID is reserved.
            // Leave the potentially blocking cleanup to the wait thread.
            unsafe {
                libc::kill(self.sid, libc::SIGKILL);
            }
        }
    }

    pub(super) fn wait(&self) -> Option<i32> {
        // Do not let the kernel recycle the SID between shell exit and the
        // final job sweep. Never target a session if child ownership was lost.
        let mut info = MaybeUninit::uninit();
        let pinned = loop {
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.sid as _,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if result == 0 {
                break true;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                tracing::warn!(%error, "could not pin PTY session leader");
                break false;
            }
        };
        let mut child = self.shell.lock().unwrap().take()?;
        if pinned {
            end_jobs(self.sid);
        }
        child.wait().ok().map(|status| status.exit_code() as i32)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Includes a failure to start one of the I/O or wait threads.
        if self.shell.get_mut().unwrap().is_some() {
            self.kill();
            self.wait();
        }
    }
}

// Darwin libproc.h and mach/task_info.h. Keep audit_token_t opaque; the
// kernel checks the process generation as well as the PID on delivery.
#[repr(C)]
struct AuditToken([u32; 8]);

extern "C" {
    fn task_name_for_pid(task: mach_port_t, pid: pid_t, name: *mut mach_port_t) -> i32;
    fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) -> i32;
    fn proc_signal_with_audittoken(token: *mut AuditToken, signal: i32) -> i32;
}

#[allow(deprecated)] // libc still exposes the Darwin Mach ABI.
fn audit_token(pid: pid_t) -> Option<AuditToken> {
    const TASK_AUDIT_TOKEN: u32 = 15;
    let mut port = 0;
    let mut token = AuditToken([0; 8]);
    let mut words = token.0.len() as u32;
    // A name right suffices; no task control or memory access is requested.
    unsafe {
        let task = libc::mach_task_self();
        if task_name_for_pid(task, pid, &mut port) != 0 {
            return None;
        }
        let result = libc::task_info(
            port,
            TASK_AUDIT_TOKEN,
            token.0.as_mut_ptr().cast(),
            &mut words,
        );
        mach_port_deallocate(task, port);
        (result == 0 && words as usize == token.0.len()).then_some(token)
    }
}

fn end_jobs(sid: pid_t) {
    // macOS has no libproc SID selector. Ask only for PIDs of the real
    // user, never commands, paths, or a system-wide process listing.
    const PROC_RUID_ONLY: u32 = 5;
    let uid = unsafe { libc::getuid() };
    let mut pids = vec![0 as pid_t; 1024];
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut empty = false;
    loop {
        let capacity = pids.len() * size_of::<pid_t>();
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_RUID_ONLY,
                uid,
                pids.as_mut_ptr().cast(),
                capacity as i32,
            )
        };
        if bytes <= 0 {
            tracing::warn!("could not list PTY job candidates");
            return;
        }
        if bytes as usize >= capacity {
            pids.resize(pids.len() * 2, 0);
            continue;
        }
        let mut found = false;
        for &pid in &pids[..bytes as usize / size_of::<pid_t>()] {
            if pid <= 1 || pid == sid || unsafe { libc::getsid(pid) } != sid {
                continue;
            }
            found = true;
            // Recheck membership *after* acquiring a generation-bound token.
            // A PID reused before lookup no longer matches the pinned SID;
            // reuse afterwards is rejected by proc_signal_with_audittoken.
            if let Some(mut token) = audit_token(pid) {
                if unsafe { libc::getsid(pid) } == sid {
                    unsafe {
                        proc_signal_with_audittoken(&mut token, libc::SIGKILL);
                    }
                }
            }
        }
        // A job can fork while its parent is being signalled. Re-enumerate
        // until quiet, but don't strand a waiter on an inaccessible process.
        if empty && !found {
            return;
        }
        if Instant::now() >= deadline {
            tracing::warn!("PTY session cleanup did not converge");
            return;
        }
        empty = !found;
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn stale_generation_cannot_signal_a_reused_pid() {
    // Exercise the Darwin ABI without forcing PID wraparound. SIGCONT is
    // harmless to this running test process. Only the pidversion changes.
    let mut token = audit_token(std::process::id() as pid_t).unwrap();
    assert_eq!(
        unsafe { proc_signal_with_audittoken(&mut token, libc::SIGCONT) },
        0
    );
    token.0[7] ^= 1;
    assert_eq!(
        unsafe { proc_signal_with_audittoken(&mut token, libc::SIGCONT) },
        libc::ESRCH
    );
}
