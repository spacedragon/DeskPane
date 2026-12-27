use deskpane_i18n as tr;
use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::ffi::OsStrExt,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
        process::CommandExt,
    },
    path::Path,
    process::Command,
    thread,
    time::Instant,
};
use windows_sys::Win32::{
    Storage::FileSystem::*,
    System::{
        LibraryLoader::GetModuleHandleW,
        ProcessStatus::{K32EnumProcesses, K32GetMappedFileNameW},
        Services::*,
        SystemInformation::GetSystemDirectoryW,
    },
};

struct Service(SC_HANDLE);
impl Service {
    fn new(h: SC_HANDLE) -> Result<Self> {
        if h.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(h))
        }
    }
    fn manager(rights: u32) -> Result<Self> {
        unsafe { Self::new(OpenSCManagerW(null(), null(), rights)) }
    }
    fn open(&self, rights: u32) -> Result<Option<Self>> {
        unsafe {
            match Self::new(OpenServiceW(self.0, wide(SERVICE_NAME).as_ptr(), rights)) {
                Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as _) => Ok(None),
                other => other.map(Some),
            }
        }
    }
    /// Stopped with an error: the service failed rather than being stopped.
    fn exited_with_error(&self) -> Result<bool> {
        unsafe {
            let mut s = zeroed::<SERVICE_STATUS>();
            checked(QueryServiceStatus(self.0, &mut s))?;
            Ok(s.dwCurrentState == SERVICE_STOPPED && s.dwWin32ExitCode != NO_ERROR)
        }
    }
    fn status(&self) -> Result<u32> {
        unsafe {
            let mut s = zeroed();
            checked(QueryServiceStatus(self.0, &mut s))?;
            Ok(s.dwCurrentState)
        }
    }
    fn verify(&self, cmd: &[u16]) -> Result<()> {
        unsafe {
            let mut buf = [0usize; 1024];
            let mut needed = 0;
            let cfg = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
            checked(QueryServiceConfigW(
                self.0,
                cfg,
                size_of_val(&buf) as _,
                &mut needed,
            ))?;
            let c = &*cfg;
            let matches = |s: *const u16, expected: &[u16]| {
                !s.is_null() && expected.iter().enumerate().all(|(i, ch)| *s.add(i) == *ch)
            };
            if !matches(c.lpBinaryPathName, cmd)
                || !matches(c.lpServiceStartName, &wide("LocalSystem"))
                || c.dwServiceType != SERVICE_WIN32_OWN_PROCESS
            {
                return Err(denied());
            }
        }
        for path in [root()?, installed()?, root()?.join("state")] {
            if fs::symlink_metadata(path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(denied());
            }
        }
        Ok(())
    }
    fn switch(&self, running: bool) -> Result<()> {
        self.transition(running, None, &mut Transition::default())
    }

    fn state(&self) -> Result<ServiceState> {
        Ok(match self.status()? {
            SERVICE_RUNNING => ServiceState::Running,
            SERVICE_STOPPED => ServiceState::Stopped,
            SERVICE_START_PENDING => ServiceState::Starting,
            SERVICE_STOP_PENDING => ServiceState::Stopping,
            SERVICE_CONTINUE_PENDING | SERVICE_PAUSE_PENDING => ServiceState::Pending,
            _ => ServiceState::Other,
        })
    }

    /// `seen` records whether the SCM accepted this call's request, and
    /// whether someone else changed the state meanwhile. A stop is only
    /// accepted while the service runs.
    fn transition(&self, running: bool, token: Option<uuid::Uuid>, seen: &mut Transition) -> Result<()> {
        switch_service(
            running,
            || self.state(),
            || {
                let sent = unsafe {
                    if let Some(id) = token {
                        let arg = wide(id.to_string());
                        checked(StartServiceW(self.0, 1, &arg.as_ptr()))
                    } else if running {
                        checked(StartServiceW(self.0, 0, null()))
                    } else {
                        checked(ControlService(self.0, SERVICE_CONTROL_STOP, &mut zeroed()))
                    }
                };
                match sent {
                    Ok(()) => Ok(true),
                    // Someone else started or stopped it since the status.
                    Err(e)
                        if matches!(
                            e.raw_os_error().map(|c| c as u32),
                            Some(
                                ERROR_SERVICE_ALREADY_RUNNING
                                    | ERROR_SERVICE_CANNOT_ACCEPT_CTRL
                                    | ERROR_SERVICE_NOT_ACTIVE
                            )
                        ) =>
                    {
                        Ok(false)
                    }
                    Err(e) => Err(e),
                }
            },
            || thread::sleep(Duration::from_millis(150)),
            io::ErrorKind::TimedOut.into(),
            io::Error::other(
                tr::service_changed(),
            ),
            seen,
        )
    }

    /// `started` is set once the SCM accepted the start request, or there
    /// is any sign that the service ran meanwhile, whoever started it.
    fn start_and_verify(&self, restoring: bool, started: &mut bool) -> Result<()> {
        let id = uuid::Uuid::new_v4();
        let event = start_event(id)?;
        let mut seen = Transition::default();
        let result = self.transition(true, Some(id), &mut seen);
        // The transition only ends without error once the service runs.
        *started = result.is_ok() || seen.accepted || seen.external;
        result?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(15) {
            // Older versions ignore SCM start arguments. Only recovery may
            // fall back to an authenticated reply in the console session.
            let confirmed = match unsafe { WaitForSingleObject(event.0, 250) } {
                WAIT_OBJECT_0 => true,
                WAIT_TIMEOUT => {
                    restoring
                        && session()? == unsafe { WTSGetActiveConsoleSessionId() }
                        && call(Request::Status {}).is_ok()
                }
                _ => return Err(io::Error::last_os_error()),
            };
            if self.status()? != SERVICE_RUNNING {
                return Err(io::Error::other(
                    tr::agent_stopped(),
                ));
            }
            if confirmed {
                return Ok(());
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            if restoring {
                tr::agent_not_verified()
            } else {
                tr::agent_not_ready()
            },
        ))
    }

    fn delete(&self) -> Result<()> {
        self.switch(false)?;
        unsafe { checked(DeleteService(self.0)) }
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}

