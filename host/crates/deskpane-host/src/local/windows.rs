//! Windows access to the installed service from the user's own processes.
//! Nothing here runs with more rights than its caller. Requests that need an
//! administrator go through `elevate`, where Windows asks the user.

use super::*;
use std::{
    ffi::{OsStr, OsString},
    io,
    mem::{size_of, size_of_val, zeroed},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::NamedPipeClient,
    time::timeout,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{
        Com::CoTaskMemFree, RemoteDesktop::*, Services::*, StationsAndDesktops::*, Threading::*,
    },
    UI::{Shell::*, WindowsAndMessaging::*},
};

/// Releases up to 0.2 installed the application as a second program beside
/// the service. Upgrades and uninstallation remove it.
pub const LEGACY_APPLICATION: &str = "deskpane-gpui.exe";
pub const SERVICE_NAME: &str = "DeskPaneHost";
/// Held by whichever process shows the tray icon and relays the clipboard.
pub const TRAY_MUTEX: &str = r"Local\DeskPane.Host.Tray.v1";
type Result<T> = io::Result<T>;

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

pub fn checked(ok: BOOL) -> Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn denied() -> io::Error {
    io::Error::from(io::ErrorKind::PermissionDenied)
}

pub struct Handle(pub HANDLE);
impl Handle {
    pub fn new(h: HANDLE) -> Result<Self> {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(h))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub struct Descriptor(pub PSECURITY_DESCRIPTOR);
impl Descriptor {
    pub fn new(sddl: &str) -> Result<Self> {
        let mut sd = null_mut();
        unsafe {
            checked(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(sddl).as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            ))?;
        }
        Ok(Self(sd))
    }
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as _,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

pub fn root() -> Result<PathBuf> {
    unsafe {
        let mut ptr = null_mut();
        if SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut ptr) < 0 {
            return Err(denied());
        }
        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let dir = OsString::from_wide(std::slice::from_raw_parts(ptr, len));
        CoTaskMemFree(ptr.cast());
        Ok(PathBuf::from(dir).join("DeskPane Host"))
    }
}

/// The one program of the installation. Started without a role it is the
/// application, which the tray opens. The service never shows it itself.
pub fn installed() -> Result<PathBuf> {
    Ok(root()?.join("deskpane.exe"))
}

pub fn legacy_application() -> Result<PathBuf> {
    Ok(root()?.join(LEGACY_APPLICATION))
}

pub fn session() -> Result<u32> {
    let mut id = 0;
    unsafe {
        checked(ProcessIdToSessionId(std::process::id(), &mut id))?;
    }
    Ok(id)
}

pub fn is_system() -> Result<bool> {
    unsafe { runs_as_system(GetCurrentProcess()) }
}

/// # Safety
/// `process` must be a process handle with query access.
pub unsafe fn runs_as_system(process: HANDLE) -> Result<bool> {
    unsafe {
        let mut token = null_mut();
        checked(OpenProcessToken(
            process,
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = Handle::new(token)?;
        let mut buf = [0usize; 64];
        let mut len = 0;
        checked(GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as _,
            &mut len,
        ))?;
        Ok(IsWellKnownSid(
            (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid,
            WinLocalSystemSid,
        ) != 0)
    }
}

/// # Safety
/// `token` must be null, for the calling thread's own token, or an open
/// impersonation token with `TOKEN_QUERY`.
pub unsafe fn administrator_member(token: HANDLE) -> bool {
    unsafe {
        let mut sid = [0usize; 16];
        let mut len = size_of_val(&sid) as u32;
        let mut member = 0;
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            null_mut(),
            sid.as_mut_ptr().cast(),
            &mut len,
        ) != 0
            && CheckTokenMembership(token, sid.as_ptr().cast_mut().cast(), &mut member) != 0
            && member != 0
    }
}

/// `None` when the service is not installed, otherwise whether it runs.
pub fn service_running() -> Result<Option<bool>> {
    struct Service(SC_HANDLE);
    impl Drop for Service {
        fn drop(&mut self) {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
    let open = |handle: SC_HANDLE| {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Service(handle))
        }
    };
    unsafe {
        let manager = open(OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT))?;
        let service = match open(OpenServiceW(
            manager.0,
            wide(SERVICE_NAME).as_ptr(),
            SERVICE_QUERY_STATUS,
        )) {
            Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as _) => {
                return Ok(None)
            }
            other => other?,
        };
        let mut status = zeroed();
        checked(QueryServiceStatus(service.0, &mut status))?;
        Ok(Some(status.dwCurrentState == SERVICE_RUNNING))
    }
}

