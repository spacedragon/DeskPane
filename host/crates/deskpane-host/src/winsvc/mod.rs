//! The Windows service roles of the single DeskPane program: the service in
//! Session 0, the SYSTEM agent and the tray in the console session, and the
//! elevated helper that installs, upgrades and removes the service. The same
//! executable is the application when it is started without a role.

mod agent;
mod audio;
mod clipboard;
mod installer;
mod ipc;
mod service;
mod ui;

use crate::winsvc_model::*;
use crate::local::windows::*;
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

/// Whether `arg`, the first command line argument, selects one of these roles
/// instead of the application.
pub fn is_role(arg: &str) -> bool {
    matches!(
        arg,
        "--service"
            | "--agent"
            | "--tray"
            | "--audio-default"
            | "--install"
            | "--uninstall"
            | "--start"
            | "--stop"
            | "--resume"
    ) || arg.starts_with("--review=")
        || arg.starts_with(ALLOW_TERMINAL)
}

/// Runs the role named on the command line and exits. Roles without a user
/// to tell report nothing, the others show their error.
pub fn main() -> ! {
    if let Err(err) = run() {
        if !matches!(
            std::env::args_os()
                .nth(1)
                .as_deref()
                .and_then(|s| s.to_str()),
            Some("--service" | "--agent" | "--tray" | "--audio-default")
        ) {
            error(&err.to_string());
        }
        std::process::exit(1);
    }
    std::process::exit(0);
}

fn run() -> Result<()> {
    // Do not hold a directory handle on the installation during uninstall,
    // including in the tray and the elevated helper itself.
    std::env::set_current_dir(root()?.parent().ok_or_else(denied)?)?;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() > 1 {
        return Err(denied());
    }
    let role = match args.first() {
        None => "",
        Some(a) => a.to_str().ok_or_else(denied)?,
    };
    match role {
        "--tray" if !is_system()? => ui::run(false),
        "--audio-default" if !is_system()? && std::env::current_exe()? == installed()? => {
            audio::report_default()
        }
        "--service" | "--agent" if is_system()? && std::env::current_exe()? == installed()? => {
            match (role, session()?) {
                ("--service", 0) => service::dispatch(),
                ("--agent", id) if id != 0 && id == unsafe { WTSGetActiveConsoleSessionId() } => {
                    agent::run(id)
                }
                _ => Err(denied()),
            }
        }
        "--install" | "--uninstall" | "--start" | "--stop" if admin() => installer::manage(role),
        "--resume" if admin() && std::env::current_exe()? == installed()? => {
            call(Request::Resume {}).map(drop)
        }
        _ if role.starts_with("--review=")
            && admin()
            && !is_system()?
            && std::env::current_exe()? == installed()? =>
        {
            // The argument only locates a live request. Only the elevated
            // window can send approval, after a click in that window.
            let id = uuid::Uuid::parse_str(&role[9..]).map_err(|_| denied())?;
            ui::review::show(id.to_string(), true)
        }
        _ if admin() && std::env::current_exe()? == installed()? => {
            let id = role
                .strip_prefix(ALLOW_TERMINAL)
                .filter(|id| valid_device_id(id))
                .ok_or_else(denied)?;
            let device = call(Request::Status {})?
                .devices
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| io::Error::other("该设备已取消配对"))?;
            if confirm(&format!("允许设备「{}」打开独立终端？\n该设备可随时以当前登录用户的普通权限运行命令，无需打开桌面。\n设备标识 {}", device.name, device.id)) {
                call(Request::AllowTerminal { id: device.id })?;
            }
            Ok(())
        }
        _ => Err(denied()),
    }
}
