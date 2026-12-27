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

static RUNNING: std::sync::OnceLock<ServiceIdentity> = std::sync::OnceLock::new();

pub(super) fn remember(identity: ServiceIdentity) {
    let _ = RUNNING.set(identity);
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Previous {
    digest: [u8; 32],
    identity: ServiceIdentity,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Check {
    expected: ServiceIdentity,
    nonce: String,
}

fn check_path() -> Result<PathBuf> {
    Ok(root()?.join("state").join("remote-update.pending"))
}

fn signal(nonce: &str, phase: &str) -> Vec<u16> {
    wide(format!(r"Global\DeskPaneHost.Update.{nonce}.{phase}"))
}

// The setup mutex serializes swaps. The protected file exists only while
// the installer holds it open. Each swap has fresh SYSTEM-only events.
pub(super) struct Verification {
    _file: fs::File,
    checked: Handle,
    committed: Handle,
}

impl Verification {
    pub(super) fn begin(expected: ServiceIdentity) -> Result<Self> {
        let sa = Descriptor::new("D:P(A;;GA;;;SY)")?;
        Self::begin_at(expected, &check_path()?, &sa.attributes())
    }

    fn begin_at(
        expected: ServiceIdentity,
        path: &Path,
        sa: *const SECURITY_ATTRIBUTES,
    ) -> Result<Self> {
        use std::{io::Write, os::windows::fs::OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
        let nonce = uuid::Uuid::new_v4().to_string();
        let create = |phase| unsafe {
            let event = Handle::new(CreateEventW(sa, 1, 0, signal(&nonce, phase).as_ptr()))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return Err(denied());
            }
            Ok(event)
        };
        let checked = create("checked")?;
        let committed = create("committed")?;
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(path)?;
        file.write_all(&serde_json::to_vec(&Check { expected, nonce })?)?;
        Ok(Self {
            _file: file,
            checked,
            committed,
        })
    }

    pub(super) fn commit(&self) -> Result<()> {
        if unsafe { WaitForSingleObject(self.checked.0, 0) } != WAIT_OBJECT_0 {
            return Err(denied());
        }
        unsafe { checked(SetEvent(self.committed.0)) }
    }
}

pub(super) struct Pending {
    pub expected: ServiceIdentity,
    pub checked: Handle,
    pub committed: Handle,
}

pub(super) fn pending() -> Result<Option<Pending>> {
    pending_at(&check_path()?)
}

fn pending_at(path: &Path) -> Result<Option<Pending>> {
    let bytes = match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let check: Check = serde_json::from_slice(&bytes)?;
    let open = |access, phase| {
        Handle::new(unsafe { OpenEventW(access, 0, signal(&check.nonce, phase).as_ptr()) })
    };
    Ok(Some(Pending {
        checked: open(EVENT_MODIFY_STATE, "checked")?,
        committed: open(SYNCHRONIZE, "committed")?,
        expected: check.expected,
    }))
}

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
        self.poll_console(id, ready, || unsafe { WTSGetActiveConsoleSessionId() });
    }

    fn poll_console(&mut self, id: u32, ready: bool, console: impl FnOnce() -> u32) {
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
        if ready && id == console() {
            let launched = image(id).and_then(|path| {
                Command::new(path)
                    .arg(Role::ServiceUpdate.argument())
                    .spawn()
            });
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
    let stop =
        Handle::new(unsafe { OpenEventW(SYNCHRONIZE, 0, service::stop_event(id).as_ptr()) })?;
    let target = image(id)?;
    installer::retire(&target)?;
    let previous = target.with_extension("previous");
    let identity = RUNNING
        .get()
        .filter(|i| i.console == id)
        .ok_or_else(denied)?
        .clone();
    let record = Previous {
        digest: installer::image_digest(&installed()?)?,
        identity,
    };
    fs::write(&previous, serde_json::to_vec(&record)?)?;
    fs::rename(verified, &target)?;
    cleanup();
    unsafe {
        checked(ResetEvent(failed.0))?;
        checked(SetEvent(requested.0))?;
    }
    wait_for_handoff(&stop, &failed, &target)
}

fn wait_for_handoff(stop: &Handle, failed: &Handle, target: &Path) -> Result<()> {
    // Runtime shutdown joins blocking tasks. Release this one as soon as
    // the supervisor stops the agent, leaving the files to the installer.
    // Stop takes priority if both manual-reset events are signalled.
    let events = [stop.0, failed.0];
    if unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, 120_000) } == WAIT_OBJECT_0 {
        return Ok(());
    }
    let _ = fs::remove_file(target.with_extension("previous"));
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

pub(super) fn verify_predecessor() -> Result<ServiceIdentity> {
    let id = console()?;
    let previous = image(id)?.with_extension("previous");
    let record: Previous = serde_json::from_slice(&fs::read(&previous)?)?;
    if record.identity.console != id || record.digest != installer::image_digest(&installed()?)? {
        return Err(denied());
    }
    fs::remove_file(previous)?;
    Ok(record.identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::IntoRawHandle;

    fn event() -> Handle {
        Handle::new(unsafe { CreateEventW(null(), 1, 0, null()) }).unwrap()
    }

    #[test]
    fn only_the_checked_attempt_can_publish_a_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-update.pending");
        let expected = ServiceIdentity {
            console: 4,
            host: "paired".into(),
            fingerprint: "tls".into(),
            tls_port: 39450,
            endpoint: Some("quic".into()),
            fixed_quic_port: Some(39450),
        };
        let begin = || Verification::begin_at(expected.clone(), &path, null()).unwrap();
        let install = begin();
        let first = pending_at(&path).unwrap().unwrap();
        assert_eq!(first.expected, expected);
        assert!(install.commit().is_err());
        drop(install);
        assert!(pending_at(&path).unwrap().is_none());

        let retry = begin();
        let second = pending_at(&path).unwrap().unwrap();
        unsafe { checked(SetEvent(first.checked.0)).unwrap() };
        assert!(retry.commit().is_err());
        unsafe { checked(SetEvent(second.checked.0)).unwrap() };
        assert_eq!(
            unsafe { WaitForSingleObject(second.committed.0, 0) },
            WAIT_TIMEOUT
        );
        retry.commit().unwrap();
        drop(retry);
        assert!(!path.exists());
        assert_eq!(
            unsafe { WaitForSingleObject(second.committed.0, 0) },
            WAIT_OBJECT_0
        );
        assert_eq!(
            unsafe { WaitForSingleObject(first.committed.0, 0) },
            WAIT_TIMEOUT
        );
    }

    #[test]
    fn refusal_before_stop_reports_failure_and_retires_staging() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("helper.exe");
        let previous = target.with_extension("previous");
        let mut handoff = Handoff::new(7, |_| Ok(event())).unwrap();
        let refused = |handoff: &mut Handoff| {
            assert_eq!(
                unsafe { WaitForSingleObject(handoff.failed.0, 0) },
                WAIT_OBJECT_0
            );
            let error = wait_for_handoff(&event(), &handoff.failed, &target).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert!(!target.exists() && !previous.exists());
            unsafe { checked(ResetEvent(handoff.failed.0)).unwrap() };
        };
        for (ready, active) in [(false, 7), (true, 8)] {
            fs::write(&target, b"helper").unwrap();
            fs::write(&previous, b"digest").unwrap();
            unsafe { checked(SetEvent(handoff.requested.0)).unwrap() };
            handoff.poll_console(7, ready, || active);
            refused(&mut handoff);
        }

        // The helper ran but returned before the service stopped.
        fs::write(&target, b"helper").unwrap();
        fs::write(&previous, b"digest").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--list", "no-test"])
            .spawn()
            .unwrap();
        child.wait().unwrap();
        handoff.helper = Some(child);
        handoff.poll_console(7, true, || 7);
        refused(&mut handoff);
    }

    // Run the blocking task in a disposable copy of the test process. No
    // service, installed files, global event names or real job are involved.
    #[test]
    fn handoff_exits_in_the_agent_grace_period() {
        const PREFIX: &str = "DESKPANE_TEST_HANDOFF";
        if let Ok(name) = std::env::var(PREFIX) {
            let open = move |access, suffix: &str| {
                Handle::new(unsafe {
                    OpenEventW(access, 0, wide(format!("{name}.{suffix}")).as_ptr())
                })
                .unwrap()
            };
            let agent_stop = open(SYNCHRONIZE, "stop");
            let (done, ended) = std::sync::mpsc::channel();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut visit = crate::update::Visit::default();
                let handoff = crate::update::Handoff::reserve(crate::update::Prepared {
                    version: "999.0.0".into(),
                    install: Box::new(move || {
                        let stop = open(SYNCHRONIZE, "stop");
                        let ready = open(EVENT_MODIFY_STATE, "ready");
                        let failed = event();
                        unsafe { checked(SetEvent(ready.0)).unwrap() };
                        wait_for_handoff(&stop, &failed, Path::new("helper.exe")).unwrap();
                        done.send(()).unwrap();
                        Ok(())
                    }),
                })
                .await
                .unwrap();
                visit.commit(handoff);
                assert_eq!(
                    unsafe { WaitForSingleObject(agent_stop.0, 20_000) },
                    WAIT_OBJECT_0
                );
            });
            drop(runtime);
            ended.try_recv().unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("helper.exe"), b"helper").unwrap();
        fs::write(dir.path().join("helper.previous"), b"digest").unwrap();
        let name = format!(r"Local\DeskPaneTest.{}", std::process::id());
        let create = |suffix: &str| {
            Handle::new(unsafe {
                CreateEventW(null(), 1, 0, wide(format!("{name}.{suffix}")).as_ptr())
            })
            .unwrap()
        };
        let stop = create("stop");
        let ready = create("ready");
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "winsvc::update::tests::handoff_exits_in_the_agent_grace_period",
            ])
            .env(PREFIX, name)
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let process = Handle::new(child.into_raw_handle()).unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(ready.0, 15_000) },
            WAIT_OBJECT_0
        );
        let mut forced = false;
        service::stop_agent(&stop, &process, || {
            forced = true;
            unsafe { TerminateProcess(process.0, 1) };
        });
        assert!(!forced);
        let mut code = 1;
        unsafe { checked(GetExitCodeProcess(process.0, &mut code)).unwrap() };
        assert_eq!(code, 0);
        assert_eq!(fs::read(dir.path().join("helper.exe")).unwrap(), b"helper");
        assert_eq!(
            fs::read(dir.path().join("helper.previous")).unwrap(),
            b"digest"
        );
    }
}
