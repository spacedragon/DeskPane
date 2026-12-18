use super::*;
use crate::local::ControlNotice;
use deskpane_i18n as tr;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};

const WIDTH: i32 = 504;
const HEIGHT: i32 = 40;
const ACTION: i32 = 402;

struct Drag {
    start: POINT,
    left: i32,
    moved: bool,
}
thread_local! {
    static DRAG: RefCell<Option<Drag>> = const { RefCell::new(None) };
    // The two tray roles run separate message loops. Keep only the public
    // notice text on the thread that owns the popup.
    static NOTICE: RefCell<Option<ControlNotice>> = const { RefCell::new(None) };
}

pub(crate) unsafe fn create(main: HWND) -> Result<HWND> {
    let class = wide("DeskPane.Host.Controlled.v1");
    let module = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        lpszClassName: class.as_ptr(),
        hInstance: module,
        hCursor: LoadCursorW(null_mut(), IDC_HAND),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err(io::Error::last_os_error());
    }
    // An owned popup would disappear when the user minimises the main window.
    let hwnd = CreateWindowExW(
        WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        class.as_ptr(),
        wide(tr::controlled_title()).as_ptr(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        module,
        null(),
    );
    if hwnd.is_null() {
        return Err(io::Error::last_os_error());
    }
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, main as _);
    Ok(hwnd)
}

pub(crate) fn target() -> Option<DisconnectTarget> {
    NOTICE.with_borrow(|n| n.as_ref().map(|n| DisconnectTarget::Desktop(n.id.clone())))
}

pub(crate) unsafe fn update(hwnd: HWND, notice: Option<ControlNotice>) {
    let Some(notice) = notice.filter(|n| n.elapsed < crate::local::NOTICE_SECONDS) else {
        NOTICE.set(None);
        hide(hwnd);
        return;
    };
    // A shell retry may repeat a stale status sample after the timer fired.
    let same = NOTICE.with_borrow(|old| {
        old.as_ref()
            .is_some_and(|old| old.id == notice.id && old.acquisition == notice.acquisition)
    });
    if !same {
        // Cancel a press and timer belonging to a previous controller.
        hide(hwnd);
    }
    let elapsed = notice.elapsed;
    NOTICE.set(Some(notice));
    if same && IsWindowVisible(hwnd) == 0 {
        return;
    }
    let metrics = View {
        dpi: GetDpiForWindow(hwnd) as _,
        ..View::default()
    };
    let w = metrics.scale(WIDTH);
    let h = metrics.scale(HEIGHT);
    let mut rect = zeroed();
    GetWindowRect(hwnd, &mut rect);
    if IsWindowVisible(hwnd) == 0 {
        // Bound the lifetime even if the next status call stalls.
        SetTimer(
            hwnd,
            1,
            (crate::local::NOTICE_SECONDS - elapsed) as u32 * 1000,
            None,
        );
    }
    if IsWindowVisible(hwnd) == 0 || rect.right - rect.left != w {
        let d = metrics.scale(18);
        let region = CreateRoundRectRgn(0, -d, w + 1, h + 1, d, d);
        if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region);
        }
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            (GetSystemMetrics(SM_CXSCREEN) - w) / 2,
            0,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    InvalidateRect(hwnd, null(), 0);
}

unsafe fn hide(hwnd: HWND) {
    KillTimer(hwnd, 1);
    if GetCapture() == hwnd {
        ReleaseCapture();
        DRAG.set(None);
    }
    if IsWindowVisible(hwnd) != 0 {
        ShowWindow(hwnd, SW_HIDE);
    }
}

unsafe fn paint(hwnd: HWND) {
    let v = View {
        dpi: GetDpiForWindow(hwnd) as _,
        ..View::default()
    };
    let (peer, elapsed) = NOTICE.with_borrow(|n| {
        n.as_ref()
            .map(|n| (n.name.clone(), n.elapsed))
            .unwrap_or_default()
    });
    let mut ps = zeroed();
    let front = BeginPaint(hwnd, &mut ps);
    let w = v.scale(WIDTH);
    let h = v.scale(HEIGHT);
    let dc = CreateCompatibleDC(front);
    let bitmap = CreateCompatibleBitmap(front, w, h);
    let old = SelectObject(dc, bitmap);
    card(dc, v.rect(0, 0, WIDTH, HEIGHT), BLUE, BLUE, 0);
    card(dc, v.rect(16, 16, 8, 8), WHITE, WHITE, v.scale(8));
    text(
        dc,
        v.rect(32, 0, 128, HEIGHT),
        tr::being_controlled(),
        v.scale(14),
        WHITE,
        1,
    );
    text(
        dc,
        v.rect(164, 0, 84, HEIGHT),
        &format!("00:00:{elapsed:02}"),
        v.scale(15),
        WHITE,
        4,
    );
    let peer = if peer.is_empty() {
        tr::paired_device()
    } else {
        &peer
    };
    text(dc, v.rect(250, 0, 146, HEIGHT), peer, v.scale(13), WHITE, 0);
    card(dc, v.rect(ACTION, 6, 92, 28), WHITE, WHITE, v.scale(10));
    text(
        dc,
        v.rect(ACTION, 6, 92, 28),
        tr::disconnect(),
        v.scale(14),
        BLUE,
        3,
    );
    BitBlt(front, 0, 0, w, h, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old);
    DeleteObject(bitmap);
    DeleteDC(dc);
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => paint(hwnd),
        WM_TIMER => hide(hwnd),
        WM_CLOSE => (),
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as _,
        WM_LBUTTONDOWN => {
            let mut start = zeroed();
            let mut rect = zeroed();
            GetCursorPos(&mut start);
            GetWindowRect(hwnd, &mut rect);
            SetCapture(hwnd);
            DRAG.set(Some(Drag {
                start,
                left: rect.left,
                moved: false,
            }));
        }
        WM_MOUSEMOVE if w & 1 != 0 => {
            let mut pt = zeroed();
            GetCursorPos(&mut pt);
            let left = DRAG.with_borrow_mut(|drag| {
                let d = drag.as_mut()?;
                let dx = pt.x - d.start.x;
                d.moved |= dx.abs() >= GetSystemMetrics(SM_CXDRAG);
                d.moved.then_some(d.left + dx)
            });
            if let Some(left) = left {
                let mut r = zeroed();
                GetClientRect(hwnd, &mut r);
                let bound = (GetSystemMetrics(SM_CXSCREEN) - r.right).max(0);
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    left.clamp(0, bound),
                    0,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        WM_CAPTURECHANGED => DRAG.set(None),
        WM_LBUTTONUP => {
            let drag = DRAG.take();
            ReleaseCapture();
            let mut r = zeroed();
            GetClientRect(hwnd, &mut r);
            let x = l as i16 as i32;
            let y = (l >> 16) as i16 as i32;
            if drag.is_some_and(|d| !d.moved)
                && (0..r.right).contains(&x)
                && (0..r.bottom).contains(&y)
            {
                let main = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as HWND;
                let cmd = if x * WIDTH >= ACTION * r.right {
                    DISCONNECT_DESKTOP
                } else {
                    OPEN
                };
                // Resolve the target on this thread before another notice can replace it.
                SendMessageW(main, WM_COMMAND, cmd, 0);
            }
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}
