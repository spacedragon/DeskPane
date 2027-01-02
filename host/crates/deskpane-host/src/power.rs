//! Remote power control: shutdown and sleep for paired app clients, and
//! the physical network interfaces a client records for wake-on-LAN.
//!
//! A power request arrives as a one-shot `SessionRequest::Power` connection.
//! The Host checks that the credential belongs to a long-term paired app
//! client (never a temporary guest or a paired browser), asks the executor
//! for a cheap pre-flight check, replies with `PowerResult`, and only then
//! runs the system call. Tests always use [`FakePower`]; the real
//! [`SystemPower`] executor is only the production default.
//!
//! Sleep is `pmset sleepnow` on macOS and `systemctl suspend` on Linux
//! (elogind's `loginctl` as fallback), following the system's sleep
//! configuration there. Windows sleep is `SetSuspendState` with the S3
//! flag only, which does not follow a hibernate setting and may fail on
//! modern-standby-only machines. Shutdown is a normal poweroff on every
//! platform.

use std::{
    collections::HashSet,
    sync::Arc,
};

use deskpane_protocol::{
    write_message, MessageBody, PhysicalInterface, PhysicalInterfaceKind, PowerAction, PowerResult,
    SessionRequest, WireMessage,
};
use netdev::{interface::types::InterfaceType, Interface};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::{
    config::PairedClient,
    pairing::constant_time_eq,
    session::HostRuntime,
};

/// Why a power request was refused before the Host acted. The stable code
/// is what travels on the wire; detail stays in the Host log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerFailure {
    /// The process may not shut the machine down.
    PermissionDenied,
    /// This Host has no way to perform the action.
    Unsupported,
    /// The system call was attempted (or could not be prepared) and failed.
    Failed,
    /// The automation permission was never asked for; a prompt has been
    /// started in the background and the request must be retried.
    AutomationPrompt,
}

impl PowerFailure {
    pub fn reason_code(self) -> &'static str {
        match self {
            Self::PermissionDenied => "power_permission_denied",
            Self::Unsupported => "power_unsupported",
            Self::Failed => "power_failed",
            Self::AutomationPrompt => "power_automation_prompt",
        }
    }
}

/// The system calls behind power control. `preflight` must stay cheap and
/// must not change the machine's power state; `execute` does the work.
pub trait PowerExecutor: Send + Sync {
    fn preflight(&self, action: PowerAction) -> Result<(), PowerFailure>;
    fn execute(&self, action: PowerAction) -> Result<(), PowerFailure>;
}

/// Records what tests ask for instead of touching the machine.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct FakePower {
    pub calls: std::sync::Mutex<Vec<PowerAction>>,
    pub preflight_failure: std::sync::Mutex<Option<PowerFailure>>,
    pub execute_failure: std::sync::Mutex<Option<PowerFailure>>,
    /// How long preflight blocks, to exercise the serve timeout.
    pub preflight_delay: std::sync::Mutex<std::time::Duration>,
}

#[cfg(any(test, feature = "test-support"))]
impl PowerExecutor for FakePower {
    fn preflight(&self, _action: PowerAction) -> Result<(), PowerFailure> {
        let delay = *self.preflight_delay.lock().unwrap();
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        self.preflight_failure.lock().unwrap().map_or(Ok(()), Err)
    }
    fn execute(&self, action: PowerAction) -> Result<(), PowerFailure> {
        self.calls.lock().unwrap().push(action);
        self.execute_failure.lock().unwrap().map_or(Ok(()), Err)
    }
}

/// The production executor: real system power calls, per platform.
#[derive(Debug, Default)]
pub struct SystemPower;

impl SystemPower {
    /// Whether this Host can attempt power actions at all. Runtime failures
    /// still surface per request, so this is only a capability hint.
    pub fn supported() -> bool {
        #[cfg(target_os = "windows")]
        {
            true
        }
        #[cfg(target_os = "macos")]
        {
            std::path::Path::new("/usr/bin/osascript").exists()
        }
        #[cfg(target_os = "linux")]
        {
            in_path("loginctl") || in_path("systemctl")
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            false
        }
    }
}

#[cfg(target_os = "linux")]
fn in_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join(name).is_file())
    })
}

/// Flags and reason for a poweroff request. `SHUTDOWN_POWEROFF` cuts
/// power, `SHUTDOWN_FORCE_SELF` covers the calling session, and
/// `SHUTDOWN_FORCE_OTHERS` is required when other users are logged on
/// (a Host running as a service in session 0 would otherwise get
/// `ERROR_SHUTDOWN_USERS_LOGGED_ON`). No hybrid flag, so wake-on-LAN
/// keeps working. The reason marks a planned, user-requested shutdown.
#[cfg(target_os = "windows")]
const SHUTDOWN_FLAGS: windows_sys::Win32::System::Shutdown::SHUTDOWN_FLAGS =
    windows_sys::Win32::System::Shutdown::SHUTDOWN_POWEROFF
        | windows_sys::Win32::System::Shutdown::SHUTDOWN_FORCE_SELF
        | windows_sys::Win32::System::Shutdown::SHUTDOWN_FORCE_OTHERS;
#[cfg(target_os = "windows")]
const SHUTDOWN_REASON: windows_sys::Win32::System::Shutdown::SHUTDOWN_REASON =
    windows_sys::Win32::System::Shutdown::SHTDN_REASON_FLAG_PLANNED
        | windows_sys::Win32::System::Shutdown::SHTDN_REASON_MAJOR_APPLICATION
        | windows_sys::Win32::System::Shutdown::SHTDN_REASON_MINOR_MAINTENANCE;

