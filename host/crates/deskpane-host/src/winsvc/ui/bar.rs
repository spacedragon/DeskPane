use deskpane_i18n as tr;
use super::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};

const WIDTH: i32 = 504;
const HEIGHT: i32 = 40;
const ACTION: i32 = 402;

struct Drag {
    start: POINT,
    left: i32,
    moved: bool,
}
thread_local! { static DRAG:RefCell<Option<Drag>>=const {RefCell::new(None)}; }

pub(super) unsafe fn create(main: HWND) -> Result<HWND> {
    let class = wide("DeskPane.Host.Controlled.v1");
    let module = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        lpszClassName: class.as_ptr(),
        hInstance: module,
        hCursor: LoadCursorW(null_mut(), IDC_HAND),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 {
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

pub(super) unsafe fn update(v: &View) {
    let hwnd = v.bar;
    if !show_control_notice(v.active(), v.snapshot.as_ref().map_or(0, |s| s.elapsed)) {
        if GetCapture() == hwnd {
            ReleaseCapture();
            DRAG.set(None);
        }
        if IsWindowVisible(hwnd) != 0 {
            ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }
    let mut metrics = v.clone();
    metrics.dpi = GetDpiForWindow(hwnd) as _;
    let w = metrics.scale(WIDTH);
    let h = metrics.scale(HEIGHT);
    let mut rect = zeroed();
    GetWindowRect(hwnd, &mut rect);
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

unsafe fn paint(hwnd: HWND) {
    let mut v = view();
    v.dpi = GetDpiForWindow(hwnd) as _;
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
        &v.elapsed(),
        v.scale(15),
        WHITE,
        4,
    );
    let peer = v
        .snapshot
        .as_ref()
        .and_then(|s| s.controller.as_deref())
        .filter(|s| !s.is_empty()).unwrap_or(tr::paired_device());
    text(dc, v.rect(250, 0, 146, HEIGHT), peer, v.scale(13), WHITE, 0);
    card(dc, v.rect(ACTION, 6, 92, 28), WHITE, WHITE, v.scale(10));
    text(dc, v.rect(ACTION, 6, 92, 28), tr::disconnect(), v.scale(14), BLUE, 3);
    BitBlt(front, 0, 0, w, h, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old);
    DeleteObject(bitmap);
    DeleteDC(dc);
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => paint(hwnd),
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
                    DISCONNECT
                } else {
                    OPEN
                };
                PostMessageW(main, WM_COMMAND, cmd, 0);
            }
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}
