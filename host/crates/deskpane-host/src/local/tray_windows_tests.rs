//! Real windows on a private, never displayed desktop. Explorer belongs to
//! the user's desktop, so substitute only Shell_NotifyIconW and its callbacks.
use super::super::NoticeKind;
use super::*;
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
    UI::Input::KeyboardAndMouse::GetActiveWindow,
};

thread_local! {
    static ACCEPT: Cell<bool> = const { Cell::new(true) };
    static ICONS: Cell<u32> = const { Cell::new(0) };
}

unsafe fn shell(_: HWND, action: u32, _: u32, _: IconLook, _: &str) -> bool {
    if !ACCEPT.get() {
        return false;
    }
    match action {
        NIM_ADD if ICONS.get() == 0 => ICONS.set(1),
        NIM_MODIFY if ICONS.get() == 1 => (),
        NIM_DELETE => ICONS.set(0),
        _ => return false,
    }
    true
}

unsafe fn report(stage: &str, window: HWND) {
    eprintln!(
        "{stage}: hwnd={window:p} visible={} iconic={} foreground={:p} active={:p} icons={}",
        IsWindowVisible(window),
        IsIconic(window),
        GetForegroundWindow(),
        GetActiveWindow(),
        ICONS.get()
    );
}

unsafe fn window() -> HWND {
    let hwnd = CreateWindowExW(
        WS_EX_APPWINDOW,
        wide("STATIC").as_ptr(),
        wide("DeskPane test").as_ptr(),
        WS_OVERLAPPEDWINDOW,
        0,
        0,
        400,
        200,
        null_mut(),
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    assert!(!hwnd.is_null());
    ShowWindow(hwnd, SW_SHOW);
    hwnd
}

#[test]
#[ignore = "requires permission to create a private Windows desktop"]
fn private_desktop_tray_lifecycle() {
    std::thread::spawn(|| unsafe {
        let original = GetThreadDesktop(GetCurrentThreadId());
        let name = format!("DeskPaneTest-{}", uuid::Uuid::new_v4());
        let desktop = CreateDesktopW(
            wide(&name).as_ptr(),
            null(),
            null(),
            0,
            DESKTOP_CREATEWINDOW | DESKTOP_CREATEMENU | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS,
            null(),
        );
        assert!(!desktop.is_null(), "{}", io::Error::last_os_error());
        assert_ne!(desktop, original);
        assert_ne!(
            SetThreadDesktop(desktop),
            0,
            "{}",
            io::Error::last_os_error()
        );
        let main = window();
        let other = window();
        let focus = GetActiveWindow();
        let foreground = GetForegroundWindow();
        assert_eq!(focus, other);
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(TrayState {
            visible: true,
            disconnect: Some(DisconnectTarget::Desktop("visit".into())),
            look: IconLook {
                enabled: true,
                active: true,
                warning: false,
            },
            tip: "DeskPane test".into(),
            notice: Some(Notice {
                kind: NoticeKind::Control {
                    id: "visit".into(),
                    acquisition: 1,
                },
                name: "Visitor".into(),
                elapsed: 0,
            }),
        }));
        let shown = Arc::new(AtomicBool::new(false));
        let taskbar = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        CONTEXT.set(Some(Context {
            state: state.clone(),
            shown: shown.clone(),
            owner: None,
            notify: Box::new(move |e| {
                let _ = tx.send(e);
            }),
            bar: null_mut(),
            taskbar,
            icon: shell,
            mutex: format!(r"Local\{name}"),
        }));
        let tray = create(&wide(SERVICE_CLASS)).unwrap() as HWND;
        assert!(
            !service_icon_shown(),
            "the message window alone is insufficient"
        );
        publish_service_icon(tray, true);
        assert!(service_icon_shown());
        publish_service_icon(tray, false);
        assert!(!service_icon_shown());
        let menu = build_menu(&state.lock().unwrap());
        assert_eq!(GetMenuDefaultItem(menu, 0, 0), OPEN as u32);
        assert_eq!(
            GetMenuState(menu, DISCONNECT_DESKTOP as u32, MF_BYCOMMAND),
            0
        );
        let mut label = [0u16; 128];
        let count = GetMenuStringW(
            menu,
            DISCONNECT_DESKTOP as u32,
            label.as_mut_ptr(),
            label.len() as i32,
            MF_BYCOMMAND,
        );
        assert_eq!(
            String::from_utf16_lossy(&label[..count as usize]),
            tr::disconnect_now()
        );
        DestroyMenu(menu);
        SendMessageW(tray, CHANGED, 0, 0);
        assert!(shown.load(Ordering::Acquire));
        assert_eq!(ICONS.get(), 1);
        let bar = with(|c| c.bar).unwrap();
        assert_ne!(IsWindowVisible(bar), 0);
        assert_ne!(
            GetWindowLongW(bar, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE,
            0
        );
        assert_ne!(
            GetWindowLongW(bar, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW,
            0
        );
        assert_eq!(GetActiveWindow(), focus);
        assert_eq!(GetForegroundWindow(), foreground);
        report("new visitor", main);
        assert!(!hide_minimized(main), "a covered window stays open");
        ShowWindow(main, SW_SHOWMINNOACTIVE);
        report("minimized", main);
        assert!(hide_minimized(main));
        assert_eq!(IsWindowVisible(main), 0);
        assert_ne!(IsWindowVisible(other), 0);
        report("hidden", main);

        let start = Instant::now();
        while IsWindowVisible(bar) != 0 && start.elapsed() < Duration::from_secs(5) {
            let mut msg = zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(IsWindowVisible(bar), 0);
        eprintln!("notice expired after {:?}", start.elapsed());
        SendMessageW(tray, CHANGED, 0, 0);
        assert_eq!(
            IsWindowVisible(bar),
            0,
            "a stale snapshot cannot renew the timer"
        );
        state.lock().unwrap().notice = None;
        for _ in 0..3 {
            SendMessageW(tray, CHANGED, 0, 0);
        }
        assert_eq!(IsWindowVisible(bar), 0);
        assert_eq!(IsWindowVisible(main), 0);
        assert_eq!(GetActiveWindow(), focus);
        assert_eq!(GetForegroundWindow(), foreground);
        // Explorer forgets the icon. The first add fails, a later retry works.
        ICONS.set(0);
        ACCEPT.set(false);
        SendMessageW(tray, taskbar, 0, 0);
        assert!(!shown.load(Ordering::Acquire));
        recover_minimized(main);
        report("shell unavailable", main);
        assert_ne!(IsIconic(main), 0);
        assert_ne!(IsWindowVisible(main), 0);
        assert_eq!(GetActiveWindow(), focus);
        ACCEPT.set(true);
        SendMessageW(tray, WM_TIMER, 1, 0);
        assert!(shown.load(Ordering::Acquire));
        assert_eq!(ICONS.get(), 1);
        assert!(hide_minimized(main));
        // A picture is announced in the same window. It takes no focus, stays
        // out of captures and offers nothing to disconnect.
        state.lock().unwrap().notice = Some(Notice {
            kind: NoticeKind::Picture {
                number: 1,
                device: "12345678…abcdef".into(),
            },
            name: "Visitor".into(),
            elapsed: 0,
        });
        SendMessageW(tray, CHANGED, 0, 0);
        assert_ne!(IsWindowVisible(bar), 0);
        let affinity = |hwnd| {
            let mut affinity = 0;
            GetWindowDisplayAffinity(hwnd, &mut affinity);
            affinity
        };
        assert_eq!(affinity(bar), WDA_EXCLUDEFROMCAPTURE);
        assert_eq!(GetActiveWindow(), focus);
        assert_eq!(GetForegroundWindow(), foreground);
        SendMessageW(tray, WM_COMMAND, DISCONNECT_DESKTOP, 0);
        assert!(rx.try_recv().is_err());
        state.lock().unwrap().notice = Some(Notice {
            kind: NoticeKind::Control {
                id: "visit".into(),
                acquisition: 2,
            },
            name: "Visitor".into(),
            elapsed: 0,
        });
        SendMessageW(tray, CHANGED, 0, 0);
        assert_ne!(IsWindowVisible(bar), 0);
        assert_eq!(affinity(bar), WDA_NONE);
        assert_eq!(IsWindowVisible(main), 0);
        assert_eq!(GetActiveWindow(), focus);
        assert_eq!(ICONS.get(), 1);
        SendMessageW(tray, ICON, 0, WM_LBUTTONUP as _);
        SendMessageW(tray, ICON, 0, WM_LBUTTONDBLCLK as _);
        SendMessageW(tray, ICON, 0, WM_LBUTTONUP as _);
        assert_eq!(rx.try_recv(), Ok(TrayEvent::Open));
        assert!(rx.try_recv().is_err());
        restore_main(main);
        report("explicit restore", main);
        assert_ne!(IsWindowVisible(main), 0);
        assert_eq!(IsIconic(main), 0);
        assert_ne!(IsWindowVisible(other), 0);
        SendMessageW(tray, WM_COMMAND, DISCONNECT_DESKTOP, 0);
        assert_eq!(
            rx.try_recv(),
            Ok(TrayEvent::Disconnect(DisconnectTarget::Desktop(
                "visit".into()
            )))
        );
        DestroyWindow(tray);
        assert_eq!(ICONS.get(), 0);
        DestroyWindow(main);
        DestroyWindow(other);
        CONTEXT.set(None);
        assert_ne!(SetThreadDesktop(original), 0);
        CloseDesktop(desktop);
    })
    .join()
    .unwrap();
}