fn start_event(id: uuid::Uuid) -> Result<Handle> {
    let sa = Descriptor::new("D:P(A;;GA;;;SY)(A;;GA;;;BA)")?;
    let name = service::confirmation_event(id);
    unsafe {
        let event = Handle::new(CreateEventW(&sa.attributes(), 1, 0, name.as_ptr()))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Err(denied());
        }
        Ok(event)
    }
}

pub(super) fn image_digest(path: &Path) -> Result<[u8; 32]> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || reparse_point(&meta) {
        return Err(denied());
    }
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest)?;
    Ok(digest.finalize().into())
}

fn source_image() -> Result<fs::File> {
    // Lock the file for the entire copy and match its resolved NT path
    // against the running image, including when a parent is a junction.
    let source = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(std::env::current_exe()?)?;
    let mut image = vec![0u16; 32768];
    let mut path = vec![0u16; 32768];
    unsafe {
        let mapped = K32GetMappedFileNameW(
            GetCurrentProcess(),
            GetModuleHandleW(null()),
            image.as_mut_ptr(),
            image.len() as _,
        ) as usize;
        let actual = GetFinalPathNameByHandleW(
            source.as_raw_handle(),
            path.as_mut_ptr(),
            path.len() as _,
            VOLUME_NAME_NT,
        ) as usize;
        if mapped == 0
            || mapped >= image.len()
            || mapped != actual
            || image[..mapped] != path[..actual]
        {
            return Err(denied());
        }
    }
    Ok(source)
}

fn copy_image(source: &mut fs::File, path: &Path) -> Result<()> {
    source.seek(SeekFrom::Start(0))?;
    // Never open an existing file. A new one inherits the protected ACL.
    let mut dest = fs::File::create_new(path)?;
    io::copy(source, &mut dest)?;
    dest.flush()?;
    dest.sync_all()
}

