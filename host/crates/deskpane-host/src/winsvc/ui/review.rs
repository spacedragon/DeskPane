use deskpane_i18n as tr;
// A separate, per-request window. Never use the tray's mutable selection or
// command-line arguments as authority to grant a pairing.
use super::*;
use std::time::Instant;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;

const CLASS_NAME: &str = "DeskPane.Host.PairReview.v1";
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
const EXT: u32 = WS_EX_TOPMOST | WS_EX_APPWINDOW;
const WIDTH: i32 = 512;
const HEIGHT: i32 = 328;
const MARGIN: i32 = 24;
const DENY_RIGHT: i32 = 178;
const APPROVE_LEFT: i32 = 190;
const BUTTON_HEIGHT: i32 = 44;
const BUTTON_BOTTOM: i32 = 22;
struct Review {
    // None is an elevated request to issue a new code.
    id: Option<String>,
    purpose: Use,
    expected: Option<OfferId>,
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
        let _ = show(Some(id), admin());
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
    let available = a.bottom - a.top - bh;
    let mut scale = (dpi as i32)
        .min((a.right - a.left - bw) * 96 / WIDTH)
        .min(available * 96 / HEIGHT)
        .max(1);
    // Measure with the same fonts and wrapping as WM_PAINT. A wrapped warning
    // pushes the buttons down, even if Windows substitutes a different font.
    let dc = GetDC(hwnd);
    let (buttons, height) = CURRENT.with_borrow_mut(|v| {
        let v = v.as_mut().unwrap();
        loop {
            let buttons = content(dc, v, scale, false);
            let height = buttons + (BUTTON_HEIGHT + BUTTON_BOTTOM) * scale / 96;
            if height <= available || scale == 1 {
                v.scale = scale;
                break (buttons, height);
            }
            scale = (scale * available / height).clamp(1, scale - 1);
        }
    });
    ReleaseDC(hwnd, dc);
    let px = |n: i32| n * scale / 96;
    let (w, h) = (px(WIDTH) + bw, height + bh);
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        (a.left + a.right - w) / 2,
        (a.top + a.bottom - h) / 2,
        w,
        h,
        SWP_NOACTIVATE,
    );
    for (id, x, right) in [
        (DENY, MARGIN, DENY_RIGHT),
        (APPROVE, APPROVE_LEFT, WIDTH - MARGIN),
    ] {
        MoveWindow(
            GetDlgItem(hwnd, id as _),
            px(x),
            buttons,
            px(right) - px(x),
            px(BUTTON_HEIGHT),
            1,
        );
    }
    InvalidateRect(hwnd, null(), 1);
}

unsafe fn review_font(size: i32, bold: bool) -> HFONT {
    let face = match tr::current() {
        tr::Language::Traditional => "Microsoft JhengHei UI",
        tr::Language::Simplified => "Microsoft YaHei UI",
        tr::Language::English => "Segoe UI",
    };
    CreateFontW(
        -size,
        0,
        0,
        0,
        if bold { 600 } else { 400 },
        0,
        0,
        0,
        DEFAULT_CHARSET as _,
        0,
        0,
        CLEARTYPE_QUALITY as _,
        0,
        wide(face).as_ptr(),
    )
}

pub(super) unsafe fn paragraph(
    dc: HDC,
    mut r: RECT,
    value: &str,
    size: i32,
    color: u32,
    bold: bool,
    draw: bool,
) -> i32 {
    let font = review_font(size, bold);
    let old = SelectObject(dc, font);
    let value = wide(value);
    let flags = DT_WORDBREAK | DT_NOPREFIX;
    let mut measured = r;
    DrawTextW(dc, value.as_ptr(), -1, &mut measured, flags | DT_CALCRECT);
    r.bottom = r.bottom.max(measured.bottom);
    if draw {
        r.top += (r.bottom - measured.bottom) / 2;
        SetTextColor(dc, rgb(color));
        SetBkMode(dc, TRANSPARENT as _);
        DrawTextW(dc, value.as_ptr(), -1, &mut r, flags);
    }
    SelectObject(dc, old);
    DeleteObject(font);
    r.bottom
}