/// WinSta0\Default only. Both processes fail closed if the input desktop
/// cannot be identified, including before logon and during UAC transitions.
pub fn ordinary() -> bool {
    unsafe {
        if session().ok() != Some(WTSGetActiveConsoleSessionId()) {
            return false;
        }
        let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desktop.is_null() {
            return false;
        }
        let mut name = [0u16; 64];
        let mut length = 0;
        let ok = GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as _,
            &mut length,
        );
        CloseDesktop(desktop);
        let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        ok != 0 && String::from_utf16_lossy(&name[..n]).eq_ignore_ascii_case("Default")
    }
}

pub fn pipe_name(id: u32, channel: Channel) -> String {
    format!(r"\\.\pipe\DeskPane.v1.{id}.{channel:?}")
}

pub fn connect(channel: Channel) -> Result<NamedPipeClient> {
    unsafe {
        let path = wide(pipe_name(session()?, channel));
        let h = CreateFileW(
            path.as_ptr(),
            GENERIC_READ | FILE_WRITE_DATA,
            0,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        );
        let handle = Handle::new(h)?;
        // Refuse a user-owned pipe squatting on a well-known name, including
        // when the caller is the elevated pairing approval helper.
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        if GetSecurityInfo(
            h,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        ) != 0
        {
            return Err(denied());
        }
        let _sd = Descriptor(descriptor);
        if owner.is_null() || IsWellKnownSid(owner, WinLocalSystemSid) == 0 {
            return Err(denied());
        }
        std::mem::forget(handle);
        NamedPipeClient::from_raw_handle(h)
    }
}

/// Full administrator tokens (including UAC disabled) already have access
/// to the Admin pipe. The agent still checks the writer on each request.
pub fn panel_request() -> Request {
    if unsafe { administrator_member(null_mut()) } {
        Request::PrivateStatus {}
    } else {
        Request::AccessStatus {}
    }
}

pub fn call(request: Request) -> Result<Snapshot> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(call_async(request, None))
}

pub(crate) async fn call_async(request: Request, expected_server: Option<u32>) -> Result<Snapshot> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

    timeout(Duration::from_millis(1200), async {
        let mut pipe = connect(request.channel())?;
        if let Some(expected) = expected_server {
            let mut pid = 0;
            unsafe { checked(GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid))? };
            if pid != expected {
                return Err(denied());
            }
        }
        let bytes = wire_request(&request)?;
        if bytes.len() > MAX_REQUEST {
            return Err(denied());
        }
        pipe.write_u16(bytes.len() as _).await?;
        pipe.write_all(&bytes).await?;
        let len = pipe.read_u16().await? as usize;
        if len > MAX_REPLY {
            return Err(denied());
        }
        let mut bytes = vec![0; len];
        pipe.read_exact(&mut bytes).await?;
        let _ = pipe.write_u8(1).await;
        let reply: Snapshot = serde_json::from_slice(&bytes)?;
        if matches!(request, Request::Generate {} | Request::ReplaceCode { .. } | Request::CreateCode { .. }) {
            if let Some(reason) = reply.generation_error() {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, reason.to_owned()));
            }
        }
        Ok(reply)
    })
    .await?
}

/// Needs an administrator. The key goes straight to the clipboard, marked so
/// that Windows neither keeps nor synchronizes it, and is shown nowhere.
pub fn copy_session_key() -> Result<()> {
    let key = call(Request::OfferSession {})?.temporary.and_then(|t| t.key).ok_or_else(denied)?;
    crate::desktop::windows::copy_pairing_text(&key).map_err(|_| {
        let _ = call(Request::WithdrawKey {});
        io::Error::other(deskpane_i18n::copy_failed())
    })
}

/// The program that runs an elevated service role, and how long to wait for
/// it. Installing and updating run `installer`, the program to install;
/// every other role runs the installed executable.
pub fn elevation(role: &str, installer: &Path) -> Result<(PathBuf, u32)> {
    // An update may need to wait for pending SCM transitions twice, then
    // restart and verify the previous service during recovery.
    const SETUP: u32 = 240_000;
    let exe = match role {
        "--install" | "--upgrade" => return Ok((installer.to_path_buf(), SETUP)),
        "--start" | "--stop" | "--uninstall" | "--resume" | "--review-code" | "--review-visit" | "--review-pair" | "--change-number" | "--session-key" => {
            installed()?
        },
        _ if matches!(crate::role::Role::parse(Some(role)), crate::role::Role::ReplaceCode(..)) => installed()?,
        _ if role
            .strip_prefix("--review=")
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok_and(|u| u.to_string() == id)) =>
        {
            installed()?
        }
        // Windows may ask the user to trust the driver publisher meanwhile.
        _ if role
            .strip_prefix(crate::role::DISPLAY_DRIVER)
            .is_some_and(|a| {
                a == crate::display_driver::windows::REUSE_ARGUMENT
                    || a == crate::display_driver::windows::REPAIR_ARGUMENT
                    || crate::display_driver::windows::valid_archive_argument(a)
            }) =>
        {
            return Ok((installed()?, 600_000))
        }
        _ => return Err(denied()),
    };
    Ok((exe, 60_000))
}

