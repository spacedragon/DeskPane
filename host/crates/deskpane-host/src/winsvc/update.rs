//! The console agent belongs to a kill-on-close job. Only the supervisor
//! can start an installer that survives stopping that job. Both processes
//! are already SYSTEM. No path or argument crosses the event boundary.
use super::*;
use std::{
    fs,
    path::Path,
    process::{Child, Command},
};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;

fn request(id: u32) -> Vec<u16> {
    wide(format!(r"Global\DeskPaneHost.Update.{id}"))
}

fn refusal(id: u32) -> Vec<u16> {
    wide(format!(r"Global\DeskPaneHost.UpdateFailed.{id}"))
}

fn image(id: u32) -> Result<PathBuf> {
    Ok(root()?
        .join("state")
        .join(format!("remote-update-{id}.exe")))
}

pub(super) struct Handoff {
    requested: Handle,
    failed: Handle,
    helper: Option<Child>,
}

impl Handoff {
    pub(super) fn new(id: u32, event: impl Fn(Vec<u16>) -> Result<Handle>) -> Result<Self> {
        Ok(Self {
            requested: event(request(id))?,
            failed: event(refusal(id))?,
            helper: None,
        })
    }

    pub(super) fn poll(&mut self, id: u32, ready: bool) {
        if let Some(child) = self.helper.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                return;
            }
            // If the same agent is still running, setup failed before stop.
            self.helper = None;
            unsafe { SetEvent(self.failed.0) };
        }
        if unsafe { WaitForSingleObject(self.requested.0, 0) } != WAIT_OBJECT_0 {
            return;
        }
        unsafe { ResetEvent(self.requested.0) };
        if ready && id == unsafe { WTSGetActiveConsoleSessionId() } {
            let launched =
                image(id).and_then(|path| Command::new(path).arg(Role::ServiceUpdate.argument()).spawn());
            if let Ok(child) = launched {
                self.helper = Some(child);
                return;
            }
        }
        unsafe { SetEvent(self.failed.0) };
    }
}

/// The agent only stages inside the SYSTEM/admin-only state directory.
pub fn handoff_update(verified: &Path, cleanup: impl FnOnce()) -> Result<()> {
    let id = session()?;
    if !is_system()?
        || Role::of_process() != Role::Agent
        || id != unsafe { WTSGetActiveConsoleSessionId() }
        || std::env::current_exe()? != installed()?
        || !verified.starts_with(root()?.join("state"))
    {
        return Err(denied());
    }
    let requested =
        Handle::new(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, request(id).as_ptr()) })?;
    let failed = Handle::new(unsafe {
        OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZE, 0, refusal(id).as_ptr())
    })?;
    let target = image(id)?;
    installer::retire(&target)?;
    let previous = target.with_extension("previous");
    fs::write(&previous, installer::image_digest(&installed()?)?)?;
    fs::rename(verified, &target)?;
    cleanup();
    unsafe {
        checked(ResetEvent(failed.0))?;
        checked(SetEvent(requested.0))?;
        // Successful setup stops this agent. Otherwise report a failure on
        // the original session, including a competing local setup.
        WaitForSingleObject(failed.0, 120_000);
    }
    let _ = fs::remove_file(previous);
    let _ = fs::remove_file(target);
    Err(io::Error::other(tr::service_busy()))
}

/// A Session 0 update may only close programs in the originating console.
/// Spanning a console change is a refusal, never permission to close another.
pub(super) fn console() -> Result<u32> {
    let id = session()?;
    if Role::of_process() != Role::ServiceUpdate {
        return Ok(id);
    }
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    if console == 0 || console == u32::MAX || std::env::current_exe()? != image(console)? {
        return Err(denied());
    }
    Ok(console)
}

pub(super) fn verify_predecessor() -> Result<()> {
    let helper = image(console()?)?;
    let previous = helper.with_extension("previous");
    if fs::read(&previous)? != installer::image_digest(&installed()?)? {
        return Err(denied());
    }
    fs::remove_file(previous)
}