fn same_image(source: &mut fs::File, path: &Path) -> Result<bool> {
    let mut installed = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if installed.metadata()?.len() != source.metadata()?.len() {
        return Ok(false);
    }
    source.seek(SeekFrom::Start(0))?;
    let (mut a, mut b) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let n = source.read(&mut a)?;
        if n == 0 {
            return Ok(true);
        }
        installed.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

/// A mapped tray or application can outlive the SCM entry, so a program
/// that cannot be deleted moves out of the installation. The unique name
/// keeps a later installation safe from the deletion at the next restart.
pub(super) fn retire(exe: &Path) -> Result<()> {
    if !exe.try_exists()? || fs::remove_file(exe).is_ok() {
        return Ok(());
    }
    let retired = exe
        .parent()
        .ok_or_else(denied)?
        .with_file_name(format!("DeskPane-{}.exe", uuid::Uuid::new_v4()));
    fs::rename(exe, &retired)?;
    unsafe {
        checked(MoveFileExW(
            wide(retired).as_ptr(),
            null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        ))
    }
}

fn reparse_point(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Beside the installation, where Program Files protects it as well.
fn leftover(dir: &Path) -> PathBuf {
    let id = uuid::Uuid::new_v4().simple().to_string();
    dir.with_file_name(format!("DeskPane Host.leftover-{}", &id[..8]))
}

/// Without a service nothing in an existing directory belongs to one. It is
/// left by an uninstallation that could not finish, or by hand. It is never
/// adopted and never deleted, but moved aside whole.
fn set_aside(dir: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        // Removes the link only, never what it points to.
        Ok(meta) if reparse_point(&meta) => fs::remove_dir(dir).map(|()| None),
        Ok(_) => {
            let aside = leftover(dir);
            fs::rename(dir, &aside).map_err(|e| {
                io::Error::other(tr::move_failed(dir.display(), e))
            })?;
            Ok(Some(aside))
        }
    }
}

/// What `files` changed, so that `unfiles` undoes exactly that.
#[derive(Default)]
struct Placement {
    /// A leftover directory moved aside, to move back on rollback.
    moved: Option<PathBuf>,
    /// This attempt created the installation directory.
    created: bool,
}

fn files(placed: &mut Placement) -> Result<()> {
    // Check the source before anything on disk changes.
    let mut source = source_image()?;
    let dir = root()?;
    placed.moved = set_aside(&dir)?;
    // Require atomic creation. Don't inherit a pre-existing ACL, reparse
    // point, hard link, user-writable config, or the source executable's ACL.
    let result = (|| {
        let bin = Descriptor::new("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)")?;
        let state = Descriptor::new("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")?;
        unsafe {
            checked(CreateDirectoryW(wide(&dir).as_ptr(), &bin.attributes()))?;
            placed.created = true;
            checked(CreateDirectoryW(
                wide(dir.join("state")).as_ptr(),
                &state.attributes(),
            ))?;
        }
        copy_image(&mut source, &installed()?)
    })();
    if let Err(e) = result {
        return Err(match unfiles(&dir, placed) {
            Ok(()) => e,
            Err(undo) => io::Error::other(format!("{e}\n{undo}")),
        });
    }
    Ok(())
}

/// Undoes `files`. A directory this attempt did not create is never
/// touched, and a leftover directory that cannot move back stays where it
/// was moved, and the error names it.
fn unfiles(dir: &Path, placed: &mut Placement) -> Result<()> {
    if placed.created {
        remove_files(dir)?;
        placed.created = false;
    }
    let Some(aside) = placed.moved.take() else {
        return Ok(());
    };
    let blocked = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(e),
        Ok(_) => Some(io::ErrorKind::AlreadyExists.into()),
    };
    match blocked.map_or_else(|| fs::rename(&aside, dir), Err) {
        Ok(()) => Ok(()),
        Err(e) => {
            let message = tr::restore_failed(dir.display(), e, aside.display());
            placed.moved = Some(aside);
            Err(io::Error::other(message))
        }
    }
}