/// Maps an `InitiateShutdownW` result code to a failure kind.
#[cfg(target_os = "windows")]
fn map_shutdown_result(result: u32) -> Result<(), PowerFailure> {
    if result == 0 {
        Ok(())
    } else if result == windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD
        || result == windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED
    {
        Err(PowerFailure::PermissionDenied)
    } else {
        tracing::warn!(code = result, "InitiateShutdownW failed");
        Err(PowerFailure::Failed)
    }
}

#[cfg(target_os = "windows")]
impl PowerExecutor for SystemPower {
    fn preflight(&self, _action: PowerAction) -> Result<(), PowerFailure> {
        // Probe the shutdown privilege for both actions so a permission
        // problem is reported before the Host acknowledges the request.
        with_shutdown_privilege(|| Ok(()))
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerFailure> {
        use windows_sys::Win32::System::{
            Power::SetSuspendState,
            Shutdown::InitiateShutdownW,
        };
        match action {
            // `InitiateShutdownW` works from a service in session 0,
            // where `ExitWindowsEx` is unreliable, and `SHUTDOWN_POWEROFF`
            // actually cuts power (unlike `EWX_SHUTDOWN`). No hybrid
            // shutdown flag, so wake-on-LAN keeps working.
            PowerAction::Shutdown => with_shutdown_privilege(|| {
                let result = unsafe {
                    InitiateShutdownW(
                        std::ptr::null(),
                        std::ptr::null(),
                        0,
                        SHUTDOWN_FLAGS,
                        SHUTDOWN_REASON,
                    )
                };
                map_shutdown_result(result)
            }),
            // `SetSuspendState` requires `SeShutdownPrivilege` and
            // requests sleep (S3) only; it does not follow the system's
            // hibernate setting, and modern-standby-only machines may
            // refuse it.
            PowerAction::Sleep => with_shutdown_privilege(|| {
                if unsafe { SetSuspendState(0, 1, 0) } != 0 {
                    Ok(())
                } else {
                    Err(PowerFailure::Failed)
                }
            }),
        }
    }
}

/// Runs `run` with `SeShutdownPrivilege` enabled, then restores the
/// token's previous privilege state and closes the token handle on every
/// exit. `ERROR_NOT_ALL_ASSIGNED` means the token cannot hold the
/// privilege at all, which is a permission refusal, not a transient error.
#[cfg(target_os = "windows")]
fn with_shutdown_privilege<T>(run: impl FnOnce() -> Result<T, PowerFailure>) -> Result<T, PowerFailure> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID},
        Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
            SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) == 0 {
            return Err(PowerFailure::PermissionDenied);
        }
        let result = (|| {
            let mut luid = LUID { LowPart: 0, HighPart: 0 };
            if LookupPrivilegeValueW(std::ptr::null(), SE_SHUTDOWN_NAME, &mut luid) == 0 {
                return Err(PowerFailure::PermissionDenied);
            }
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let mut previous: TOKEN_PRIVILEGES = std::mem::zeroed();
            let mut previous_len: u32 = std::mem::size_of::<TOKEN_PRIVILEGES>() as u32;
            let enabled = AdjustTokenPrivileges(
                token,
                0,
                &privileges,
                previous_len,
                &mut previous,
                &mut previous_len,
            );
            if enabled == 0 || GetLastError() == ERROR_NOT_ALL_ASSIGNED {
                return Err(PowerFailure::PermissionDenied);
            }
            let outcome = run();
            // Restore the token's previous privilege state on every exit.
            let mut restore_len: u32 = std::mem::size_of::<TOKEN_PRIVILEGES>() as u32;
            let _ = AdjustTokenPrivileges(
                token,
                0,
                &previous,
                restore_len,
                std::ptr::null_mut(),
                &mut restore_len,
            );
            outcome
        })();
        let _ = CloseHandle(token);
        result
    }
}

