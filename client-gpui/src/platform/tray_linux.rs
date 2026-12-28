//! Linux system tray over the StatusNotifierItem and DBusMenu D-Bus protocols.
//!
//! Uses `zbus` (pure Rust, already in the Linux dependency tree) so the binary
//! still links only glibc and starts cleanly without a desktop or D-Bus.

use deskpane_host::local::DisconnectTarget;
use std::{
    collections::HashMap,
    future::poll_fn,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::mpsc;
use zbus::{
    Connection, MatchRule, MessageStream, Proxy,
    connection::Builder,
    fdo::{DBusProxy, RequestNameFlags, RequestNameReply},
    interface,
    names::{BusName, WellKnownName},
    object_server::SignalEmitter,
    zvariant::{OwnedObjectPath, OwnedValue, StructureBuilder, Value},
};

const INSTANCE_PATH: &str = "/Instance";
const INSTANCE_INTERFACE: &str = "io.deskpane.Instance";
const WATCHER_SERVICE: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const WATCHER_INTERFACE: &str = "org.kde.StatusNotifierWatcher";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";

const ID_ROOT: i32 = 0;
const ID_STATUS: i32 = 1;
const ID_OPEN: i32 = 2;
const ID_DISCONNECT_DESKTOP: i32 = 3;
const ID_SEPARATOR: i32 = 4;
const ID_QUIT: i32 = 5;
const ID_DISCONNECT_ALL: i32 = 6;
const ID_ACCESS: i32 = 7;

const STARTUP_WAIT: Duration = Duration::from_secs(2);
const DBUS_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

static INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEvent {
    /// The icon was activated, "Open DeskPane" was selected in the menu, or a
    /// second instance asked this one to show its window. Carries an optional
    /// xdg-activation token supplied by the desktop or launcher.
    Open(Option<String>),
    Access(Option<String>),
    Disconnect(DisconnectTarget),
    Quit,
    /// Whether a StatusNotifierWatcher with an active tray host is reachable.
    Availability(bool),
}

/// Outcome of acquiring the per-profile single-instance D-Bus name.
pub enum Instance {
    First(Tray),
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IconLook {
    pub enabled: bool,
    pub active: bool,
    pub warning: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuLabels {
    pub open: String,
    pub access: String,
    pub disconnect_now: String,
    pub disconnect_visitors: String,
    pub quit: String,
}

impl Default for MenuLabels {
    fn default() -> Self {
        Self::current()
    }
}

impl MenuLabels {
    pub fn current() -> Self {
        use deskpane_i18n as tr;
        Self {
            open: tr::open_app().into(),
            access: tr::remote_access().into(),
            disconnect_now: tr::disconnect_now().into(),
            disconnect_visitors: tr::disconnect_visitors().into(),
            quit: tr::quit_app().into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayState {
    pub look: IconLook,
    pub tip: String,
    pub disconnect: Option<DisconnectTarget>,
    pub labels: MenuLabels,
}

impl Default for TrayState {
    fn default() -> Self {
        Self {
            look: IconLook {
                enabled: true,
                active: false,
                warning: false,
            },
            tip: deskpane_i18n::tip_idle().into(),
            disconnect: None,
            labels: MenuLabels::current(),
        }
    }
}

enum Command {
    Update(TrayState),
    Shutdown,
}

type NotifyCallback = Arc<dyn Fn(TrayEvent) + Send + Sync>;

struct SharedState {
    tray: TrayState,
    revision: u32,
    icon_pixmap: Vec<(i32, i32, Vec<u8>)>,
    item_id: String,
    activation_token: Option<String>,
}

impl SharedState {
    fn new(item_id: String, tray: TrayState) -> Self {
        let icon_pixmap = icon_pixmaps(tray.look);
        Self {
            tray,
            revision: 1,
            icon_pixmap,
            item_id,
            activation_token: None,
        }
    }

    fn update(&mut self, next: TrayState) -> bool {
        let changed = self.tray.look != next.look;
        if changed { self.icon_pixmap = icon_pixmaps(next.look); }
        self.revision = self.revision.wrapping_add(1).max(1);
        self.tray = next;
        changed
    }

    fn take_activation_token(&mut self) -> Option<String> {
        self.activation_token.take().filter(|t| !t.is_empty())
    }

    fn status_name(&self) -> &'static str {
        if self.tray.look.warning {
            "NeedsAttention"
        } else {
            "Active"
        }
    }

    fn tooltip(&self) -> (String, Vec<(i32, i32, Vec<u8>)>, String, String) {
        let tip = self.tray.tip.as_str();
        let (title, description) = match tip.strip_prefix("DeskPane · ") {
            Some(detail) => ("DeskPane".to_owned(), detail.to_owned()),
            None if tip.is_empty() => ("DeskPane".to_owned(), String::new()),
            None => (tip.to_owned(), String::new()),
        };
        (String::new(), Vec::new(), title, description)
    }
}

pub struct Tray {
    commands: Mutex<Option<mpsc::UnboundedSender<Command>>>,
    last_state: Mutex<TrayState>,
    shown: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Tray {
    /// Starts the Linux StatusNotifierItem tray and acquires the per-profile
    /// single-instance D-Bus name when `instance_name` is provided.
    ///
    /// When `queue_instance` is true (an updated launch waiting for the old
    /// process to exit after the new window is ready), the bus name is
    /// requested in the queue without `DoNotQueue` and without calling `Open`
    /// on the old instance, so the new process continues immediately and
    /// automatically inherits the name once the old process exits.
    ///
    /// Otherwise, if another instance already owns `instance_name`, forwards
    /// `activation_token` to it over D-Bus and returns `Instance::Running`.
    /// When D-Bus is unavailable or times out, starts normally with `shown()`
    /// staying false.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        address: Option<String>,
        instance_name: Option<String>,
        activation_token: Option<String>,
        queue_instance: bool,
        item_id: String,
        initial: TrayState,
        notify: impl Fn(TrayEvent) + Send + Sync + 'static,
    ) -> Instance {
        let shown = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let notify: NotifyCallback = Arc::new(notify);
        let worker_shown = shown.clone();
        let worker_initial = initial.clone();
        let thread = std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(error) => {
                        tracing::warn!("tray runtime unavailable: {error}");
                        let _ = ready_tx.send(true);
                        return;
                    }
                };
                runtime.block_on(run_worker(
                    address,
                    instance_name,
                    activation_token,
                    queue_instance,
                    item_id,
                    worker_initial,
                    rx,
                    worker_shown,
                    notify,
                    ready_tx,
                ));
            })
            .ok();
        let is_first = thread
            .as_ref()
            .and_then(|_| ready_rx.recv_timeout(STARTUP_WAIT).ok())
            .unwrap_or(true);
        if !is_first {
            if let Some(handle) = thread {
                let _ = handle.join();
            }
            return Instance::Running;
        }
        Instance::First(Self {
            commands: Mutex::new(Some(tx)),
            last_state: Mutex::new(initial),
            shown,
            thread: Mutex::new(thread),
        })
    }

    pub fn set(&self, state: TrayState) {
        let mut last = self.last_state.lock().unwrap();
        if *last == state {
            return;
        }
        *last = state.clone();
        drop(last);
        if let Some(tx) = self.commands.lock().unwrap().as_ref() {
            let _ = tx.send(Command::Update(state));
        }
    }

    /// Whether a StatusNotifierWatcher with an active tray host currently holds
    /// our icon, so a hidden window can be reached again from the tray.
    pub fn shown(&self) -> bool {
        self.shown.load(Ordering::Acquire)
    }

    /// Closes the D-Bus connection cleanly so the icon leaves the tray before
    /// the process exits. Bounded so a stalled bus can never hang quit.
    pub fn close(&self) {
        if let Some(tx) = self.commands.lock().unwrap().take() {
            let _ = tx.send(Command::Shutdown);
        }
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let _ = std::thread::Builder::new()
                .name("tray-join".into())
                .spawn(move || {
                    let _ = handle.join();
                    let _ = done_tx.send(());
                });
            let _ = done_rx.recv_timeout(SHUTDOWN_WAIT);
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.close();
    }
}

struct InstanceService {
    notify: NotifyCallback,
}

#[interface(name = "io.deskpane.Instance")]
impl InstanceService {
    fn open(&self, activation_token: &str) {
        let token = (!activation_token.is_empty()).then(|| activation_token.to_owned());
        (self.notify)(TrayEvent::Open(token));
    }
}

struct StatusNotifierItem {
    shared: Arc<Mutex<SharedState>>,
    notify: NotifyCallback,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.shared.lock().unwrap().item_id.clone()
    }

    #[zbus(property)]
    fn title(&self) -> &'static str {
        "DeskPane"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        self.shared.lock().unwrap().status_name()
    }

    #[zbus(property)]
    fn window_id(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(MENU_PATH).expect("valid menu object path")
    }

    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        self.shared.lock().unwrap().icon_pixmap.clone()
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<(i32, i32, Vec<u8>)>, String, String) {
        self.shared.lock().unwrap().tooltip()
    }

    fn activate(&self, _x: i32, _y: i32) {
        let token = self.shared.lock().unwrap().take_activation_token();
        (self.notify)(TrayEvent::Open(token));
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {}

    fn context_menu(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    fn provide_xdg_activation_token(&self, token: &str) {
        if !token.is_empty() {
            self.shared.lock().unwrap().activation_token = Some(token.to_owned());
        }
    }

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

struct DBusMenu {
    shared: Arc<Mutex<SharedState>>,
    notify: NotifyCallback,
}

#[derive(Debug, Clone)]
struct MenuEntry {
    id: i32,
    properties: HashMap<String, OwnedValue>,
}

fn escape_mnemonic(text: &str) -> String {
    text.replace('_', "__")
}

fn str_prop(value: impl Into<String>) -> OwnedValue {
    Value::from(value.into())
        .try_into()
        .expect("owned string value")
}

fn bool_prop(value: bool) -> OwnedValue {
    Value::from(value).try_into().expect("owned bool value")
}

fn menu_entries(state: &TrayState) -> Vec<MenuEntry> {
    let status_label = if state.tip.is_empty() {
        "DeskPane".to_owned()
    } else {
        escape_mnemonic(&state.tip)
    };
    let (disconnect_id, disconnect_label, disconnect_enabled) = match &state.disconnect {
        Some(DisconnectTarget::Desktop(_)) => (
            ID_DISCONNECT_DESKTOP,
            escape_mnemonic(&state.labels.disconnect_now),
            true,
        ),
        Some(DisconnectTarget::All) => (
            ID_DISCONNECT_ALL,
            escape_mnemonic(&state.labels.disconnect_visitors),
            true,
        ),
        None => (
            ID_DISCONNECT_DESKTOP,
            escape_mnemonic(&state.labels.disconnect_now),
            false,
        ),
    };

    vec![
        MenuEntry {
            id: ID_STATUS,
            properties: HashMap::from([
                ("label".into(), str_prop(status_label)),
                ("enabled".into(), bool_prop(false)),
                ("visible".into(), bool_prop(true)),
            ]),
        },
        MenuEntry {
            id: ID_OPEN,
            properties: HashMap::from([
                (
                    "label".into(),
                    str_prop(escape_mnemonic(&state.labels.open)),
                ),
                ("enabled".into(), bool_prop(true)),
                ("visible".into(), bool_prop(true)),
            ]),
        },
        MenuEntry {
            id: disconnect_id,
            properties: HashMap::from([
                ("label".into(), str_prop(disconnect_label)),
                ("enabled".into(), bool_prop(disconnect_enabled)),
                ("visible".into(), bool_prop(true)),
            ]),
        },
        MenuEntry {
            id: ID_ACCESS,
            properties: HashMap::from([
                ("label".into(), str_prop(escape_mnemonic(&state.labels.access))),
                ("enabled".into(), bool_prop(true)),
                ("visible".into(), bool_prop(true)),
            ]),
        },
        MenuEntry {
            id: ID_SEPARATOR,
            properties: HashMap::from([
                ("type".into(), str_prop("separator")),
                ("visible".into(), bool_prop(true)),
            ]),
        },
        MenuEntry {
            id: ID_QUIT,
            properties: HashMap::from([
                (
                    "label".into(),
                    str_prop(escape_mnemonic(&state.labels.quit)),
                ),
                ("enabled".into(), bool_prop(true)),
                ("visible".into(), bool_prop(true)),
            ]),
        },
    ]
}

fn filter_properties(
    properties: HashMap<String, OwnedValue>,
    property_names: &[String],
) -> HashMap<String, OwnedValue> {
    if property_names.is_empty() {
        return properties;
    }
    properties
        .into_iter()
        .filter(|(key, _)| property_names.iter().any(|wanted| wanted == key))
        .collect()
}

fn encode_menu_node(
    id: i32,
    properties: HashMap<String, OwnedValue>,
    children: Vec<OwnedValue>,
) -> OwnedValue {
    let structure = StructureBuilder::new()
        .add_field(id)
        .add_field(properties)
        .add_field(children)
        .build()
        .expect("menu node has three fields");
    Value::Structure(structure)
        .try_into()
        .expect("owned menu node")
}

/// Only accepts a disconnect click that still matches the currently active
/// disconnect target kind, matching the Windows tray menu guard.
fn resolve_menu_click(id: i32, shared: &mut SharedState) -> Option<TrayEvent> {
    match id {
        ID_ACCESS => Some(TrayEvent::Access(shared.take_activation_token())),
        ID_OPEN => Some(TrayEvent::Open(shared.take_activation_token())),
        ID_DISCONNECT_DESKTOP => match &shared.tray.disconnect {
            Some(DisconnectTarget::Desktop(visit)) => Some(TrayEvent::Disconnect(
                DisconnectTarget::Desktop(visit.clone()),
            )),
            _ => None,
        },
        ID_DISCONNECT_ALL => match &shared.tray.disconnect {
            Some(DisconnectTarget::All) => Some(TrayEvent::Disconnect(DisconnectTarget::All)),
            _ => None,
        },
        ID_QUIT => Some(TrayEvent::Quit),
        _ => None,
    }
}

#[interface(name = "com.canonical.dbusmenu")]
impl DBusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &'static str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> (u32, (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>)) {
        let guard = self.shared.lock().unwrap();
        let revision = guard.revision;
        let entries = menu_entries(&guard.tray);
        drop(guard);

        if parent_id == ID_ROOT {
            let root_props = filter_properties(
                HashMap::from([("children-display".into(), str_prop("submenu"))]),
                &property_names,
            );
            let children = if recursion_depth == 0 {
                Vec::new()
            } else {
                entries
                    .into_iter()
                    .map(|entry| {
                        encode_menu_node(
                            entry.id,
                            filter_properties(entry.properties, &property_names),
                            Vec::new(),
                        )
                    })
                    .collect()
            };
            (revision, (ID_ROOT, root_props, children))
        } else if let Some(entry) = entries.into_iter().find(|entry| entry.id == parent_id) {
            (
                revision,
                (
                    entry.id,
                    filter_properties(entry.properties, &property_names),
                    Vec::new(),
                ),
            )
        } else {
            (revision, (parent_id, HashMap::new(), Vec::new()))
        }
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let entries = {
            let guard = self.shared.lock().unwrap();
            menu_entries(&guard.tray)
        };
        entries
            .into_iter()
            .filter(|entry| ids.is_empty() || ids.contains(&entry.id))
            .map(|entry| {
                (
                    entry.id,
                    filter_properties(entry.properties, &property_names),
                )
            })
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> zbus::fdo::Result<OwnedValue> {
        let entries = {
            let guard = self.shared.lock().unwrap();
            menu_entries(&guard.tray)
        };
        if id == ID_ROOT && name == "children-display" {
            return Ok(str_prop("submenu"));
        }
        entries
            .into_iter()
            .find(|entry| entry.id == id)
            .and_then(|mut entry| entry.properties.remove(name))
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("unknown property {name}")))
    }

    fn event(&self, id: i32, event_id: &str, _data: OwnedValue, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let event = {
            let mut guard = self.shared.lock().unwrap();
            resolve_menu_click(id, &mut guard)
        };
        if let Some(event) = event {
            (self.notify)(event);
        }
    }

    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        for (id, event_id, data, timestamp) in events {
            self.event(id, &event_id, data, timestamp);
        }
        Vec::new()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

