use super::*;
use std::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
    thread,
    time::Instant,
};
use windows_sys::Win32::System::{
    Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
    JobObjects::*,
    Services::*,
};

static STOP: AtomicBool = AtomicBool::new(false);
static CONSOLE: AtomicU32 = AtomicU32::new(0);
static LOGON_CHANGED: AtomicBool = AtomicBool::new(false);

pub fn dispatch() -> Result<()> {
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    unsafe { checked(StartServiceCtrlDispatcherW(table.as_ptr())) }
}

unsafe extern "system" fn control(
    code: u32,
    event: u32,
    data: *mut std::ffi::c_void,
    _ctx: *mut std::ffi::c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => STOP.store(true, SeqCst),
        SERVICE_CONTROL_SESSIONCHANGE => {
            // Lock/unlock keep the same agent. Its windowless thread follows
            // OpenInputDesktop. Never adopt the ID from an unrelated RDP event.
            if matches!(event, WTS_SESSION_LOGON | WTS_SESSION_LOGOFF)
                && !data.is_null()
                && (*(data as *const WTSSESSION_NOTIFICATION)).dwSessionId == CONSOLE.load(SeqCst)
            {
                LOGON_CHANGED.store(true, SeqCst);
            }
        }
        SERVICE_CONTROL_INTERROGATE => (),
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    }
    NO_ERROR
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let scm = RegisterServiceCtrlHandlerExW(wide(SERVICE_NAME).as_ptr(), Some(control), null_mut());
    if scm.is_null() {
        return;
    }
    let report = |state, accepted| {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: u32::from(state == SERVICE_STOP_PENDING),
            dwWaitHint: if state == SERVICE_STOP_PENDING {
                5000
            } else {
                0
            },
        };
        SetServiceStatus(scm, &status)
    };
    if report(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
    ) == 0
    {
        return;
    }
    let mut child: Option<Agent> = None;
    let mut retry = Instant::now();
    let mut tray_started = false;
    loop {
        let id = WTSGetActiveConsoleSessionId();
        CONSOLE.store(id, SeqCst);
        let stop = STOP.load(SeqCst);
        if stop {
            report(SERVICE_STOP_PENDING, 0);
        }
        let exited = child
            .as_ref()
            .is_some_and(|a| WaitForSingleObject(a.process.0, 0) != WAIT_TIMEOUT);
        let changed = LOGON_CHANGED.swap(false, SeqCst);
        match reconcile(id, child.as_ref().map(|a| a.id), exited, changed, stop) {
            Action::Retire => {
                drop(child.take());
                tray_started = false;
                retry = Instant::now() + Duration::from_millis(if exited { 2000 } else { 0 });
            }
            Action::Spawn(id) if Instant::now() >= retry => {
                child = Agent::start(id).ok();
                retry = Instant::now() + Duration::from_secs(2);
            }
            _ => (),
        }
        if stop {
            break;
        }
        if !tray_started && id != 0 && id != u32::MAX {
            let mut token = null_mut();
            if WTSQueryUserToken(id, &mut token) != 0 {
                tray_started = launch(&Handle(token), &Role::Tray.argument(), None).is_ok();
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    report(SERVICE_STOPPED, 0);
}

pub fn stop_event(id: u32) -> Vec<u16> {
    wide(format!(r"Global\DeskPaneHost.Stop.{id}"))
}

struct Agent {
    id: u32,
    process: Handle,
    stop: Handle,
    _job: Handle,
}

impl Agent {
    fn start(id: u32) -> Result<Self> {
        unsafe {
            let sa = Descriptor::new("D:P(A;;GA;;;SY)")?;
            let stop = Handle::new(CreateEventW(
                &sa.attributes(),
                1,
                0,
                stop_event(id).as_ptr(),
            ))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return Err(denied());
            }
            let job = Handle::new(CreateJobObjectW(null(), null()))?;
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            checked(SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&info) as _,
            ))?;
            let mut source = null_mut();
            checked(OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY,
                &mut source,
            ))?;
            let source = Handle(source);
            let mut token = null_mut();
            checked(DuplicateTokenEx(
                source.0,
                TOKEN_ALL_ACCESS,
                null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut token,
            ))?;
            let token = Handle(token);
            checked(SetTokenInformation(
                token.0,
                TokenSessionId,
                (&id as *const u32).cast(),
                4,
            ))?;
            let process = launch(&token, &Role::Agent.argument(), Some(&job))?;
            Ok(Self {
                id,
                process,
                stop,
                _job: job,
            })
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        unsafe {
            SetEvent(self.stop.0);
            if WaitForSingleObject(self.process.0, 2500) != WAIT_OBJECT_0 {
                TerminateJobObject(self._job.0, 1);
                WaitForSingleObject(self.process.0, 500);
            }
        }
    }
}

pub(super) fn launch(token: &Handle, role: &str, job: Option<&Handle>) -> Result<Handle> {
    let exe = installed()?;
    let dir = wide(root()?);
    let mut cmd = wide(format!("\"{}\" {}", exe.display(), role));
    let mut desktop = wide(r"winsta0\default");
    unsafe {
        let mut startup: STARTUPINFOW = zeroed();
        startup.cb = size_of_val(&startup) as _;
        startup.lpDesktop = desktop.as_mut_ptr();
        let mut info = zeroed();
        let mut env = null_mut();
        checked(CreateEnvironmentBlock(&mut env, token.0, 0))?;
        let created = checked(CreateProcessAsUserW(
            token.0,
            wide(exe).as_ptr(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            // A debug build of the program is a console program. Roles show no console.
            CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED | CREATE_NO_WINDOW,
            env,
            dir.as_ptr(),
            &startup,
            &mut info,
        ));
        DestroyEnvironmentBlock(env);
        created?;
        let process = Handle(info.hProcess);
        let thread = Handle(info.hThread);
        if job.is_some_and(|j| AssignProcessToJobObject(j.0, process.0) == 0)
            || ResumeThread(thread.0) == u32::MAX
        {
            let err = io::Error::last_os_error();
            TerminateProcess(process.0, 1);
            return Err(err);
        }
        Ok(process)
    }
}
