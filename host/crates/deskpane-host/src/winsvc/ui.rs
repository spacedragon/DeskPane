use deskpane_i18n as tr;
use super::*;
pub(crate) mod bar;
pub(super) mod review;
use crate::local::tray::{
    self, IconLook, DISCONNECT_ALL, DISCONNECT_DESKTOP, OPEN, SERVICE_CLASS as CLASS,
};
use crate::local::DisconnectTarget;
use std::cell::{Cell, RefCell};
use windows_sys::Win32::{
    Graphics::Gdi::*,
    System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Registry::*},
    UI::{Controls::*, HiDpi::*, Input::KeyboardAndMouse::{GetCapture, VK_SPACE}},
};

const TRAY: u32 = WM_APP + 7;
const DONE: u32 = WM_APP + 8;
const POLLED: u32 = WM_APP + 9;
const ACTION_DONE: u32 = WM_APP + 10;
// Capture the pipe client on the UI thread so tests can supply a private
// agent per window while exercising the real queue, workers and messages.
#[cfg(not(test))]
fn action_client() -> impl Fn(Request) -> Result<Snapshot> + Send {
    call
}
#[cfg(not(test))]
use super::{confirm as confirm_exit, service_running as action_running};
#[cfg(test)]
use tests::{action_client, action_running, confirm_exit};

#[derive(Clone, Copy)]
enum Closing {
    Waiting(std::time::Instant),
    Checking(std::time::Instant),
    Asking,
}

type Operation = Box<dyn FnOnce() -> Result<()> + Send>;
#[derive(Default)]
struct Operations {
    queue: std::collections::VecDeque<(usize, Operation)>,
    running: Option<usize>,
    closing: Option<Closing>,
}

impl Operations {
    fn submit(&mut self, id: usize, action: Operation) -> bool {
        if self.closing.is_some() || self.running == Some(id)
            || self.queue.iter().any(|(pending, _)| *pending == id) {
            return false;
        }
        self.queue.push_back((id, action));
        true
    }

    fn overdue(&mut self, now: std::time::Instant) -> Option<&'static str> {
        let (at, warning) = match self.closing? {
            Closing::Waiting(at) => (at, tr::tray_exit_pending()),
            Closing::Checking(at) => (at, tr::tray_exit_unknown()),
            Closing::Asking => return None,
        };
        if now.duration_since(at) < Duration::from_secs(5) { return None; }
        self.closing = Some(Closing::Asking);
        Some(warning)
    }

    fn busy(&self) -> bool {
        self.running.is_some() || !self.queue.is_empty() || self.closing.is_some()
    }
}
type PanelReply = (Result<Option<bool>>, Option<Snapshot>);
// 1 and 2 are reserved for IDOK / IDCANCEL by IsDialogMessageW.
const GENERATE: usize = 13;
const PAIR: usize = 20;
const LEGACY: usize = 21;
const LINK: usize = 22;
const NUMBER: usize = 23;
const CHANGE: usize = 24;
const FIRST_GUEST: usize = 100;
const COLLAPSE: usize = 15;
const COPY_CODE: usize = 17;
const CANCEL_CODE: usize = 19;
const COPY: usize = 3;
const ADDRESS: usize = 4;
const TOGGLE: usize = 5;
const START: usize = 6;
const REMOVE: usize = 7;
const DENY: usize = 8;
const APPROVE: usize = 9;
const EXIT: usize = 10;
const TICKET: usize = 11;
const INK: u32 = 0x18181b;
const MUTED: u32 = 0x52525b;
const BLUE: u32 = 0x2563eb;
const WHITE: u32 = 0xffffff;
const BORDER: u32 = 0xe4e4e7;
const RED: u32 = 0xb91c1c;

#[derive(Default, Clone)]
struct View {
    bar: HWND,
    installed_ui: bool,
    status: Option<bool>,
    snapshot: Option<Snapshot>,
    error: bool,
    busy: bool,
    added: bool,
    fallback: bool,
    taskbar: u32,
    dpi: i32,
}
thread_local! {
    static OPERATIONS: RefCell<Operations> = RefCell::new(Operations::default());
    static POLL: RefCell<TrayPoll<PanelReply>> = const { RefCell::new(TrayPoll::new()) };
    static OFFER: RefCell<Option<Snapshot>> = const { RefCell::new(None) };
    static VIEW:RefCell<View>=RefCell::new(View::default());
    /// What the Disconnect button offered when it went down, while it is held.
    static PRESS: RefCell<Option<Option<DisconnectTarget>>> = const { RefCell::new(None) };
    static BUTTON: Cell<WNDPROC> = const { Cell::new(None) };
}
fn view() -> View {
    VIEW.with_borrow(Clone::clone)
}

impl View {
    fn elapsed(&self) -> String {
        let secs = self.snapshot.as_ref().map_or(0, |s| s.elapsed);
        format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    }
    fn active(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|s| s.controller.is_some())
    }
    fn terminals(&self) -> usize {
        self.snapshot.as_ref().map_or(0, |s| s.terminals)
    }
    fn connected(&self) -> bool {
        self.active() || self.terminals() != 0
    }
    fn enabled(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|s| s.enabled)
    }
    fn status(&self) -> &'static str {
        match self.status {
            _ if self.error => tr::query_failed(),
            None => tr::service_missing(),
            Some(false) => tr::service_stopped(),
            Some(true) if self.snapshot.is_none() => tr::waiting_agent(),
            _ if !self.enabled() => tr::control_paused(),
            _ if self.active() && self.snapshot.as_ref().is_some_and(|s| s.viewing) => {
                tr::now_viewed()
            }
            _ if self.active() => tr::now_controlled(),
            _ if self.terminals() != 0 => tr::terminal_active(),
            _ => tr::service_waiting(),
        }
    }
    fn scale(&self, v: i32) -> i32 {
        (v * self.dpi + 48) / 96
    }
    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.scale(x),
            top: self.scale(y),
            right: self.scale(x + w),
            bottom: self.scale(y + h),
        }
    }
    fn buttons(&self) -> [(usize, &'static str, RECT, bool); 13] {
        let s = self.snapshot.as_ref();
        let can_pair = self.enabled();
        let pending = s.is_some_and(|s| s.pending.is_some());
        let retry = s.and_then(|s| s.access.as_ref()).is_some_and(|a| a.status == OfferStatus::RemovalFailed);
        let active_code = s.is_some_and(|s| s.seconds > 0);
        [
            (
                GENERATE,
                if s.is_some_and(|s| s.access.is_some()) { tr::use_temporary() } else if active_code {
                    tr::generate_again()
                } else {
                    tr::generate_code()
                },
                self.rect(44, 300, 128, 36),
                s.is_some_and(|s| s.allows_code(if s.access.is_some() { Use::Temporary } else { Use::Legacy })),
            ),
            (COPY, tr::copy_pairing_info(), self.rect(180, 300, 148, 36), s.is_some_and(|s| s.code.is_some())),
            (CANCEL_CODE, if retry { tr::retry_offer() } else { tr::cancel_code() }, self.rect(336, 300, 116, 36), active_code || retry),
            (
                ADDRESS,
                tr::copy_address(),
                self.rect(348, 348, 104, 32),
                s.is_some_and(|s| s.addresses.lan.is_some()),
            ),
            (
                TICKET,
                tr::copy_ticket_tray(),
                self.rect(348, 390, 104, 32),
                s.is_some_and(|s| s.addresses.ticket.is_some()),
            ),
            (
                TOGGLE,
                if can_pair {
                    tr::disconnect_pause()
                } else {
                    tr::turn_on_remote_access()
                },
                self.rect(646, if self.connected() { 132 } else { 110 }, 170, 40),
                s.is_some(),
            ),
            (
                COLLAPSE,
                tr::minimize_to_tray(),
                self.rect(500, 84, 134, 40),
                self.active(),
            ),
            (
                DISCONNECT_DESKTOP,
                tr::disconnect_now(),
                self.rect(646, 84, 170, 40),
                self.active(),
            ),
            (
                DISCONNECT_ALL,
                tr::disconnect_all(),
                self.rect(646, 84, 170, 40),
                !self.active() && self.terminals() > 0,
            ),
            (
                START,
                match self.status {
                    None => tr::install_start(),
                    Some(true) => tr::stop_service(),
                    Some(false) => tr::start_service(),
                },
                self.rect(520, 300, 170, 36),
                !self.error,
            ),
            (
                REMOVE,
                tr::uninstall_service(),
                self.rect(702, 300, 114, 36),
                self.status.is_some(),
            ),
            (DENY, tr::deny(), self.rect(520, 458, 122, 36), pending),
            (APPROVE, tr::review_request(), self.rect(654, 458, 162, 36), pending),
        ]
    }
}