/// Removes what DeskPane put into the installation: its programs, including
/// ones kept aside by an update, and the files of the service in `state`
/// with the pairings. Everything else is kept. The directory then moves
/// aside, and its new path is returned, so that a later installation starts
/// clean.
fn remove_files(dir: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(meta) if reparse_point(&meta) => return fs::remove_dir(dir).map(|()| None),
        Ok(_) => {}
    }
    let mut kept = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if !installed_file(&entry.file_name().to_string_lossy(), meta.is_dir()) {
            kept = true;
        } else if reparse_point(&meta) {
            // Removes the link only, never what it points to.
            if meta.is_dir() {
                fs::remove_dir(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        } else if meta.is_dir() {
            kept |= !remove_state(&path)?;
        } else {
            retire(&path)?;
        }
    }
    if !kept {
        return fs::remove_dir(dir).map(|()| None);
    }
    let aside = leftover(dir);
    fs::rename(dir, &aside)?;
    Ok(Some(aside))
}

/// Removes the files of the service from `state`, and the directory if
/// nothing else is in it. Returns whether it is gone.
fn remove_state(dir: &Path) -> Result<bool> {
    let mut others = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_file()
            && !reparse_point(&meta)
            && state_file(&entry.file_name().to_string_lossy())
        {
            fs::remove_file(entry.path())?;
        } else {
            others = true;
        }
    }
    if !others {
        fs::remove_dir(dir)?;
    }
    Ok(!others)
}

/// Processes that run a program of the installation, in any session. The
/// identity is read with the least access, the right to end is asked for
/// separately, so that a process is never overlooked for lack of it.
fn running_programs() -> Result<Vec<(Running, Option<Handle>)>> {
    let targets: Vec<Vec<u16>> = [installed()?, legacy_application()?]
        .iter()
        .map(|p| p.as_os_str().encode_wide().collect())
        .collect();
    let same = |a: &[u16], b: &[u16]| {
        let lower = |c: u16| {
            if (b'A' as u16..=b'Z' as u16).contains(&c) {
                c + 32
            } else {
                c
            }
        };
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| lower(*x) == lower(*y))
    };
    let ids = all_ids(|buf| {
        let mut bytes = 0;
        let ok = unsafe { K32EnumProcesses(buf.as_mut_ptr(), size_of_val(buf) as _, &mut bytes) };
        (ok != 0).then_some(bytes as usize / size_of::<u32>())
    })
    .ok_or_else(io::Error::last_os_error)?;
    let mut found = Vec::new();
    for id in ids {
        if id == 0 || id == std::process::id() {
            continue;
        }
        unsafe {
            let Ok(query) = Handle::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id))
            else {
                continue;
            };
            let mut name = vec![0u16; 32768];
            let mut len = name.len() as u32;
            if QueryFullProcessImageNameW(query.0, 0, name.as_mut_ptr(), &mut len) == 0
                || !targets.iter().any(|t| same(&name[..len as usize], t))
            {
                continue;
            }
            let mut sid = 0;
            let session = (ProcessIdToSessionId(id, &mut sid) != 0).then_some(sid);
            let end = Handle::new(OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, id)).ok();
            let running = Running {
                id,
                session,
                can_end: end.is_some(),
                // Unknown counts as a user's process, which is checked.
                service: runs_as_system(query.0).unwrap_or(false),
            };
            found.push((running, end));
        }
    }
    Ok(found)
}

fn refusal(refusal: CloseRefusal) -> io::Error {
    io::Error::other(match refusal {
        CloseRefusal::OtherSession(id) => tr::other_user(id),
        CloseRefusal::CannotEnd(id) => {
            tr::quit_failed(id)
        }
        CloseRefusal::ServiceRunning(id) => {
            tr::process_running(id)
        }
    })
}

