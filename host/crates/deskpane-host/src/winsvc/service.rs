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

/// The installer supplies a fresh UUID through StartServiceW, never a path
/// or an arbitrary kernel object name. Normal service starts have no argument.
pub(super) fn confirmation_event(id: uuid::Uuid) -> Vec<u16> {
    wide(format!(r"Global\DeskPaneHost.Start.{id}"))
}

unsafe fn confirmation(argc: u32, argv: *mut *mut u16) -> Option<Handle> {
    if argc != 2 || argv.is_null() || (*argv.add(1)).is_null() {
        return None;
    }
    let arg = *argv.add(1);
    let mut bytes = [0; 36];
    for (i, byte) in bytes.iter_mut().enumerate() {
        let ch = *arg.add(i);
        if ch == 0 || ch > 127 {
            return None;
        }
        *byte = ch as u8;
    }
    if *arg.add(bytes.len()) != 0 {
        return None;
    }
    let id = uuid::Uuid::try_parse_ascii(&bytes).ok()?;
    Handle::new(OpenEventW(
        EVENT_MODIFY_STATE,
        0,
        confirmation_event(id).as_ptr(),
    ))
    .ok()
}

unsafe extern "system" fn service_main(argc: u32, argv: *mut *mut u16) {
    let mut confirm = confirmation(argc, argv);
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
    let mut trays = TrayStarts::<Handle>::new();
    loop {
        let id = WTSGetActiveConsoleSessionId();
        CONSOLE.store(id, SeqCst);
        let stop = STOP.load(SeqCst);
        if stop {
            report(SERVICE_STOP_PENDING, 0);
        }
        if let Some(agent) = child.as_mut() {
            let signaled = WaitForSingleObject(agent.retiring.0, 0) == WAIT_OBJECT_0;
            if agent.retirement.overdue(signaled, Instant::now()) {
                terminate_agent_job(&agent._job);
            }
        }
        let exited = child
            .as_ref()
            .is_some_and(|a| WaitForSingleObject(a.process.0, 0) != WAIT_TIMEOUT);
        let changed = LOGON_CHANGED.swap(false, SeqCst);
        let action = reconcile(id, child.as_ref().map(|a| a.id), exited, changed, stop);
        match action {
            Action::Retire => {
                drop(child.take());
                retry = Instant::now() + Duration::from_millis(if exited { 2000 } else { 0 });
            }
            Action::Spawn(id) if Instant::now() >= retry => {
                child = Agent::start(id, confirm.is_some()).ok();
                retry = Instant::now() + Duration::from_secs(2);
            }
            _ => (),
        }
        if stop {
            break;
        }
        if let (Some(event), Some(agent)) = (&confirm, &child) {
            if agent_ready(
                WTSGetActiveConsoleSessionId(),
                agent.id,
                WaitForSingleObject(agent.process.0, 0) == WAIT_TIMEOUT,
                agent
                    .ready
                    .as_ref()
                    .is_some_and(|ready| WaitForSingleObject(ready.0, 0) == WAIT_OBJECT_0),
            ) && SetEvent(event.0) != 0
            {
                confirm = None;
            }
        }
        if let Some(agent) = child.as_mut() {
            if let Some(update) = agent.update.as_mut() {
                update.poll(agent.id, confirm.is_none());
            }
        }
        // While an installer still checks this start, the update may roll
        // back. A tray opened now would outlive this service and keep the
        // single instance from the restored one, so it waits for the check.
        if confirm.is_none() {
            trays.update(
                id,
                changed,
                &action,
                || {
                    let mut token = null_mut();
                    checked(WTSQueryUserToken(id, &mut token)).ok()?;
                    let token = Handle(token);
                    Some((ipc::logon(token.0).ok()?, token))
                },
                |process| tray_exit_code(process.0),
                |token| launch(&token, &Role::Tray.argument(), None).ok(),
            );
        }
        thread::sleep(Duration::from_millis(250));
    }
    report(SERVICE_STOPPED, 0);
}

fn tray_exit_code(process: HANDLE) -> Option<u32> {
    unsafe {
        if WaitForSingleObject(process, 0) != WAIT_OBJECT_0 { return None; }
        let mut code = 0;
        checked(GetExitCodeProcess(process, &mut code)).ok()?;
        Some(code)
    }
}

pub fn stop_event(id: u32) -> Vec<u16> {
    wide(format!(r"Global\DeskPaneHost.Stop.{id}"))
}

pub(super) fn retiring_event(id: u32) -> Vec<u16> {
    wide(format!(r"Global\DeskPaneHost.Retiring.{id}"))
}

fn terminate_agent_job(job: &Handle) {
    unsafe { TerminateJobObject(job.0, 1); }
}

pub(super) fn ready_event(id: u32) -> Vec<u16> {
    wide(format!(r"Global\DeskPaneHost.AgentReady.{id}"))
}

