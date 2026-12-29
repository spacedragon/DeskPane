//! The application's presence outside its windows: one instance per user and
//! profile, and the only DeskPane icon in the notification area.

use super::windows::*;
use super::{ControlNotice, DisconnectTarget};
use deskpane_i18n as tr;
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
pub(crate) const SERVICE_CLASS: &str = "DeskPane.Host.Main.v1";
pub(crate) const OPEN: usize = 12;
pub(crate) const DISCONNECT_DESKTOP: usize = 14;
pub(crate) const DISCONNECT_ALL: usize = 18;
const READY: &str = "DeskPane.Host.TrayReady.v1";

/// A Windows command can only select the action offered by the original menu.
pub(crate) fn selected_disconnect(
    command: usize,
    offered: Option<DisconnectTarget>,
) -> Option<DisconnectTarget> {
    offered.filter(|target| {
        matches!(
            (command, target),
            (DISCONNECT_DESKTOP, DisconnectTarget::Desktop(_))
                | (DISCONNECT_ALL, DisconnectTarget::All)
        )
    })
}

/// A mutex or hidden message window alone does not prove that Explorer
/// accepted the service icon. Publish only a usable restore path.
pub(crate) unsafe fn publish_service_icon(hwnd: HWND, available: bool) {
    if available {
        SetPropW(hwnd, wide(READY).as_ptr(), 1usize as HANDLE);
    } else {
        RemovePropW(hwnd, wide(READY).as_ptr());
    }
}

pub fn service_icon_shown() -> bool {
    unsafe {
        let hwnd = FindWindowW(wide(SERVICE_CLASS).as_ptr(), null());
        !hwnd.is_null() && !GetPropW(hwnd, wide(READY).as_ptr()).is_null()
    }
}

const QUIT: usize = 3;
const ACCESS: usize = 25;

/// # Safety
/// The handle must identify the caller's main window on this thread.
pub unsafe fn hide_minimized(hwnd: HWND) -> bool {
    if IsIconic(hwnd) == 0 || IsWindowVisible(hwnd) == 0 {
        return false;
    }
    ShowWindow(hwnd, SW_HIDE);
    IsWindowVisible(hwnd) == 0
}

/// # Safety
/// The handle must identify the caller's main window on this thread.
pub unsafe fn recover_minimized(hwnd: HWND) {
    if IsWindowVisible(hwnd) == 0 {
        ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
    }
}