fn set_shown(shown: &AtomicBool, notify: &NotifyCallback, value: bool) {
    if shown.swap(value, Ordering::AcqRel) != value {
        notify(TrayEvent::Availability(value));
    }
}

async fn next_stream_item<S>(stream: &mut S) -> Option<S::Item>
where
    S: futures_core::Stream + Unpin,
{
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

async fn connect_bus(
    address: Option<&str>,
    instance_name: Option<&str>,
    activation_token: Option<&str>,
    queue_instance: bool,
    shared: Arc<Mutex<SharedState>>,
    notify: NotifyCallback,
) -> zbus::Result<Option<(Connection, String)>> {
    let builder = match address {
        Some(addr) => Builder::address(addr)?,
        None => Builder::session()?,
    };
    let sni = StatusNotifierItem {
        shared: shared.clone(),
        notify: notify.clone(),
    };
    let menu = DBusMenu {
        shared,
        notify: notify.clone(),
    };
    let instance = InstanceService { notify };
    let conn = builder
        .method_timeout(DBUS_TIMEOUT)
        .serve_at(ITEM_PATH, sni)?
        .serve_at(MENU_PATH, menu)?
        .serve_at(INSTANCE_PATH, instance)?
        .build()
        .await?;

    if let Some(name_str) = instance_name
        && let Ok(name) = WellKnownName::try_from(name_str)
    {
        // `BitFlags::<RequestNameFlags>::default()` in zbus 5 sets all flags
        // including `DoNotQueue`. Use XOR to obtain an empty flag set so an
        // updated launch actually queues for the name without adding a crate.
        #[expect(clippy::eq_op, reason = "XOR clears every flag so an updated instance can queue")]
        let flags = if queue_instance {
            RequestNameFlags::DoNotQueue ^ RequestNameFlags::DoNotQueue
        } else {
            RequestNameFlags::DoNotQueue.into()
        };
        let reply = match DBusProxy::new(&conn).await {
            Ok(dbus) => dbus.request_name(name, flags).await,
            Err(error) => Err(error.into()),
        };
        let taken = match reply {
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => false,
            Ok(RequestNameReply::InQueue) if queue_instance => false,
            Ok(RequestNameReply::Exists | RequestNameReply::InQueue) => true,
            Err(error) => {
                tracing::debug!("single-instance name request failed: {error}");
                false
            }
        };
        if taken {
            if let Ok(proxy) = Proxy::new(&conn, name_str, INSTANCE_PATH, INSTANCE_INTERFACE).await
            {
                let token = activation_token.unwrap_or("");
                let _ = proxy.call::<_, _, ()>("Open", &(token,)).await;
            }
            return Ok(None);
        }
    }

    let seq = INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let candidate = format!("org.kde.StatusNotifierItem-{}-{seq}", std::process::id());
    let service_name = match WellKnownName::try_from(candidate.as_str()) {
        Ok(name) if conn.request_name(name.clone()).await.is_ok() => candidate,
        _ => conn
            .unique_name()
            .map(|name| name.as_str().to_owned())
            .unwrap_or_else(|| ITEM_PATH.to_owned()),
    };
    Ok(Some((conn, service_name)))
}

async fn sync_watcher(
    conn: &Connection,
    dbus: &DBusProxy<'_>,
    service_name: &str,
    shown: &AtomicBool,
    notify: &NotifyCallback,
) {
    let watcher_name = BusName::from_static_str(WATCHER_SERVICE).expect("valid watcher name");
    let has_owner = dbus.name_has_owner(watcher_name).await.unwrap_or(false);
    if !has_owner {
        set_shown(shown, notify, false);
        return;
    }

    let Ok(watcher) = Proxy::new(conn, WATCHER_SERVICE, WATCHER_PATH, WATCHER_INTERFACE).await
    else {
        set_shown(shown, notify, false);
        return;
    };

    if let Err(error) = watcher
        .call::<_, _, ()>("RegisterStatusNotifierItem", &(service_name,))
        .await
    {
        tracing::debug!("StatusNotifierWatcher registration failed: {error}");
        set_shown(shown, notify, false);
        return;
    }

    let host_registered = watcher
        .get_property::<bool>("IsStatusNotifierHostRegistered")
        .await
        .unwrap_or(false);
    set_shown(shown, notify, host_registered);
}

#[allow(clippy::too_many_arguments)]
async fn run_worker(
    address: Option<String>,
    instance_name: Option<String>,
    activation_token: Option<String>,
    queue_instance: bool,
    item_id: String,
    initial: TrayState,
    mut commands: mpsc::UnboundedReceiver<Command>,
    shown: Arc<AtomicBool>,
    notify: NotifyCallback,
    ready: std::sync::mpsc::Sender<bool>,
) {
    let shared = Arc::new(Mutex::new(SharedState::new(item_id, initial)));
    let (conn, service_name) = match connect_bus(
        address.as_deref(),
        instance_name.as_deref(),
        activation_token.as_deref(),
        queue_instance,
        shared.clone(),
        notify.clone(),
    )
    .await
    {
        Ok(Some(connected)) => {
            let _ = ready.send(true);
            connected
        }
        Ok(None) => {
            let _ = ready.send(false);
            return;
        }
        Err(error) => {
            tracing::debug!("Linux tray disabled (session D-Bus unavailable): {error}");
            let _ = ready.send(true);
            return;
        }
    };

    let Ok(dbus) = DBusProxy::new(&conn).await else {
        return;
    };
    let Ok(mut owner_changes) = dbus
        .receive_name_owner_changed_with_args(&[(0, WATCHER_SERVICE)])
        .await
    else {
        return;
    };

    let host_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(WATCHER_INTERFACE)
        .and_then(|b| b.path(WATCHER_PATH))
        .map(|b| b.build());
    let mut host_signals = match host_rule {
        Ok(rule) => MessageStream::for_match_rule(rule, &conn, Some(16))
            .await
            .ok(),
        Err(_) => None,
    };

    sync_watcher(&conn, &dbus, &service_name, &shown, &notify).await;

    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Update(next)) => {
                    let (revision, status_name, changed) = {
                        let mut guard = shared.lock().unwrap();
                        let changed = guard.update(next);
                        (guard.revision, guard.status_name(), changed)
                    };
                    if let Ok(item_ref) = conn.object_server().interface::<_, StatusNotifierItem>(ITEM_PATH).await {
                        let emitter = item_ref.signal_emitter();
                        if changed {
                            let _ = StatusNotifierItem::new_icon(emitter).await;
                            let _ = StatusNotifierItem::new_status(emitter, status_name).await;
                        }
                        let _ = StatusNotifierItem::new_tool_tip(emitter).await;
                    }
                    if let Ok(menu_ref) = conn.object_server().interface::<_, DBusMenu>(MENU_PATH).await {
                        let _ = DBusMenu::layout_updated(menu_ref.signal_emitter(), revision, ID_ROOT).await;
                    }
                }
                Some(Command::Shutdown) | None => break,
            },
            change = next_stream_item(&mut owner_changes) => match change {
                Some(signal) => {
                    let Ok(args) = signal.args() else {
                        continue;
                    };
                    if args.new_owner.is_none() {
                        set_shown(&shown, &notify, false);
                    } else {
                        sync_watcher(&conn, &dbus, &service_name, &shown, &notify).await;
                    }
                }
                None => break,
            },
            signal = async {
                match host_signals.as_mut() {
                    Some(stream) => next_stream_item(stream).await,
                    None => std::future::pending().await,
                }
            } => match signal {
                Some(Ok(message)) => {
                    let member = message
                        .header()
                        .member()
                        .map(|m| m.as_str().to_owned());
                    if matches!(
                        member.as_deref(),
                        Some("StatusNotifierHostRegistered" | "StatusNotifierHostUnregistered")
                    ) {
                        sync_watcher(&conn, &dbus, &service_name, &shown, &notify).await;
                    }
                }
                Some(Err(_)) => continue,
                None => break,
            },
        }
    }

    set_shown(&shown, &notify, false);
    drop(owner_changes);
    drop(host_signals);
    drop(dbus);
    drop(conn);
}