// Keep trusted text complete. Only the remote device name may be ellipsized.
unsafe fn content(dc: HDC, review: &Review, scale: i32, draw: bool) -> i32 {
    let s = &review.snapshot;
    let px = |n: i32| n * scale / 96;
    let bounds = |top, height| RECT {
        left: px(MARGIN),
        top,
        right: px(WIDTH - MARGIN),
        bottom: top + px(height),
    };
    let row = |top, height, value: &str, size, color, bold| {
        paragraph(dc, bounds(top, height), value, px(size), color, bold, draw)
    };
    if review.id.is_none() {
        let mut y = row(px(16), 32, review.purpose.title(), 20, INK, true);
        let warning = if review.purpose == Use::Temporary { tr::temporary_hint() } else { tr::service_code_warning() };
        y = row(y + px(12), 48, warning, 16, RED, true);
        if s.code.is_none() {
            y = row(y + px(8), 24, tr::replace_offer(), 15, INK, false);
        }
        if let Some(code) = s.display_code() {
            if let Some(number) = s.access.as_ref().and_then(|a| a.number.as_deref()) {
                y = row(y + px(4), 24, number, 18, INK, false);
            }
            y = row(y + px(8), 44, &code, 30, BLUE, true);
            y = row(
                y,
                24,
                &tr::expires_in(s.seconds / 60, s.seconds % 60),
                14,
                MUTED,
                false,
            );
        }
        return y + px(18);
    }
    let mut y = row(px(16), 32, tr::review_title(), 20, INK, true) + px(8);
    if draw {
        if let Some((_, name)) = &s.pending {
            text(dc, bounds(y, 26), &tr::request_device(name), px(16), INK, 1);
        }
    }
    y = row(
        y + px(28),
        22,
        &tr::device_id(s.peer_key.as_deref().unwrap_or(tr::legacy_code())),
        13,
        MUTED,
        false,
    ) + px(4);
    y = if let Some(tag) = &s.comparison {
        let end = row(y, 42, &tr::verification_code(tag), 23, BLUE, true);
        row(end, 23, tr::verify_warning(), 14, INK, false)
    } else {
        row(y, 65, tr::verified_code(), 15, BLUE, true)
    };
    y = row(y + px(6), 24, tr::pairing_is_trust(), 14, INK, false);
    y = row(y, 24, tr::all_users(), 14, RED, false);
    y = row(y, 22, tr::remember_device(), 14, MUTED, false);
    y = row(
        y + px(2),
        22,
        &tr::expires_auto(s.approval_seconds),
        13,
        MUTED,
        false,
    );
    y + px(11)
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut area = zeroed();
    GetClientRect(hwnd, &mut area);
    FillRect(dc, &area, GetSysColorBrush(COLOR_WINDOW));
    CURRENT.with_borrow(|v| {
        let v = v.as_ref().unwrap();
        content(dc, v, v.scale, true);
    });
    EndPaint(hwnd, &ps);
}

fn button_text(allow: bool) -> &'static str {
    CURRENT.with_borrow(|slot| {
        let v = slot.as_ref().unwrap();
        match (v.id.is_some(), allow) {
            (false, false) => tr::close(),
            (false, true) if v.snapshot.code.is_some() => tr::copy_pairing_info(),
            (false, true) if v.purpose == Use::Legacy => tr::make_digits(),
            (false, true) => tr::make_code(),
            (true, false) => tr::deny(),
            (true, true) if v.admin => tr::allow_pairing(),
            (true, true) => tr::review_admin(),
        }
    })
}

