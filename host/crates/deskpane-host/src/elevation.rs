use std::fmt;
use std::time::{Duration, Instant};

/// Hidden CLI flag appended to UAC-relaunched child processes so elevation can never loop.
pub const ELEVATED_CHILD_FLAG: &str = "--elevated-child";

/// Optional environment guard also recognized as an anti-loop indicator.
pub const ELEVATED_CHILD_ENV: &str = "DESKPANE_ELEVATED_CHILD";

/// Current privilege level of the DeskPane Host process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevationStatus {
    /// Running as Administrator (High integrity) on Windows.
    Elevated,
    /// Running as a standard user (Medium integrity) on Windows.
    Standard,
    /// Elevation state could not be queried from the Windows process token.
    Unknown,
    /// Non-Windows platform (macOS/Linux development or mock mode).
    NotApplicable,
}

impl ElevationStatus {
    pub fn banner_label(self) -> &'static str {
        match self {
            Self::Elevated => "Administrator (High integrity)",
            Self::Standard => "Standard (Medium integrity — UIPI blocks elevated windows)",
            Self::Unknown => "Unknown (could not query Windows token elevation)",
            Self::NotApplicable => "N/A (non-Windows host)",
        }
    }

    pub fn is_elevated(self) -> bool {
        matches!(self, Self::Elevated)
    }
}

/// Inputs to the startup elevation decision state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElevationContext {
    pub is_windows: bool,
    pub is_serve_command: bool,
    pub no_elevate: bool,
    pub is_elevated_child: bool,
    pub is_already_elevated: bool,
}

/// Action returned by [`decide_elevation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevationAction {
    /// Continue serving in the current process without triggering UAC.
    ContinueInline,
    /// Request a single UAC elevation via `ShellExecuteW("runas")` and exit the parent process.
    RelaunchElevated,
    /// Process was already relaunched as an elevated child yet still lacks elevation.
    /// Never trigger UAC again; continue inline with a clear warning.
    ContinueAfterFailedElevation,
}

/// Pure, cross-platform decision function controlling Windows UAC self-elevation.
pub fn decide_elevation(ctx: ElevationContext) -> ElevationAction {
    if !ctx.is_windows || !ctx.is_serve_command || ctx.no_elevate {
        return ElevationAction::ContinueInline;
    }
    if ctx.is_already_elevated {
        return ElevationAction::ContinueInline;
    }
    if ctx.is_elevated_child {
        return ElevationAction::ContinueAfterFailedElevation;
    }
    ElevationAction::RelaunchElevated
}

/// Structured parameters used to reconstruct child CLI arguments when relaunching elevated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeRelaunchParams {
    pub state_dir: Option<String>,
    pub mock_desktop: bool,
    pub listen: String,
    pub open_pairing: bool,
    pub pairing_code: Option<String>,
    pub pairing_ttl_secs: u64,
    pub auto_approve_pairing: bool,
    pub print_ready_json: bool,
}

/// Builds the exact argument vector passed to the elevated child process, always
/// including [`ELEVATED_CHILD_FLAG`] and never including `--no-elevate`.
pub fn build_elevated_serve_args(params: &ServeRelaunchParams) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(dir) = &params.state_dir {
        args.push("--state-dir".to_string());
        args.push(dir.clone());
    }
    if params.mock_desktop {
        args.push("--mock-desktop".to_string());
    }
    args.push("serve".to_string());
    args.push("--listen".to_string());
    args.push(params.listen.clone());
    if params.open_pairing {
        args.push("--open-pairing".to_string());
    }
    if let Some(code) = &params.pairing_code {
        args.push("--pairing-code".to_string());
        args.push(code.clone());
    }
    args.push("--pairing-ttl-secs".to_string());
    args.push(params.pairing_ttl_secs.to_string());
    if params.auto_approve_pairing {
        args.push("--auto-approve-pairing".to_string());
    }
    if params.print_ready_json {
        args.push("--print-ready-json".to_string());
    }
    args.push(ELEVATED_CHILD_FLAG.to_string());
    args
}

/// Escapes a single argument according to Win32 `CommandLineToArgvW` / MSVC CRT rules.
pub fn escape_windows_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '"'));
    if !needs_quotes {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
            }
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(other);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Joins an argument slice into a single Win32 `lpParameters` command-line string.
pub fn join_windows_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| escape_windows_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns true if the optional anti-loop environment guard is explicitly set.
pub fn is_elevated_child_env_set() -> bool {
    std::env::var(ELEVATED_CHILD_ENV)
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
}

