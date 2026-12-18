//! The application's presence outside its windows: one instance per user and
//! profile, and the only DeskPane icon in the notification area.

use deskpane_i18n as tr;
use super::windows::*;
use std::{
    cell::RefCell,
    io,
    mem::{size_of_val, zeroed},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
};
use windows_sys::Win32::{
    Foundation::*,
    System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW},
    UI::{Shell::*, WindowsAndMessaging::*},
};

const ICON: u32 = WM_APP + 1;
const CHANGED: u32 = WM_APP + 2;
const RAISE: u32 = WM_APP + 3;
const OPEN: usize = 1;
const DISCONNECT: usize = 2;
const QUIT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// The icon was clicked or the application was started again.
    Open,
    Disconnect,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IconLook {
    pub enabled: bool,
    pub active: bool,
    pub warning: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrayState {
    /// Wanted, but another DeskPane process may already show the icon.
    pub visible: bool,
    pub look: IconLook,
    pub tip: String,
    /// Somebody can be disconnected from the menu.
    pub connected: bool,
}

pub enum Instance {
    First(Tray),
    /// The other one has been asked to come to the front.
    Running,
}

pub struct Tray {
    window: usize,
    state: Arc<Mutex<TrayState>>,
    shown: Arc<AtomicBool>,
}

struct Context {
    state: Arc<Mutex<TrayState>>,
    shown: Arc<AtomicBool>,
    notify: Box<dyn Fn(TrayEvent)>,
    /// Held while the icon exists, see `TRAY_MUTEX`.
    owner: Option<Handle>,
    taskbar: u32,
}
thread_local! { static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) }; }

impl Tray {
    /// `name` separates profiles that may run side by side.
    pub fn start(name: &str, notify: impl Fn(TrayEvent) + Send + 'static) -> io::Result<Instance> {
        let class = wide(format!("DeskPane.Client.{name}"));
        let state = Arc::new(Mutex::new(TrayState::default()));
        let shown = Arc::new(AtomicBool::new(false));
        let (ready, started) = mpsc::channel();
        let shared = (state.clone(), shown.clone());
        std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || unsafe {
                let instance = match instance(&class) {
                    Ok(Some(instance)) => instance,
                    other => return drop(ready.send(other.map(|_| None))),
                };
                CONTEXT.set(Some(Context {
                    state: shared.0,
                    shown: shared.1,
                    notify: Box::new(notify),
                    owner: None,
                    taskbar: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                }));
                let window = create(&class);
                let running = window.is_ok();
                let _ = ready.send(window.map(Some));
                let mut msg = zeroed();
                while running && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                UnregisterClassW(class.as_ptr(), GetModuleHandleW(null()));
                drop(instance);
            })?;
        Ok(match started.recv().map_err(io::Error::other)?? {
            Some(window) => Instance::First(Self {
                window,
                state,
                shown,
            }),
            None => Instance::Running,
        })
    }

    pub fn set(&self, state: TrayState) {
        let mut current = self.state.lock().unwrap();
        if *current != state {
            *current = state;
            unsafe { PostMessageW(self.window as _, CHANGED, 0, 0) };
        }
    }

    /// Whether a hidden window could be reached again through the icon.
    pub fn shown(&self) -> bool {
        self.shown.load(Ordering::Acquire)
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // Blocks until the icon is gone, so that none outlives the process.
        unsafe { SendMessageTimeoutW(self.window as _, WM_CLOSE, 0, 0, 0, 1000, null_mut()) };
    }
}

unsafe fn instance(class: &[u16]) -> io::Result<Option<Handle>> {
    let mut name = wide(r"Local\");
    name.pop();
    name.extend(class);
    let mutex = CreateMutexW(null(), 0, name.as_ptr());
    let exists = GetLastError() == ERROR_ALREADY_EXISTS;
    let mutex = Handle::new(mutex)?;
    if !exists {
        return Ok(Some(mutex));
    }
    let other = FindWindowW(class.as_ptr(), null());
    if !other.is_null() {
        // Windows only lets the process the user just started pass the focus on.
        let mut pid = 0;
        GetWindowThreadProcessId(other, &mut pid);
        AllowSetForegroundWindow(pid);
        PostMessageW(other, RAISE, 0, 0);
    }
    Ok(None)
}

unsafe fn create(class: &[u16]) -> io::Result<usize> {
    let module = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        lpszClassName: class.as_ptr(),
        hInstance: module,
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 {
        return Err(io::Error::last_os_error());
    }
    // Never shown. A message-only window would miss "TaskbarCreated".
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        class.as_ptr(),
        null(),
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
        Err(io::Error::last_os_error())
    } else {
        Ok(hwnd as usize)
    }
}

/// Shell calls may deliver other messages to this window meanwhile, so the
/// context is never borrowed across one.
unsafe fn update(hwnd: HWND) {
    let Some((state, owned)) = with(|c| (c.state.lock().unwrap().clone(), c.owner.is_some()))
    else {
        return;
    };
    let mut owner = None;
    if !state.visible {
        if owned {
            notify_icon(hwnd, NIM_DELETE, ICON, IconLook::default(), "");
        }
    } else if owned {
        notify_icon(hwnd, NIM_MODIFY, ICON, state.look, &state.tip);
        return;
    } else {
        let mutex = CreateMutexW(null(), 0, wide(TRAY_MUTEX).as_ptr());
        let taken = GetLastError() == ERROR_ALREADY_EXISTS;
        if let Ok(mutex) = Handle::new(mutex) {
            if !taken && notify_icon(hwnd, NIM_ADD, ICON, state.look, &state.tip) {
                owner = Some(mutex);
            }
        }
    }
    with(|c| {
        c.shown.store(owner.is_some(), Ordering::Release);
        c.owner = owner;
    });
}