#[cfg(target_os = "macos")]
impl PowerExecutor for SystemPower {
    fn preflight(&self, action: PowerAction) -> Result<(), PowerFailure> {
        match action {
            // `pmset` needs no automation permission.
            PowerAction::Sleep => {
                if std::path::Path::new("/usr/bin/pmset").exists() {
                    Ok(())
                } else {
                    Err(PowerFailure::Unsupported)
                }
            }
            // Shutdown goes through System Events, which needs the
            // automation permission. Ask without prompting: a denial
            // is a refusal, and a not-yet-asked state refuses now
            // while one detached prompt asks once in the background.
            // The user grants it once, then presses Shut down again.
            PowerAction::Shutdown => match automation_permitted("com.apple.systemevents") {
                Ok(()) => Ok(()),
                Err(AutomationCheck::NotPermitted) => Err(PowerFailure::PermissionDenied),
                Err(AutomationCheck::NotYetAsked) => {
                    request_automation_permission("com.apple.systemevents");
                    Err(PowerFailure::AutomationPrompt)
                }
                Err(_) => Err(PowerFailure::Failed),
            },
        }
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerFailure> {
        match action {
            PowerAction::Sleep => match std::process::Command::new("/usr/bin/pmset").arg("sleepnow").output() {
                Ok(output) if output.status.success() => Ok(()),
                Ok(_) => Err(PowerFailure::Failed),
                Err(_) => Err(PowerFailure::Unsupported),
            },
            PowerAction::Shutdown => match run_applescript("tell application \"System Events\" to shut down") {
                Ok(()) => Ok(()),
                Err(AutomationCheck::NotPermitted) => Err(PowerFailure::PermissionDenied),
                Err(_) => Err(PowerFailure::Failed),
            },
        }
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum AutomationCheck {
    NotPermitted,
    /// The permission was never asked for; asking once (with a prompt)
    /// may grant it. Distinct from a denial, which never prompts again.
    NotYetAsked,
    /// The target application is not running; retry after launching it.
    ProcNotFound,
    Failed,
}

/// Maps an `AEDeterminePermissionToAutomateTarget` status to a result.
/// `noErr` is permitted; -1743 is a denial; -1744 means the permission
/// was never asked for; -600 means the target is not running.
#[cfg(target_os = "macos")]
fn map_automation_status(status: i16) -> Result<(), AutomationCheck> {
    match status {
        0 => Ok(()),
        -1743 => Err(AutomationCheck::NotPermitted),
        -1744 => Err(AutomationCheck::NotYetAsked),
        -600 => Err(AutomationCheck::ProcNotFound),
        _ => Err(AutomationCheck::Failed),
    }
}

/// The layout of `AEDesc` as Apple defines it: a descriptor type and a
/// handle, with two-byte packing (12 bytes on 64-bit platforms).
#[cfg(target_os = "macos")]
#[repr(C, packed(2))]
struct AEDesc {
    descriptor_type: u32,
    data_handle: *mut std::ffi::c_void,
}
#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<AEDesc>() == 12);

#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AECreateDesc(
        desc_type: u32,
        data_ptr: *const std::ffi::c_void,
        data_size: isize,
        desc: *mut AEDesc,
    ) -> i16;
    fn AEDeterminePermissionToAutomateTarget(
        target: *const AEDesc,
        event_class: u32,
        event_id: u32,
        ask_user_if_needed: u8,
    ) -> i16;
    fn AEDisposeDesc(desc: *mut AEDesc) -> i16;
}

#[cfg(target_os = "macos")]
const TYPE_APPLICATION_BUNDLE_ID: u32 = 0x62756e64; // 'bund'
#[cfg(target_os = "macos")]
const TYPE_WILD_CARD: u32 = 0x2a2a2a2a; // '****'

/// Creates a descriptor for an application by bundle ID and disposes it,
/// exercising the FFI layout without asking for any permission. Only
/// the layout test uses it.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
fn create_and_dispose(bundle_id: &str) -> Result<(), AutomationCheck> {
    unsafe {
        let mut target = std::mem::MaybeUninit::<AEDesc>::uninit();
        let created = AECreateDesc(
            TYPE_APPLICATION_BUNDLE_ID,
            bundle_id.as_ptr().cast(),
            bundle_id.len() as isize,
            target.as_mut_ptr(),
        );
        if created != 0 {
            return Err(AutomationCheck::Failed);
        }
        let disposed = AEDisposeDesc(target.as_mut_ptr());
        if disposed == 0 {
            Ok(())
        } else {
            Err(AutomationCheck::Failed)
        }
    }
}

/// One permission check against an application, without prompting when
/// `ask_user` is false.
#[cfg(target_os = "macos")]
fn check_automation_once(bundle_id: &str, ask_user: bool) -> Result<(), AutomationCheck> {
    unsafe {
        let mut target = std::mem::MaybeUninit::<AEDesc>::uninit();
        let created = AECreateDesc(
            TYPE_APPLICATION_BUNDLE_ID,
            bundle_id.as_ptr().cast(),
            bundle_id.len() as isize,
            target.as_mut_ptr(),
        );
        if created != 0 {
            return Err(AutomationCheck::Failed);
        }
        let status = AEDeterminePermissionToAutomateTarget(
            target.as_ptr(),
            TYPE_WILD_CARD,
            TYPE_WILD_CARD,
            u8::from(ask_user),
        );
        let _ = AEDisposeDesc(target.as_mut_ptr());
        map_automation_status(status)
    }
}

/// Whether this process may automate the given app, without prompting.
/// System Events is an on-demand process, so when it is not running the
/// check is retried briefly after launching it in the background; the
/// total stays well under the preflight deadline.
#[cfg(target_os = "macos")]
fn automation_permitted(bundle_id: &str) -> Result<(), AutomationCheck> {
    match check_automation_once(bundle_id, false) {
        Ok(()) => Ok(()),
        Err(AutomationCheck::ProcNotFound) => {
            let _ = std::process::Command::new("/usr/bin/open")
                .args(["-gj", "-b", bundle_id])
                .output();
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                match check_automation_once(bundle_id, false) {
                    Ok(()) => return Ok(()),
                    Err(AutomationCheck::ProcNotFound) => {}
                    Err(other) => return Err(other),
                }
            }
            Err(AutomationCheck::Failed)
        }
        Err(other) => Err(other),
    }
}

/// At most one detached permission prompt at a time. The prompt only
/// asks; it never shuts anything down, even if approved later.
#[cfg(target_os = "macos")]
static PROMPT_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the one detached prompt that may grant automation permission.
/// The user then presses Shut down again; this never acts on its own.
#[cfg(target_os = "macos")]
fn request_automation_permission(bundle_id: &str) {
    if PROMPT_IN_FLIGHT.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let bundle_id = bundle_id.to_owned();
    std::thread::spawn(move || {
        let _ = check_automation_once(&bundle_id, true);
        PROMPT_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
    });
}

