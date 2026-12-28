//! The Windows service roles of the single DeskPane program: the service in
//! Session 0, the SYSTEM agent and the tray in the console session, and the
//! elevated helper that installs, upgrades and removes the service. The same
//! executable is the application when it is started without a role.

use deskpane_i18n as tr;
mod agent;
mod audio;
mod clipboard;
mod installer;
mod ipc;
mod service;
mod update;
pub use update::handoff_update;
mod ui;
pub(crate) use ui::bar;

use crate::local::windows::*;
use crate::role::Role;
use crate::winsvc_model::*;
use std::{
    ffi::OsString,
    io,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr::{null, null_mut},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::*,
    System::{RemoteDesktop::*, Threading::*},
    UI::{Shell::*, WindowsAndMessaging::*},
};

const SERVICE_PORT: &str = env!("DESKPANE_SERVICE_PORT");
const TITLE: &str = "DeskPane";
type Result<T> = io::Result<T>;

fn admin() -> bool {
    unsafe { administrator_member(null_mut()) }
}

/// The running executable is also the installer.
fn launch_helper(parent: HWND, role: &str) -> Result<()> {
    elevate(parent, role, &std::env::current_exe()?)
}

pub fn error(msg: &str) {
    if session().unwrap_or(0) == 0 {
        return;
    }
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(msg).as_ptr(),
            wide(TITLE).as_ptr(),
            MB_ICONERROR,
        );
    }
}

fn notice(msg: &str) {
    if session().unwrap_or(0) == 0 {
        return;
    }
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(msg).as_ptr(),
            wide(TITLE).as_ptr(),
            MB_ICONINFORMATION,
        );
    }
}

fn confirm(msg: &str) -> bool {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(msg).as_ptr(),
            wide(TITLE).as_ptr(),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND,
        ) == IDYES
    }
}

/// Runs a role of the service and exits. Roles that nobody watches report
/// nothing, the others show their error.
pub fn main(role: Role) -> ! {
    // Only interactive roles read the user's preferences. The service and its
    // agent run as LocalSystem and exchange language-neutral data.
    if !matches!(role, Role::Service | Role::Agent | Role::AudioDefault | Role::ServiceUpdate) {
        let profile = std::env::var_os("DESKPANE_PROFILE_DIR")
            .filter(|p| !p.is_empty()).map(PathBuf::from)
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("DeskPane/Client")));
        let language = profile.and_then(|p| std::fs::read(p.join("client_prefs.json")).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|v| v["language"].as_str().map(String::from));
        tr::initialize(language.as_deref().unwrap_or_default());
    }
    if let Err(err) = run(&role) {
        if !role.unattended() {
            error(&err.to_string());
        }
        std::process::exit(1);
    }
    std::process::exit(0);
}

fn run(role: &Role) -> Result<()> {
    // Do not hold a directory handle on the installation during uninstall,
    // including in the tray and the elevated helper itself.
    std::env::set_current_dir(root()?.parent().ok_or_else(denied)?)?;
    // A role is the only argument.
    if std::env::args_os().len() != 2 {
        return Err(denied());
    }
    let installed_program = || -> Result<bool> { Ok(std::env::current_exe()? == installed()?) };
    match role {
        Role::Tray if !is_system()? => ui::run(false),
        Role::AudioDefault if !is_system()? && installed_program()? => audio::report_default(),
        Role::Service | Role::Agent if is_system()? && installed_program()? => {
            match (role, session()?) {
                (Role::Service, 0) => service::dispatch(),
                (Role::Agent, id) if id != 0 && id == unsafe { WTSGetActiveConsoleSessionId() } => {
                    agent::run(id)
                }
                _ => Err(denied()),
            }
        }
        Role::ServiceUpdate if is_system()? && session()? == 0 => installer::manage(role),
        Role::Install | Role::Upgrade | Role::Uninstall | Role::Start | Role::Stop if admin() => {
            installer::manage(role)
        }
        Role::Resume if admin() && installed_program()? => call(Request::Resume {}).map(drop),
        Role::Review(id) if admin() && !is_system()? && installed_program()? => {
            // The argument only locates a live request. Only the elevated
            // window can send approval, after a click in that window.
            let id = uuid::Uuid::parse_str(id).map_err(|_| denied())?;
            ui::review::show(Some(id.to_string()), true)
        }
        Role::ReplaceCode(purpose, expected) if admin() && !is_system()? && installed_program()? => {
            ui::review::show_code(*purpose, Some(*expected))
        }
        Role::Generate | Role::TemporaryCode | Role::PairCode
            if admin() && !is_system()? && installed_program()? => {
            let purpose = match role {
                Role::TemporaryCode => Use::Temporary,
                Role::PairCode => Use::Pair,
                _ => Use::Legacy,
            };
            ui::review::show_code(purpose, None)
        }
        Role::ChangeNumber if admin() && !is_system()? && installed_program()? => {
            if confirm(tr::number_effect()) { call(Request::ChangeNumber {})?; }
            Ok(())
        }
        Role::SessionKey if admin() && !is_system()? && installed_program()? => {
            crate::local::windows::copy_session_key()
        }
        Role::DisplayDriver(path) if admin() && installed_program()? => {
            use crate::display_driver::windows as driver;
            // The application turns the code into a message.
            let outcome = if path == driver::REUSE_ARGUMENT {
                driver::run_reuse()
            } else if path == driver::REPAIR_ARGUMENT {
                driver::run_repair()
            } else if driver::valid_archive_argument(path) {
                driver::run_install(std::path::Path::new(path))
            } else {
                return Err(denied());
            };
            std::process::exit(outcome.code() as i32)
        }
        Role::Grant(_) => {
            notice(tr::pairing_covers_everything());
            Ok(())
        }
        _ => Err(denied()),
    }
}
