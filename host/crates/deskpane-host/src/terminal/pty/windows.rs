//! ConPTY shell for the interactive console user.
//!
//! The shell runs with the token Windows already issued to that user: the
//! Host's own token in user mode, or the console session's token when the Host
//! is the LocalSystem agent. Nothing here builds a weaker token out of a
//! privileged one. If the available identity is not an ordinary logged-in user
//! the terminal is refused.

use std::ffi::c_void;
use std::fs::File;
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::io::FromRawHandle;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::thread;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::Threading::*;

use super::{pump_input, pump_output, watch_exit, PtySize, SpawnedPty, TerminalPty};

// winnt.h: SE_GROUP_ENABLED and the mandatory label RIDs.
const GROUP_ENABLED: u32 = 0x0000_0004;
const HIGH_INTEGRITY_RID: u32 = 0x3000;

struct Handle(HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    fn new(value: HANDLE, context: &str) -> Result<Self, String> {
        if value.is_null() || value == INVALID_HANDLE_VALUE {
            Err(last_error(context))
        } else {
            Ok(Self(value))
        }
    }

    fn into_file(self) -> File {
        let raw = self.0;
        std::mem::forget(self);
        unsafe { File::from_raw_handle(raw.cast()) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct PseudoConsole(Mutex<Option<HPCON>>);

impl PseudoConsole {
    fn new(size: PtySize, input: &Handle, output: &Handle) -> Result<Self, String> {
        let mut hpc: HPCON = 0;
        let hr = unsafe { CreatePseudoConsole(coord(size), input.0, output.0, 0, &mut hpc) };
        if hr < 0 {
            return Err(format!("CreatePseudoConsole failed: 0x{hr:08x}"));
        }
        Ok(Self(Mutex::new(Some(hpc))))
    }

    fn raw(&self) -> Option<HPCON> {
        *self.0.lock().unwrap()
    }

    fn resize(&self, size: PtySize) -> Result<(), String> {
        // Hold the lock so close() cannot free the console underneath us.
        let guard = self.0.lock().unwrap();
        let hpc = guard.ok_or("terminal has already closed")?;
        let hr = unsafe { ResizePseudoConsole(hpc, coord(size)) };
        if hr < 0 {
            Err(format!("ResizePseudoConsole failed: 0x{hr:08x}"))
        } else {
            Ok(())
        }
    }

    fn close(&self) {
        let Some(hpc) = self.0.lock().unwrap().take() else {
            return;
        };
        // Before Windows 11 24H2 this blocks until the output pipe is drained.
        let close = move || unsafe { ClosePseudoConsole(hpc) };
        if thread::Builder::new()
            .name("deskpane-conpty-close".into())
            .spawn(close)
            .is_err()
        {
            close();
        }
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        self.close();
    }
}

struct WindowsPty {
    process: Arc<Handle>,
    /// Kill-on-close, so losing the Host process also ends the shell tree.
    job: Handle,
    console: PseudoConsole,
}

impl TerminalPty for WindowsPty {
    fn resize(&self, size: PtySize) -> Result<(), String> {
        self.console.resize(size)
    }

    fn kill(&self) {
        unsafe {
            TerminateJobObject(self.job.0, 1);
            TerminateProcess(self.process.0, 1);
        }
        self.console.close();
    }
}

impl Drop for WindowsPty {
    fn drop(&mut self) {
        self.kill();
    }
}

fn coord(size: PtySize) -> COORD {
    COORD {
        X: size.cols.min(i16::MAX as u16) as i16,
        Y: size.rows.min(i16::MAX as u16) as i16,
    }
}

fn last_error(context: &str) -> String {
    let error = unsafe { GetLastError() };
    format!("{context}: Win32 error {error}")
}

fn checked(ok: BOOL, context: &str) -> Result<(), String> {
    if ok == 0 {
        Err(last_error(context))
    } else {
        Ok(())
    }
}

fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

/// What the policy below needs to know about a token.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    session: u32,
    service_account: bool,
    elevated: bool,
    administrators_enabled: bool,
    integrity: u32,
}

impl Identity {
    fn of(token: HANDLE) -> Result<Self, String> {
        Ok(Self {
            session: token_u32(token, TokenSessionId)?,
            service_account: is_service_account(token)?,
            elevated: token_u32(token, TokenElevation)? != 0,
            administrators_enabled: administrators_enabled(token)?,
            integrity: integrity_rid(token)?,
        })
    }

    fn require_ordinary_console_user(&self, console: u32) -> Result<(), String> {
        if console == 0 || console == u32::MAX {
            return Err("no active console session; sign in to Windows first".into());
        }
        if self.service_account {
            return Err("refusing to run a terminal as SYSTEM or a service account".into());
        }
        if self.session != console {
            return Err("refusing to run a terminal outside the active console session".into());
        }
        if self.elevated || self.administrators_enabled || self.integrity >= HIGH_INTEGRITY_RID {
            return Err(
                "refusing to run a terminal with Administrator privileges; use the DeskPane service with a standard or UAC-filtered sign-in, or start the Host with --no-elevate"
                    .into(),
            );
        }
        Ok(())
    }
}

/// `usize` storage keeps the returned structures suitably aligned.
fn query_token(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Result<Vec<usize>, String> {
    let mut required = 0u32;
    unsafe {
        GetTokenInformation(token, class, null_mut(), 0, &mut required);
    }
    if required == 0 {
        return Err(last_error("GetTokenInformation size query failed"));
    }
    let mut buffer = vec![0usize; (required as usize).div_ceil(size_of::<usize>())];
    checked(
        unsafe {
            GetTokenInformation(
                token,
                class,
                buffer.as_mut_ptr().cast(),
                required,
                &mut required,
            )
        },
        "GetTokenInformation failed",
    )?;
    Ok(buffer)
}

fn token_u32(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Result<u32, String> {
    let mut value = 0u32;
    let mut size = 0u32;
    checked(
        unsafe {
            GetTokenInformation(
                token,
                class,
                (&mut value as *mut u32).cast(),
                size_of::<u32>() as u32,
                &mut size,
            )
        },
        "GetTokenInformation failed",
    )?;
    Ok(value)
}

fn is_service_account(token: HANDLE) -> Result<bool, String> {
    let buffer = query_token(token, TokenUser)?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    Ok(
        [WinLocalSystemSid, WinLocalServiceSid, WinNetworkServiceSid]
            .into_iter()
            .any(|kind| unsafe { IsWellKnownSid(user.User.Sid, kind) != 0 }),
    )
}

fn administrators_enabled(token: HANDLE) -> Result<bool, String> {
    let buffer = query_token(token, TokenGroups)?;
    let groups = buffer.as_ptr().cast::<TOKEN_GROUPS>();
    let groups = unsafe {
        std::slice::from_raw_parts((*groups).Groups.as_ptr(), (*groups).GroupCount as usize)
    };
    // UAC leaves the group in a filtered token as deny-only, without ENABLED.
    Ok(groups.iter().any(|group| {
        group.Attributes & GROUP_ENABLED != 0
            && unsafe { IsWellKnownSid(group.Sid, WinBuiltinAdministratorsSid) != 0 }
    }))
}

fn integrity_rid(token: HANDLE) -> Result<u32, String> {
    let buffer = query_token(token, TokenIntegrityLevel)?;
    unsafe {
        let sid = (*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err("token has no integrity level".into());
        }
        Ok(*GetSidSubAuthority(sid, u32::from(count) - 1))
    }
}

struct ShellUser {
    token: Handle,
    /// The token is the console user's, not the Host's own.
    impersonated: bool,
}

/// The only identity a terminal may use, or an explicit refusal.
fn ordinary_console_user() -> Result<ShellUser, String> {
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    let mut own = null_mut();
    checked(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut own) },
        "OpenProcessToken failed",
    )?;
    let own = Handle::new(own, "OpenProcessToken failed")?;
    let mut sid = query_token(own.0, TokenUser)?;
    let host_is_system = unsafe {
        IsWellKnownSid(
            (*sid.as_mut_ptr().cast::<TOKEN_USER>()).User.Sid,
            WinLocalSystemSid,
        ) != 0
    };
    let user = if host_is_system {
        // With UAC this is the filtered half of an administrator's sign-in.
        // Without UAC it is the full token, which the policy then refuses.
        let mut token = null_mut();
        checked(
            unsafe { WTSQueryUserToken(console, &mut token) },
            "no user is signed in to the Windows console",
        )?;
        ShellUser {
            token: Handle::new(token, "WTSQueryUserToken failed")?,
            impersonated: true,
        }
    } else {
        ShellUser {
            token: own,
            impersonated: false,
        }
    };
    Identity::of(user.token.0)?.require_ordinary_console_user(console)?;
    Ok(user)
}

/// Service transfers use the same filtered console token as terminals.
/// Restore the thread identity before yielding to the async executor.
pub(crate) struct FileUser(ShellUser);

impl FileUser {
    pub(crate) fn console() -> Result<Self, String> {
        ordinary_console_user().map(Self)
    }

    pub(crate) fn home(&self) -> Option<PathBuf> {
        Environment::new(&self.0.token).ok()?.get("USERPROFILE").map(PathBuf::from)
    }

    pub(crate) async fn run(&self, work: impl std::future::Future<Output = ()>) {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                if unsafe { RevertToSelf() } == 0 {
                    std::process::abort();
                }
            }
        }
        let mut work = std::pin::pin!(work);
        std::future::poll_fn(|cx| {
            if unsafe { ImpersonateLoggedOnUser(self.0.token.0) } == 0 {
                return std::task::Poll::Ready(());
            }
            let _restore = Restore;
            work.as_mut().poll(cx)
        }).await
    }
}

