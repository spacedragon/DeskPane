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
//! Sleep follows the Host's own configuration: Windows suspends through
//! `SetSuspendState`, macOS sleeps through System Events, and Linux uses
//! `loginctl`/`systemctl suspend`, so a machine configured to hibernate
//! hibernates. Shutdown is a normal poweroff on every platform.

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
}

impl PowerFailure {
    pub fn reason_code(self) -> &'static str {
        match self {
            Self::PermissionDenied => "power_permission_denied",
            Self::Unsupported => "power_unsupported",
            Self::Failed => "power_failed",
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
}

#[cfg(any(test, feature = "test-support"))]
impl PowerExecutor for FakePower {
    fn preflight(&self, _action: PowerAction) -> Result<(), PowerFailure> {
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

#[cfg(target_os = "windows")]
impl PowerExecutor for SystemPower {
    fn preflight(&self, _action: PowerAction) -> Result<(), PowerFailure> {
        // Probe the shutdown privilege for both actions so a permission
        // problem is reported before the Host acknowledges the request.
        with_shutdown_privilege(|| Ok(()))
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerFailure> {
        use windows_sys::Win32::{
            Foundation::ERROR_PRIVILEGE_NOT_HELD,
            Foundation::GetLastError,
            System::{
                Power::SetSuspendState,
                Shutdown::{ExitWindowsEx, EWX_FORCEIFHUNG, EWX_SHUTDOWN},
            },
        };
        match action {
            PowerAction::Shutdown => with_shutdown_privilege(|| {
                if unsafe { ExitWindowsEx(EWX_SHUTDOWN | EWX_FORCEIFHUNG, 0) } != 0 {
                    Ok(())
                } else if unsafe { GetLastError() } == ERROR_PRIVILEGE_NOT_HELD {
                    Err(PowerFailure::PermissionDenied)
                } else {
                    Err(PowerFailure::Failed)
                }
            }),
            // Suspend to RAM, following the system's own sleep settings.
            PowerAction::Sleep => {
                if unsafe { SetSuspendState(0, 1, 0) } != 0 {
                    Ok(())
                } else {
                    Err(PowerFailure::Failed)
                }
            }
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
    fn preflight(&self, _action: PowerAction) -> Result<(), PowerFailure> {
        if std::path::Path::new("/usr/bin/osascript").exists() {
            Ok(())
        } else {
            Err(PowerFailure::Unsupported)
        }
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerFailure> {
        let script = match action {
            PowerAction::Shutdown => "tell application \"System Events\" to shut down",
            PowerAction::Sleep => "tell application \"System Events\" to sleep",
        };
        match std::process::Command::new("/usr/bin/osascript")
            .args(["-e", script])
            .output()
        {
            Ok(output) if output.status.success() => Ok(()),
            Ok(_) => Err(PowerFailure::Failed),
            Err(_) => Err(PowerFailure::Unsupported),
        }
    }
}

#[cfg(target_os = "linux")]
impl PowerExecutor for SystemPower {
    fn preflight(&self, _action: PowerAction) -> Result<(), PowerFailure> {
        if in_path("loginctl") || in_path("systemctl") {
            Ok(())
        } else {
            Err(PowerFailure::Unsupported)
        }
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerFailure> {
        let (loginctl, systemctl) = match action {
            PowerAction::Shutdown => ("shutdown", "poweroff"),
            // `suspend` follows systemd's sleep configuration.
            PowerAction::Sleep => ("suspend", "suspend"),
        };
        for (program, verb) in [("loginctl", loginctl), ("systemctl", systemctl)] {
            if !in_path(program) {
                continue;
            }
            match std::process::Command::new(program).arg(verb).output() {
                Ok(output) if output.status.success() => return Ok(()),
                Ok(_) => return Err(PowerFailure::Failed),
                Err(_) => continue,
            }
        }
        Err(PowerFailure::Unsupported)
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
    if let Err(failure) = executor.preflight(action) {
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
    use std::time::Duration;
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
}
