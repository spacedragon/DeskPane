use deskpane_i18n as tr;
// A separate, per-request window. Never use the tray's mutable selection or
// command-line arguments as authority to grant a pairing.
use super::*;
use std::time::Instant;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;

const CLASS_NAME: &str = "DeskPane.Host.PairReview.v1";
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
const EXT: u32 = WS_EX_TOPMOST | WS_EX_APPWINDOW;
const WIDTH: i32 = 464;
const HEIGHT: i32 = 328;
struct Review {
    id: String,
    snapshot: Snapshot,
    admin: bool,
    started: Instant,
    attention: Option<Handle>,
    scale: i32,
    elevate: bool,
}
thread_local! {static CURRENT: RefCell<Option<Review>> = const {RefCell::new(None)};}

// A network request must not initiate a Windows consent/password prompt.
// Only a split-token administrator with OS-configured silent consent may
// open the installed admin panel directly. Shell "runas" and the Admin
// pipe still enforce Windows policy; never obtain or duplicate linked tokens.
fn silent_admin() -> bool {
    unsafe {
        let mut t = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t) == 0 {
            return false;
        }
        let Ok(token) = Handle::new(t) else {
            return false;
        };
        let mut kind = 0i32;
        let mut len = 4;
        let mut policy = u32::MAX;
        GetTokenInformation(
            token.0,
            TokenElevationType,
            std::ptr::from_mut(&mut kind).cast(),
            4,
            &mut len,
        ) != 0
            && kind == TokenElevationTypeLimited
            && RegGetValueW(
                HKEY_LOCAL_MACHINE,
                wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System").as_ptr(),
                wide("ConsentPromptBehaviorAdmin").as_ptr(),
                RRF_RT_REG_DWORD,
                null_mut(),
                std::ptr::from_mut(&mut policy).cast(),
                &mut len,
            ) == ERROR_SUCCESS
            && policy == 0
    }
}

// One auto-reset event per request. The launcher holds it while waiting for
// the elevated helper. It can only request attention, never a decision.
fn event_name(id: &str) -> Vec<u16> {
    wide(format!(r"Local\DeskPane.Review.Attention.{id}"))
}

pub(super) fn open(id: String) {
    std::thread::spawn(move || {
        let event = unsafe { CreateEventW(null(), 0, 0, event_name(&id).as_ptr()) };
        let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let Ok(guard) = Handle::new(event) else {
            return;
        };
        if existing {
            unsafe {
                SetEvent(guard.0);
            }
            return;
        }
        if !admin()
            && silent_admin()
            && launch_helper(null_mut(), &Role::Review(id.to_string()).argument()).is_ok()
        {
            return;
        }
        let _ = show(id, admin());
    });
}

fn current(s: &Snapshot, id: &str) -> bool {
    s.enabled && s.approval_seconds > 0 && s.pending.as_ref().is_some_and(|p| p.0 == id)
}

unsafe fn present(hwnd: HWND, requested: bool) {
    // A network request must not take keyboard focus. The tray can explicitly
    // restore and activate the same window, with a fresh click guard.
    EnableWindow(GetDlgItem(hwnd, APPROVE as _), 0);
    CURRENT.with_borrow_mut(|v| v.as_mut().unwrap().started = Instant::now());
    ShowWindow(
        hwnd,
        if requested {
            SW_RESTORE
        } else {
            SW_SHOWNOACTIVATE
        },
    );
    layout(hwnd, GetDpiForWindow(hwnd));
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
    if requested {
        SetForegroundWindow(hwnd);
    }
    let flash = FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as _,
        hwnd,
        dwFlags: FLASHW_TRAY,
        uCount: 5,
        dwTimeout: 0,
    };
    FlashWindowEx(&flash);
}