unsafe fn layout(hwnd: HWND, v: &View) {
    for (id, name, rect, enabled) in v.buttons() {
        let b = GetDlgItem(hwnd, id as _);
        SetWindowTextW(b, wide(name).as_ptr());
        MoveWindow(
            b,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            1,
        );
        windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
            b,
            (enabled
                && (!v.busy
                    || matches!(id, TOGGLE | CANCEL_CODE | DISCONNECT_DESKTOP | DISCONNECT_ALL | COLLAPSE)))
                as _,
        );
        let hidden = (!enabled
            && matches!(
                id,
                APPROVE
                    | CANCEL_CODE
                    | DENY
                    | TICKET
                    | REMOVE
                    | DISCONNECT_DESKTOP
                    | DISCONNECT_ALL
                    | COLLAPSE
            ))
            || (id == TOGGLE && v.snapshot.is_none());
        ShowWindow(b, if hidden { SW_HIDE } else { SW_SHOWNA });
    }
    InvalidateRect(hwnd, null(), 0);
}

fn panel_reply(status: Result<Option<bool>>, query: impl FnOnce() -> Result<Snapshot>) -> PanelReply {
    let snapshot = if matches!(status, Ok(Some(true))) { query().ok() } else { None };
    (status, snapshot)
}

unsafe fn refresh(hwnd: HWND) {
    if OPERATIONS.with_borrow(Operations::busy) {
        pump(hwnd);
        return;
    }
    let target = hwnd as usize;
    POLL.with_borrow_mut(|poll| poll.start(
        || panel_reply(service_running(), || call(panel_request())),
        move || { PostMessageW(target as HWND, POLLED, 0, 0); },
    ));
}

unsafe fn apply_poll(hwnd: HWND, (status, snapshot): PanelReply) {
    let old = view();
    if old.installed_ui && matches!(status, Ok(None)) && !old.busy && !OPERATIONS.with_borrow(Operations::busy) {
        DestroyWindow(hwnd);
        return;
    }
    let mut v = View {
        snapshot,
        error: status.is_err(),
        status: status.ok().flatten(),
        ..old.clone()
    };
    let pending = |v: &View| v.snapshot.as_ref().and_then(|s| s.pending.clone());
    let controller = |v: &View| v.snapshot.as_ref().and_then(|s| s.controller.clone());
    let changed = controller(&v) != controller(&old);
    if old.status() != v.status() || !old.added || changed {
        v.added = notify_icon(hwnd, &v, if old.added { NIM_MODIFY } else { NIM_ADD })
            || (!old.added && notify_icon(hwnd, &v, NIM_MODIFY));
    }
    tray::publish_service_icon(hwnd, v.added && v.installed_ui);
    if v.installed_ui && pending(&v) != pending(&old) {
        let request = pending(&v);
        if v.added {
            pairing_notice(hwnd, request.is_some().then(tr::pair_request_hint));
        }
        if let Some((id, _)) = request {
            review::open(id);
        }
    }
    if v.added && v.installed_ui {
        if let Some(name) = v.snapshot.as_ref().and_then(|s| s.paired.as_deref()) {
            if old.snapshot.as_ref().and_then(|s| s.paired.as_deref()) != Some(name) {
                pairing_notice(hwnd, Some(&tr::paired_with(name)));
            }
        }
    }
    // When the shell is down the GPUI client can provide its own taskbar
    // button. Only fall back to the native panel if it is the sole UI.
    let fallback = !v.added && FindWindowW(wide("DeskPane.Client.v1").as_ptr(), null()).is_null();
    let recover = fallback && IsWindowVisible(hwnd) == 0;
    let retire = !fallback && old.fallback && IsIconic(hwnd) != 0;
    v.fallback = recover || (fallback && old.fallback && IsIconic(hwnd) != 0);
    VIEW.with_borrow_mut(|state| *state = v.clone());
    layout(hwnd, &v);
    let notice = v.snapshot.as_ref().and_then(Snapshot::control_notice);
    if v.snapshot.is_some() || v.status != Some(true) {
        bar::update(v.bar, notice);
    }
    // A failed shell registration must leave a way back without opening a
    // large window or taking focus on each poll.
    if recover {
        tray::recover_minimized(hwnd);
    } else if retire {
        tray::hide_minimized(hwnd);
    }
}

// Pairing requests never contain peer-provided text. Success uses the bounded device label.
// Clearing szInfo removes a pending notice on cancellation or expiry.
unsafe fn pairing_notice(hwnd: HWND, message: Option<&str>) {
    let mut icon: NOTIFYICONDATAW = zeroed();
    icon.cbSize = size_of_val(&icon) as _;
    icon.hWnd = hwnd;
    icon.uID = 1;
    icon.uFlags = NIF_INFO;
    if let Some(message) = message {
        icon.dwInfoFlags = NIIF_INFO;
        let title = wide(TITLE);
        let body = wide(message);
        icon.szInfoTitle[..title.len()].copy_from_slice(&title);
        icon.szInfo[..body.len()].copy_from_slice(&body);
    }
    Shell_NotifyIconW(NIM_MODIFY, &icon);
}

unsafe fn notify_icon(hwnd: HWND, v: &View, action: u32) -> bool {
    let look = IconLook {
        enabled: v.enabled(),
        active: v.active(),
        warning: v.error || (v.status == Some(true) && v.snapshot.is_none()),
    };
    let tip = format!(
        "DeskPane · {} {}",
        v.status(),
        v.snapshot
            .as_ref()
            .and_then(|s| s.controller.as_deref())
            .unwrap_or("")
    );
    tray::notify_icon(hwnd, action, TRAY, look, &tip)
}

/// The DeskPane application, where it is installed next to the service. It
/// replaces this window, so that the computer has one interface. A second
/// start only brings the running one to the front.
fn open_application(v: &View) -> bool {
    let start = || -> Result<bool> {
        // The tray is the installed program. Without a role it is the application.
        let path = installed()?;
        if !v.installed_ui || !path.is_file() {
            return Ok(false);
        }
        std::process::Command::new(path).spawn()?;
        Ok(true)
    };
    start().unwrap_or(false)
}

unsafe fn popup(hwnd: HWND, menu: HMENU, original: &View) {
    let mut pt = zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let choice = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        null(),
    ) as usize;
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    match choice {
        0 => (),
        n if (FIRST_GUEST..FIRST_GUEST + 8).contains(&n) => {
            if let Some(guest) = original.snapshot.as_ref().and_then(|s| s.access.as_ref())
                .and_then(|a| a.visitors.get(n - FIRST_GUEST)) {
                send_action(hwnd, n, Request::EndVisit { id: guest.id.clone() });
            }
        }
        DISCONNECT_DESKTOP | DISCONNECT_ALL => {
            // WM_TIMER may have changed VIEW while TrackPopupMenu was open.
            let offered = original.snapshot.as_ref().and_then(Snapshot::disconnect_target);
            if let Err(e) = disconnect(hwnd, choice, offered) {
                error(&e.to_string());
            }
        }
        GENERATE | LEGACY | PAIR | CANCEL_CODE | COPY | COPY_CODE | LINK | NUMBER => {
            if let Err(e) = offer_action(hwnd, choice, original.snapshot.as_ref()) {
                error(&e.to_string());
            }
        }
        _ => {
            PostMessageW(hwnd, WM_COMMAND, choice, 0);
        }
    }
}

/// The visit a click refers to. WM_TIMER may have replaced the one that was
/// shown when the button went down.
fn clicked_target(id: usize) -> Option<DisconnectTarget> {
    (id == DISCONNECT_DESKTOP)
        .then(|| PRESS.take())
        .flatten()
        .unwrap_or_else(|| view().snapshot.as_ref().and_then(Snapshot::disconnect_target))
}