fn running() -> Result<Vec<Running>> {
    Ok(running_programs()?.into_iter().map(|(r, _)| r).collect())
}

/// Ends the trays and applications that run from the installation. They
/// offer no request to quit from outside, and the service is stopped first,
/// so no visitor is connected through them anymore. Programs in another
/// user's session are not ended: the update stops instead.
fn close_programs() -> Result<()> {
    // The agent may take a moment to follow the stopped service.
    let start = Instant::now();
    let found = loop {
        let found = running_programs()?;
        let running: Vec<Running> = found.iter().map(|(r, _)| *r).collect();
        match to_close(&running, update::console()?) {
            Err(CloseRefusal::ServiceRunning(_)) if start.elapsed() < Duration::from_secs(5) => {
                thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(refusal(e)),
            Ok(_) => break found,
        }
    };
    for (running, end) in &found {
        let end = end
            .as_ref()
            .ok_or_else(|| refusal(CloseRefusal::CannotEnd(running.id)))?;
        if unsafe { TerminateProcess(end.0, 1) } == 0 {
            return Err(refusal(CloseRefusal::CannotEnd(running.id)));
        }
    }
    for (running, end) in &found {
        let exited = end
            .as_ref()
            .is_some_and(|end| unsafe { WaitForSingleObject(end.0, 5000) } == WAIT_OBJECT_0);
        if !exited {
            return Err(io::Error::other(tr::app_running(running.id)));
        }
    }
    Ok(())
}

/// Waits until the service's own processes from the installation are gone,
/// after the service stopped.
fn wait_for_service_processes() -> Result<()> {
    let start = Instant::now();
    loop {
        let running = running()?;
        match running.iter().find(|p| p.service) {
            None => return Ok(()),
            Some(p) if start.elapsed() > Duration::from_secs(5) => {
                return Err(refusal(CloseRefusal::ServiceRunning(p.id)));
            }
            Some(_) => thread::sleep(Duration::from_millis(250)),
        }
    }
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Carries out the steps of `crate::winsvc_model::upgrade`.
struct Updater<'a> {
    service: &'a Service,
    expected: Option<ServiceIdentity>,
    verification: Option<update::Verification>,
    source: fs::File,
    previous: [u8; 32],
    staged: PathBuf,
    /// Programs moved aside by `swap`, the service program first.
    kept: Vec<(PathBuf, PathBuf)>,
    /// The staged program took the place of the service program.
    swapped: bool,
    /// This update stopped the instance that ran last, see
    /// `UpgradeOps::stopped_running`.
    stopped_running: bool,
    /// The replacement's start request was accepted, or it was seen running.
    replacement: bool,
}

impl UpgradeOps for Updater<'_> {
    type Error = io::Error;

    fn preflight(&mut self) -> Result<()> {
        may_close(&running()?, update::console()?).map_err(refusal)
    }

    fn stage(&mut self) -> Result<()> {
        copy_image(&mut self.source, &self.staged).inspect_err(|_| {
            let _ = fs::remove_file(&self.staged);
        })
    }

    fn unstage(&mut self) -> Result<()> {
        remove_if_exists(&self.staged)
    }

    fn stop(&mut self) -> Result<()> {
        let mut seen = Transition::default();
        let result = self.service.transition(false, None, &mut seen);
        // A replacement that stopped without this request either failed on
        // its own, with an exit code, or was stopped cleanly by someone else.
        // Any sign of someone else's start or stop leaves it theirs.
        let failed = || {
            self.replacement
                && !seen.external
                && self.service.exited_with_error().unwrap_or(false)
        };
        if seen.accepted || failed() {
            self.stopped_running = true;
        }
        result
    }

    fn stopped_running(&self) -> bool {
        self.stopped_running
    }

    fn start_and_verify(&mut self) -> Result<()> {
        let mut started = false;
        let result = self.service.start_and_verify(false, &mut started);
        if started {
            // From here on, a stop is about the replacement, also one that
            // someone else started.
            self.stopped_running = false;
            self.replacement = true;
        }
        result
    }

    fn close(&mut self) -> Result<()> {
        close_programs()
    }

    fn swap(&mut self) -> Result<()> {
        if let Some(expected) = self.expected.take() {
            if !self.stopped_running {
                return Err(denied());
            }
            self.verification = Some(update::Verification::begin(expected)?);
        }
        for program in [installed()?, legacy_application()?] {
            if program.try_exists()? {
                let meta = fs::symlink_metadata(&program)?;
                if !meta.is_file() || reparse_point(&meta) {
                    return Err(denied());
                }
                let name = program.file_name().ok_or_else(denied)?.to_string_lossy();
                let aside = program.with_file_name(format!("{name}.{}.old", uuid::Uuid::new_v4()));
                fs::rename(&program, &aside)?;
                self.kept.push((program, aside));
            }
        }
        fs::rename(&self.staged, installed()?)?;
        self.swapped = true;
        Ok(())
    }

    fn unswap(&mut self) -> Result<()> {
        self.verification = None;
        let mut failed = Vec::new();
        if self.swapped {
            match fs::rename(installed()?, &self.staged) {
                Ok(()) => self.swapped = false,
                Err(e) => failed.push(format!("{}: {e}", installed()?.display())),
            }
        }
        let mut still = Vec::new();
        for (program, aside) in std::mem::take(&mut self.kept) {
            if let Err(e) = fs::rename(&aside, &program) {
                failed.push(format!("{} -> {}: {e}", aside.display(), program.display()));
                still.push((program, aside));
            }
        }
        self.kept = still;
        if failed.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(tr::programs_left(failed.join("\n"))))
        }
    }

    fn verify_previous(&mut self) -> Result<()> {
        if image_digest(&installed()?)? != self.previous {
            return Err(io::Error::other(
                tr::image_not_verified(),
            ));
        }
        Ok(())
    }

    fn restart_previous(&mut self) -> Result<()> {
        self.service.start_and_verify(true, &mut false)
    }

    fn commit(&mut self) -> Result<()> {
        if let Some(check) = &self.verification {
            update::console()?;
            check.commit()?;
            self.verification = None;
        }
        for (_, aside) in self.kept.drain(..) {
            let _ = retire(&aside);
        }
        Ok(())
    }
}

