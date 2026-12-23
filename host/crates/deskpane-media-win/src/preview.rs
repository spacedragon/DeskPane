//! Positive session and foreground checks in addition to the capture
//! thread's desktop binding and DXGI protected-content checks.

#[cfg(any(windows, test))]
fn safe_foreground(name: &str) -> bool {
    !name.is_empty()
        && !["LockApp.exe", "LogonUI.exe", "consent.exe"]
            .iter()
            .any(|blocked| name.eq_ignore_ascii_case(blocked))
}

#[cfg(windows)]
pub fn unlocked() -> bool {
    use windows::{
        core::PWSTR,
        Win32::{
            Foundation::CloseHandle,
            System::{RemoteDesktop::*, Threading::*},
            UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
        },
    };
    // SAFETY: WTS owns the result until WTSFreeMemory. Check its size and
    // level before reading the union. Never persist the process path.
    unsafe {
        let mut session = 0;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session).is_err()
            || session == 0
            || session != WTSGetActiveConsoleSessionId()
        {
            return false;
        }
        let mut ptr = PWSTR::null();
        let mut bytes = 0;
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session,
            WTSSessionInfoEx,
            &mut ptr,
            &mut bytes,
        )
        .is_err()
            || ptr.is_null()
        {
            return false;
        }
        let unlocked = if bytes as usize >= std::mem::size_of::<WTSINFOEXW>() {
            let info = ptr.0.cast::<WTSINFOEXW>().read_unaligned();
            info.Level == 1 && {
                let state = info.Data.WTSInfoExLevel1;
                state.SessionId == session
                    && state.SessionState == WTSActive
                    && state.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
            }
        } else {
            false
        };
        WTSFreeMemory(ptr.0.cast());
        if !unlocked {
            return false;
        }
        let window = GetForegroundWindow();
        let mut pid = 0;
        if window.is_invalid() || GetWindowThreadProcessId(window, Some(&mut pid)) == 0 || pid == 0
        {
            return false;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(process);
        ok && GetForegroundWindow() == window
            && path
                .get(..len as usize)
                .and_then(|p| String::from_utf16(p).ok())
                .and_then(|name| {
                    name.rsplit_once('\\')
                        .map(|(_, base)| safe_foreground(base))
                })
                == Some(true)
    }
}

#[test]
fn default_desktop_is_insufficient_even_if_wts_reports_unlocked() {
    for process in ["", "lockapp.EXE", "LogonUI.exe", "consent.exe"] {
        assert!(!safe_foreground(process));
    }
    assert!(safe_foreground("explorer.exe"));
}