/// Errors returned when attempting to relaunch the current binary with UAC elevation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevationError {
    /// The user cancelled or declined the Windows UAC elevation prompt.
    Cancelled,
    /// Launching the elevated process failed for another reason.
    Failed(String),
}

impl fmt::Display for ElevationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "UAC elevation prompt was cancelled or denied"),
            Self::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ElevationError {}

/// Rate-limits foreground-window elevation probes and UIPI warning logs when running non-elevated.
#[derive(Debug)]
pub struct UipiWarnRateLimiter {
    probe_interval: Duration,
    warn_interval: Duration,
    last_probe: Option<Instant>,
    last_warn: Option<Instant>,
    last_warned_pid: Option<u32>,
}

impl UipiWarnRateLimiter {
    pub fn new(probe_interval: Duration, warn_interval: Duration) -> Self {
        Self {
            probe_interval,
            warn_interval,
            last_probe: None,
            last_warn: None,
            last_warned_pid: None,
        }
    }

    /// Returns true if a foreground process probe should run at `now`.
    pub fn should_probe(&mut self, now: Instant) -> bool {
        let due = self
            .last_probe
            .is_none_or(|prev| now.duration_since(prev) >= self.probe_interval);
        if due {
            self.last_probe = Some(now);
        }
        due
    }

    /// Records that foreground `pid` is elevated and returns true if a WARN log should be emitted.
    pub fn should_warn_for_pid(&mut self, pid: u32, now: Instant) -> bool {
        let pid_changed = self.last_warned_pid != Some(pid);
        let interval_elapsed = self
            .last_warn
            .is_none_or(|prev| now.duration_since(prev) >= self.warn_interval);
        if pid_changed || interval_elapsed {
            self.last_warn = Some(now);
            self.last_warned_pid = Some(pid);
            true
        } else {
            false
        }
    }

    /// Clears the last warned PID when the foreground window is no longer elevated.
    pub fn clear_elevated_foreground(&mut self) {
        self.last_warned_pid = None;
    }
}

/// Queries the current process elevation status on Windows, or [`ElevationStatus::NotApplicable`] elsewhere.
pub fn current_elevation_status() -> ElevationStatus {
    #[cfg(windows)]
    {
        match is_process_elevated() {
            Ok(true) => ElevationStatus::Elevated,
            Ok(false) => ElevationStatus::Standard,
            Err(err) => {
                tracing::warn!("Could not determine Windows elevation status: {err}");
                ElevationStatus::Unknown
            }
        }
    }
    #[cfg(not(windows))]
    {
        ElevationStatus::NotApplicable
    }
}

/// Returns whether the current Windows process token is elevated (Administrator / High integrity).
#[cfg(windows)]
pub fn is_process_elevated() -> Result<bool, String> {
    use std::mem::size_of;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(format!(
                "OpenProcessToken failed with Win32 error {}",
                GetLastError()
            ));
        }

        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut return_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut return_len,
        );
        let err = if ok == 0 { Some(GetLastError()) } else { None };
        CloseHandle(token);

        if let Some(code) = err {
            return Err(format!(
                "GetTokenInformation(TokenElevation) failed with Win32 error {code}"
            ));
        }

        Ok(elevation.TokenIsElevated != 0)
    }
}

#[cfg(windows)]
fn to_wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Relaunches the current executable with Administrator privileges using Win32 `ShellExecuteW("runas")`.
#[cfg(windows)]
pub fn relaunch_self_elevated(args: &[String]) -> Result<(), ElevationError> {
    use std::ffi::OsStr;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED, ERROR_CANCELLED};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe().map_err(|e| {
        ElevationError::Failed(format!("failed to resolve current executable path: {e}"))
    })?;
    let cwd = std::env::current_dir().ok();
    let params = join_windows_args(args);

    let verb_wide = to_wide_null(OsStr::new("runas"));
    let exe_wide = to_wide_null(exe.as_os_str());
    let params_wide = to_wide_null(OsStr::new(&params));
    let dir_wide = cwd.as_ref().map(|p| to_wide_null(p.as_os_str()));
    let dir_ptr = dir_wide.as_ref().map_or(null(), |v| v.as_ptr());

    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            verb_wide.as_ptr(),
            exe_wide.as_ptr(),
            params_wide.as_ptr(),
            dir_ptr,
            SW_SHOWNORMAL,
        )
    };

    let code = result as usize;
    if code > 32 {
        return Ok(());
    }

    let last_err = unsafe { GetLastError() };
    if last_err == ERROR_CANCELLED || code == ERROR_ACCESS_DENIED as usize {
        return Err(ElevationError::Cancelled);
    }

    Err(ElevationError::Failed(format!(
        "ShellExecuteW(\"runas\") failed (return code {code}, Win32 last error {last_err})"
    )))
}