const CHECKED: u32 = WM_APP + 30;
const COPIED: u32 = WM_APP + 31;
thread_local! {
    static CHECK: RefCell<TrayPoll<Result<Snapshot>>> = const { RefCell::new(TrayPoll::new()) };
    static CLOSE_AFTER_COPY: Cell<bool> = const { Cell::new(false) };
    static COPYING: Cell<bool> = const { Cell::new(false) };
    static ATTENTION: Cell<bool> = const { Cell::new(false) };
}

unsafe fn check(hwnd: HWND) {
    if COPYING.get() || CHECK.with_borrow(TrayPoll::pending) { return; }
    let request = CURRENT.with_borrow(|review| {
        let review = review.as_ref().unwrap();
        match &review.id {
            Some(id) if IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 =>
                Request::Review { id: id.clone() },
            None if review.snapshot.code.is_some() => Request::PrivateStatus {},
            None => Request::AccessStatus {},
            _ => Request::Status {},
        }
    });
    let target = hwnd as usize;
    CHECK.with_borrow_mut(|poll| poll.start(move || call(request), move || {
        PostMessageW(target as HWND, CHECKED, 0, 0);
    }));
}

unsafe fn copy_displayed(hwnd: HWND, shown: Snapshot) {
    copy_displayed_with(hwnd, shown, call, |owner, text, private| copy(owner, text, private));
}