unsafe fn layout(hwnd: HWND, dpi: u32) {
    let mut monitor: MONITORINFO = zeroed();
    monitor.cbSize = size_of::<MONITORINFO>() as _;
    // Place a new request on the monitor in use, not a remembered launch monitor.
    let foreground = GetForegroundWindow();
    let anchor = if IsWindowVisible(hwnd) == 0 && !foreground.is_null() {
        foreground
    } else {
        hwnd
    };
    if GetMonitorInfoW(
        MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST),
        &mut monitor,
    ) == 0
    {
        return;
    }
    let a = monitor.rcWork;
    let mut border: RECT = zeroed();
    AdjustWindowRectExForDpi(&mut border, STYLE, 0, EXT, dpi);
    let bw = border.right - border.left;
    let bh = border.bottom - border.top;
    let scale = (dpi as i32)
        .min((a.right - a.left - bw) * 96 / WIDTH)
        .min((a.bottom - a.top - bh) * 96 / HEIGHT)
        .max(1);
    CURRENT.with_borrow_mut(|v| v.as_mut().unwrap().scale = scale);
    let px = |n: i32| n * scale / 96;
    let (w, h) = (px(WIDTH) + bw, px(HEIGHT) + bh);
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        (a.left + a.right - w) / 2,
        (a.top + a.bottom - h) / 2,
        w,
        h,
        SWP_NOACTIVATE,
    );
    for (id, x, width) in [(DENY, 24, 154), (APPROVE, 190, 250)] {
        MoveWindow(
            GetDlgItem(hwnd, id as _),
            px(x),
            px(262),
            px(width),
            px(44),
            1,
        );
    }
    InvalidateRect(hwnd, null(), 1);
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    CURRENT.with_borrow(|v| {
        let v = v.as_ref().unwrap();
        let s = &v.snapshot;
        let px = |n: i32| n * v.scale / 96;
        let mut area = zeroed();
        GetClientRect(hwnd, &mut area);
        FillRect(dc, &area, GetSysColorBrush(COLOR_WINDOW));
        let line = |y, h, string: &str, size, color, style| {
            text(
                dc,
                RECT {
                    left: px(24),
                    top: px(y),
                    right: px(440),
                    bottom: px(y + h),
                },
                string,
                px(size),
                color,
                style,
            )
        };
        line(16, 32, tr::review_title(), 20, INK, 1);
        if let Some((_, name)) = &s.pending {
            line(56, 26, &tr::request_device(name), 16, INK, 1);
        }
        line(
            84,
            22,
            &tr::device_id(s.peer_key.as_deref().unwrap_or(tr::legacy_code())),
            13,
            MUTED,
            0,
        );
        if let Some(tag) = &s.comparison {
            line(110, 42, &tr::verification_code(tag), 23, BLUE, 1);
            line(
                151,
                23,
                tr::verify_warning(),
                14,
                INK,
                0,
            );
        } else {
            line(
                115,
                48,
                tr::verified_code(),
                15,
                BLUE,
                1,
            );
        }
        line(
            181,
            24,
            tr::all_users(),
            14,
            RED,
            0,
        );
        line(
            205,
            22,
            tr::remember_device(),
            14,
            MUTED,
            0,
        );
        line(
            229,
            22,
            &tr::expires_auto(s.approval_seconds),
            13,
            MUTED,
            0,
        );
    });
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => paint(hwnd),
        WM_DPICHANGED => layout(hwnd, (w & 0xffff) as _),
        WM_DRAWITEM if l != 0 => {
            let d = &*(l as *const DRAWITEMSTRUCT);
            if d.CtlID as usize != APPROVE && d.CtlID as usize != DENY {
                return 0;
            }
            let (scale, elevated) = CURRENT.with_borrow(|v| {
                let v = v.as_ref().unwrap();
                (v.scale, v.admin)
            });
            let allow = d.CtlID as usize == APPROVE;
            let (bg, fg) = if d.itemState & ODS_DISABLED != 0 {
                (0xf4f4f5, MUTED)
            } else if d.itemState & ODS_SELECTED != 0 {
                (INK, WHITE)
            } else if allow {
                (BLUE, WHITE)
            } else {
                (WHITE, RED)
            };
            card(d.hDC, d.rcItem, bg, BORDER, scale / 8);
            let name = if !allow {
                tr::deny()
            } else if elevated {
                tr::allow_pairing()
            } else {
                tr::review_admin()
            };
            text(d.hDC, d.rcItem, name, 16 * scale / 96, fg, 3);
            return 1;
        }
        WM_TIMER => {
            let id = CURRENT.with_borrow(|v| v.as_ref().unwrap().id.clone());
            let requested = CURRENT.with_borrow(|v| {
                v.as_ref()
                    .unwrap()
                    .attention
                    .as_ref()
                    .is_some_and(|e| WaitForSingleObject(e.0, 0) == WAIT_OBJECT_0)
            });
            let request = if IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 {
                Request::Review { id: id.clone() }
            } else {
                Request::Status {}
            };
            match call(request) {
                Ok(s) if current(&s, &id) => {
                    let ready = CURRENT.with_borrow_mut(|v| {
                        let v = v.as_mut().unwrap();
                        v.snapshot = s;
                        v.started.elapsed() >= Duration::from_millis(600)
                    });
                    if requested {
                        present(hwnd, true);
                    } else if ready {
                        EnableWindow(GetDlgItem(hwnd, APPROVE as _), 1);
                    }
                    InvalidateRect(hwnd, null(), 0);
                }
                _ => {
                    DestroyWindow(hwnd);
                }
            }
        }
        WM_CLOSE | WM_COMMAND => {
            let action = w & 0xffff;
            if msg == WM_COMMAND
                && (w >> 16 != BN_CLICKED as usize
                    || !matches!(action, APPROVE | DENY)
                    || l == 0
                    || l as HWND != GetDlgItem(hwnd, action as _))
            {
                return 0;
            }
            let (id, admin, ready) = CURRENT.with_borrow(|v| {
                let v = v.as_ref().unwrap();
                (
                    v.id.clone(),
                    v.admin,
                    v.started.elapsed() >= Duration::from_millis(600),
                )
            });
            let allow = msg == WM_COMMAND && action == APPROVE;
            if allow
                && (!ready
                    || IsIconic(hwnd) != 0
                    || IsWindowVisible(hwnd) == 0
                    || GetForegroundWindow() != hwnd
                    || windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(l as HWND)
                        == 0)
            {
                return 0;
            }
            if allow && !admin {
                CURRENT.with_borrow_mut(|v| v.as_mut().unwrap().elevate = true);
            } else {
                let request = if allow {
                    Request::Approve { id }
                } else {
                    Request::Deny { id }
                };
                let _ = call(request);
            }
            DestroyWindow(hwnd);
        }
        WM_DESTROY => PostQuitMessage(0),
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