/// Replaces the program of an installed service and keeps its state, so that
/// paired devices stay paired. A failed update starts the previous program
/// again, see `crate::winsvc_model::upgrade`.
fn upgrade(service: &Service, expected: Option<ServiceIdentity>) -> Result<()> {
    let mut source = source_image()?;
    // Let a start or stop in progress finish first. Whether the service runs
    // afterwards is decided by whether this update's stop request stopped
    // it, see `crate::winsvc_model::upgrade`.
    settled_running(
        || service.state(),
        || thread::sleep(Duration::from_millis(250)),
        120,
        |_| io::Error::other(tr::service_busy()),
    )?;
    if same_image(&mut source, &installed()?)? && !legacy_application()?.try_exists()? {
        return Ok(());
    }
    let mut updater = Updater {
        service,
        expected,
        verification: None,
        source,
        previous: image_digest(&installed()?)?,
        staged: root()?.join(format!("deskpane.exe.{}.new", uuid::Uuid::new_v4())),
        kept: Vec::new(),
        swapped: false,
        stopped_running: false,
        replacement: false,
    };
    crate::winsvc_model::upgrade(&mut updater).map_err(|errors| {
        let details = errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        io::Error::other(tr::update_failed(details))
    })
}

fn kept_notice(aside: &Path) {
    notice(&tr::files_moved(aside.display()));
}