/// Like `elevate`, and returns the exit code of the helper. Cancelling the
/// UAC prompt is an error with `ERROR_CANCELLED`.
pub fn elevate_status(parent: HWND, role: &str, installer: &Path) -> Result<u32> {
    let (exe, timeout) = elevation(role, installer)?;
    let dir = wide(exe.parent().ok_or_else(denied)?);
    let path = wide(exe);
    let verb = wide("runas");
    // A path argument may contain spaces. Paths never contain quotes.
    let args = wide(if role.contains(' ') { format!("\"{role}\"") } else { role.to_owned() });
    unsafe {
        let mut info: SHELLEXECUTEINFOW = zeroed();
        info.cbSize = size_of_val(&info) as _;
        info.hwnd = parent;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        info.lpVerb = verb.as_ptr();
        info.lpFile = path.as_ptr();
        info.lpParameters = args.as_ptr();
        info.lpDirectory = dir.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        checked(ShellExecuteExW(&mut info))?;
        let child = Handle::new(info.hProcess)?;
        if WaitForSingleObject(child.0, timeout) != WAIT_OBJECT_0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut code = 0;
        checked(GetExitCodeProcess(child.0, &mut code))?;
        Ok(code)
    }
}

/// Asks the user, through UAC, to run one service role, see `elevation`.
/// Waits for it to finish, so never call this on a UI thread.
pub fn elevate(parent: HWND, role: &str, installer: &Path) -> Result<()> {
    let guarded = crate::role::Role::parse(Some(role));
    if let crate::role::Role::ReplaceCode(purpose, expected) = guarded {
        // The menu has already negotiated support. Check the actual
        // offer under the creation lock, including after an elevation.
        if unsafe { administrator_member(null_mut()) } {
            return call(Request::ReplaceCode { purpose, expected, audio: false }).map(drop);
        }
    }
    let generate = matches!(guarded, crate::role::Role::ReplaceCode(..)) || matches!(role, "--review-code" | "--review-visit" | "--review-pair");
    if matches!(role, "--review-visit" | "--review-pair" | "--change-number") {
        // Do not launch an unknown role on an earlier installation.
        call(Request::AccessStatus {})?;
        if unsafe { administrator_member(null_mut()) } {
            let request = match role {
                "--review-visit" => Use::Temporary.request(false),
                "--review-pair" => Use::Pair.request(false),
                _ => Request::ChangeNumber {},
            };
            return call(request).map(drop);
        }
    }
    if role == "--review-code" {
        // An older installed program could mistake a new role for an app launch.
        // Require support before elevating. Never retry Generate as Operator.
        if call(Request::AccessStatus {})?.access.is_some() {
            return Err(io::Error::other(deskpane_i18n::menu_changed()));
        }
        if unsafe { administrator_member(null_mut()) } {
            return call(Request::Generate {}).map(drop);
        }
    }
    if role == "--session-key" {
        call(Request::SessionStatus {})?;
        if unsafe { administrator_member(null_mut()) } {
            return copy_session_key();
        }
    }
    let (exe, timeout) = elevation(role, installer)?;
    let dir = wide(exe.parent().ok_or_else(denied)?);
    let path = wide(exe);
    let verb = wide("runas");
    let args = wide(role);
    unsafe {
        let mut info: SHELLEXECUTEINFOW = zeroed();
        info.cbSize = size_of_val(&info) as _;
        info.hwnd = parent;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        info.lpVerb = verb.as_ptr();
        info.lpFile = path.as_ptr();
        info.lpParameters = args.as_ptr();
        info.lpDirectory = dir.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        checked(ShellExecuteExW(&mut info))?;
        let child = Handle::new(info.hProcess)?;
        // The elevated panel can stay open until expiry. Do not block Pause.
        if generate {
            return Ok(());
        }
        if WaitForSingleObject(child.0, timeout) != WAIT_OBJECT_0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // The helper reports its own errors in the interactive session.
        Ok(())
    }
}
