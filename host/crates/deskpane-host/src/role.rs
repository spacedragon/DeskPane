//! What the one DeskPane program runs as. The first command line argument
//! names a role. Without one, or with options of its own, the program is the
//! application. This part is shared by every system. Each system plugs its
//! roles in at `system::run`; today only Windows has any.

use std::ffi::OsString;
use crate::local::{OfferId, Use};

fn offer_role(arg: &str) -> Option<Role> {
    let mut fields = arg.strip_prefix("--replace-code=")?.split(',');
    let mut purpose = || match fields.next()? {
        "Temporary" => Some(Use::Temporary),
        "Pair" => Some(Use::Pair),
        "Legacy" => Some(Use::Legacy),
        _ => None,
    };
    let next = purpose()?;
    let expected = OfferId { purpose: purpose()?, generation: fields.next()?.parse().ok()? };
    let role = Role::ReplaceCode(next, expected);
    (role.argument() == arg).then_some(role)
}


/// Followed by the identity of a paired device. Earlier versions granted
/// these one by one. Now pairing includes them.
const GRANTS: [&str; 3] = ["--allow-gamepad=", "--allow-terminal=", "--allow-file-transfer="];
/// Followed by the identity of a pending pairing request.
pub const REVIEW: &str = "--review=";
/// Followed by the path of the downloaded display driver archive.
pub const DISPLAY_DRIVER: &str = "--display-driver=";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// The application. Its own options are left to it.
    App,
    /// Prints the version and exits.
    Version,
    /// The system service. Windows: the SCM service in Session 0.
    Service,
    /// The Host of the console session, started by the service.
    Agent,
    /// The tray of the logged-in user, started by the service.
    Tray,
    /// Reports the default audio output to the agent.
    AudioDefault,
    /// Installs the service, or updates an installed one.
    Install,
    /// Updates the installed service, and never installs one.
    Upgrade,
    /// The supervisor's verified replacement, launched in Session 0.
    ServiceUpdate,
    Uninstall,
    Start,
    Stop,
    /// Accepts connections again after a pause.
    Resume,
    /// Approval of one pairing request, in a window that only the
    /// administrator's click can confirm.
    Review(String),
    /// Opens the administrator review window. Never grants from argv.
    Generate,
    ReplaceCode(Use, OfferId),
    TemporaryCode,
    PairCode,
    ChangeNumber,
    /// Copies a key for one browser session. The UAC prompt is the consent.
    SessionKey,
    /// The whole argument of a grant that no longer exists. An application of
    /// an earlier version may still ask the installed program for one.
    Grant(String),
    /// Checks and installs the downloaded virtual display driver.
    DisplayDriver(String),
}

impl Role {
    /// The role named by the first argument, without the program name.
    pub fn parse(first: Option<&str>) -> Self {
        let Some(arg) = first else {
            return Self::App;
        };
        match arg {
            "--version" => Self::Version,
            "--service" => Self::Service,
            "--agent" => Self::Agent,
            "--tray" => Self::Tray,
            "--audio-default" => Self::AudioDefault,
            "--install" => Self::Install,
            "--upgrade" => Self::Upgrade,
            "--service-update" => Self::ServiceUpdate,
            "--uninstall" => Self::Uninstall,
            "--start" => Self::Start,
            "--stop" => Self::Stop,
            "--resume" => Self::Resume,
            "--review-visit" => Self::TemporaryCode,
            "--review-pair" => Self::PairCode,
            "--change-number" => Self::ChangeNumber,
            "--review-code" => Self::Generate,
            "--session-key" => Self::SessionKey,
            _ => {
                if let Some(role) = offer_role(arg) {
                    role
                } else if let Some(id) = arg.strip_prefix(REVIEW) {
                    Self::Review(id.into())
                } else if GRANTS.iter().any(|grant| arg.starts_with(grant)) {
                    Self::Grant(arg.into())
                } else if let Some(path) = arg.strip_prefix(DISPLAY_DRIVER) {
                    Self::DisplayDriver(path.into())
                } else {
                    Self::App
                }
            }
        }
    }

    pub fn of_process() -> Self {
        let first: Option<OsString> = std::env::args_os().nth(1);
        // A role is always plain ASCII. Anything else belongs to the application.
        Self::parse(first.as_deref().and_then(|arg| arg.to_str()))
    }