/// The user's own environment, without variables private to the Host process.
struct Environment(*mut c_void);

impl Environment {
    fn new(token: &Handle) -> Result<Self, String> {
        let mut block = null_mut();
        checked(
            unsafe { CreateEnvironmentBlock(&mut block, token.0, 0) },
            "CreateEnvironmentBlock failed",
        )?;
        Ok(Self(block))
    }

    fn get(&self, wanted: &str) -> Option<String> {
        let mut entry = self.0.cast::<u16>().cast_const();
        unsafe {
            while *entry != 0 {
                let len = (0..).take_while(|&i| *entry.add(i) != 0).count();
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(entry, len));
                if let Some((name, value)) = text.split_once('=') {
                    if name.eq_ignore_ascii_case(wanted) {
                        return Some(value.to_string());
                    }
                }
                entry = entry.add(len + 1);
            }
        }
        None
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        unsafe {
            DestroyEnvironmentBlock(self.0);
        }
    }
}

/// Fixed program and arguments. Nothing from the network selects what runs.
fn shell() -> (PathBuf, String) {
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32");
    let powershell = system.join(r"WindowsPowerShell\v1.0\powershell.exe");
    if powershell.is_file() {
        let command = format!("\"{}\" -NoLogo", powershell.display());
        (powershell, command)
    } else {
        let cmd = system.join("cmd.exe");
        let command = format!("\"{}\"", cmd.display());
        (cmd, command)
    }
}