/// Renders the DeskPane tray icon in big-endian ARGB32 network byte order as
/// required by `org.kde.StatusNotifierItem.IconPixmap`.
fn icon_pixmaps(look: IconLook) -> Vec<(i32, i32, Vec<u8>)> {
    vec![render_icon(32, look), render_icon(64, look)]
}

fn render_icon(size: i32, look: IconLook) -> (i32, i32, Vec<u8>) {
    const BLUE: u32 = 0x2563eb;
    const GREY: u32 = 0x71717a;
    const WHITE: u32 = 0xffffff;
    const ACTIVE: u32 = 0xdc2626;
    const WARNING: u32 = 0xf59e0b;

    let mut bytes = Vec::with_capacity((size * size * 4) as usize);
    let tile_rgb = if look.enabled { BLUE } else { GREY };
    let has_badge = look.active || look.warning;
    let badge_rgb = if look.active { ACTIVE } else { WARNING };

    // Coordinates match assets/brand/build.py (1024x1024 viewBox).
    let scale = 1024.0 / size as f32;
    for py in 0..size {
        let y = (py as f32 + 0.5) * scale;
        for px in 0..size {
            let x = (px as f32 + 0.5) * scale;

            let mut argb = 0u32;

            // Rounded square tile: [0..1024] with corner radius 208.
            if in_rounded_rect(x, y, 0.0, 0.0, 1024.0, 1024.0, 208.0) {
                argb = 0xff000000 | tile_rgb;

                // DeskPane "D" screen silhouette with pointer cutout.
                let in_d = in_d_screen(x, y, 212.0, 192.0, 620.0, 640.0, 72.0);
                let in_pointer = in_pointer_shape(x, y, 360.0, 372.0, 20.0);
                if in_d && !in_pointer {
                    argb = 0xff000000 | WHITE;
                }
            }

            if has_badge {
                let dx = x - 772.0;
                let dy = y - 772.0;
                let dist_sq = dx * dx + dy * dy;
                if dist_sq <= 172.0 * 172.0 {
                    argb = 0xff000000 | badge_rgb;
                } else if dist_sq <= 228.0 * 228.0 {
                    argb = 0xff000000 | WHITE;
                }
            }

            bytes.extend_from_slice(&argb.to_be_bytes());
        }
    }
    (size, size, bytes)
}

