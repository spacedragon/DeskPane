use super::*;
use std::{
    fs,
    io::Write,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
        process::CommandExt,
    },
    process::Command,
    thread,
    time::Instant,
};
use windows_sys::Win32::{
    Storage::FileSystem::*,
    System::{
        LibraryLoader::GetModuleHandleW, ProcessStatus::K32GetMappedFileNameW, Services::*,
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
        let target = if running {
            SERVICE_RUNNING
        } else {
            SERVICE_STOPPED
        };
        let start = Instant::now();
        let mut sent = false;
        while start.elapsed() < Duration::from_secs(15) {
            let status = self.status()?;
            if status == target {
                return Ok(());
            }
            if !sent && !matches!(status, SERVICE_START_PENDING | SERVICE_STOP_PENDING) {
                unsafe {
                    if running {
                        checked(StartServiceW(self.0, 0, null()))?;
                    } else {
                        checked(ControlService(self.0, SERVICE_CONTROL_STOP, &mut zeroed()))?;
                    }
                }
                sent = true;
            }
            thread::sleep(Duration::from_millis(150));
        }
        Err(io::ErrorKind::TimedOut.into())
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

/// The application beside the installer. It only ever runs with the user's
/// rights, so a missing one is no reason to refuse the service.
fn source_application() -> Result<Option<fs::File>> {
    let path = std::env::current_exe()?.with_file_name(APPLICATION);
    match fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
        Ok(_) => Err(denied()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn files() -> Result<()> {
    let dir = root()?;
    // Require atomic creation. Don't inherit a pre-existing ACL, reparse
    // point, hard link, user-writable config, or the source executable's ACL.
    let bin = Descriptor::new("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)")?;
    let state = Descriptor::new("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")?;
    let mut source = source_image()?;
    let gui = source_application()?;
    unsafe {
        checked(CreateDirectoryW(wide(&dir).as_ptr(), &bin.attributes()))?;
    }
    let result = (|| {
        unsafe {
            checked(CreateDirectoryW(
                wide(dir.join("state")).as_ptr(),
                &state.attributes(),
            ))?;
        }
        let copy = |source: &mut fs::File, path: PathBuf| {
            let mut dest = fs::File::create_new(path)?;
            io::copy(source, &mut dest)?;
            dest.flush()?;
            dest.sync_all()
        };
        if let Some(mut gui) = gui {
            copy(&mut gui, application()?)?;
        }
        copy(&mut source, installed()?)
    })();
    if result.is_err() {
        remove_files()?;
    }
    result
}

fn remove_files() -> Result<()> {
    let dir = root()?;
    let state = dir.join("state");
    for name in [
        "host_cert.pem",
        "host_key.pem",
        "host_state.json",
        "host_iroh.key",
        "iroh.json",
    ] {
        let path = state.join(name);
        if path.try_exists()? {
            fs::remove_file(path)?;
        }
    }
    if state.try_exists()? {
        fs::remove_dir(state)?;
    }
    for exe in [application()?, installed()?] {
        if !exe.try_exists()? || fs::remove_file(&exe).is_ok() {
            continue;
        }
        // A mapped tray or application can outlive the SCM entry. Use a unique
        // tombstone so a subsequent install cannot be removed on reboot.
        let retired = dir.with_file_name(format!("DeskPane-{}.exe", uuid::Uuid::new_v4()));
        fs::rename(exe, &retired)?;
        unsafe {
            checked(MoveFileExW(
                wide(retired).as_ptr(),
                null(),
                MOVEFILE_DELAY_UNTIL_REBOOT,
            ))?;
        }
    }
    fs::remove_dir(dir)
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
        Err(io::Error::other("Windows 防火墙规则操作失败"))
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

pub fn manage(role: &str) -> Result<()> {
    let descriptor = Descriptor::new("D:P(A;;GA;;;SY)(A;;GA;;;BA)")?;
    let _lock = Handle::new(unsafe {
        CreateMutexW(
            &descriptor.attributes(),
            0,
            wide(r"Global\DeskPaneHost.Setup").as_ptr(),
        )
    })?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Err(io::Error::other("另一个服务管理操作正在进行"));
    }
    let cmd = wide(format!("\"{}\" --service", installed()?.display()));
    let manager = Service::manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let rights =
        SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP | DELETE;
    let mut svc = manager.open(rights)?;
    if let Some(ref service) = svc {
        service.verify(&cmd)?;
        return match role {
            "--stop" => service.switch(false),
            "--uninstall" => {
                service.switch(false)?;
                let rule = firewall(false);
                service.delete()?;
                drop(svc);
                remove_files()?;
                rule
            }
            "--start" | "--install" => service.switch(true),
            _ => Err(denied()),
        };
    }
    if role != "--install" {
        return if role == "--uninstall" {
            Ok(())
        } else {
            Err(io::ErrorKind::NotFound.into())
        };
    }
    crate::model::install(|step, undo| match (step, undo) {
        (Step::Files, false) => files(),
        (Step::Files, true) => remove_files(),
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
            svc.as_ref().unwrap().switch(true)?;
            let id = session()?;
            if id != 0 && id == unsafe { WTSGetActiveConsoleSessionId() } {
                let start = Instant::now();
                while let Err(err) = call(Request::Status {}) {
                    if start.elapsed() > Duration::from_secs(12) {
                        return Err(io::Error::other(
                            format!("桌面代理状态检查超时（TCP {SERVICE_PORT}），最后一次本地通信错误 {err}"),
                        ));
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            }
            Ok(())
        }
    })
}