unsafe fn copy_displayed_with(
    hwnd: HWND,
    shown: Snapshot,
    query: impl FnOnce(Request) -> Result<Snapshot> + Send + 'static,
    write: impl FnOnce(HWND, String, bool) -> Result<()> + Send + 'static,
) {
    if COPYING.get() { return; }
    let mut link = false;
    if shown.access.as_ref().is_some_and(AccessPanel::link_available) {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, 0, 1, wide(tr::copy_invite()).as_ptr());
        AppendMenuW(menu, 0, 2, wide(tr::copy_link()).as_ptr());
        let mut point = zeroed();
        GetCursorPos(&mut point);
        let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY,
            point.x, point.y, 0, hwnd, null());
        DestroyMenu(menu);
        if choice == 0 || IsWindow(hwnd) == 0 { return; }
        link = choice == 2;
    }
    COPYING.set(true);
    CHECK.with_borrow_mut(TrayPoll::invalidate);
    EnableWindow(GetDlgItem(hwnd, APPROVE as _), 0);
    let target = hwnd as usize;
    std::thread::spawn(move || {
        let status = match query(Request::PrivateStatus {}) {
            Ok(latest) => match shown.selected_copy(&latest, link, false) {
                Some(text) => usize::from(write(target as HWND, text, true).is_err()),
                None => 2,
            },
            Err(_) => 1,
        };
        PostMessageW(target as HWND, COPIED, status, 0);
    });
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
            let scale = CURRENT.with_borrow(|v| v.as_ref().unwrap().scale);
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
            let name = button_text(allow);
            text(d.hDC, d.rcItem, name, 16 * scale / 96, fg, 3);
            return 1;
        }
        WM_TIMER => {
            let attention = CURRENT.with_borrow(|v| v.as_ref().unwrap().attention.as_ref()
                .is_some_and(|e| WaitForSingleObject(e.0, 0) == WAIT_OBJECT_0));
            if attention { ATTENTION.set(true); }
            check(hwnd);
        }
        COPIED => {
            COPYING.set(false);
            if CLOSE_AFTER_COPY.take() {
                DestroyWindow(hwnd);
                return 0;
            }
            if w != 0 { error(if w == 2 { tr::menu_changed() } else { tr::copy_failed() }); }
            check(hwnd);
        }
        CHECKED => {
            let Some(reply) = CHECK.with_borrow_mut(TrayPoll::take) else { return 0 };
            let requested = ATTENTION.take();
            let live = |s: &Snapshot| CURRENT.with_borrow(|v| {
                let v = v.as_ref().unwrap();
                match &v.id {
                    Some(id) => current(s, id),
                    None => v.snapshot.review_current(s),
                }
            });
            match reply {
                Ok(s) if live(&s) => {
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
            if COPYING.get() {
                if msg == WM_CLOSE || action == DENY { CLOSE_AFTER_COPY.set(true); }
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
            let Some(id) = id else {
                if allow && admin {
                    let (shown, purpose, expected) = CURRENT.with_borrow(|v| {
                        let v = v.as_ref().unwrap();
                        (v.snapshot.clone(), v.purpose, v.expected)
                    });
                    if shown.code.is_some() {
                        copy_displayed(hwnd, shown);
                        return 0;
                    } else {
                        CHECK.with_borrow_mut(TrayPoll::invalidate);
                        let Some(request) = shown.review_request(purpose, expected) else {
                            error(tr::menu_changed());
                            DestroyWindow(hwnd);
                            return 0;
                        };
                        let s = match call(request) {
                            Ok(s) => s,
                            Err(e) => {
                                if e.kind() == std::io::ErrorKind::WouldBlock {
                                    error(&e.to_string());
                                } else {
                                    error(tr::code_unavailable());
                                }
                                DestroyWindow(hwnd);
                                return 0;
                            }
                        };
                        if let Some(seconds) = s.retry_seconds.filter(|_| purpose == Use::Legacy) {
                            error(&tr::code_retry(seconds));
                            DestroyWindow(hwnd);
                            return 0;
                        }
                        CURRENT.with_borrow_mut(|v| v.as_mut().unwrap().snapshot = s);
                        SetWindowTextW(l as HWND, wide(button_text(true)).as_ptr());
                        // A second click must not accidentally copy the secret.
                        present(hwnd, true);
                        return 0;
                    }
                }
                DestroyWindow(hwnd);
                return 0;
            };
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
        wide(CURRENT.with_borrow(|v| {
            if v.as_ref().unwrap().id.is_none() {
                tr::pair_new_device()
            } else {
                tr::pair_request_title()
            }
        }))
        .as_ptr(),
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
    for (id, name) in [(DENY, button_text(false)), (APPROVE, button_text(true))] {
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

pub(in crate::winsvc) fn show_code(purpose: Use, expected: Option<OfferId>) -> Result<()> {
    show_review(None, true, purpose, expected)
}

pub(in crate::winsvc) fn show(id: Option<String>, elevated: bool) -> Result<()> {
    show_review(id, elevated, Use::Legacy, None)
}

fn show_review(id: Option<String>, elevated: bool, purpose: Use, expected: Option<OfferId>) -> Result<()> {
    // Older launchers supply no offer. Query the public panel before
    // approval so the first private refresh uses the same service schema.
    let snapshot = call(if id.is_none() { Request::AccessStatus {} } else { Request::Status {} })?;
    if !match &id {
        Some(id) => current(&snapshot, id),
        None => elevated && snapshot.enabled && snapshot.code.is_none(),
    } {
        return Ok(());
    }
    CURRENT.with_borrow_mut(|v| {
        *v = Some(Review {
            id: id.clone(),
            purpose,
            expected,
            snapshot,
            admin: elevated,
            started: Instant::now(),
            attention: id.as_deref().and_then(|id| unsafe {
                Handle::new(OpenEventW(
                    SYNCHRONIZATION_SYNCHRONIZE,
                    0,
                    event_name(id).as_ptr(),
                ))
                .ok()
            }),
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
        present(hwnd, id.is_none());
        let mut msg = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            // No default button, dialog accelerators or implicit Enter.
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if CURRENT.with_borrow_mut(|v| v.take().unwrap().elevate) {
        launch_helper(null_mut(), &Role::Review(id.ok_or_else(denied)?).argument())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn localized_review_text_fits() {
        // The UI language is process-wide. Do not change it for unrelated tests.
        const LANG: &str = "DESKPANE_TEST_REVIEW_LANGUAGE";
        let Ok(language) = std::env::var(LANG) else {
            for tag in ["en", "zh-Hans", "zh-Hant"] {
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .arg("winsvc::ui::review::tests::localized_review_text_fits")
                    .args(["--exact", "--nocapture"])
                    .env(LANG, tag)
                    .status()
                    .unwrap();
                assert!(status.success(), "{tag}");
            }
            return;
        };
        tr::initialize(&language);
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            assert!(!dc.is_null());
            for dpi in [96, 120, 144, 192] {
                let px = |n: i32| n * dpi / 96;
                let body = WIDTH - 2 * MARGIN;
                let deny = DENY_RIGHT - MARGIN - 16;
                let allow = WIDTH - MARGIN - APPROVE_LEFT - 16;
                for (label, size, bold, width, height) in [
                    (tr::review_title(), 20, true, body, 32),
                    (tr::all_users(), 14, false, body, 24),
                    (tr::verified_code(), 15, true, body, 65),
                    (tr::verify_warning(), 14, false, body, 23),
                    (tr::remember_device(), 14, false, body, 22),
                    (tr::deny(), 16, true, deny, BUTTON_HEIGHT),
                    (tr::generate_code(), 16, true, allow, BUTTON_HEIGHT),
                    (tr::copy_pairing_info(), 16, true, allow, BUTTON_HEIGHT),
                    (tr::review_admin(), 16, true, allow, BUTTON_HEIGHT),
                    (tr::allow_pairing(), 16, true, allow, BUTTON_HEIGHT),
                ] {
                    let font = review_font(px(size), bold);
                    assert!(!font.is_null());
                    let old = SelectObject(dc, font);
                    let mut r: RECT = zeroed();
                    DrawTextW(
                        dc,
                        wide(label).as_ptr(),
                        -1,
                        &mut r,
                        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
                    );
                    SelectObject(dc, old);
                    DeleteObject(font);
                    assert!(
                        r.right > 0 && r.right <= px(width) && r.bottom <= px(height),
                        "{language} {dpi} DPI: {label} {}x{} exceeds {}x{}",
                        r.right,
                        r.bottom,
                        px(width),
                        px(height)
                    );
                }
                // A warning that needs more than one line must grow its row.
                let narrow = RECT {
                    left: px(MARGIN),
                    top: px(16),
                    right: px(240),
                    bottom: px(40),
                };
                let bottom = paragraph(dc, narrow, tr::all_users(), px(14), RED, false, false);
                assert!(bottom > narrow.bottom, "{language} {dpi} DPI");
                assert_eq!(
                    bottom,
                    paragraph(dc, narrow, tr::all_users(), px(14), RED, false, true)
                );
            }
            DeleteDC(dc);
        }
    }

    fn copy_offer(renewed: bool) -> Snapshot {
        Snapshot {
            addresses: crate::session::HostAddresses {
                lan: Some("192.0.2.7:39450".into()), ticket: None,
            },
            enabled: true,
            code: Some("123456".into()),
            seconds: 30,
            access: renewed.then(|| AccessPanel {
                purpose: Use::Pair, status: crate::local::OfferStatus::Open,
                reach: crate::local::Reach::Ready, number: Some("482 913 053".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn close_during_copy(shown: Snapshot, timeout: bool, renewed: bool, expected_writes: usize) {
        use std::sync::{mpsc, Arc, atomic::{AtomicUsize, Ordering}};

        CURRENT.set(Some(Review {
            id: None,
            purpose: Use::Legacy,
            expected: None,
            snapshot: shown.clone(),
            admin: true,
            started: Instant::now(),
            attention: None,
            scale: 96,
            elevate: false,
        }));
        let (started, queried) = mpsc::channel();
        let (release, delayed) = mpsc::channel();
        let writes = Arc::new(AtomicUsize::new(0));
        let written = writes.clone();
        let expected = shown.pairing_info();
        unsafe {
            let hwnd = create().unwrap();
            let owner = hwnd as usize;
            assert_ne!(SetTimer(hwnd, 1, 10_000, None), 0);
            copy_displayed_with(
                hwnd,
                shown.clone(),
                move |request| {
                    assert_eq!(request, Request::PrivateStatus {});
                    started.send(()).unwrap();
                    delayed.recv().unwrap()
                },
                move |target, text, private| {
                    assert!(private && target as usize == owner && text == expected);
                    written.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            );
            queried.recv_timeout(Duration::from_secs(5)).unwrap();
            // A second click while the read is outstanding must do nothing.
            let (second, duplicate) = mpsc::channel();
            let again = writes.clone();
            copy_displayed_with(
                hwnd,
                shown.clone(),
                move |_| {
                    second.send(()).unwrap();
                    Err(io::ErrorKind::TimedOut.into())
                },
                move |_, _, _| {
                    again.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            );
            assert_eq!(duplicate.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            let close = GetDlgItem(hwnd, DENY as _);
            SendMessageW(hwnd, WM_COMMAND, DENY, 0);
            assert!(!CLOSE_AFTER_COPY.get());
            if timeout {
                SendMessageW(hwnd, WM_COMMAND, DENY, close as _);
            } else {
                SendMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            assert_ne!(IsWindow(hwnd), 0);
            assert!(CLOSE_AFTER_COPY.get());
            assert_eq!(writes.load(Ordering::SeqCst), 0);
            let mut shown = shown;
            if renewed { shown.access.as_mut().unwrap().number = Some("100 000 006".into()); }
            release.send(if timeout { Err(io::ErrorKind::TimedOut.into()) } else { Ok(shown) }).unwrap();

            let mut message = zeroed();
            loop {
                assert!(GetMessageW(&mut message, hwnd, WM_TIMER, COPIED) > 0);
                assert_ne!(message.message, WM_TIMER, "missing copy completion");
                if message.message == COPIED { break; }
            }
            assert_eq!(message.wParam, if timeout { 1 } else if expected_writes == 0 { 2 } else { 0 });
            DispatchMessageW(&message);
            assert_eq!(writes.load(Ordering::SeqCst), expected_writes);
            assert_eq!(IsWindow(hwnd), 0);
            // Each destroyed review posts a quit message for its own loop.
            PeekMessageW(&mut message, null_mut(), WM_QUIT, WM_QUIT, PM_REMOVE);
            assert!(!COPYING.get() && !CLOSE_AFTER_COPY.get());
        }
    }

    #[test]
    fn close_during_slow_copy_writes_the_private_clipboard_once() {
        close_during_copy(copy_offer(false), false, false, 1);
    }

    #[test]
    fn close_during_copy_timeout_writes_nothing() {
        close_during_copy(copy_offer(false), true, false, 0);
    }

    #[test]
    fn number_renewal_during_elevated_copy_writes_nothing() {
        close_during_copy(copy_offer(true), false, true, 0);
    }

    #[test]
    fn elevated_legacy_copy_requires_a_route_on_both_service_versions() {
        for extended in [false, true] {
            let mut shown = copy_offer(false);
            if extended {
                shown.access = Some(AccessPanel { purpose: Use::Legacy, ..Default::default() });
            }
            close_during_copy(shown.clone(), false, false, 1);
            shown.addresses.lan = None;
            close_during_copy(shown.clone(), false, false, 0);
            shown.addresses.lan = Some("  ".into());
            shown.addresses.ticket = Some("\t".into());
            close_during_copy(shown.clone(), false, false, 0);
            shown.addresses.lan = None;
            let id = deskpane_iroh::SecretKey::generate().public();
            let addr = deskpane_iroh::EndpointAddr::new(id).with_ip_addr("127.0.0.1:39450".parse().unwrap());
            shown.addresses.ticket = Some(deskpane_iroh::EndpointTicket::new(addr).to_string());
            close_during_copy(shown, false, false, 1);
        }
    }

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
                id: Some("fake".into()),
                purpose: Use::Legacy,
                expected: None,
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