fn firewall_rule(
    system: &PathBuf,
    add: bool,
    name: &str,
    protocol: &str,
    local_port: Option<&str>,
) -> Result<()> {
    let mut cmd = Command::new(system.join("netsh.exe"));
    cmd.current_dir(system)
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "advfirewall",
            "firewall",
            if add { "add" } else { "delete" },
            "rule",
        ])
        .arg(format!("name={name}"))
        .args(["dir=in"])
        .arg(format!("protocol={protocol}"));
    if let Some(port) = local_port {
        cmd.arg(format!("localport={port}"));
    }
    cmd.args(["profile=private"])
        .arg(format!("program={}", installed()?.display()));
    if add {
        cmd.args(["action=allow", "enable=yes", "edge=no"]);
    }
    let status = cmd.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(tr::firewall_failed()))
    }
}

fn firewall(add: bool) -> Result<()> {
    let mut buf = [0u16; 512];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as _) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(denied());
    }
    let system = PathBuf::from(OsString::from_wide(&buf[..n]));
    let tcp_rule = format!("DeskPaneHost.Private.TCP.{SERVICE_PORT}");
    if add {
        firewall_rule(&system, true, &tcp_rule, "TCP", Some(SERVICE_PORT))?;
        if let Err(err) = firewall_rule(&system, true, "DeskPaneHost.Private.UDP", "UDP", None) {
            let _ = firewall_rule(&system, false, &tcp_rule, "TCP", Some(SERVICE_PORT));
            return Err(err);
        }
        Ok(())
    } else {
        let tcp = firewall_rule(&system, false, &tcp_rule, "TCP", Some(SERVICE_PORT));
        let _ = firewall_rule(&system, false, "DeskPaneHost.Private.UDP", "UDP", None);
        tcp
    }
}