/// Runs one AppleScript line through `osascript`, mapping its result.
/// A denial (error -1743) is a permission refusal.
#[cfg(target_os = "macos")]
fn run_applescript(script: &str) -> Result<(), AutomationCheck> {
    match std::process::Command::new("/usr/bin/osascript").args(["-e", script]).output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stderr);
            if text.contains("-1743") {
                Err(AutomationCheck::NotPermitted)
            } else {
                Err(AutomationCheck::Failed)
            }
        }
        Err(_) => Err(AutomationCheck::Failed),
    }
}
#[cfg(target_os = "linux")]
impl PowerExecutor for SystemPower {
    fn preflight(&self, action: PowerAction) -> Result<(), PowerFailure> {
        if !in_path("systemctl") && !in_path("loginctl") {
            return Err(PowerFailure::Unsupported);
        }
        // logind decides who may power off or suspend. `challenge` (a
        // password prompt we cannot show) and `no` are refusals, and
        // `na` means the hardware cannot do it. Without busctl, fall
        // back to program presence.
        if let Some(Err(failure)) = logind_can(action) {
            return Err(failure);
        }
        Ok(())
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerFailure> {
        execute_linux(action, &|program, verb| {
            std::process::Command::new(program)
                .arg(verb)
                .output()
                .map(|output| output.status.success())
                .map_err(|_| ())
        }, &|program| in_path(program))
    }
}

/// The power commands to try, in order, for a Linux action. systemd's
/// `systemctl` comes first; systemd's `loginctl` has no power verbs
/// (elogind's does), so it is only a fallback.
#[cfg(target_os = "linux")]
fn linux_power_plan(action: PowerAction) -> &'static [(&'static str, &'static str)] {
    match action {
        PowerAction::Shutdown => &[("systemctl", "poweroff"), ("loginctl", "poweroff")],
        PowerAction::Sleep => &[("systemctl", "suspend"), ("loginctl", "suspend")],
    }
}

/// Tries each planned command in order, falling through on a missing
/// program, a spawn failure, or a non-zero exit. `run` returns whether
/// the command succeeded; `present` reports whether the program exists.
#[cfg(target_os = "linux")]
fn execute_linux(
    action: PowerAction,
    run: &dyn Fn(&str, &str) -> Result<bool, ()>,
    present: &dyn Fn(&str) -> bool,
) -> Result<(), PowerFailure> {
    let mut any_present = false;
    for (program, verb) in linux_power_plan(action) {
        if !present(program) {
            continue;
        }
        any_present = true;
        if run(program, verb).unwrap_or(false) {
            return Ok(());
        }
    }
    if any_present {
        Err(PowerFailure::Failed)
    } else {
        Err(PowerFailure::Unsupported)
    }
}