/// # Safety
/// The handle must identify the caller's main window on this thread.
pub unsafe fn restore_main(hwnd: HWND) {
    ShowWindow(
        hwnd,
        if IsIconic(hwnd) != 0 {
            SW_RESTORE
        } else {
            SW_SHOW
        },
    );
    SetForegroundWindow(hwnd);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEvent {
    /// The icon was clicked or the application was started again.
    Open,
    Access,
    Disconnect(DisconnectTarget),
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
    pub access: String,
    /// Somebody can be disconnected from the menu.
    pub disconnect: Option<DisconnectTarget>,
    pub notice: Option<ControlNotice>,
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
    icon: unsafe fn(HWND, u32, u32, IconLook, &str) -> bool,
    mutex: String,
    taskbar: u32,
    bar: HWND,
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
                    icon: notify_icon,
                    mutex: TRAY_MUTEX.into(),
                    bar: null_mut(),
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
    let Some((state, owned, icon, mutex)) = with(|c| {
        (
            c.state.lock().unwrap().clone(),
            c.owner.is_some(),
            c.icon,
            c.mutex.clone(),
        )
    }) else {
        return;
    };
    let mut bar = with(|c| c.bar).unwrap_or_default();
    if state.visible && state.notice.is_some() && bar.is_null() {
        if let Ok(created) = crate::winsvc::bar::create(hwnd) {
            bar = created;
            with(|c| c.bar = created);
        }
    }
    if !bar.is_null() {
        crate::winsvc::bar::update(bar, state.notice.filter(|_| state.visible));
    }
    let mut owner = None;
    if !state.visible {
        if owned {
            icon(hwnd, NIM_DELETE, ICON, IconLook::default(), "");
        }
    } else if owned {
        if icon(hwnd, NIM_MODIFY, ICON, state.look, &state.tip) {
            return;
        }
    } else {
        let mutex = CreateMutexW(null(), 0, wide(mutex).as_ptr());
        let taken = GetLastError() == ERROR_ALREADY_EXISTS;
        if let Ok(mutex) = Handle::new(mutex) {
            // A transient shell failure can leave our original icon alive.
            if !taken
                && (icon(hwnd, NIM_ADD, ICON, state.look, &state.tip)
                    || icon(hwnd, NIM_MODIFY, ICON, state.look, &state.tip))
            {
                owner = Some(mutex);
            }
        }
    }
    if state.visible && owner.is_none() {
        SetTimer(hwnd, 1, 1000, None);
    } else {
        KillTimer(hwnd, 1);
    }
    with(|c| {
        c.shown.store(owner.is_some(), Ordering::Release);
        c.owner = owner;
    });
}

fn with<T>(f: impl FnOnce(&mut Context) -> T) -> Option<T> {
    CONTEXT.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

unsafe fn build_menu(state: &TrayState) -> HMENU {
    let menu = CreatePopupMenu();
    let tip = state.tip.replace('&', "&&");
    AppendMenuW(menu, MF_GRAYED, 0, wide(tip).as_ptr());
    AppendMenuW(menu, 0, OPEN, wide(tr::open_app()).as_ptr());
    SetMenuDefaultItem(menu, OPEN as _, 0);
    AppendMenuW(menu, 0, ACCESS, wide(state.access.replace('&', "&&")).as_ptr());
    if let Some(target) = &state.disconnect {
        let (id, label) = match target {
            DisconnectTarget::Desktop(_) => (DISCONNECT_DESKTOP, tr::disconnect_now()),
            DisconnectTarget::All => (DISCONNECT_ALL, tr::disconnect_visitors()),
        };
        AppendMenuW(menu, 0, id, wide(label).as_ptr());
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, 0, QUIT, wide(tr::quit_app()).as_ptr());
    menu
}

unsafe fn menu(hwnd: HWND) {
    let state = with(|c| c.state.lock().unwrap().clone()).unwrap_or_default();
    let menu = build_menu(&state);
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
        ACCESS => notify(TrayEvent::Access),
        DISCONNECT_DESKTOP | DISCONNECT_ALL => {
            if let Some(target) = selected_disconnect(choice as usize, state.disconnect) {
                notify(TrayEvent::Disconnect(target));
            }
        }
        QUIT => notify(TrayEvent::Quit),
        _ => (),
    }
}

fn notify(event: TrayEvent) {
    with(|c| (c.notify)(event));
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        CHANGED | WM_TIMER => update(hwnd),
        WM_COMMAND if w == OPEN => notify(TrayEvent::Open),
        WM_COMMAND if w == DISCONNECT_DESKTOP => {
            if let Some(target) = crate::winsvc::bar::target() {
                notify(TrayEvent::Disconnect(target));
            }
        }
        RAISE => notify(TrayEvent::Open),
        ICON if l as u32 == WM_LBUTTONDBLCLK => notify(TrayEvent::Open),
        ICON if l as u32 == WM_RBUTTONUP => menu(hwnd),
        WM_DESTROY => {
            with(|c| c.state.lock().unwrap().visible = false);
            update(hwnd);
            if let Some(bar) = with(|c| c.bar).filter(|h| !h.is_null()) {
                DestroyWindow(bar);
            }
            PostQuitMessage(0);
        }
        _ => {
            if with(|c| msg != 0 && msg == c.taskbar) != Some(true) {
                return DefWindowProcW(hwnd, msg, w, l);
            }
            // Explorer forgot every icon.
            with(|c| {
                c.shown.store(false, Ordering::Release);
                c.owner = None;
            });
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
                0xdc2626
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
#[path = "tray_windows_tests.rs"]
mod windows_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_stale_desktop_command_cannot_select_disconnect_all() {
        let desktop = DisconnectTarget::Desktop("original".into());
        let terminals = super::super::Snapshot {
            terminals: 1,
            ..Default::default()
        };
        let selected = selected_disconnect(DISCONNECT_DESKTOP, Some(desktop.clone())).unwrap();
        assert!(selected.request(None).is_none());
        assert!(selected.request(Some(&terminals)).is_none());
        assert!(selected_disconnect(DISCONNECT_DESKTOP, terminals.disconnect_target()).is_none());
        assert!(selected_disconnect(DISCONNECT_ALL, Some(desktop)).is_none());
        assert_eq!(
            selected_disconnect(DISCONNECT_ALL, terminals.disconnect_target()),
            Some(DisconnectTarget::All)
        );
    }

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