    /// The argument that selects this role.
    pub fn argument(&self) -> String {
        match self {
            Self::App => String::new(),
            Self::Version => "--version".into(),
            Self::Service => "--service".into(),
            Self::Agent => "--agent".into(),
            Self::Tray => "--tray".into(),
            Self::AudioDefault => "--audio-default".into(),
            Self::Install => "--install".into(),
            Self::Upgrade => "--upgrade".into(),
            Self::ServiceUpdate => "--service-update".into(),
            Self::Uninstall => "--uninstall".into(),
            Self::Start => "--start".into(),
            Self::Stop => "--stop".into(),
            Self::Resume => "--resume".into(),
            Self::TemporaryCode => "--review-visit".into(),
            Self::PairCode => "--review-pair".into(),
            Self::ChangeNumber => "--change-number".into(),
            Self::ReplaceCode(next, expected) => format!(
                "--replace-code={next:?},{:?},{}", expected.purpose, expected.generation
            ),
            Self::Generate => "--review-code".into(),
            Self::SessionKey => "--session-key".into(),
            Self::Review(id) => format!("{REVIEW}{id}"),
            Self::Grant(argument) => argument.clone(),
            Self::DisplayDriver(path) => format!("{DISPLAY_DRIVER}{path}"),
        }
    }

    /// Roles that nobody watches. They report errors to no one.
    pub fn unattended(&self) -> bool {
        matches!(
            self,
            Self::Service | Self::Agent | Self::Tray | Self::AudioDefault | Self::ServiceUpdate
        )
    }
}

/// Runs the role of this process and exits, unless it is the application.
/// Call it first in `main`. It returns only for `Role::App`.
pub fn run_unless_app() {
    match Role::of_process() {
        Role::App => {}
        Role::Version => {
            print_version();
            std::process::exit(0);
        }
        role => system::run(role),
    }
}

pub fn print_version() {
    system::attach_console();
    println!("deskpane {}", crate::FULL_VERSION);
}

#[cfg(windows)]
mod system {
    pub fn run(role: super::Role) -> ! {
        crate::winsvc::main(role)
    }

    /// A windows program has no console. Print to the one it was started
    /// from, unless its output is already redirected.
    pub fn attach_console() {
        use windows_sys::Win32::{
            Foundation::INVALID_HANDLE_VALUE,
            System::Console::{AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE},
        };
        unsafe {
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            if out.is_null() || out == INVALID_HANDLE_VALUE {
                AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }
}

#[cfg(not(windows))]
mod system {
    pub fn run(role: super::Role) -> ! {
        eprintln!(
            "deskpane: {} is not available on this system",
            role.argument()
        );
        std::process::exit(2);
    }

    pub fn attach_console() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_has_one_argument() {
        let id = "0f7c4a52-8a6e-4f0e-9d55-5b8f8f4b2a11".to_string();
        for role in [
            Role::Version,
            Role::Service,
            Role::Agent,
            Role::Tray,
            Role::AudioDefault,
            Role::Install,
            Role::Upgrade,
            Role::ServiceUpdate,
            Role::Uninstall,
            Role::Start,
            Role::Stop,
            Role::Resume,
            Role::TemporaryCode,
            Role::PairCode,
            Role::ChangeNumber,
            Role::ReplaceCode(Use::Temporary, OfferId { purpose: Use::Pair, generation: u64::MAX }),
            Role::Generate,
            Role::SessionKey,
            Role::Review(id.clone()),
            Role::Grant(format!("--allow-gamepad={id}")),
            Role::Grant(format!("--allow-terminal={id}")),
            Role::Grant(format!("--allow-file-transfer={id}")),
            Role::DisplayDriver(r"C:\Users\A B\AppData\Local\Temp\x.zip".into()),
        ] {
            assert_eq!(Role::parse(Some(&role.argument())), role);
        }
    }

    #[test]
    fn everything_else_is_the_application() {
        for first in [None, Some("--source"), Some("--connect"), Some("service"), Some("")] {
            assert_eq!(Role::parse(first), Role::App);
        }
        assert!(Role::Service.unattended());
        assert!(!Role::Install.unattended());
    }
}