fn in_rounded_rect(x: f32, y: f32, rx: f32, ry: f32, rw: f32, rh: f32, r: f32) -> bool {
    if x < rx || x > rx + rw || y < ry || y > ry + rh {
        return false;
    }
    let cx = if x < rx + r {
        rx + r
    } else if x > rx + rw - r {
        rx + rw - r
    } else {
        return true;
    };
    let cy = if y < ry + r {
        ry + r
    } else if y > ry + rh - r {
        ry + rh - r
    } else {
        return true;
    };
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= r * r
}

fn in_d_screen(x: f32, y: f32, rx: f32, ry: f32, rw: f32, rh: f32, left_r: f32) -> bool {
    if x < rx || x > rx + rw || y < ry || y > ry + rh {
        return false;
    }
    let right_r = rh * 0.5;
    let right_cx = rx + rw - right_r;
    if x > right_cx {
        let dx = x - right_cx;
        let dy = y - (ry + right_r);
        return dx * dx + dy * dy <= right_r * right_r;
    }
    if x < rx + left_r {
        if y < ry + left_r {
            let dx = x - (rx + left_r);
            let dy = y - (ry + left_r);
            return dx * dx + dy * dy <= left_r * left_r;
        }
        if y > ry + rh - left_r {
            let dx = x - (rx + left_r);
            let dy = y - (ry + rh - left_r);
            return dx * dx + dy * dy <= left_r * left_r;
        }
    }
    true
}