fn disconnect(hwnd: HWND, id: usize, offered: Option<DisconnectTarget>) -> Result<()> {
    if let Some(target) = tray::selected_disconnect(id, offered) {
        dispatch_disconnect(hwnd, target)?;
    }
    Ok(())
}

fn background(hwnd: HWND, id: usize, action: impl FnOnce() -> Result<()> + Send + 'static) {
    if OPERATIONS.with_borrow_mut(|ops| ops.submit(id, Box::new(action))) {
        POLL.with_borrow_mut(TrayPoll::invalidate);
        pump(hwnd);
    }
}

// Poll and action reads share one slot. A nested menu or confirmation
// loop may dispatch more clicks before the current worker completes.
fn pump(hwnd: HWND) {
    if POLL.with_borrow(TrayPoll::pending) { return; }
    let work = OPERATIONS.with_borrow_mut(|ops| {
        if ops.running.is_some() || matches!(ops.closing, Some(Closing::Asking)) { return None; }
        let (id, action) = if let Some(job) = ops.queue.pop_front() {
            job
        } else if let Some(Closing::Waiting(at)) = ops.closing {
            if view().busy { return None; }
            ops.closing = Some(Closing::Checking(at));
            let send = action_client();
            let close: Operation = Box::new(move || {
                if action_running()? == Some(true) { disconnect_on_exit(send)?; }
                Ok(())
            });
            (EXIT, close)
        } else {
            return None;
        };
        ops.running = Some(id);
        Some(action)
    });
    if let Some(action) = work {
        let target = hwnd as usize;
        std::thread::spawn(move || {
            let status = match action() {
                Ok(()) => 0,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => 2,
                Err(_) => 1,
            };
            unsafe { PostMessageW(target as HWND, ACTION_DONE, status, 0); }
        });
    }
}

fn disconnect_on_exit(mut send: impl FnMut(Request) -> Result<Snapshot>) -> Result<()> {
    let s = send(Request::TrayStatus {})?;
    if s.controller.is_some() || s.terminals != 0 || s.file_transfers != 0 {
        send(Request::Disconnect {})?;
    }
    Ok(())
}

fn send_action(hwnd: HWND, id: usize, request: Request) {
    let send = action_client();
    background(hwnd, id, move || send(request).map(drop));
}

fn dispatch_disconnect(hwnd: HWND, target: DisconnectTarget) -> Result<()> {
    if target.request(view().snapshot.as_ref()).is_none() {
        return Ok(());
    }
    let send = action_client();
    background(hwnd, DISCONNECT_DESKTOP, move || {
        let latest = send(Request::TrayStatus {})?;
        if let Some(request) = target.request(Some(&latest)) { send(request)?; }
        Ok(())
    });
    Ok(())
}

unsafe fn menu(hwnd: HWND) {
    let v = view();
    popup(hwnd, build_menu(&v), &v);
}

unsafe fn build_menu(v: &View) -> HMENU {
    let menu = CreatePopupMenu();
    let item = |id, label: &str, flags| AppendMenuW(menu, flags, id, wide(label).as_ptr());
    item(0, TITLE, MF_GRAYED);
    item(0, v.status(), MF_GRAYED);
    if let Some(a) = v.snapshot.as_ref().and_then(|s| s.access.as_ref()) {
        if let Some(number) = &a.number {
            item(NUMBER, &format!("{}  {number} · {}", tr::short_number(), tr::copy()), 0);
            item(CHANGE, tr::number_change(), if !v.enabled() || a.change.blocked() { MF_GRAYED } else { 0 });
        }
        for message in [a.availability().map(String::from), a.receipt(), a.result(), a.blocker().map(String::from)].into_iter().flatten() {
            item(0, &message, MF_GRAYED);
        }
        if let Some(s) = &v.snapshot {
            if s.seconds > 0 {
                item(0, &format!("{} · {}", a.purpose.title(), tr::expires_in(s.seconds / 60, s.seconds % 60)), MF_GRAYED);
                item(0, tr::replace_offer(), MF_GRAYED);
            }
            if s.code.is_some() && a.link_available() { item(LINK, tr::copy_link(), 0); }
            let flags = |purpose| if s.allows_code(purpose) { 0 } else { MF_GRAYED };
            item(PAIR, tr::use_pair(), flags(Use::Pair));
            item(LEGACY, tr::make_digits(), flags(Use::Legacy));
        }
        for (index, guest) in a.visitors.iter().enumerate() {
            let seconds = guest.seconds;
            let state = if guest.connected {
                tr::guest_in_use(format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60))
            } else if seconds != 0 {
                tr::guest_gap(format!("{}:{:02}", seconds / 60, seconds % 60))
            } else {
                tr::guest_idle().to_owned()
            };
            item(FIRST_GUEST + index, &format!("{} · {} · {state}", tr::end_guest(), guest.name.replace('&', "&&")), 0);
        }
    } else if let Some(iroh) = v.snapshot.as_ref().and_then(|s| s.iroh.as_ref()) {
        item(
            0,
            &tr::network_summary(format_iroh_summary(iroh)),
            MF_GRAYED,
        );
    }
    if let Some(wait) = v.snapshot.as_ref().and_then(|s| s.retry_seconds) {
        item(0, &tr::code_retry(wait), MF_GRAYED);
    }
    item(0, "", MF_SEPARATOR);
    if v.installed_ui && v.snapshot.as_ref().is_some_and(|s| s.pending.is_some()) {
        item(APPROVE, tr::review_action(), 0);
    }
    item(OPEN, tr::open_app(), 0);
    SetMenuDefaultItem(menu, OPEN as _, 0);
    if v.snapshot.as_ref().is_some_and(|s| s.code.is_some()) {
        item(COPY_CODE, tr::copy_code(), 0);
    }
    for (id, name, _, enabled) in v.buttons() {
        if matches!(id, DENY | APPROVE | COLLAPSE)
            || (!enabled
                && matches!(
                    id,
                    REMOVE | TICKET | ADDRESS | COPY | CANCEL_CODE | DISCONNECT_DESKTOP | DISCONNECT_ALL
                ))
            || (id == GENERATE && v.snapshot.as_ref().is_some_and(|s| s.access.is_none() && s.code.is_some()))
            || (id == TICKET && v.snapshot.as_ref().is_some_and(|s| s.access.is_some()))
        {
            continue;
        }
        if id == TOGGLE || id == START {
            item(0, "", MF_SEPARATOR);
        }
        item(
            id,
            match id {
                TOGGLE => tr::remote_access(),
                _ => name,
            },
            if !enabled {
                MF_GRAYED
            } else if id == TOGGLE && v.enabled() {
                MF_CHECKED
            } else {
                0
            },
        );
    }
    item(0, "", MF_SEPARATOR);
    item(EXIT, tr::quit_tray(), 0);
    menu
}

unsafe fn copy(hwnd: HWND, text: String, private: bool) -> Result<()> {
    copy_on(hwnd, text, private, ordinary)
}

pub(super) unsafe fn copy_on(
    hwnd: HWND, text: String, private: bool, ordinary: fn() -> bool,
) -> Result<()> {
    let data = wide(text);
    checked(OpenClipboard(hwnd))?;
    let result = (|| {
        if !ordinary() {
            return Err(denied());
        }
        checked(EmptyClipboard())?;
        if private {
            crate::desktop::windows::mark_pairing_clipboard().map_err(io::Error::other)?;
        }
        let mem = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2);
        if mem.is_null() {
            return Err(io::Error::last_os_error());
        }
        let ptr = GlobalLock(mem);
        if !ptr.is_null() {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast(), data.len());
            GlobalUnlock(mem);
            if !SetClipboardData(13, mem).is_null() {
                return Ok(());
            }
        }
        let err = io::Error::last_os_error();
        GlobalFree(mem);
        Err(err)
    })();
    CloseClipboard();
    result
}