pub fn manage(role: &Role) -> Result<()> {
    let descriptor = Descriptor::new("D:P(A;;GA;;;SY)(A;;GA;;;BA)")?;
    let _lock = Handle::new(unsafe {
        CreateMutexW(
            &descriptor.attributes(),
            0,
            wide(r"Global\DeskPaneHost.Setup").as_ptr(),
        )
    })?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Err(io::Error::other(tr::management_busy()));
    }
    // A service handoff is upgrade-only. Recheck the installed predecessor
    // under the same setup mutex as local updates before touching the service.
    let expected = (role == &Role::ServiceUpdate)
        .then(update::verify_predecessor)
        .transpose()?;
    let cmd = wide(format!("\"{}\" --service", installed()?.display()));
    let manager = Service::manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let rights =
        SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP | DELETE;
    let mut svc = manager.open(rights)?;
    // Decided under the lock: an update of a service removed meanwhile
    // must not turn into a new installation.
    match setup(role, svc.is_some()) {
        Setup::Existing | Setup::Create => {}
        Setup::Done => return Ok(()),
        Setup::Missing => {
            return Err(io::Error::other(tr::already_removed()));
        }
    }
    if let Some(ref service) = svc {
        service.verify(&cmd)?;
        return match role {
            Role::Stop => service.switch(false),
            Role::Uninstall => {
                service.switch(false)?;
                // Its agent may still hold files of `state` for a moment.
                wait_for_service_processes()?;
                // A display kept because it was the only display goes too.
                crate::virtual_display::windows::stop_recorded_display(&root()?.join("state"));
                let rule = firewall(false);
                service.delete()?;
                drop(svc);
                if let Some(aside) = remove_files(&root()?)? {
                    kept_notice(&aside);
                }
                rule
            }
            Role::ServiceUpdate => {
                let result = upgrade(service, expected);
                // The helper is still mapped. Use the installer's normal
                // retirement path after it has released its source handle.
                let _ = retire(&std::env::current_exe()?);
                result
            }
            Role::Install | Role::Upgrade => upgrade(service, None),
            Role::Start => service.switch(true),
            _ => Err(denied()),
        };
    }
    let mut placed = Placement::default();
    crate::winsvc_model::install(|step, undo| match (step, undo) {
        (Step::Files, false) => files(&mut placed),
        (Step::Files, true) => unfiles(&root()?, &mut placed),
        (Step::Service, false) => {
            svc = Some(Service::new(unsafe {
                CreateServiceW(
                    manager.0,
                    wide(SERVICE_NAME).as_ptr(),
                    wide("DeskPane Host").as_ptr(),
                    rights,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    cmd.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(),
                    null(),
                )
            })?);
            Ok(())
        }
        (Step::Service, true) => svc.take().unwrap().delete(),
        (Step::Firewall, _) => firewall(!undo),
        (Step::Start, _) => {
            let service = svc.as_ref().unwrap();
            service.start_and_verify(false, &mut false)
        }
    })?;
    if let Some(aside) = placed.moved {
        kept_notice(&aside);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftover_183_survives_rollback_and_uninstall_preserves_ambiguous_files() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let dir = scratch.path().join("DeskPane Host");
        let create = || unsafe { checked(CreateDirectoryW(wide(&dir).as_ptr(), null())) };
        create()?;
        let backup = "deskpane.exe.9b6b756.previous";
        fs::write(dir.join(backup), b"previous")?;
        assert_eq!(
            create().unwrap_err().raw_os_error(),
            Some(ERROR_ALREADY_EXISTS as i32)
        );

        // Fail after creating the new directory, then retry the same install.
        let mut placed = Placement {
            moved: set_aside(&dir)?,
            created: false,
        };
        create()?;
        placed.created = true;
        fs::write(dir.join("deskpane.exe"), b"partial")?;
        unfiles(&dir, &mut placed)?;
        assert_eq!(fs::read(dir.join(backup))?, b"previous");
        let original = set_aside(&dir)?.unwrap();
        create()?;
        let state = dir.join("state");
        fs::create_dir(&state)?;
        fs::write(state.join("host_state.json"), b"owned")?;
        fs::write(state.join(".tmp-family-backup"), b"sentinel")?;
        fs::create_dir(dir.join(LEGACY_APPLICATION))?;
        fs::write(dir.join(LEGACY_APPLICATION).join("keep.txt"), b"keep")?;
        let kept = remove_files(&dir)?.unwrap();
        assert!(!dir.exists());
        assert_eq!(fs::read(original.join(backup))?, b"previous");
        assert_eq!(
            fs::read(kept.join("state/.tmp-family-backup"))?,
            b"sentinel"
        );
        assert!(!kept.join("state/host_state.json").exists());
        assert_eq!(
            fs::read(kept.join(LEGACY_APPLICATION).join("keep.txt"))?,
            b"keep"
        );
        Ok(())
    }

    #[test]
    fn a_directory_created_by_someone_else_is_never_cleaned_up() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let dir = scratch.path().join("DeskPane Host");
        fs::create_dir(&dir)?;
        fs::write(dir.join("deskpane.exe.old-backup"), b"previous")?;
        let mut placed = Placement {
            moved: set_aside(&dir)?,
            created: false,
        };
        // Another program creates the directory before this attempt can.
        fs::create_dir(&dir)?;
        fs::write(dir.join("deskpane.exe"), b"theirs")?;
        fs::create_dir(dir.join("state"))?;
        fs::write(dir.join("state/host_state.json"), b"theirs")?;
        assert_eq!(
            unsafe { checked(CreateDirectoryW(wide(&dir).as_ptr(), null())) }
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_ALREADY_EXISTS as i32)
        );

        let error = unfiles(&dir, &mut placed).unwrap_err();
        assert_eq!(fs::read(dir.join("deskpane.exe"))?, b"theirs");
        assert_eq!(fs::read(dir.join("state/host_state.json"))?, b"theirs");
        // The backup stays aside and the error says where.
        let aside = placed.moved.clone().unwrap();
        assert!(error.to_string().contains(&aside.display().to_string()));
        assert_eq!(fs::read(aside.join("deskpane.exe.old-backup"))?, b"previous");

        // Once the directory is gone, the backup moves back.
        fs::remove_dir_all(&dir)?;
        unfiles(&dir, &mut placed)?;
        assert_eq!(fs::read(dir.join("deskpane.exe.old-backup"))?, b"previous");
        assert!(placed.moved.is_none());
        Ok(())
    }
}