unsafe fn create() -> Result<HWND> {
    let class = wide(CLASS_NAME);
    let module = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        lpszClassName: class.as_ptr(),
        hInstance: module,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err(io::Error::last_os_error());
    }
    let hwnd = CreateWindowExW(
        EXT,
        class.as_ptr(),
        wide(tr::pair_request_title()).as_ptr(),
        STYLE,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        WIDTH,
        HEIGHT,
        null_mut(),
        null_mut(),
        module,
        null(),
    );
    if hwnd.is_null() {
        return Err(io::Error::last_os_error());
    }
    let elevated = CURRENT.with_borrow(|v| v.as_ref().unwrap().admin);
    for (id, name) in [
        (DENY, tr::deny()),
        (
            APPROVE,
            if elevated {
                tr::allow_pairing()
            } else {
                tr::review_admin()
            },
        ),
    ] {
        let button = CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide(name).as_ptr(),
            WS_CHILD
                | WS_VISIBLE
                | BS_OWNERDRAW as u32
                | if id == APPROVE { WS_DISABLED } else { 0 },
            0,
            0,
            0,
            0,
            hwnd,
            id as _,
            module,
            null(),
        );
        if button.is_null() {
            DestroyWindow(hwnd);
            return Err(denied());
        }
    }
    layout(hwnd, GetDpiForWindow(hwnd));
    Ok(hwnd)
}

pub(in crate::winsvc) fn show(id: String, elevated: bool) -> Result<()> {
    let snapshot = call(Request::Status {})?;
    if !current(&snapshot, &id) {
        return Ok(());
    }
    CURRENT.with_borrow_mut(|v| {
        *v = Some(Review {
            id: id.clone(),
            snapshot,
            admin: elevated,
            started: Instant::now(),
            attention: unsafe {
                Handle::new(OpenEventW(
                    SYNCHRONIZATION_SYNCHRONIZE,
                    0,
                    event_name(&id).as_ptr(),
                ))
                .ok()
            },
            scale: 96,
            elevate: false,
        })
    });
    unsafe {
        let hwnd = create()?;
        if SetTimer(hwnd, 1, 400, None) == 0 {
            DestroyWindow(hwnd);
            return Err(denied());
        }
        present(hwnd, false);
        let mut msg = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            // No default button, dialog accelerators or implicit Enter.
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if CURRENT.with_borrow_mut(|v| v.take().unwrap().elevate) {
        launch_helper(null_mut(), &Role::Review(id.to_string()).argument())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hidden_review_geometry_and_stale_requests() {
        let s = Snapshot {
            enabled: true,
            approval_seconds: 30,
            pending: Some(("fake".into(), "Sample device".repeat(12))),
            comparison: Some("ABCD 1234".into()),
            ..Snapshot::default()
        };
        assert!(current(&s, "fake"));
        assert!(!current(&s, "changed"));
        assert!(!current(
            &Snapshot {
                approval_seconds: 0,
                ..s.clone()
            },
            "fake"
        ));
        assert!(!current(
            &Snapshot {
                enabled: false,
                ..s.clone()
            },
            "fake"
        ));
        CURRENT.with_borrow_mut(|v| {
            *v = Some(Review {
                id: "fake".into(),
                snapshot: s,
                admin: true,
                started: Instant::now(),
                attention: None,
                scale: 96,
                elevate: false,
            })
        });
        unsafe {
            // No timer, ShowWindow, IPC, simulated input, or running service.
            let hwnd = create().unwrap();
            assert_eq!(IsWindowVisible(hwnd), 0);
            assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST, 0);
            for dpi in [96, 120, 144, 192, 240, 288] {
                layout(hwnd, dpi);
                let mut client = zeroed();
                assert_ne!(GetClientRect(hwnd, &mut client), 0);
                let mut edge = 0;
                for id in [DENY, APPROVE] {
                    let button = GetDlgItem(hwnd, id as _);
                    assert!(!button.is_null());
                    let style = GetWindowLongW(button, GWL_STYLE) as u32;
                    assert_ne!(style & WS_VISIBLE, 0);
                    assert_eq!(style & WS_DISABLED != 0, id == APPROVE);
                    let mut r: RECT = zeroed();
                    assert_ne!(GetWindowRect(button, &mut r), 0);
                    MapWindowPoints(null_mut(), hwnd, std::ptr::from_mut(&mut r).cast(), 2);
                    assert!(
                        r.left > edge
                            && r.right <= client.right
                            && r.bottom <= client.bottom
                            && r.top > 0
                            && r.bottom - r.top >= 30
                    );
                    edge = r.right;
                }
                println!(
                    "hidden window dpi={dpi} client={}x{} buttons=2",
                    client.right, client.bottom
                );
            }
            DestroyWindow(hwnd);
        }
    }
}