unsafe fn offer_action(hwnd: HWND, id: usize, original: Option<&Snapshot>) -> Result<()> {
    let changed = || io::Error::other(tr::menu_changed());
    let shown = original.ok_or_else(changed)?;
    let latest = view().snapshot.ok_or_else(changed)?;
    if shown.offer_id() != latest.offer_id() { return Err(changed()); }
    if id == CANCEL_CODE {
        send_action(hwnd, id, shown.selected_void(&latest).ok_or_else(changed)?);
        return Ok(());
    }
    if matches!(id, COPY | COPY_CODE | LINK | NUMBER) {
        let payload = move |shown: &Snapshot, fresh: &Snapshot| {
            if id == NUMBER {
                shown.selected_number(fresh)
            } else {
                shown.selected_copy(fresh, id == LINK, id == COPY_CODE)
            }
        };
        if payload(shown, &latest).is_none() { return Err(changed()); }
        let shown = shown.clone();
        let target = hwnd as usize;
        let send = action_client();
        #[cfg(test)]
        let copy = tests::clipboard();
        background(hwnd, COPY, move || {
            let fresh = send(panel_request())?;
            let text = payload(&shown, &fresh)
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
            copy(target as HWND, text, id != NUMBER)
        });
        return Ok(());
    }
    let purpose = match id {
        GENERATE if shown.access.is_some() => Use::Temporary,
        GENERATE | LEGACY => Use::Legacy,
        PAIR => Use::Pair,
        _ => return Err(changed()),
    };
    let role = match shown.selected_code(purpose, &latest).ok_or_else(changed)? {
        Request::ReplaceCode { purpose, expected, .. } => Role::ReplaceCode(purpose, expected),
        Request::Generate {} => Role::Generate,
        _ => return Err(changed()),
    };
    start_role(hwnd, &role.argument())
}

fn request_exit(hwnd: HWND, ask: impl FnOnce() -> bool) {
    if OPERATIONS.with_borrow(|ops| ops.closing.is_none()) && ask() {
        OPERATIONS.with_borrow_mut(|ops| ops.closing = Some(Closing::Waiting(std::time::Instant::now())));
        POLL.with_borrow_mut(TrayPoll::invalidate);
        pump(hwnd);
    }
}

// MessageBox dispatches timer and completion messages. Keep the queue
// paused while the user decides, without holding a RefCell borrow.
unsafe fn quit_anyway(hwnd: HWND, warning: &str) {
    if confirm_exit(warning) {
        DestroyWindow(hwnd);
    } else {
        OPERATIONS.with_borrow_mut(|ops| ops.closing = None);
        pump(hwnd);
    }
}