/// Whether logind allows this action, as answered by its
/// `CanPowerOff`/`CanSuspend` methods: `Some(Ok(()))` for "yes",
/// `Some(Err(PermissionDenied))` for "challenge" or "no",
/// `Some(Err(Unsupported))` for "na" (the hardware cannot do it), and
/// `None` when the answer cannot be obtained (for example, `busctl`
/// is not installed).
#[cfg(target_os = "linux")]
fn logind_can(action: PowerAction) -> Option<Result<(), PowerFailure>> {
    let method = match action {
        PowerAction::Shutdown => "CanPowerOff",
        PowerAction::Sleep => "CanSuspend",
    };
    let output = std::process::Command::new("busctl")
        .args([
            "--system", "call", "org.freedesktop.login1", "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager", method,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_logind_answer(&String::from_utf8_lossy(&output.stdout))
}

/// Maps a busctl reply for `CanPowerOff`/`CanSuspend` to an answer.
#[cfg(target_os = "linux")]
fn parse_logind_answer(text: &str) -> Option<Result<(), PowerFailure>> {
    if text.contains("\"yes\"") {
        Some(Ok(()))
    } else if text.contains("\"challenge\"") || text.contains("\"no\"") {
        Some(Err(PowerFailure::PermissionDenied))
    } else if text.contains("\"na\"") {
        Some(Err(PowerFailure::Unsupported))
    } else {
        None
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
impl PowerExecutor for SystemPower {
    fn preflight(&self, _action: PowerAction) -> Result<(), PowerFailure> {
        Err(PowerFailure::Unsupported)
    }
    fn execute(&self, _action: PowerAction) -> Result<(), PowerFailure> {
        Err(PowerFailure::Unsupported)
    }
}

/// Names that never belong to a physical adapter, even when the platform
/// reports a usable MAC address for them.
const VIRTUAL_NAME_PREFIXES: &[&str] = &[
    "lo", "tun", "utun", "wg", "tailscale", "zt", "docker", "veth", "br-", "virbr", "awdl",
    "llwpan", "gif", "stf", "ppp", "ipsec", "vmnet", "vnic", "hyperv", "tap", "ztna",
];

/// Well-known virtual adapter OUIs (QEMU, VMware, VirtualBox, Xen, KVM).
const VIRTUAL_OUIS: &[&str] = &[
    "52:54:00", "00:16:3e", "00:0c:29", "00:50:56", "08:00:27", "00:05:69", "00:1c:42",
];

/// Friendly names of virtual adapters, which carry no useful prefix on
/// Windows (where the system name is a GUID).
const VIRTUAL_FRIENDLY_NAMES: &[&str] = &[
    "vEthernet", "Tailscale", "WireGuard", "TAP", "VPN", "VirtualBox", "VMware", "Hyper-V",
];

fn virtual_friendly_name(interface: &Interface) -> bool {
    interface.friendly_name.as_deref().is_some_and(|name| {
        VIRTUAL_FRIENDLY_NAMES
            .iter()
            .any(|prefix| name.to_lowercase().starts_with(&prefix.to_lowercase()))
    })
}

fn hardware_evidence(interface: &Interface) -> bool {
    #[cfg(target_os = "linux")]
    {
        let base = std::path::Path::new("/sys/class/net").join(&interface.name);
        // A PCI/USB-backed adapter has a `device` link; a wireless one
        // carries a `wireless` directory. Virtual pairs have neither.
        base.join("device").exists() || base.join("wireless").exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        true
    }
}

/// The Host's physical interfaces, for wake-on-LAN. Best effort: an empty
/// list simply means the client cannot wake this Host yet.
pub fn physical_interfaces() -> Vec<PhysicalInterface> {
    select_physical(&netdev::get_interfaces(), &hardware_evidence)
}

/// Keep only interfaces a wake packet could reach: up, not loopback,
/// point-to-point or tunnel-like, with a usable MAC and a plausible
/// hardware-backed name. Wired and wireless are both kept. `evidence`
/// confirms the adapter is backed by hardware; production checks `/sys`
/// on Linux, tests supply their own.
pub fn select_physical(
    interfaces: &[Interface],
    evidence: &dyn Fn(&Interface) -> bool,
) -> Vec<PhysicalInterface> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut selected: Vec<PhysicalInterface> = interfaces
        .iter()
        .filter(|i| {
            i.is_up()
                && !i.is_loopback()
                && !i.is_point_to_point()
                && !i.is_tun()
                && !VIRTUAL_NAME_PREFIXES.iter().any(|prefix| i.name.starts_with(prefix))
                && matches!(
                    i.if_type,
                    InterfaceType::Ethernet
                        | InterfaceType::Wireless80211
                        | InterfaceType::GigabitEthernet
                        | InterfaceType::FastEthernetT
                        | InterfaceType::Unknown
                )
                && !virtual_friendly_name(i)
                && evidence(i)
        })
        .filter_map(|i| {
            let mac = i.mac_addr.as_ref()?;
            let mac_address = mac.to_string();
            if mac_address == "00:00:00:00:00:00" || mac_address == "ff:ff:ff:ff:ff:ff" {
                return None;
            }
            if VIRTUAL_OUIS.iter().any(|oui| mac_address.starts_with(oui)) {
                return None;
            }
            if !seen.insert(mac_address.clone()) {
                return None;
            }
            let kind = match i.if_type {
                InterfaceType::Wireless80211 => PhysicalInterfaceKind::Wireless,
                InterfaceType::Ethernet
                | InterfaceType::GigabitEthernet
                | InterfaceType::FastEthernetT => PhysicalInterfaceKind::Ethernet,
                _ => PhysicalInterfaceKind::Other,
            };
            let name = i
                .friendly_name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(&i.name)
                .to_owned();
            Some(PhysicalInterface {
                name,
                mac_address,
                kind,
            })
        })
        .collect();
    // Wired first, then wireless, then the rest; stable by name within a kind.
    let rank = |kind: PhysicalInterfaceKind| match kind {
        PhysicalInterfaceKind::Ethernet => 0,
        PhysicalInterfaceKind::Wireless => 1,
        PhysicalInterfaceKind::Other => 2,
    };
    selected.sort_by(|a, b| rank(a.kind).cmp(&rank(b.kind)).then_with(|| a.name.cmp(&b.name)));
    selected
}

/// Whether this credential is a long-term paired app client. Temporary
/// guests and paired browsers are never in `paired_clients` with `App` kind
/// for this purpose, and the token must match exactly.
fn authorized_client<'a>(
    state: &'a crate::config::HostState,
    hello: &deskpane_protocol::Hello,
) -> Option<&'a PairedClient> {
    state.paired_clients.iter().find(|c| {
        c.client_id == hello.client_id
            && c.kind == deskpane_protocol::code::Kind::App
            && constant_time_eq(c.auth_token.as_bytes(), hello.auth_token.as_bytes())
    })
}

/// Preflight must finish well before the client gives up waiting for
/// the reply; a slower preflight is refused rather than executed.
const POWER_PREFLIGHT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Serves one `SessionRequest::Power`. Authorizes, pre-flights, replies,
/// then acts. The connection ends afterwards either way.
pub async fn serve<S>(stream: &mut S, runtime: &Arc<HostRuntime>, hello: &deskpane_protocol::Hello)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let action = match hello.session {
        Some(SessionRequest::Power { action }) => action,
        _ => return,
    };
    let authorized = {
        let state = runtime.state.lock().await;
        authorized_client(&state, hello).is_some()
    };
    if !authorized {
        let _ = write_message(
            stream,
            &WireMessage::v1(MessageBody::PowerResult(PowerResult {
                accepted: false,
                reason: Some("power_permission_denied".into()),
            })),
        )
        .await;
        return;
    }
    let executor = runtime.power_executor.clone();
    let preflight_executor = executor.clone();
    // Preflight runs off the async worker and must answer well within
    // the client's reply timeout; a preflight that does not finish is
    // refused, never executed.
    let preflight = tokio::task::spawn_blocking(move || preflight_executor.preflight(action));
    match tokio::time::timeout(POWER_PREFLIGHT_TIMEOUT, preflight).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(failure))) => {
            let _ = write_message(
                stream,
                &WireMessage::v1(MessageBody::PowerResult(PowerResult {
                    accepted: false,
                    reason: Some(failure.reason_code().into()),
                })),
            )
            .await;
            return;
        }
        Ok(Err(_)) | Err(_) => {
            let _ = write_message(
                stream,
                &WireMessage::v1(MessageBody::PowerResult(PowerResult {
                    accepted: false,
                    reason: Some("power_failed".into()),
                })),
            )
            .await;
            return;
        }
    }
    // Accepted first; the machine may be gone before the call returns.
    if write_message(
        stream,
        &WireMessage::v1(MessageBody::PowerResult(PowerResult {
            accepted: true,
            reason: None,
        })),
    )
    .await
    .is_err()
    {
        return;
    }
    let executed = tokio::task::spawn_blocking(move || executor.execute(action)).await;
    match executed {
        Ok(Ok(())) => tracing::info!(?action, "power action accepted and executed"),
        Ok(Err(failure)) => tracing::warn!(?action, reason = failure.reason_code(), "power action failed"),
        Err(_) => tracing::warn!(?action, "power action task did not finish"),
    }
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use netdev::MacAddr;
    use netdev::interface::interface::Interface;

    fn up_flags() -> u32 {
        #[cfg(unix)]
        {
            0x1 | 0x40
        }
        #[cfg(windows)]
        {
            0x1
        }
    }

    /// Tests confirm hardware themselves; production checks `/sys` on Linux.
    fn select(interfaces: &[Interface]) -> Vec<PhysicalInterface> {
        select_physical(interfaces, &|_| true)
    }

    fn iface(name: &str, if_type: InterfaceType, mac: Option<&str>) -> Interface {
        let mut i = Interface::dummy();
        i.name = name.into();
        i.if_type = if_type;
        i.flags = up_flags();
        i.mac_addr = mac.and_then(|m| m.parse::<MacAddr>().ok());
        i
    }

    #[test]
    fn keeps_wired_and_wireless_physical_interfaces() {
        // Names that can never be real interfaces, so the Linux
        // `/sys/class/net` evidence check cannot accidentally pass.
        let interfaces = vec![
            iface("zzeth0", InterfaceType::Ethernet, Some("aa:bb:cc:dd:ee:01")),
            iface("zzwlan0", InterfaceType::Wireless80211, Some("aa:bb:cc:dd:ee:02")),
            iface("zzlo", InterfaceType::Loopback, Some("00:00:00:00:00:00")),
        ];
        let selected = select(&interfaces);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].kind, PhysicalInterfaceKind::Ethernet);
        assert_eq!(selected[1].kind, PhysicalInterfaceKind::Wireless);
    }

    #[test]
    fn drops_tunnels_virtual_and_unusable_interfaces() {
        let interfaces = vec![
            iface("tun0", InterfaceType::Tunnel, Some("aa:bb:cc:dd:ee:10")),
            iface("utun3", InterfaceType::Unknown, Some("aa:bb:cc:dd:ee:11")),
            iface("wg0", InterfaceType::Unknown, Some("aa:bb:cc:dd:ee:12")),
            iface("veth0", InterfaceType::Ethernet, Some("52:54:00:12:34:56")),
            iface("en0", InterfaceType::Ethernet, Some("00:00:00:00:00:00")),
            iface("en1", InterfaceType::Ethernet, None),
            iface("en2", InterfaceType::Ethernet, Some("ff:ff:ff:ff:ff:ff")),
            iface("en3", InterfaceType::Ethernet, Some("aa:bb:cc:dd:ee:13")),
        ];
        let selected = select(&interfaces);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].mac_address, "aa:bb:cc:dd:ee:13");
    }

    #[test]
    fn deduplicates_by_mac_address() {
        let interfaces = vec![
            iface("zzeth0", InterfaceType::Ethernet, Some("aa:bb:cc:dd:ee:20")),
            iface("zzeth1", InterfaceType::Ethernet, Some("aa:bb:cc:dd:ee:20")),
        ];
        assert_eq!(select(&interfaces).len(), 1);
    }

    #[test]
    fn fake_power_records_calls_and_failures() {
        let fake = FakePower::default();
        fake.execute(PowerAction::Shutdown).unwrap();
        fake.execute(PowerAction::Sleep).unwrap();
        assert_eq!(fake.calls.lock().unwrap().as_slice(), &[PowerAction::Shutdown, PowerAction::Sleep]);
        *fake.preflight_failure.lock().unwrap() = Some(PowerFailure::PermissionDenied);
        assert_eq!(fake.preflight(PowerAction::Shutdown), Err(PowerFailure::PermissionDenied));
        // The privilege probe covers sleep as well as shutdown.
        assert_eq!(fake.preflight(PowerAction::Sleep), Err(PowerFailure::PermissionDenied));
        *fake.execute_failure.lock().unwrap() = Some(PowerFailure::Failed);
        assert_eq!(fake.execute(PowerAction::Shutdown), Err(PowerFailure::Failed));
        assert_eq!(fake.execute(PowerAction::Sleep), Err(PowerFailure::Failed));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_plan_prefers_systemctl_then_elogind_loginctl() {
        assert_eq!(
            linux_power_plan(PowerAction::Shutdown),
            &[("systemctl", "poweroff"), ("loginctl", "poweroff")]
        );
        assert_eq!(
            linux_power_plan(PowerAction::Sleep),
            &[("systemctl", "suspend"), ("loginctl", "suspend")]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_execute_falls_back_when_systemctl_fails_or_is_missing() {
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        // systemctl present but refuses; elogind's loginctl works.
        let run = |program: &str, verb: &str| -> Result<bool, ()> {
            calls.borrow_mut().push((program.to_owned(), verb.to_owned()));
            Ok(program == "loginctl")
        };
        assert_eq!(execute_linux(PowerAction::Shutdown, &run, &|_| true), Ok(()));
        assert_eq!(
            calls.borrow().as_slice(),
            &[("systemctl".to_owned(), "poweroff".to_owned()), ("loginctl".to_owned(), "poweroff".to_owned())]
        );
        // systemctl missing entirely: only elogind is tried.
        let run = |_: &str, _: &str| -> Result<bool, ()> { Ok(true) };
        assert_eq!(execute_linux(PowerAction::Sleep, &run, &|p| p == "loginctl"), Ok(()));
        // Everything present but failing is a failure, not unsupported.
        let run = |_: &str, _: &str| -> Result<bool, ()> { Ok(false) };
        assert_eq!(execute_linux(PowerAction::Sleep, &run, &|_| true), Err(PowerFailure::Failed));
        // Nothing present is unsupported.
        assert_eq!(execute_linux(PowerAction::Sleep, &run, &|_| false), Err(PowerFailure::Unsupported));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn logind_answers_only_yes_counts() {
        assert_eq!(parse_logind_answer("s \"yes\""), Some(Ok(())));
        assert_eq!(parse_logind_answer("s \"challenge\""), Some(Err(PowerFailure::PermissionDenied)));
        assert_eq!(parse_logind_answer("s \"no\""), Some(Err(PowerFailure::PermissionDenied)));
        // Hardware that cannot suspend or power off is unsupported,
        // not a permission problem.
        assert_eq!(parse_logind_answer("s \"na\""), Some(Err(PowerFailure::Unsupported)));
        assert_eq!(parse_logind_answer("unexpected"), None);
    }

    #[tokio::test]
    async fn an_immediate_disconnect_after_the_reply_still_executes_once() {
        use crate::{
            config::{HostStore, PairedClient},
            desktop::mock::MockDesktopBackend,
            session::handle_connection,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients.push(PairedClient {
            kind: deskpane_protocol::code::Kind::App,
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let mut runtime = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None);
        let fake = Arc::new(FakePower::default());
        runtime.power_executor = fake.clone() as Arc<dyn PowerExecutor>;
        let runtime = Arc::new(runtime);
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_connection(server, runtime));
        let hello = deskpane_protocol::Hello {
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            capabilities: deskpane_protocol::Capabilities { power: true, ..Default::default() },
            session: Some(SessionRequest::Power { action: PowerAction::Shutdown }),
        };
        write_message(&mut client, &WireMessage::v1(MessageBody::Hello(hello)))
            .await
            .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(3), deskpane_protocol::read_message(&mut client))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(message.body, MessageBody::PowerResult(result) if result.accepted));
        // The client hangs up as soon as it has the reply.
        drop(client);
        let began = Instant::now();
        while fake.calls.lock().unwrap().is_empty() {
            assert!(began.elapsed() < Duration::from_secs(3), "the accepted action never ran");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        assert_eq!(fake.calls.lock().unwrap().as_slice(), &[PowerAction::Shutdown]);
    }

    #[tokio::test]
    async fn a_preflight_that_outlives_its_deadline_is_refused_without_executing() {
        use crate::{
            config::{HostStore, PairedClient},
            desktop::mock::MockDesktopBackend,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients.push(PairedClient {
            kind: deskpane_protocol::code::Kind::App,
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let mut runtime = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None);
        let fake = Arc::new(FakePower::default());
        *fake.preflight_delay.lock().unwrap() = Duration::from_secs(POWER_PREFLIGHT_TIMEOUT.as_secs() + 1);
        runtime.power_executor = fake.clone() as Arc<dyn PowerExecutor>;
        let runtime = Arc::new(runtime);
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let hello = deskpane_protocol::Hello {
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            capabilities: deskpane_protocol::Capabilities { power: true, ..Default::default() },
            session: Some(SessionRequest::Power { action: PowerAction::Shutdown }),
        };
        let began = Instant::now();
        serve(&mut server, &runtime, &hello).await;
        assert!(began.elapsed() < Duration::from_secs(POWER_PREFLIGHT_TIMEOUT.as_secs() + 3));
        let message = tokio::time::timeout(Duration::from_secs(3), deskpane_protocol::read_message(&mut client))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let MessageBody::PowerResult(result) = message.body else { panic!("expected PowerResult, got {:?}", message.body) };
        assert!(!result.accepted && result.reason.as_deref() == Some("power_failed"));
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn failure_reason_codes_are_stable() {
        assert_eq!(PowerFailure::PermissionDenied.reason_code(), "power_permission_denied");
        assert_eq!(PowerFailure::Unsupported.reason_code(), "power_unsupported");
        assert_eq!(PowerFailure::Failed.reason_code(), "power_failed");
    }

    async fn serve_with(kind: deskpane_protocol::code::Kind, token: &str, preflight: Option<PowerFailure>) -> (PowerResult, Vec<PowerAction>) {
        use crate::{config::{HostStore, PairedClient}, desktop::mock::MockDesktopBackend};
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients.push(PairedClient {
            kind,
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: "token".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let mut runtime = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None);
        let fake = Arc::new(FakePower::default());
        *fake.preflight_failure.lock().unwrap() = preflight;
        runtime.power_executor = fake.clone() as Arc<dyn PowerExecutor>;
        let runtime = Arc::new(runtime);
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let hello = deskpane_protocol::Hello {
            client_id: "visitor".into(),
            client_name: "Visitor".into(),
            auth_token: token.into(),
            capabilities: deskpane_protocol::Capabilities { power: true, ..Default::default() },
            session: Some(SessionRequest::Power { action: PowerAction::Sleep }),
        };
        serve(&mut server, &runtime, &hello).await;
        let message = tokio::time::timeout(Duration::from_secs(3), deskpane_protocol::read_message(&mut client)).await.unwrap().unwrap().unwrap();
        let MessageBody::PowerResult(result) = message.body else { panic!("expected PowerResult, got {:?}", message.body) };
        let calls = fake.calls.lock().unwrap().clone();
        (result, calls)
    }

    #[tokio::test]
    async fn paired_app_client_is_accepted_and_executed() {
        let (result, calls) = serve_with(deskpane_protocol::code::Kind::App, "token", None).await;
        assert!(result.accepted && result.reason.is_none());
        assert_eq!(calls, vec![PowerAction::Sleep]);
    }

    #[tokio::test]
    async fn browser_and_wrong_token_are_refused_without_executing() {
        let (result, calls) = serve_with(deskpane_protocol::code::Kind::Browser, "token", None).await;
        assert!(!result.accepted && result.reason.as_deref() == Some("power_permission_denied"));
        assert!(calls.is_empty());
        let (result, calls) = serve_with(deskpane_protocol::code::Kind::App, "wrong", None).await;
        assert!(!result.accepted && calls.is_empty());
    }

    #[tokio::test]
    async fn preflight_failure_reports_reason_and_does_not_execute() {
        let (result, calls) = serve_with(deskpane_protocol::code::Kind::App, "token", Some(PowerFailure::Unsupported)).await;
        assert!(!result.accepted && result.reason.as_deref() == Some("power_unsupported"));
        assert!(calls.is_empty());
    }

    #[test]
    fn virtual_friendly_names_are_dropped() {
        let mut veth = iface("zz-guid-1", InterfaceType::Ethernet, Some("aa:bb:cc:dd:ee:30"));
        veth.friendly_name = Some("vEthernet (WSL)".into());
        let mut tailscale = iface("zz-guid-2", InterfaceType::Ethernet, Some("aa:bb:cc:dd:ee:31"));
        tailscale.friendly_name = Some("Tailscale".into());
        let mut real = iface("zzeth0", InterfaceType::Ethernet, Some("aa:bb:cc:dd:ee:32"));
        real.friendly_name = Some("Ethernet".into());
        let selected = select(&[veth, tailscale, real]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].mac_address, "aa:bb:cc:dd:ee:32");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn shutdown_flags_force_others_and_reason_is_planned() {
        use windows_sys::Win32::System::Shutdown::{
            SHUTDOWN_FORCE_OTHERS, SHUTDOWN_FORCE_SELF, SHUTDOWN_POWEROFF, SHTDN_REASON_FLAG_PLANNED,
        };
        assert_ne!(SHUTDOWN_FLAGS & SHUTDOWN_POWEROFF, 0);
        assert_ne!(SHUTDOWN_FLAGS & SHUTDOWN_FORCE_SELF, 0);
        assert_ne!(SHUTDOWN_FLAGS & SHUTDOWN_FORCE_OTHERS, 0);
        assert_ne!(SHUTDOWN_REASON & SHTDN_REASON_FLAG_PLANNED, 0);
        assert_eq!(map_shutdown_result(0), Ok(()));
        assert_eq!(map_shutdown_result(5), Err(PowerFailure::PermissionDenied));
        assert_eq!(map_shutdown_result(1314), Err(PowerFailure::PermissionDenied));
        assert_eq!(map_shutdown_result(1234), Err(PowerFailure::Failed));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn automation_status_mapping_covers_each_outcome() {
        assert_eq!(map_automation_status(0), Ok(()));
        assert_eq!(map_automation_status(-1743), Err(AutomationCheck::NotPermitted));
        assert_eq!(map_automation_status(-1744), Err(AutomationCheck::NotYetAsked));
        assert_eq!(map_automation_status(-600), Err(AutomationCheck::ProcNotFound));
        assert_eq!(map_automation_status(-999), Err(AutomationCheck::Failed));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn descriptor_creation_and_disposal_exercise_the_ffi_layout() {
        // No permission prompt is involved: only the descriptor is made
        // and disposed, which CI can run on any Mac.
        assert_eq!(std::mem::size_of::<AEDesc>(), 12);
        assert_eq!(create_and_dispose("com.apple.systemevents"), Ok(()));
    }

            }