fn in_pointer_shape(x: f32, y: f32, ox: f32, oy: f32, scale: f32) -> bool {
    let lx = (x - ox) / scale;
    let ly = (y - oy) / scale;
    let poly = [(0.0f32, 0.0f32), (16.0, 5.9), (9.0, 9.0), (5.9, 16.0)];
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let intersects = ((yi > ly) != (yj > ly)) && (lx < (xj - xi) * (ly - yi) / (yj - yi) + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_countdown_update_preserves_the_icon() {
        let mut state = SharedState::new("test".into(), TrayState::default());
        let first = state.icon_pixmap.as_ptr();
        let mut next = state.tray.clone();
        next.labels.access = "1:00".to_owned();
        assert!(!state.update(next.clone()));
        assert_eq!(state.icon_pixmap.as_ptr(), first);
        next.look.active = !next.look.active;
        assert!(state.update(next));
    }

    #[test]
    fn pixmap_encodes_argb32_and_distinguishes_icon_states() {
        let pixel_at = |look: IconLook, x: usize, y: usize| -> [u8; 4] {
            let (w, h, bytes) = render_icon(32, look);
            assert_eq!((w, h), (32, 32));
            assert_eq!(bytes.len(), 32 * 32 * 4);
            let idx = (y * 32 + x) * 4;
            [bytes[idx], bytes[idx + 1], bytes[idx + 2], bytes[idx + 3]]
        };

        let idle = IconLook {
            enabled: true,
            active: false,
            warning: false,
        };
        let paused = IconLook {
            enabled: false,
            active: false,
            warning: false,
        };
        let active = IconLook {
            enabled: true,
            active: true,
            warning: false,
        };
        let warning = IconLook {
            enabled: true,
            active: false,
            warning: true,
        };

        // Top-left transparent corner (alpha = 0).
        assert_eq!(pixel_at(idle, 0, 0)[0], 0x00);
        // Tile body (big-endian ARGB: FF 25 63 EB vs FF 71 71 7A).
        assert_eq!(pixel_at(idle, 16, 2), [0xff, 0x25, 0x63, 0xeb]);
        assert_eq!(pixel_at(paused, 16, 2), [0xff, 0x71, 0x71, 0x7a]);
        // Badge center (772/1024 * 32 = 24).
        assert_eq!(pixel_at(active, 24, 24), [0xff, 0xdc, 0x26, 0x26]);
        assert_eq!(pixel_at(warning, 24, 24), [0xff, 0xf5, 0x9e, 0x0b]);
        assert_ne!(pixel_at(idle, 24, 24), pixel_at(active, 24, 24));
    }

    #[test]
    fn menu_node_has_dbusmenu_signature_and_escapes_mnemonics() {
        let state = TrayState {
            tip: "DeskPane · Controlled by dev_box".into(),
            disconnect: Some(DisconnectTarget::Desktop("visit-1".into())),
            ..Default::default()
        };

        let entries = menu_entries(&state);
        assert_eq!(entries.len(), 6);
        let status_label: String = entries[0]
            .properties
            .get("label")
            .unwrap()
            .try_clone()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(status_label, "DeskPane · Controlled by dev__box");

        let encoded = encode_menu_node(entries[0].id, entries[0].properties.clone(), Vec::new());
        assert_eq!(encoded.value_signature().to_string(), "(ia{sv}av)");
        let decoded: zbus::zvariant::Structure<'_> = encoded.try_into().unwrap();
        let fields = decoded.into_fields();
        let props: HashMap<String, OwnedValue> = fields[1].try_clone().unwrap().try_into().unwrap();
        assert_eq!(
            String::try_from(props.get("label").unwrap().try_clone().unwrap()).unwrap(),
            "DeskPane · Controlled by dev__box"
        );
    }

    #[test]
    fn stale_disconnect_click_cannot_trigger_different_target_kind() {
        let mut idle = SharedState::new("deskpane-test".into(), TrayState::default());
        assert_eq!(resolve_menu_click(ID_DISCONNECT_DESKTOP, &mut idle), None);
        assert_eq!(resolve_menu_click(ID_DISCONNECT_ALL, &mut idle), None);

        let mut desktop = SharedState::new(
            "deskpane-test".into(),
            TrayState {
                disconnect: Some(DisconnectTarget::Desktop("visit-42".into())),
                ..TrayState::default()
            },
        );
        assert_eq!(
            resolve_menu_click(ID_DISCONNECT_DESKTOP, &mut desktop),
            Some(TrayEvent::Disconnect(DisconnectTarget::Desktop(
                "visit-42".into()
            )))
        );
        assert_eq!(resolve_menu_click(ID_DISCONNECT_ALL, &mut desktop), None);

        let mut terminals = SharedState::new(
            "deskpane-test".into(),
            TrayState {
                disconnect: Some(DisconnectTarget::All),
                ..TrayState::default()
            },
        );
        assert_eq!(
            resolve_menu_click(ID_DISCONNECT_DESKTOP, &mut terminals),
            None
        );
        assert_eq!(
            resolve_menu_click(ID_DISCONNECT_ALL, &mut terminals),
            Some(TrayEvent::Disconnect(DisconnectTarget::All))
        );
    }

    #[test]
    fn open_menu_click_consumes_activation_token_once() {
        let mut state = SharedState::new("deskpane-test".into(), TrayState::default());
        state.activation_token = Some("tok-123".into());
        assert_eq!(
            resolve_menu_click(ID_OPEN, &mut state),
            Some(TrayEvent::Open(Some("tok-123".into())))
        );
        assert_eq!(
            resolve_menu_click(ID_OPEN, &mut state),
            Some(TrayEvent::Open(None))
        );
    }

    #[test]
    fn external_activation_token_is_scoped_and_restored() {
        gpui_linux::with_activation_token(Some("outer".into()), || {
            let inner = gpui_linux::with_activation_token(Some("inner".into()), || "ok");
            assert_eq!(inner, "ok");
        });
    }
}