/// Non-Windows stub; [`decide_elevation`] never selects [`ElevationAction::RelaunchElevated`] off Windows.
#[cfg(not(windows))]
pub fn relaunch_self_elevated(_args: &[String]) -> Result<(), ElevationError> {
    Err(ElevationError::Failed(
        "Windows UAC self-elevation is not supported on this platform".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pure-Rust implementation of the Win32 `CommandLineToArgvW` / MSVC CRT argument parser
    /// (for parameter lists after argv[0]) used to verify round-trip fidelity of `escape_windows_arg`.
    fn parse_windows_params(cmdline: &str) -> Vec<String> {
        let chars: Vec<char> = cmdline.chars().collect();
        let mut i = 0;
        let mut args = Vec::new();

        while i < chars.len() {
            while i < chars.len() && matches!(chars[i], ' ' | '\t') {
                i += 1;
            }
            if i >= chars.len() {
                break;
            }

            let mut current = String::new();
            let mut in_quotes = false;

            while i < chars.len() {
                if !in_quotes && matches!(chars[i], ' ' | '\t') {
                    break;
                }

                if chars[i] == '\\' {
                    let mut slashes = 0;
                    while i < chars.len() && chars[i] == '\\' {
                        slashes += 1;
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '"' {
                        for _ in 0..(slashes / 2) {
                            current.push('\\');
                        }
                        if slashes % 2 == 1 {
                            current.push('"');
                        } else {
                            in_quotes = !in_quotes;
                        }
                        i += 1;
                    } else {
                        for _ in 0..slashes {
                            current.push('\\');
                        }
                    }
                } else if chars[i] == '"' {
                    if in_quotes && i + 1 < chars.len() && chars[i + 1] == '"' {
                        current.push('"');
                        i += 2;
                    } else {
                        in_quotes = !in_quotes;
                        i += 1;
                    }
                } else {
                    current.push(chars[i]);
                    i += 1;
                }
            }

            args.push(current);
        }

        args
    }

    #[test]
    fn escape_windows_arg_handles_plain_and_special_cases() {
        assert_eq!(escape_windows_arg("serve"), "serve");
        assert_eq!(escape_windows_arg("--listen"), "--listen");
        assert_eq!(escape_windows_arg("0.0.0.0:39450"), "0.0.0.0:39450");
        assert_eq!(escape_windows_arg(r"C:\DeskPane\state"), r"C:\DeskPane\state");
        assert_eq!(escape_windows_arg(r"C:\DeskPane\"), r"C:\DeskPane\");
        assert_eq!(escape_windows_arg(""), "\"\"");
        assert_eq!(
            escape_windows_arg(r"C:\Program Files\DeskPane"),
            r#""C:\Program Files\DeskPane""#
        );
        assert_eq!(
            escape_windows_arg(r"C:\Program Files\DeskPane\"),
            r#""C:\Program Files\DeskPane\\""#
        );
        assert_eq!(
            escape_windows_arg(r"C:\My Dir\\"),
            r#""C:\My Dir\\\\""#
        );
        assert_eq!(
            escape_windows_arg(r#"say "hello""#),
            r#""say \"hello\"""#
        );
        assert_eq!(escape_windows_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(escape_windows_arg(r#"a\\"b"#), r#""a\\\\\"b""#);
        assert_eq!(escape_windows_arg("foo\tbar"), "\"foo\tbar\"");
    }

    #[test]
    fn escape_and_join_round_trips_through_win32_parser() {
        let cases: Vec<String> = vec![
            "".to_string(),
            "serve".to_string(),
            "--state-dir".to_string(),
            r"C:\Users\Test User\AppData\Roaming\DeskPane\".to_string(),
            r"C:\Program Files (x86)\DeskPane\\".to_string(),
            r#"quote "inside" arg"#.to_string(),
            r#"trailing\slash\"and"quotes\"#.to_string(),
            r"a\\\b".to_string(),
            r#"a\\\"b"#.to_string(),
            "tab\there".to_string(),
            "--elevated-child".to_string(),
        ];

        let joined = join_windows_args(&cases);
        let parsed = parse_windows_params(&joined);
        assert_eq!(parsed, cases);
    }

    #[test]
    fn decide_elevation_state_machine_covers_all_paths() {
        // Non-Windows never elevates.
        assert_eq!(
            decide_elevation(ElevationContext {
                is_windows: false,
                is_serve_command: true,
                no_elevate: false,
                is_elevated_child: false,
                is_already_elevated: false,
            }),
            ElevationAction::ContinueInline
        );

        // Non-serve commands on Windows never elevate (safe for CI --version/displays/devices).
        assert_eq!(
            decide_elevation(ElevationContext {
                is_windows: true,
                is_serve_command: false,
                no_elevate: false,
                is_elevated_child: false,
                is_already_elevated: false,
            }),
            ElevationAction::ContinueInline
        );

        // Explicit --no-elevate never elevates.
        assert_eq!(
            decide_elevation(ElevationContext {
                is_windows: true,
                is_serve_command: true,
                no_elevate: true,
                is_elevated_child: false,
                is_already_elevated: false,
            }),
            ElevationAction::ContinueInline
        );

        // Already elevated runs inline in the same terminal without UAC.
        assert_eq!(
            decide_elevation(ElevationContext {
                is_windows: true,
                is_serve_command: true,
                no_elevate: false,
                is_elevated_child: false,
                is_already_elevated: true,
            }),
            ElevationAction::ContinueInline
        );

        // Elevated child process that succeeded runs inline.
        assert_eq!(
            decide_elevation(ElevationContext {
                is_windows: true,
                is_serve_command: true,
                no_elevate: false,
                is_elevated_child: true,
                is_already_elevated: true,
            }),
            ElevationAction::ContinueInline
        );

        // Standard Windows serve without opt-out triggers single UAC relaunch.
        assert_eq!(
            decide_elevation(ElevationContext {
                is_windows: true,
                is_serve_command: true,
                no_elevate: false,
                is_elevated_child: false,
                is_already_elevated: false,
            }),
            ElevationAction::RelaunchElevated
        );

        // Child already marked --elevated-child yet still not elevated must NOT loop.
        assert_eq!(
            decide_elevation(ElevationContext {
                is_windows: true,
                is_serve_command: true,
                no_elevate: false,
                is_elevated_child: true,
                is_already_elevated: false,
            }),
            ElevationAction::ContinueAfterFailedElevation
        );
    }

    #[test]
    fn build_elevated_serve_args_preserves_flags_and_adds_guard() {
        let args = build_elevated_serve_args(&ServeRelaunchParams {
            state_dir: Some(r"C:\My State\DeskPane".to_string()),
            mock_desktop: true,
            listen: "0.0.0.0:39450".to_string(),
            open_pairing: true,
            pairing_code: Some("482913".to_string()),
            pairing_ttl_secs: 90,
            auto_approve_pairing: true,
            print_ready_json: true,
        });

        assert_eq!(
            args,
            vec![
                "--state-dir",
                r"C:\My State\DeskPane",
                "--mock-desktop",
                "serve",
                "--listen",
                "0.0.0.0:39450",
                "--open-pairing",
                "--pairing-code",
                "482913",
                "--pairing-ttl-secs",
                "90",
                "--auto-approve-pairing",
                "--print-ready-json",
                "--elevated-child",
            ]
        );
    }

    #[test]
    fn uipi_rate_limiter_throttles_probes_and_warns_per_pid() {
        let base = Instant::now();
        let mut limiter =
            UipiWarnRateLimiter::new(Duration::from_millis(500), Duration::from_secs(5));

        assert!(limiter.should_probe(base));
        assert!(!limiter.should_probe(base + Duration::from_millis(200)));
        assert!(limiter.should_probe(base + Duration::from_millis(500)));

        // First elevated foreground PID warns immediately.
        assert!(limiter.should_warn_for_pid(1001, base));
        // Same PID within warn interval is suppressed.
        assert!(!limiter.should_warn_for_pid(1001, base + Duration::from_secs(2)));
        // Switching to a different elevated PID warns immediately.
        assert!(limiter.should_warn_for_pid(2002, base + Duration::from_secs(3)));
        // Same PID warns again once warn interval elapses.
        assert!(limiter.should_warn_for_pid(2002, base + Duration::from_secs(8)));
        // Leaving and returning to an elevated PID warns again.
        limiter.clear_elevated_foreground();
        assert!(limiter.should_warn_for_pid(2002, base + Duration::from_secs(9)));
    }
}