struct AttributeList(Vec<usize>);

impl AttributeList {
    fn with_console(hpc: HPCON) -> Result<Self, String> {
        unsafe {
            let mut bytes = 0usize;
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
            let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>()).max(1)];
            checked(
                InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes),
                "InitializeProcThreadAttributeList failed",
            )?;
            let mut list = Self(storage);
            checked(
                UpdateProcThreadAttribute(
                    list.raw(),
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    hpc as *const c_void,
                    size_of::<HPCON>(),
                    null_mut(),
                    null(),
                ),
                "UpdateProcThreadAttribute failed",
            )?;
            Ok(list)
        }
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.raw()) }
    }
}

fn pipe() -> Result<(Handle, Handle), String> {
    let (mut read, mut write) = (null_mut(), null_mut());
    checked(
        unsafe { CreatePipe(&mut read, &mut write, null(), 0) },
        "CreatePipe failed",
    )?;
    Ok((
        Handle::new(read, "CreatePipe failed")?,
        Handle::new(write, "CreatePipe failed")?,
    ))
}

fn kill_on_close_job() -> Result<Handle, String> {
    unsafe {
        let job = Handle::new(CreateJobObjectW(null(), null()), "CreateJobObject failed")?;
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        checked(
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&limits) as u32,
            ),
            "SetInformationJobObject failed",
        )?;
        Ok(job)
    }
}