unsafe fn command(hwnd: HWND, id: usize) -> Result<()> {
    let v = view();
    let s = v.snapshot.clone().unwrap_or_default();
    let role = match id {
        OPEN => {
            if open_application(&v) {
                return Ok(());
            }
            tray::restore_main(hwnd);
            return Ok(());
        }
        EXIT => {
            request_exit(hwnd, || confirm(tr::quit_tray_warning()));
            return Ok(());
        }
        GENERATE | LEGACY | PAIR | CANCEL_CODE | COPY | COPY_CODE | LINK | NUMBER => {
            let shown = OFFER.take();
            return offer_action(hwnd, id, shown.as_ref().or(v.snapshot.as_ref()));
        }
        CHANGE => {
            if admin() && !confirm(tr::number_effect()) { return Ok(()); }
            "--change-number"
        }
        COLLAPSE => {
            ShowWindow(hwnd, if v.added { SW_HIDE } else { SW_SHOWMINNOACTIVE });
            return Ok(());
        }
        DISCONNECT_DESKTOP | DISCONNECT_ALL => return disconnect(hwnd, id, clicked_target(id)),
        ADDRESS => return copy(hwnd, s.addresses.lan.ok_or_else(denied)?, false),
        TICKET => return copy(hwnd, s.addresses.ticket.ok_or_else(denied)?, false),
        TOGGLE if s.enabled => {
            if confirm(tr::pause_warning()) {
                send_action(hwnd, id, Request::Pause {});
            }
            return Ok(());
        }
        TOGGLE => "--resume",
        START => match v.status {
            None => "--install",
            Some(false) => "--start",
            Some(true) if confirm(tr::stop_warning()) => {
                "--stop"
            }
            _ => return Ok(()),
        },
        REMOVE if confirm(tr::remove_warning()) => {
            "--uninstall"
        }
        DENY => {
            send_action(hwnd, id, Request::Deny { id: s.pending.ok_or_else(denied)?.0 });
            return Ok(());
        }
        APPROVE => {
            if v.installed_ui {
                review::open(s.pending.ok_or_else(denied)?.0);
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    start_role(hwnd, role)
}

unsafe fn start_role(hwnd: HWND, role: &str) -> Result<()> {
    if !view().busy && OPERATIONS.with_borrow(|ops| ops.closing.is_none()) {
        VIEW.with_borrow_mut(|v| v.busy = true);
        let target = hwnd as usize;
        let role = role.to_owned();
        std::thread::spawn(move || {
            if let Err(err) = launch_helper(target as HWND, &role) {
                if err.raw_os_error() != Some(ERROR_CANCELLED as _) {
                    error(&err.to_string());
                }
            }
            PostMessageW(target as HWND, DONE, 0, 0);
        });
    }
    Ok(())
}

fn format_iroh_summary(iroh: &crate::iroh_server::IrohStatus) -> String {
    let route = if iroh.relay_url.is_some() && iroh.mdns {
        tr::lan_relay()
    } else if iroh.relay_url.is_some() {
        tr::relay_ready()
    } else if iroh.mdns {
        tr::lan()
    } else if iroh.ticket.is_some() {
        tr::route_direct()
    } else {
        tr::waiting_route()
    };
    format!("{} · {route}", short_hex(&iroh.endpoint_id))
}

fn rgb(value: u32) -> u32 {
    value.swap_bytes() >> 8
}
unsafe fn card(dc: HDC, r: RECT, fill: u32, edge: u32, radius: i32) {
    let brush = CreateSolidBrush(rgb(fill));
    let pen = CreatePen(PS_SOLID, 1, rgb(edge));
    let old_brush = SelectObject(dc, brush);
    let old_pen = SelectObject(dc, pen);
    RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(pen);
    DeleteObject(brush);
}

unsafe fn text(dc: HDC, mut r: RECT, s: &str, size: i32, color: u32, style: u32) {
    let face = wide(if style & 4 != 0 {
        "Consolas"
    } else {
        match tr::current() {
            tr::Language::Traditional => "Microsoft JhengHei UI",
            tr::Language::Simplified => "Microsoft YaHei UI",
            tr::Language::English => "Segoe UI",
        }
    });
    let font = CreateFontW(
        -size,
        0,
        0,
        0,
        if style & 1 != 0 { 600 } else { 400 },
        0,
        0,
        0,
        DEFAULT_CHARSET as _,
        0,
        0,
        CLEARTYPE_QUALITY as _,
        0,
        face.as_ptr(),
    );
    let old = SelectObject(dc, font);
    SetTextColor(dc, rgb(color));
    SetBkMode(dc, TRANSPARENT as _);
    DrawTextW(
        dc,
        wide(s).as_ptr(),
        -1,
        &mut r,
        DT_VCENTER
            | DT_SINGLELINE
            | DT_NOPREFIX
            | DT_END_ELLIPSIS
            | if style & 2 != 0 { DT_CENTER } else { 0 },
    );
    SelectObject(dc, old);
    DeleteObject(font);
}

unsafe fn paint(hwnd: HWND) {
    let v = view();
    let s = v.snapshot.clone().unwrap_or_default();
    let mut ps = zeroed();
    let front = BeginPaint(hwnd, &mut ps);
    let mut r = zeroed();
    GetClientRect(hwnd, &mut r);
    let dc = CreateCompatibleDC(front);
    let bitmap = CreateCompatibleBitmap(front, r.right, r.bottom);
    let old = SelectObject(dc, bitmap);
    let rect = |x, y, w, h| v.rect(x, y, w, h);
    let label = |x, y, w, h, t: &str, size, color, style| {
        text(dc, rect(x, y, w, h), t, v.scale(size), color, style)
    };
    let block = |x, y, w, h, bg, border, diameter| {
        card(dc, rect(x, y, w, h), bg, border, v.scale(diameter))
    };
    block(0, 0, 860, 548, 0xfafafa, 0xfafafa, 0);
    block(22, 21, 24, 18, BLUE, BLUE, 6);
    block(30, 28, 24, 18, INK, INK, 6);
    label(66, 14, 180, 40, "DeskPane", 20, INK, 1);
    label(242, 16, 150, 36, tr::local_host(), 15, MUTED, 1);
    let (bg, fg) = if v.enabled() {
        (0xdcfce7, 0x166534)
    } else {
        (0xf4f4f5, MUTED)
    };
    block(616, 16, 222, 36, bg, bg, 30);
    label(618, 16, 218, 36, v.status(), 14, fg, 3);
    let (bg, fg, secondary) = if v.active() {
        (BLUE, WHITE, 0xeff6ff)
    } else {
        (0xeff6ff, INK, MUTED)
    };
    block(
        22,
        68,
        816,
        120,
        bg,
        if v.active() { BLUE } else { 0xbfdbfe },
        24,
    );
    let title = if v.active() {
        tr::control_time(v.elapsed())
    } else {
        v.status().to_owned()
    };
    label(44, 85, 440, 44, &title, 27, fg, 1);
    let detail = if let Some(error) = &s.input_error {
        tr::input_error(tr::peer_message(error))
    } else if let Some(peer) = &s.controller {
        format!(
            "{}   ·   {}   ·   {}",
            if peer.is_empty() { tr::paired_device() } else { peer },
            s.host,
            if s.clipboard_active {
                tr::input_clipboard()
            } else {
                tr::input_control()
            }
        )
    } else if v.terminals() != 0 {
        tr::terminal_count(&s.host, s.terminals)
    } else if v.enabled() {
        tr::paired_allowed(&s.host)
    } else if v.status == Some(true) && v.snapshot.is_none() {
        tr::check_port(SERVICE_PORT)
    } else {
        tr::start_to_pair().into()
    };
    label(44, 132, 585, 34, &detail, 14, secondary, 0);
    block(22, 208, 452, 316, WHITE, BORDER, 24);
    label(44, 221, 244, 34, s.access.as_ref().map_or_else(tr::pair_new_device, |a| a.purpose.title()), 16, INK, 1);
    if s.seconds > 0 {
        label(
            294,
            222,
            160,
            30,
            &tr::expires_in(s.seconds / 60, s.seconds % 60),
            13,
            MUTED,
            2,
        );
    }
    block(44, 256, 408, 38, 0xf4f4f5, 0xf4f4f5, 12);
    let hint = pairing_hint(&s);
    label(
        44,
        256,
        408,
        38,
        s.display_code().as_deref().unwrap_or(&hint),
        if s.code.is_some() { 28 } else { 14 },
        INK,
        7,
    );
    label(44, 348, 72, 32, tr::lan(), 14, MUTED, 0);
    label(
        118,
        348,
        222,
        32,
        s.addresses.lan.as_deref().unwrap_or(tr::no_address()),
        14,
        INK,
        4,
    );
    label(44, 390, 72, 32, tr::network(), 14, MUTED, 0);
    let iroh_line = if let Some(iroh) = &s.iroh {
        format_iroh_summary(iroh)
    } else if s.addresses.ticket.is_some() {
        tr::ready().to_owned()
    } else if v.snapshot.is_some() {
        tr::not_enabled().to_owned()
    } else {
        "—".to_owned()
    };
    label(118, 390, 222, 32, &iroh_line, 13, INK, 4);
    label(44, 432, 72, 28, tr::fingerprint_short(), 14, MUTED, 0);
    let fp = if s.fingerprint.len() == 64 {
        format!("{}…{}", &s.fingerprint[..10], &s.fingerprint[54..])
    } else {
        "—".to_owned()
    };
    label(118, 432, 334, 28, &fp, 13, INK, 4);
    label(
        44,
        474,
        405,
        32,
        tr::share_securely(),
        13,
        MUTED,
        0,
    );
    block(498, 208, 340, 150, WHITE, BORDER, 24);
    label(520, 221, 292, 34, tr::windows_service(), 16, INK, 1);
    label(
        520,
        254,
        292,
        32,
        if v.busy {
            tr::waiting_admin()
        } else {
            tr::autostart()
        },
        13,
        MUTED,
        0,
    );
    if let Some((_, peer)) = &s.pending {
        block(498, 378, 340, 146, 0xfffbeb, 0xfde68a, 24);
        label(
            520,
            390,
            296,
            30,
            &tr::peer_request(peer),
            15,
            0x92400e,
            1,
        );
        label(
            520,
            419,
            296,
            29,
            &tr::expires_seconds(s.approval_seconds),
            13,
            0x92400e,
            0,
        );
    } else {
        block(498, 378, 340, 146, WHITE, BORDER, 24);
        if v.snapshot.is_some() {
            let area = rect(520, 390, 296, 120);
            review::paragraph(
                dc,
                area,
                tr::service_code_warning(),
                v.scale(14),
                INK,
                false,
                true,
            );
        } else {
            label(
                520,
                470,
                296,
                36,
                tr::tray_hint(),
                14,
                MUTED,
                0,
            );
        }
    }
    BitBlt(front, 0, 0, r.right, r.bottom, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old);
    DeleteObject(bitmap);
    DeleteDC(dc);
    EndPaint(hwnd, &ps);
}

unsafe fn button(d: &DRAWITEMSTRUCT) {
    let v = view();
    let id = d.CtlID as usize;
    let Some((_, name, _, _)) = v.buttons().into_iter().find(|b| b.0 == id) else {
        return;
    };
    let (bg, fg, edge) = if d.itemState & ODS_DISABLED != 0 {
        (0xf4f4f5, 0x71717a, BORDER)
    } else if matches!(id, REMOVE | DISCONNECT_DESKTOP | DISCONNECT_ALL)
        || (id == TOGGLE && v.enabled())
    {
        (WHITE, RED, 0xfecaca)
    } else if matches!(id, START | COPY | APPROVE) {
        (INK, WHITE, INK)
    } else {
        (WHITE, INK, BORDER)
    };
    card(
        d.hDC,
        d.rcItem,
        if d.itemState & ODS_SELECTED != 0 {
            BLUE
        } else {
            bg
        },
        edge,
        v.scale(12),
    );
    text(
        d.hDC,
        d.rcItem,
        name,
        v.scale(14),
        if d.itemState & ODS_SELECTED != 0 {
            WHITE
        } else {
            fg
        },
        3,
    );
    if d.itemState & ODS_FOCUS != 0 {
        DrawFocusRect(d.hDC, &d.rcItem);
    }
}

unsafe fn create_buttons(hwnd: HWND, module: HINSTANCE) -> Result<()> {
    for (id, name, _, _) in view().buttons() {
        let b = CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide(name).as_ptr(),
            WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
            0,
            0,
            0,
            0,
            hwnd,
            id as _,
            module,
            null(),
        );
        if b.is_null() {
            return Err(io::Error::last_os_error());
        }
        if matches!(id, DISCONNECT_DESKTOP | GENERATE | CANCEL_CODE | COPY) {
            let original = GetWindowLongPtrW(b, GWLP_WNDPROC);
            BUTTON.set(std::mem::transmute::<isize, WNDPROC>(original));
            SetWindowLongPtrW(b, GWLP_WNDPROC, disconnect_button as *const () as isize);
        }
    }
    Ok(())
}

/// Remembers the visit on screen when the button goes down. The standard
/// button reports a click only on release, after any number of refreshes.
unsafe extern "system" fn disconnect_button(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let space = w == VK_SPACE as usize;
    // Bit 30 marks a repeat of a key that is already down.
    let down = matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK)
        || (msg == WM_KEYDOWN && space && l & (1 << 30) == 0);
    if down && GetCapture() != hwnd {
        OFFER.set(view().snapshot);
        let offered = view().snapshot.as_ref().and_then(Snapshot::disconnect_target);
        PRESS.set(Some(offered));
    }
    let result = CallWindowProcW(BUTTON.get(), hwnd, msg, w, l);
    // A click has reached the panel by now. Forget a press that ended elsewhere.
    let up = msg == WM_LBUTTONUP || (msg == WM_KEYUP && space);
    if up && GetCapture() != hwnd {
        PRESS.set(None);
        OFFER.set(None);
    }
    result
}

unsafe fn resize(hwnd: HWND, dpi: u32) {
    VIEW.with_borrow_mut(|v| v.dpi = dpi as i32);
    let mut r = view().rect(0, 0, 860, 548);
    AdjustWindowRectExForDpi(&mut r, STYLE, 0, 0, dpi);
    SetWindowPos(
        hwnd,
        null_mut(),
        0,
        0,
        r.right - r.left,
        r.bottom - r.top,
        SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER,
    );
    layout(hwnd, &view());
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            let overdue = OPERATIONS.with_borrow_mut(|ops| ops.overdue(std::time::Instant::now()));
            if let Some(warning) = overdue {
                quit_anyway(hwnd, warning);
            } else {
                refresh(hwnd);
            }
        }
        POLLED => match POLL.with_borrow_mut(TrayPoll::take) {
            Some(reply) => apply_poll(hwnd, reply),
            None => refresh(hwnd),
        },
        ACTION_DONE => {
            let action = OPERATIONS.with_borrow_mut(|ops| ops.running.take());
            if action == Some(EXIT) {
                // A late reply cannot undo a decision to stay or satisfy
                // a new exit request made after the previous check timed out.
                if !OPERATIONS.with_borrow(|ops| matches!(ops.closing, Some(Closing::Checking(_)))) {
                    pump(hwnd);
                } else if w == 0 {
                    DestroyWindow(hwnd);
                } else {
                    OPERATIONS.with_borrow_mut(|ops| ops.closing = Some(Closing::Asking));
                    quit_anyway(hwnd, tr::tray_exit_unknown());
                }
                return 0;
            }
            if w != 0 {
                OPERATIONS.with_borrow_mut(|ops| {
                    if matches!(ops.closing, Some(Closing::Waiting(_))) { ops.closing = None; }
                });
                error(if w == 2 { tr::menu_changed() } else { tr::query_failed() });
            }
            refresh(hwnd);
        }
        WM_PAINT => paint(hwnd),
        WM_DRAWITEM if l != 0 => {
            button(&*(l as *const DRAWITEMSTRUCT));
            return 1;
        }
        WM_DPICHANGED => resize(hwnd, (w & 0xffff) as _),
        WM_COMMAND if w & 0xffff == IDCANCEL as usize => {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        WM_COMMAND => {
            let result = if w == DISCONNECT_DESKTOP && l == 0 {
                bar::target().map_or(Ok(()), |target| dispatch_disconnect(hwnd, target))
            } else {
                command(hwnd, w & 0xffff)
            };
            if let Err(e) = result {
                error(&e.to_string());
            }
            // The operation's completion triggers the next read. A
            // duplicate click must not enqueue an extra status query.
        }
        DONE => {
            POLL.with_borrow_mut(TrayPoll::invalidate);
            VIEW.with_borrow_mut(|v| v.busy = false);
            refresh(hwnd);
        }
        TRAY => match l as u32 {
            NIN_BALLOONUSERCLICK => {
                let _ = command(hwnd, APPROVE);
            }
            WM_LBUTTONDBLCLK => {
                let _ = command(hwnd, OPEN);
            }
            WM_RBUTTONUP => menu(hwnd),
            _ => (),
        },
        WM_SIZE if w == SIZE_MINIMIZED as usize && view().added && view().active() => {
            tray::hide_minimized(hwnd);
        }
        WM_CLOSE => {
            ShowWindow(
                hwnd,
                if view().added {
                    SW_HIDE
                } else {
                    SW_SHOWMINNOACTIVE
                },
            );
        }
        WM_DESTROY => {
            tray::publish_service_icon(hwnd, false);
            let bar = view().bar;
            if !bar.is_null() {
                DestroyWindow(bar);
            }
            notify_icon(hwnd, &view(), NIM_DELETE);
            PostQuitMessage(0);
        }
        _ if msg != 0 && msg == VIEW.with_borrow(|v| v.taskbar) => {
            tray::publish_service_icon(hwnd, false);
            VIEW.with_borrow_mut(|v| v.added = false);
            refresh(hwnd);
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
fn tray_instance(name: &str, show: bool) -> Result<Handle> {
    unsafe {
        let name = wide(name);
        let instance = Handle::new(CreateMutexW(null(), 0, name.as_ptr()))?;
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return Ok(instance);
        }
        if show {
            let existing = FindWindowW(wide(CLASS).as_ptr(), null());
            if !existing.is_null() {
                PostMessageW(existing, WM_COMMAND, OPEN, 0);
            }
        }
        // The service may have restarted while the previous tray survived.
        // A duplicate launch tells us nothing about the user's intent.
        std::process::exit(TRAY_ALREADY_RUNNING as i32)
    }
}

pub fn run(show: bool) -> Result<()> {
    let _instance = tray_instance(TRAY_MUTEX, show)?;
    unsafe {
        let class = wide(CLASS);
        let module = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            lpszClassName: class.as_ptr(),
            hInstance: module,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..zeroed()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(io::Error::last_os_error());
        }
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide(TITLE).as_ptr(),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            860,
            548,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let installed_ui = std::env::current_exe()? == installed()?;
        let bar = bar::create(hwnd)?;
        VIEW.with_borrow_mut(|v| {
            v.bar = bar;
            v.installed_ui = installed_ui;
            v.dpi = GetDpiForWindow(hwnd) as _;
            v.taskbar = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        });
        create_buttons(hwnd, module)?;
        resize(hwnd, GetDpiForWindow(hwnd));
        let mut screen: RECT = zeroed();
        let mut window: RECT = zeroed();
        if SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            std::ptr::from_mut(&mut screen).cast(),
            0,
        ) != 0
            && GetWindowRect(hwnd, &mut window) != 0
        {
            SetWindowPos(
                hwnd,
                null_mut(),
                screen.left + (screen.right - screen.left - window.right + window.left).max(0) / 2,
                screen.top + (screen.bottom - screen.top - window.bottom + window.top).max(0) / 2,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        clipboard::start(hwnd);
        refresh(hwnd);
        if show && !open_application(&view()) {
            ShowWindow(hwnd, SW_SHOWNORMAL);
        }
        SetTimer(hwnd, 1, 1000, None);
        let mut msg = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

#[test]
fn duplicate_tray_exits_without_claiming_a_user_quit() -> Result<()> {
    const NAME: &str = "DESKPANE_TEST_TRAY_MUTEX";
    if let Ok(name) = std::env::var(NAME) {
        let _instance = tray_instance(&name, false)?;
        return Ok(());
    }
    let name = format!(r"Local\DeskPane.Test.Tray.{}", uuid::Uuid::new_v4());
    let original = tray_instance(&name, false)?;
    let try_start = || {
        std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "winsvc::ui::duplicate_tray_exits_without_claiming_a_user_quit"])
            .env(NAME, &name)
            .status()
    };
    for _ in 0..2 {
        assert_eq!(try_start()?.code(), Some(TRAY_ALREADY_RUNNING as i32));
    }
    drop(original);
    assert!(try_start()?.success());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::DesktopVisit;
    use std::sync::{Arc, Mutex};

    #[test]
    fn an_open_menu_cannot_target_a_replacement_or_a_missing_service_reply() {
        let mut shown = visit("one");
        shown.access = Some(AccessPanel { generation: 1, ..Default::default() });
        let mut latest = shown.clone();
        latest.access = Some(AccessPanel { generation: 2, purpose: Use::Pair, ..Default::default() });
        for snapshot in [Some(latest), None] {
            VIEW.with_borrow_mut(|view| view.snapshot = snapshot);
            for id in [COPY, COPY_CODE, LINK, NUMBER, CANCEL_CODE, GENERATE, PAIR, LEGACY] {
                let err = unsafe { offer_action(null_mut(), id, Some(&shown)) }.unwrap_err();
                assert_eq!(err.to_string(), tr::menu_changed());
                // The panel button path also keeps the snapshot at press time.
                OFFER.set(Some(shown.clone()));
                let err = unsafe { command(null_mut(), id) }.unwrap_err();
                assert_eq!(err.to_string(), tr::menu_changed());
            }
        }
        assert!(!OPERATIONS.with_borrow(Operations::busy));
        assert!(!view().busy);
    }

    #[test]
    fn tray_refuses_copies_after_number_renewal_or_loss_of_reachability() {
        use crate::local::{OfferStatus, Reach};
        let shown = Snapshot {
            code: Some("ABC-DEF".into()),
            seconds: 30,
            access: Some(AccessPanel {
                number: Some("482 913 053".into()), reach: Reach::Ready,
                status: OfferStatus::Open, ..Default::default()
            }),
            ..Default::default()
        };
        for (number, reach) in [(Some("100 000 006"), Reach::Ready), (None, Reach::Offline)] {
            let mut latest = shown.clone();
            let panel = latest.access.as_mut().unwrap();
            panel.number = number.map(String::from);
            panel.reach = reach;
            VIEW.with_borrow_mut(|view| view.snapshot = Some(latest));
            for id in [NUMBER, COPY, LINK, COPY_CODE] {
                let err = unsafe { offer_action(null_mut(), id, Some(&shown)) }.unwrap_err();
                assert_eq!(err.to_string(), tr::menu_changed());
                assert!(!OPERATIONS.with_borrow(Operations::busy));
            }
        }
    }

    #[test]
    fn an_unanswered_panel_query_never_enables_legacy_commands() {
        for kind in [io::ErrorKind::TimedOut, io::ErrorKind::BrokenPipe, io::ErrorKind::WouldBlock] {
            let (_, snapshot) = panel_reply(Ok(Some(true)), || Err(kind.into()));
            VIEW.with_borrow_mut(|view| view.snapshot = snapshot);
            let current = view();
            for (id, _, _, enabled) in current.buttons() {
                if matches!(id, GENERATE | CANCEL_CODE | COPY) {
                    assert!(!enabled);
                    assert!(unsafe { offer_action(null_mut(), id, current.snapshot.as_ref()) }.is_err());
                }
            }
        }
    }

    #[derive(Default)]
    struct Agent {
        writes: Vec<(String, bool)>,
        requests: Vec<Request>,
        replies: std::collections::VecDeque<Result<Snapshot>>,
    }

    thread_local! {
        static AGENT: Arc<Mutex<Agent>> = Arc::default();
        static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static QUIT: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn clipboard() -> impl FnOnce(HWND, String, bool) -> Result<()> + Send {
        let agent = AGENT.with(Arc::clone);
        move |_, text, private| {
            agent.lock().unwrap().writes.push((text, private));
            Ok(())
        }
    }

    #[test]
    fn both_service_menus_copy_legacy_digits_without_a_route() {
        for extended in [false, true] {
            for blank in [false, true] {
                let mut shown = Snapshot {
                    code: Some("123456".into()), seconds: 30,
                    access: extended.then(|| AccessPanel { purpose: Use::Legacy, ..Default::default() }),
                    ..Default::default()
                };
                if blank {
                    shown.addresses.lan = Some("  ".into());
                    shown.addresses.ticket = Some("\t".into());
                }
                VIEW.with_borrow_mut(|v| v.snapshot = Some(shown.clone()));
                AGENT.with(|agent| agent.lock().unwrap().replies.push_back(Ok(shown.clone())));
                // Hold the queue so the real copy worker can run synchronously.
                OPERATIONS.with_borrow_mut(|ops| ops.running = Some(GENERATE));
                unsafe {
                    let menu = build_menu(&view());
                    for id in [COPY, COPY_CODE] {
                        assert_eq!(GetMenuState(menu, id as u32, MF_BYCOMMAND), 0);
                    }
                    DestroyMenu(menu);
                    assert!(offer_action(null_mut(), COPY, Some(&shown)).is_err());
                    assert!(OPERATIONS.with_borrow(|ops| ops.queue.is_empty()));
                    offer_action(null_mut(), COPY_CODE, Some(&shown)).unwrap();
                }
                let (_, work) = OPERATIONS.with_borrow_mut(|ops| ops.queue.pop_front().unwrap());
                work().unwrap();
                AGENT.with(|agent| {
                    let mut agent = agent.lock().unwrap();
                    assert_eq!(std::mem::take(&mut agent.writes), [("123456".to_owned(), true)]);
                });
                OPERATIONS.with_borrow_mut(|ops| ops.running = None);
                assert!(!OPERATIONS.with_borrow(Operations::busy));
            }
        }
    }

    pub(super) fn action_running() -> Result<Option<bool>> {
        Ok(Some(true))
    }

    pub(super) fn action_client() -> impl Fn(Request) -> Result<Snapshot> + Send {
        let agent = AGENT.with(Arc::clone);
        move |request| {
            let mut agent = agent.lock().unwrap();
            agent.requests.push(request);
            agent.replies.pop_front().expect("unexpected agent request")
        }
    }

    pub(super) fn confirm_exit(message: &str) -> bool {
        WARNINGS.with_borrow_mut(|list| list.push(message.to_owned()));
        QUIT.take()
    }

    fn tray(replies: impl IntoIterator<Item = Result<Snapshot>>) -> HWND {
        AGENT.with(|agent| agent.lock().unwrap().replies.extend(replies));
        unsafe {
            // A private message destination. DestroyWindow is real, but the
            // window never publishes an icon, opens a dialog or calls a service.
            let hwnd = CreateWindowExW(
                0, wide("STATIC").as_ptr(), null(), WS_POPUP, 0, 0, 0, 0,
                null_mut(), null_mut(), GetModuleHandleW(null()), null(),
            );
            assert!(!hwnd.is_null());
            assert_ne!(SetTimer(hwnd, 1, 10_000, None), 0);
            hwnd
        }
    }

    fn completed_action(hwnd: HWND, expected: usize, failed: bool) {
        unsafe {
            let mut msg = zeroed();
            // The timer bounds a missing worker reply. It never drives the test.
            loop {
                assert!(GetMessageW(&mut msg, hwnd, WM_TIMER, ACTION_DONE) > 0);
                assert_ne!(msg.message, WM_TIMER, "missing action completion");
                if msg.message == ACTION_DONE { break; }
            }
            assert_eq!(msg.wParam != 0, failed);
            assert_eq!(OPERATIONS.with_borrow(|ops| ops.running), Some(expected));
            proc(hwnd, msg.message, msg.wParam, msg.lParam);
        }
    }

    fn failed_exit(hwnd: HWND, quit: bool) {
        QUIT.set(quit);
        request_exit(hwnd, || true);
        completed_action(hwnd, EXIT, true);
        assert_eq!(WARNINGS.take(), [tr::tray_exit_unknown()]);
        assert_eq!(unsafe { IsWindow(hwnd) } == 0, quit);
        if !quit {
            assert!(!OPERATIONS.with_borrow(Operations::busy));
        }
    }

    #[test]
    fn running_service_without_an_agent_allows_exit() {
        let hwnd = tray([Err(io::ErrorKind::NotFound.into())]);
        failed_exit(hwnd, true);
    }

    #[test]
    fn repeated_timeouts_offer_exit_after_staying_in_the_tray() {
        let hwnd = tray((0..3).map(|_| Err(io::ErrorKind::TimedOut.into())));
        failed_exit(hwnd, false);
        failed_exit(hwnd, false);
        failed_exit(hwnd, true);
        AGENT.with(|agent| assert_eq!(agent.lock().unwrap().requests.len(), 3));
    }

    #[test]
    fn refusing_exit_after_a_failed_disconnect_allows_a_fresh_check() {
        let hwnd = tray([
            Ok(visit("first")), Err(io::ErrorKind::BrokenPipe.into()),
            Ok(visit("second")), Ok(Snapshot::default()),
        ]);
        failed_exit(hwnd, false);
        request_exit(hwnd, || true);
        completed_action(hwnd, EXIT, false);
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
        assert!(WARNINGS.take().is_empty());
        AGENT.with(|agent| assert_eq!(agent.lock().unwrap().requests, [
            Request::TrayStatus {}, Request::Disconnect {},
            Request::TrayStatus {}, Request::Disconnect {},
        ]));
    }

    #[test]
    fn recovering_agent_disconnects_a_session_after_a_failed_check() {
        let hwnd = tray([
            Err(io::ErrorKind::NotFound.into()),
            Ok(visit("recovered")), Ok(Snapshot::default()),
        ]);
        failed_exit(hwnd, false);
        request_exit(hwnd, || true);
        completed_action(hwnd, EXIT, false);
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
        assert!(WARNINGS.take().is_empty());
        AGENT.with(|agent| assert_eq!(agent.lock().unwrap().requests, [
            Request::TrayStatus {}, Request::TrayStatus {}, Request::Disconnect {},
        ]));
    }

    #[test]
    fn exit_waits_for_clicks_behind_a_slow_poll_and_rechecks_after_confirmation() {
        let (release, delay) = std::sync::mpsc::channel();
        let (done, completed) = std::sync::mpsc::channel();
        let shown = visit("one");
        let hwnd = tray([
            Ok(shown.clone()), Ok(shown.clone()), Ok(Snapshot::default()),
            Ok(visit("joined during confirmation")), Ok(Snapshot::default()),
        ]);
        VIEW.with_borrow_mut(|view| view.snapshot = Some(shown.clone()));
        POLL.with_borrow_mut(|poll| poll.start(move || {
            delay.recv().unwrap();
            (Ok(Some(true)), Some(visit("one")))
        }, move || done.send(()).unwrap()));
        for _ in 0..2 {
            unsafe { offer_action(hwnd, CANCEL_CODE, Some(&shown)).unwrap(); }
            dispatch_disconnect(hwnd, shown.disconnect_target().unwrap()).unwrap();
        }
        request_exit(hwnd, || true);
        request_exit(hwnd, || panic!("duplicate prompt"));
        OPERATIONS.with_borrow(|ops| {
            assert!(ops.running.is_none());
            assert_eq!(ops.queue.len(), 2);
        });
        release.send(()).unwrap();
        completed.recv().unwrap();
        unsafe { proc(hwnd, POLLED, 0, 0); }
        for id in [CANCEL_CODE, DISCONNECT_DESKTOP, EXIT] {
            completed_action(hwnd, id, false);
        }
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
        AGENT.with(|agent| assert_eq!(agent.lock().unwrap().requests, [
            Request::CancelCode {}, Request::TrayStatus {},
            Request::DisconnectDesktop { id: "one".into() },
            Request::TrayStatus {}, Request::Disconnect {},
        ]));
    }

    #[test]
    fn pending_action_keeps_its_own_timeout_warning_and_runs_once() {
        let hwnd = tray([Ok(Snapshot::default()), Ok(Snapshot::default())]);
        send_action(hwnd, CANCEL_CODE, Request::CancelCode {});
        request_exit(hwnd, || true);
        OPERATIONS.with_borrow_mut(|ops| {
            ops.closing = Some(Closing::Waiting(std::time::Instant::now() - Duration::from_secs(5)));
        });
        unsafe { proc(hwnd, WM_TIMER, 0, 0); }
        assert_eq!(WARNINGS.take(), [tr::tray_exit_pending()]);
        assert_ne!(unsafe { IsWindow(hwnd) }, 0);
        request_exit(hwnd, || true);
        completed_action(hwnd, CANCEL_CODE, false);
        completed_action(hwnd, EXIT, false);
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
        AGENT.with(|agent| assert_eq!(agent.lock().unwrap().requests, [
            Request::CancelCode {}, Request::TrayStatus {},
        ]));
    }

    #[test]
    fn late_failure_after_the_exit_deadline_does_not_prompt_twice() {
        let hwnd = tray([Err(io::ErrorKind::TimedOut.into()), Ok(Snapshot::default())]);
        request_exit(hwnd, || true);
        OPERATIONS.with_borrow_mut(|ops| {
            let now = std::time::Instant::now();
            ops.closing = Some(Closing::Checking(now - Duration::from_secs(5)));
            assert!(ops.overdue(now - Duration::from_secs(1)).is_none());
        });
        unsafe { proc(hwnd, WM_TIMER, 0, 0); }
        assert_eq!(WARNINGS.take(), [tr::tray_exit_unknown()]);
        request_exit(hwnd, || true);
        completed_action(hwnd, EXIT, true);
        assert!(WARNINGS.take().is_empty());
        assert_ne!(unsafe { IsWindow(hwnd) }, 0);
        completed_action(hwnd, EXIT, false);
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
    }

    #[test]
    fn invalidating_a_hidden_code_is_distinct_from_disconnect_and_copy() {
        let view = View {
            snapshot: Some(Snapshot { seconds: 60, ..Default::default() }),
            ..Default::default()
        };
        let mut ids = std::collections::HashSet::new();
        for (id, _, _, enabled) in view.buttons() {
            assert!(ids.insert(id));
            if id == COPY || id == CANCEL_CODE {
                assert_eq!(enabled, id == CANCEL_CODE);
            }
        }
        assert!(ids.contains(&CANCEL_CODE));
    }

    thread_local! {
        static CLICKS: RefCell<Vec<DisconnectTarget>> = const { RefCell::new(Vec::new()) };
    }

    /// Resolves a click like the panel does, without calling the service.
    unsafe extern "system" fn panel(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_COMMAND {
            let id = w & 0xffff;
            let target = tray::selected_disconnect(id, clicked_target(id));
            CLICKS.with_borrow_mut(|clicks| clicks.extend(target));
            return 0;
        }
        DefWindowProcW(hwnd, msg, w, l)
    }

    fn visit(id: &str) -> Snapshot {
        Snapshot {
            controller: Some("Same name".into()),
            desktop: Some(DesktopVisit {
                id: id.into(),
                acquisition: 1,
                control_seconds: Some(0),
            }),
            enabled: true,
            ..Snapshot::default()
        }
    }

    /// What a status refresh does to the panel.
    unsafe fn show(hwnd: HWND, id: &str) {
        VIEW.with_borrow_mut(|v| v.snapshot = Some(visit(id)));
        layout(hwnd, &view());
    }

    #[test]
    fn a_held_disconnect_button_keeps_the_visit_it_was_pressed_for() {
        unsafe {
            let class = wide("DeskPane.Test.Panel");
            let module = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(panel),
                lpszClassName: class.as_ptr(),
                hInstance: module,
                ..zeroed()
            };
            assert_ne!(RegisterClassW(&wc), 0);
            // Real buttons on a window that is never shown.
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                860,
                548,
                null_mut(),
                null_mut(),
                module,
                null(),
            );
            assert!(!hwnd.is_null());
            VIEW.with_borrow_mut(|v| {
                v.dpi = 96;
                v.status = Some(true);
            });
            create_buttons(hwnd, module).unwrap();
            let button = GetDlgItem(hwnd, DISCONNECT_DESKTOP as _);
            let inside = (10 << 16) | 10;
            let mouse = [(WM_LBUTTONDOWN, 1, inside), (WM_LBUTTONUP, 0, inside)];
            let space = VK_SPACE as usize;
            let key = [(WM_KEYDOWN, space, 1), (WM_KEYUP, space, 0xc0000001)];
            let desktop = |id: &str| DisconnectTarget::Desktop(id.into());

            for [down, up] in [mouse, key] {
                show(hwnd, "first");
                SendMessageW(button, down.0, down.1, down.2);
                show(hwnd, "second");
                // Holding the key repeats it and must not select the new visit.
                if down.0 == WM_KEYDOWN {
                    SendMessageW(button, down.0, down.1, down.2 | (1 << 30));
                }
                SendMessageW(button, up.0, up.1, up.2);
                let clicks = CLICKS.take();
                assert_eq!(clicks, [desktop("first")]);
                assert!(clicks[0].request(Some(&visit("second"))).is_none());

                // The next press refers to what is shown now, also when the
                // same visit is refreshed meanwhile.
                SendMessageW(button, down.0, down.1, down.2);
                show(hwnd, "second");
                SendMessageW(button, up.0, up.1, up.2);
                let clicks = CLICKS.take();
                assert_eq!(clicks, [desktop("second")]);
                assert!(clicks[0].request(Some(&visit("second"))).is_some());
            }

            // Released outside: no click, and nothing is left for a later one.
            SendMessageW(button, WM_LBUTTONDOWN, 1, inside);
            SendMessageW(button, WM_MOUSEMOVE, 1, (500 << 16) | 500);
            SendMessageW(button, WM_LBUTTONUP, 0, (500 << 16) | 500);
            assert!(CLICKS.take().is_empty());
            show(hwnd, "third");
            SendMessageW(hwnd, WM_COMMAND, DISCONNECT_DESKTOP, button as _);
            assert_eq!(CLICKS.take(), [desktop("third")]);

            DestroyWindow(hwnd);
            UnregisterClassW(class.as_ptr(), module);
        }
    }
}
