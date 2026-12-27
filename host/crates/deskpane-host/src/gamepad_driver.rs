//! Local Windows UI only. This operation has no service or network request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    Missing,
    Installed,
    Restart,
    Cancelled,
    Failed,
    Unknown,
}

impl Driver {
    pub fn can_install(self) -> bool {
        matches!(self, Self::Missing | Self::Failed | Self::Cancelled)
    }

    fn after_setup(code: Option<i32>, detected: Self) -> Self {
        match code {
            Some(3010) => Self::Restart,
            Some(0) if detected == Self::Installed => Self::Installed,
            Some(1223 | 1602) => Self::Cancelled,
            _ => Self::Failed,
        }
    }

    /// Keep actionable feedback across refreshes until Windows changes state.
    pub fn refreshed(self, detected: Self) -> Self {
        match (self, detected) {
            (Self::Restart, _) | (Self::Failed | Self::Cancelled, Self::Missing) => self,
            _ => detected,
        }
    }
}

#[cfg(windows)]
pub use windows::{detect, install};

#[cfg(windows)]
mod windows {
    use super::Driver;
    use crate::local::windows::wide;
    use std::ffi::OsString;
    use std::os::windows::{ffi::OsStringExt, process::CommandExt};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::{
            Registry::{HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW},
            SystemInformation::GetSystemDirectoryW,
            Threading::CREATE_NO_WINDOW,
        },
    };

    pub fn detect() -> Driver {
        let service = wide(r"SYSTEM\CurrentControlSet\Services\ViGEmBus");
        let mut key = std::ptr::null_mut();
        // SAFETY: the key name is nul-terminated and the output lives through the call.
        match unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, service.as_ptr(), 0, KEY_READ, &mut key) }
        {
            ERROR_SUCCESS => {
                // SAFETY: we own this handle only on success.
                unsafe { RegCloseKey(key) };
                Driver::Installed
            }
            ERROR_FILE_NOT_FOUND => Driver::Missing,
            _ => Driver::Unknown,
        }
    }

    pub fn install() -> Driver {
        let current = detect();
        if current != Driver::Missing {
            return current;
        }
        let mut buf = [0u16; 512];
        // SAFETY: size is the buffer capacity in UTF-16 code units.
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as _) } as usize;
        if n == 0 || n >= buf.len() {
            return Driver::Failed;
        }
        // Embed the pinned helper. Never search PATH or execute a sibling script.
        let system = PathBuf::from(OsString::from_wide(&buf[..n]));
        let status = Command::new(system.join(r"WindowsPowerShell\v1.0\powershell.exe"))
            .current_dir(system)
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg(include_str!(
                "../../../../scripts/install-gamepad-driver.ps1"
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        Driver::after_setup(status.ok().and_then(|s| s.code()), detect())
    }
}

#[cfg(test)]
mod tests {
    use super::Driver::{self, *};

    #[test]
    fn success_requires_windows_to_report_the_driver() {
        assert_eq!(Driver::after_setup(Some(0), Installed), Installed);
        for state in [Missing, Unknown] {
            assert_eq!(Driver::after_setup(Some(0), state), Failed);
        }
        for code in [None, Some(1), Some(1603)] {
            assert_eq!(Driver::after_setup(code, Installed), Failed);
        }
    }

    #[test]
    fn cancellation_allows_retry_but_reboot_and_detection_errors_do_not() {
        for code in [1223, 1602] {
            let result = Driver::after_setup(Some(code), Missing);
            assert_eq!(result.refreshed(Missing), Cancelled);
            assert!(result.can_install());
            assert_eq!(result.refreshed(Installed), Installed);
        }
        let result = Driver::after_setup(Some(3010), Missing);
        assert_eq!(result.refreshed(Installed), Restart);
        for state in [result, Installed, Unknown] {
            assert!(!state.can_install());
        }
        assert!(Failed.refreshed(Missing).can_install());
    }
}