fn with<T>(f: impl FnOnce(&mut Context) -> T) -> Option<T> {
    CONTEXT.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

unsafe fn menu(hwnd: HWND) {
    let connected = with(|c| c.state.lock().unwrap().connected) == Some(true);
    let menu = CreatePopupMenu();
    AppendMenuW(menu, 0, OPEN, wide(tr::open_app()).as_ptr());
    if connected {
        AppendMenuW(menu, 0, DISCONNECT, wide(tr::disconnect_visitors()).as_ptr());
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, 0, QUIT, wide(tr::quit_app()).as_ptr());
    let mut at = zeroed();
    GetCursorPos(&mut at);
    // Without the focus the menu would not close on a click elsewhere.
    SetForegroundWindow(hwnd);
    let choice = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
        at.x,
        at.y,
        0,
        hwnd,
        null(),
    );
    DestroyMenu(menu);
    match choice as usize {
        OPEN => notify(TrayEvent::Open),
        DISCONNECT => notify(TrayEvent::Disconnect),
        QUIT => notify(TrayEvent::Quit),
        _ => (),
    }
}

fn notify(event: TrayEvent) {
    with(|c| (c.notify)(event));
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        CHANGED => update(hwnd),
        RAISE => notify(TrayEvent::Open),
        ICON if l as u32 == WM_LBUTTONUP => notify(TrayEvent::Open),
        ICON if l as u32 == WM_RBUTTONUP => menu(hwnd),
        WM_DESTROY => {
            with(|c| c.state.lock().unwrap().visible = false);
            update(hwnd);
            PostQuitMessage(0);
        }
        _ => {
            if with(|c| msg != 0 && msg == c.taskbar) != Some(true) {
                return DefWindowProcW(hwnd, msg, w, l);
            }
            // Explorer forgot every icon.
            with(|c| c.owner = None);
            update(hwnd);
        }
    }
    0
}

/// Adds, changes or removes the DeskPane icon of a window.
///
/// # Safety
/// `hwnd` must belong to the calling thread.
pub unsafe fn notify_icon(
    hwnd: HWND,
    action: u32,
    message: u32,
    look: IconLook,
    tip: &str,
) -> bool {
    let mut icon: NOTIFYICONDATAW = zeroed();
    icon.cbSize = size_of_val(&icon) as _;
    icon.hWnd = hwnd;
    icon.uID = 1;
    icon.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    icon.uCallbackMessage = message;
    let tip = wide(tip);
    let n = tip.len().min(127);
    icon.szTip[..n].copy_from_slice(&tip[..n]);
    icon.hIcon = CreateIcon(
        null_mut(),
        32,
        32,
        1,
        32,
        [0u8; 128].as_ptr(),
        pixels(look).as_ptr().cast(),
    );
    let result = Shell_NotifyIconW(action, &icon) != 0;
    DestroyIcon(icon.hIcon);
    result
}

fn pixels(look: IconLook) -> [u32; 1024] {
    const INK: u32 = 0x18181b;
    const BLUE: u32 = 0x2563eb;
    let mut colors = [0u32; 1024];
    for (i, color) in colors.iter_mut().enumerate() {
        let (x, y) = ((i % 32) as i32, (i / 32) as i32);
        let badge = (x - 25).pow(2) + (y - 25).pow(2) < 32;
        let rgb = if badge && (look.active || look.warning) {
            if look.active {
                BLUE
            } else {
                0xf59e0b
            }
        } else if (9..28).contains(&x) && (10..26).contains(&y) {
            INK
        } else if (2..22).contains(&x) && (3..20).contains(&y) {
            if look.enabled {
                BLUE
            } else {
                0xa1a1aa
            }
        } else {
            continue;
        };
        *color = 0xff000000 | rgb;
    }
    colors
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_second_start_raises_the_first_and_leaves() {
        let name = format!("test-{}", uuid::Uuid::new_v4());
        let (tx, rx) = mpsc::channel();
        let Instance::First(tray) = Tray::start(&name, move |e| tx.send(e).unwrap()).unwrap()
        else {
            panic!("a fresh name is free");
        };
        assert!(!tray.shown(), "no icon unless wanted");
        let second = Tray::start(&name, |_| panic!("must not run")).unwrap();
        assert!(matches!(second, Instance::Running));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(TrayEvent::Open));
        // Another profile is independent, and the name is free after the end.
        let other = Tray::start(&format!("{name}-b"), |_| ()).unwrap();
        assert!(matches!(other, Instance::First(_)));
        drop(tray);
        let again = (0..20).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            matches!(Tray::start(&name, |_| ()).unwrap(), Instance::First(_))
        });
        assert!(again);
    }

    #[test]
    fn the_badge_tells_a_visit_from_a_warning() {
        let at = |look| pixels(look)[25 * 32 + 25];
        let idle = IconLook {
            enabled: true,
            ..Default::default()
        };
        let active = IconLook {
            active: true,
            ..idle
        };
        let warning = IconLook {
            warning: true,
            ..idle
        };
        assert_ne!(at(idle), at(active));
        assert_ne!(at(active), at(warning));
    }
}