struct Agent {
    id: u32,
    process: Handle,
    stop: Handle,
    ready: Option<Handle>,
    retiring: Handle,
    retirement: Retirement,
    update: Option<update::Handoff>,
    _job: Handle,
}

impl Agent {
    fn start(id: u32, checking: bool) -> Result<Self> {
        unsafe {
            let sa = Descriptor::new("D:P(A;;GA;;;SY)")?;
            // Each child gets new, initially unsignalled SYSTEM-only events.
            // Never reuse an event left open by a previous agent.
            let event = |name: Vec<u16>| {
                let h = Handle::new(CreateEventW(&sa.attributes(), 1, 0, name.as_ptr()))?;
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    return Err(denied());
                }
                Ok(h)
            };
            let stop = event(stop_event(id))?;
            let retiring = event(retiring_event(id))?;
            let ready = checking.then(|| event(ready_event(id))).transpose()?;
            // Update events are optional. A name collision must never
            // prevent the agent from starting.
            let update = update::Handoff::new(id, event).ok();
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
                ready,
                retiring,
                retirement: Retirement::default(),
                update,
                _job: job,
            })
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        stop_agent(&self.stop, &self.process, || unsafe {
            TerminateJobObject(self._job.0, 1);
        });
    }
}

pub(super) fn stop_agent(stop: &Handle, process: &Handle, force: impl FnOnce()) {
    unsafe {
        SetEvent(stop.0);
        if WaitForSingleObject(process.0, 2500) != WAIT_OBJECT_0 {
            force();
            WaitForSingleObject(process.0, 500);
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

#[test]
fn tray_process_distinguishes_clean_exit_and_failure() -> Result<()> {
    use std::{os::windows::io::AsRawHandle, process::Command};
    const EXIT: &str = "DESKPANE_TEST_TRAY_EXIT";
    if let Ok(code) = std::env::var(EXIT) {
        std::process::exit(code.parse().unwrap());
    }
    assert_eq!(tray_exit_code(unsafe { GetCurrentProcess() }), None);
    for code in [0, 1, TRAY_ALREADY_RUNNING] {
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--exact", "winsvc::service::tray_process_distinguishes_clean_exit_and_failure"])
            .env(EXIT, code.to_string())
            .spawn()?;
        child.wait()?;
        assert_eq!(tray_exit_code(child.as_raw_handle() as _), Some(code));
    }
    Ok(())
}

#[test]
fn installer_confirmation_is_specific_to_one_start() -> Result<()> {
    let id = uuid::Uuid::new_v4();
    // Simulate both ends as the unelevated test user. Production restricts
    // the installer event to administrators and SYSTEM.
    let create =
        |id| unsafe { Handle::new(CreateEventW(null(), 1, 0, confirmation_event(id).as_ptr())) };
    let event = create(id)?;
    let other = create(uuid::Uuid::new_v4())?;
    let mut arg = wide(id.to_string());
    let mut argv = [null_mut(), arg.as_mut_ptr()];
    unsafe {
        assert!(confirmation(1, argv.as_mut_ptr()).is_none());
        let service = confirmation(2, argv.as_mut_ptr()).unwrap();
        assert_eq!(WaitForSingleObject(event.0, 0), WAIT_TIMEOUT);
        checked(SetEvent(service.0))?;
        assert_eq!(WaitForSingleObject(event.0, 0), WAIT_OBJECT_0);
        assert_eq!(WaitForSingleObject(other.0, 0), WAIT_TIMEOUT);
    }
    Ok(())
}

#[test]
fn supervisor_ends_a_stalled_job_after_the_retirement_deadline() -> Result<()> {
    use std::{os::windows::io::AsRawHandle, process::Command};
    const CHILD: &str = "DESKPANE_TEST_STALLED_JOB";
    if std::env::var_os(CHILD).is_some() {
        loop { thread::park(); }
    }
    let job = Handle::new(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut child = Command::new(std::env::current_exe()?)
        .args(["--exact", "winsvc::service::supervisor_ends_a_stalled_job_after_the_retirement_deadline"])
        .env(CHILD, "1").spawn()?;
    let process = child.as_raw_handle() as _;
    let assigned = unsafe { AssignProcessToJobObject(job.0, process) };
    if assigned == 0 {
        let err = io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }
    let mut timer = Retirement::default();
    let started = Instant::now();
    assert!(!timer.overdue(true, started));
    assert_eq!(unsafe { WaitForSingleObject(process, 0) }, WAIT_TIMEOUT);
    if timer.overdue(true, started + Duration::from_secs(5)) {
        terminate_agent_job(&job);
    }
    let result = unsafe { WaitForSingleObject(process, 5000) };
    if result != WAIT_OBJECT_0 { let _ = child.kill(); }
    assert!(!child.wait()?.success());
    assert_eq!(result, WAIT_OBJECT_0);
    Ok(())
}