pub(super) fn spawn(size: PtySize) -> Result<SpawnedPty, String> {
    let user = ordinary_console_user()?;
    let environment = Environment::new(&user.token)?;
    let home = environment
        .get("USERPROFILE")
        .ok_or("the signed-in user has no profile directory")?;

    let (console_input, input) = pipe()?;
    let (output, console_output) = pipe()?;
    let console = PseudoConsole::new(size, &console_input, &console_output)?;
    // The console duplicated its ends. Keeping ours would hide end-of-output.
    drop((console_input, console_output));

    let job = kill_on_close_job()?;
    let (executable, command_line) = shell();
    let executable = wide(executable);
    let mut command_line = wide(command_line);
    let home = wide(home);
    let mut desktop = wide(r"winsta0\default");
    let mut attributes =
        AttributeList::with_console(console.raw().ok_or("pseudoconsole closed early")?)?;

    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.lpDesktop = desktop.as_mut_ptr();
    // Without explicit invalid handles a Host with redirected stdio leaks them
    // into the shell, which then bypasses the pseudoconsole.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    startup.lpAttributeList = attributes.raw();

    let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    let created = unsafe {
        // A Host started from a process group that ignores Ctrl+C would pass
        // that on to every program in the shell.
        SetConsoleCtrlHandler(None, 0);
        if user.impersonated {
            CreateProcessAsUserW(
                user.token.0,
                executable.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                0,
                flags,
                environment.0,
                home.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        } else {
            CreateProcessW(
                executable.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                0,
                flags,
                environment.0,
                home.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        }
    };
    checked(created, "could not start the user's shell")?;
    let main_thread = Handle(info.hThread);
    // Owns the suspended shell, so every early return below kills it.
    let pty = Arc::new(WindowsPty {
        process: Arc::new(Handle(info.hProcess)),
        job,
        console,
    });
    checked(
        unsafe { AssignProcessToJobObject(pty.job.0, pty.process.0) },
        "AssignProcessToJobObject failed",
    )?;

    let output_rx = pump_output(output.into_file())?;
    let input_tx = pump_input(input.into_file())?;
    let process = pty.process.clone();
    let exit_rx = watch_exit(move || unsafe {
        if WaitForSingleObject(process.0, INFINITE) != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0u32;
        (GetExitCodeProcess(process.0, &mut code) != 0).then_some(code as i32)
    })?;
    if unsafe { ResumeThread(main_thread.0) } == u32::MAX {
        return Err(last_error("ResumeThread failed"));
    }
    Ok(SpawnedPty {
        handle: pty,
        input_tx,
        output_rx,
        exit_rx,
    })
}

#[cfg(test)]
#[path = "../../../tests/support/windows_token.rs"]
mod windows_token;

#[cfg(test)]
mod tests {
    use super::*;

    fn ordinary() -> Identity {
        Identity {
            session: 3,
            service_account: false,
            elevated: false,
            administrators_enabled: false,
            integrity: 0x2000,
        }
    }

    #[test]
    fn only_an_ordinary_console_user_is_accepted() {
        assert!(ordinary().require_ordinary_console_user(3).is_ok());
        for (identity, console, reason) in [
            (ordinary(), 0, "no active console"),
            (ordinary(), u32::MAX, "no active console"),
            (ordinary(), 4, "outside the active console"),
            (
                Identity {
                    service_account: true,
                    integrity: 0x4000,
                    ..ordinary()
                },
                3,
                "SYSTEM",
            ),
            (
                Identity {
                    elevated: true,
                    ..ordinary()
                },
                3,
                "Administrator",
            ),
            (
                Identity {
                    administrators_enabled: true,
                    ..ordinary()
                },
                3,
                "Administrator",
            ),
            (
                Identity {
                    integrity: 0x3000,
                    ..ordinary()
                },
                3,
                "Administrator",
            ),
        ] {
            let error = identity.require_ordinary_console_user(console).unwrap_err();
            assert!(error.contains(reason), "{identity:?}: {error}");
        }
    }

    #[test]
    fn reads_the_real_process_token() {
        let mut token = null_mut();
        checked(
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) },
            "OpenProcessToken",
        )
        .unwrap();
        let token = Handle::new(token, "OpenProcessToken").unwrap();
        let identity = Identity::of(token.0).unwrap();
        assert_eq!(identity.session, windows_token::process_session());
        assert_eq!(
            identity.service_account,
            matches!(
                windows_token::user_sid(),
                "S-1-5-18" | "S-1-5-19" | "S-1-5-20"
            )
        );
        assert_eq!(
            identity.elevated,
            crate::elevation::is_process_elevated().unwrap()
        );
        // Elevation and mandatory integrity are independent (e.g. Network
        // Service). Neither may override a service SID or session mismatch.
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        let allowed = identity.require_ordinary_console_user(console).is_ok();
        assert_eq!(
            allowed,
            !matches!(console, 0 | u32::MAX)
                && identity.session == console
                && !identity.service_account
                && !identity.elevated
                && !identity.administrators_enabled
                && identity.integrity < HIGH_INTEGRITY_RID
        );
    }
}
