//! Which paired devices answer right now, and which unpaired ones are nearby.
//! Runs only while the main window can be seen.
use super::*;
use crate::transport::{
    client::shared_runtime,
    presence::{self, Reach},
};
use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    time::{Duration, Instant, SystemTime},
};

/// How often the loop looks for a reason to check.
const TICK: Duration = Duration::from_secs(3);
const REFRESH: Duration = Duration::from_secs(60);
/// Window focus can change many times in a row.
const SETTLE: Duration = Duration::from_secs(5);
/// Announcements repeat faster than this. What is missing afterwards has gone.
const RELEARN: Duration = Duration::from_secs(10);

/// What the list, the header and the connection card say about a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostStatus {
    Connected,
    Connecting,
    Failed,
    Online,
    NotFound,
    /// Asked, but this computer has no way to find out.
    Unknown,
    Checking,
}

impl HostStatus {
    /// The connection comes first. `reach` only describes an idle device.
    fn new(link: &HostLink, failed: bool, reach: Option<Reach>) -> Self {
        match (link, reach) {
            (HostLink::Connected { .. }, _) => Self::Connected,
            (HostLink::Connecting, _) => Self::Connecting,
            (HostLink::Error(_), _) => Self::Failed,
            (HostLink::Disconnected, _) if failed => Self::Failed,
            (_, Some(Reach::Online)) => Self::Online,
            (_, Some(Reach::NotFound)) => Self::NotFound,
            (_, Some(Reach::Unknown)) => Self::Unknown,
            (_, None) => Self::Checking,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Connected => tr::connected(),
            Self::Connecting => tr::connecting(),
            Self::Failed => tr::connection_failed(),
            Self::Online => tr::online(),
            Self::NotFound => tr::not_found(),
            Self::Unknown => tr::unknown_state(),
            Self::Checking => tr::checking_state(),
        }
    }

    pub(super) fn detail(self) -> Option<&'static str> {
        match self {
            Self::Online => Some(tr::online_detail()),
            Self::NotFound => Some(tr::not_found_detail()),
            Self::Unknown => Some(tr::unknown_state_detail()),
            _ => None,
        }
    }

    /// Background, text and dot.
    pub(super) fn colors(self) -> (u32, u32, u32) {
        match self {
            Self::Connected => (tokens::PRIMARY_SOFT_BG, tokens::PRIMARY_HOVER, tokens::PRIMARY),
            Self::Connecting => (tokens::WARNING_BG, tokens::WARNING_FG, tokens::WARNING),
            Self::Failed => (0xFEF2F2, tokens::DANGER_FG, tokens::DANGER),
            Self::Online => (tokens::SUCCESS_TAG_BG, tokens::SUCCESS_TAG_FG, tokens::SUCCESS),
            Self::NotFound => (0xF4F4F5, tokens::SECONDARY_FG, 0xA1A1AA),
            Self::Unknown | Self::Checking => (0xF4F4F5, tokens::SECONDARY_FG, 0xD4D4D8),
        }
    }

    pub(super) fn reachable(self) -> bool {
        matches!(self, Self::Connected | Self::Connecting | Self::Online)
    }
}

/// A device that just answered may miss one check. Ask again before saying so.
#[derive(Default)]
struct Answers(HashMap<String, (Reach, bool)>);

impl Answers {
    /// Returns what is shown from now on.
    fn record(&mut self, host: String, reach: Reach) -> Reach {
        let entry = self.0.entry(host).or_insert((reach, false));
        *entry = match *entry {
            (Reach::Online, false) if reach == Reach::NotFound => (Reach::Online, true),
            _ => (reach, false),
        };
        entry.0
    }

    fn doubtful(&self) -> bool {
        self.0.values().any(|(_, missed)| *missed)
    }
}

pub(super) struct Presence {
    answers: Answers,
    checking: bool,
    /// Asked for while a check was running.
    again: bool,
    /// Wall time, so that waking from sleep counts as a long pause.
    checked: Option<SystemTime>,
    networks: Option<BTreeSet<IpAddr>>,
    discovery: Option<Task<()>>,
    /// Announced since discovery started, until older entries are dropped.
    seen: Option<(Instant, BTreeSet<deskpane_iroh::EndpointId>)>,
    _clock: Task<()>,
}

impl Presence {
    pub(super) fn start(window: &Window, cx: &mut Context<MainWindowView>) -> Self {
        let visible = window.is_visible();
        let clock = cx.spawn(async move |this, cx| {
            if this.update(cx, |view, cx| view.watch_network(visible, cx)).is_err() {
                return;
            }
            loop {
                cx.background_executor().timer(TICK).await;
                let Ok(watching) = this.update(cx, |view, _| view.presence.discovery.is_some())
                else {
                    return;
                };
                if !watching {
                    continue;
                }
                let networks = cx.background_spawn(async { deskpane_iroh::networks() }).await;
                if this.update(cx, |view, cx| view.presence_tick(networks, cx)).is_err() {
                    return;
                }
            }
        });
        Self {
            answers: Answers::default(),
            checking: false,
            again: false,
            checked: None,
            networks: None,
            discovery: None,
            seen: None,
            _clock: clock,
        }
    }

    fn older_than(&self, age: Duration) -> bool {
        // A clock that went backwards is no reason to wait.
        self.checked
            .is_none_or(|at| at.elapsed().map_or(true, |elapsed| elapsed >= age))
    }

    #[cfg(test)]
    pub(super) fn record_for_test(&mut self, host_id: &str, reach: Reach) {
        self.answers.record(host_id.to_string(), reach);
    }
}

impl MainWindowView {
    pub(super) fn host_status(&self, host_id: &str, ctrl: &AppController) -> HostStatus {
        let link = ctrl.lifecycle.host_link_for(Some(host_id));
        let failed = ctrl
            .last_connect_error
            .as_ref()
            .is_some_and(|(id, _)| id == host_id);
        let reach = self.presence.answers.0.get(host_id).map(|(reach, _)| *reach);
        HostStatus::new(&link, failed, reach)
    }

    /// Discovery and checks stop while nobody can see the result.
    pub(super) fn watch_network(&mut self, visible: bool, cx: &mut Context<Self>) {
        if !visible {
            self.presence.discovery = None;
            return;
        }
        if self.presence.discovery.is_some() {
            return;
        }
        self.lan_error = None;
        self.presence.seen = Some((Instant::now(), BTreeSet::new()));
        let rx = crate::transport::discover();
        self.presence.discovery = Some(cx.spawn(async move |this, cx| {
            while let Ok(update) = rx.recv().await {
                if this.update(cx, |view, cx| view.discovered(update, cx)).is_err() {
                    break;
                }
            }
            // The task ended, but stays in place so that a failure is not
            // repeated until the window is shown again.
        }));
        self.refresh_presence(cx);
    }

    fn discovered(
        &mut self,
        update: Result<(deskpane_iroh::EndpointId, Option<deskpane_iroh::LanHost>), String>,
        cx: &mut Context<Self>,
    ) {
        match update {
            Ok((id, Some(host))) => {
                if let Some((_, seen)) = &mut self.presence.seen {
                    seen.insert(id);
                }
                if self.lan_hosts.len() >= 128 && !self.lan_hosts.contains_key(&id) {
                    return;
                }
                self.lan_hosts.insert(id, host);
                // A paired device that just appeared is worth asking at once.
                let key = id.to_string();
                let ctrl = self.controller.read(cx);
                if ctrl.store_data.hosts.iter().any(|h| {
                    h.cert_fingerprint == key
                        && !self.host_status(&h.host_id, ctrl).reachable()
                }) {
                    self.check_presence(cx);
                }
            }
            Ok((id, None)) => self.forget_nearby(id),
            Err(err) => self.lan_error = Some(err),
        }
        cx.notify();
    }

    fn forget_nearby(&mut self, id: deskpane_iroh::EndpointId) {
        self.lan_hosts.remove(&id);
        if self.pairing.nearby == Some(id) {
            self.pairing.nearby = None;
        }
    }

    fn presence_tick(&mut self, networks: BTreeSet<IpAddr>, cx: &mut Context<Self>) {
        if let Some((_, seen)) = self.presence.seen.take_if(|(at, _)| at.elapsed() >= RELEARN) {
            let gone: Vec<_> = self.lan_hosts.keys().copied().filter(|id| !seen.contains(id)).collect();
            for id in gone {
                self.forget_nearby(id);
            }
            cx.notify();
        }
        let before = self.presence.networks.replace(networks);
        let changed = before.is_some() && before != self.presence.networks;
        if changed {
            self.presence.discovery = None;
            self.watch_network(true, cx);
        }
        // Those that failed before.
        self.controller.update(cx, |ctrl, cx| ctrl.fetch_previews(cx));
        let wait = if self.presence.answers.doubtful() { SETTLE } else { REFRESH };
        if changed || self.presence.older_than(wait) {
            self.check_presence(cx);
        }
    }

    pub(super) fn refresh_presence(&mut self, cx: &mut Context<Self>) {
        if self.presence.older_than(SETTLE) {
            self.check_presence(cx);
        }
    }

    fn check_presence(&mut self, cx: &mut Context<Self>) {
        if self.presence.checking {
            self.presence.again = true;
            return;
        }
        let ctrl = self.controller.read(cx);
        let hints: HashMap<_, _> = self
            .lan_hosts
            .iter()
            .map(|(id, host)| (id.to_string(), host.ticket.clone()))
            .collect();
        let hosts = &ctrl.store_data.hosts;
        self.presence.answers.0.retain(|id, _| hosts.iter().any(|h| h.host_id == *id));
        // An open connection already answers the question.
        let (connected, idle): (Vec<_>, Vec<_>) = hosts.iter().partition(|h| {
            let link = ctrl.lifecycle.host_link_for(Some(&h.host_id));
            link.is_connected() || link.is_connecting()
        });
        let mut online = Vec::new();
        for host in connected.into_iter().filter(|h| ctrl.is_host_connected_for(&h.host_id)) {
            self.presence.answers.record(host.host_id.clone(), Reach::Online);
            online.push(host.host_id.clone());
        }
        let client_id = ctrl.store_data.client_id.clone();
        let targets: Vec<_> = idle
            .into_iter()
            .map(|h| presence::Target {
                host: h.clone(),
                hint: hints.get(&h.cert_fingerprint).cloned(),
            })
            .collect();
        // A device found at a new address is asked for its preview there.
        let routes: HashMap<_, _> = targets
            .iter()
            .map(|t| (t.host.host_id.clone(), (t.host.clone(), t.address())))
            .collect();
        self.controller.update(cx, |ctrl, cx| {
            online.iter().for_each(|id| ctrl.host_online(id, None));
            ctrl.fetch_previews(cx);
        });
        self.presence.checked = Some(SystemTime::now());
        self.presence.again = false;
        if targets.is_empty() {
            return;
        }
        self.presence.checking = true;
        let (tx, rx) = async_channel::unbounded();
        shared_runtime().spawn(presence::check(targets, move |host, reach| {
            let _ = tx.try_send((host, reach));
        }));
        cx.spawn(async move |this, cx| {
            while let Ok((host, reach)) = rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    let Some((probed, route)) = routes.get(&host) else { return };
                    let ctrl = view.controller.read(cx);
                    if !ctrl.store_data.hosts.iter().any(|h| {
                        h.effective_pairing(&ctrl.store_data.client_id)
                            .same_pairing(&probed.effective_pairing(&client_id))
                    })
                        || ctrl.is_host_connected_for(&host)
                    {
                        return;
                    }
                    let shown = view.presence.answers.record(host.clone(), reach);
                    if shown == Reach::NotFound {
                        view.dismiss_remote_app_overlays_for_host(&host);
                    }
                    view.controller.update(cx, |ctrl, cx| {
                        match shown {
                            Reach::Online if reach == Reach::Online => ctrl.host_online(&host, route.clone()),
                            Reach::Online => ctrl.host_unknown(&host),
                            Reach::NotFound => ctrl.host_offline(&host),
                            // This computer could not ask, which says nothing.
                            Reach::Unknown => ctrl.host_unknown(&host),
                        }
                        ctrl.fetch_previews(cx);
                    });
                    cx.notify();
                });
            }
            let _ = this.update(cx, |view, cx| {
                view.presence.checking = false;
                if view.presence.again {
                    view.check_presence(cx);
                }
            });
        })
        .detach();
    }

    /// Devices that announce themselves on the LAN and are neither paired nor
    /// this computer. The name is only what they claim, so the pairing sheet
    /// and its comparison still decide.
    pub(super) fn render_nearby(&self, query: &str, cx: &Context<Self>) -> Vec<AnyElement> {
        let own = self.local_host.read(cx).endpoint_id();
        let paired = &self.controller.read(cx).store_data.hosts;
        let nearby: Vec<_> = self
            .lan_hosts
            .iter()
            .filter(|(id, host)| {
                let key = id.to_string();
                host.nearby && own != Some(key.as_str())
                    && !already_paired(&key, &host.ticket, paired)
                    && (query.is_empty() || host.name.to_lowercase().contains(query))
            })
            .collect();
        if nearby.is_empty() {
            return Vec::new();
        }
        let title = div()
            .px(px(8.0))
            .pt(px(14.0))
            .pb(px(6.0))
            .flex_shrink_0()
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(tokens::MUTED_FG))
            .child(tr::nearby_devices());
        let rows = nearby.into_iter().map(|(&id, host)| {
            let name = match host.name.trim() {
                "" => tr::unnamed_device().to_string(),
                name => name.to_string(),
            };
            div()
                .id(SharedString::from(format!("nearby-{id}")))
                .role(Role::Button)
                .aria_label(tr::pair_nearby(&name))
                .tab_index(0)
                .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
                .flex_shrink_0()
                .h(px(36.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .gap(px(10.0))
                .cursor_pointer()
                .hover(|h| h.bg(rgb(tokens::LIST_ACTIVE)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_pair_modal(window, cx);
                    this.pairing.nearby = Some(id);
                }))
                .child(
                    Icon::new(LucideIcon::MonitorSmartphone)
                        .size(px(16.0))
                        .text_color(rgb(tokens::MUTED_FG)),
                )
                .child(div().flex_1().truncate().child(name))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(12.0))
                        .text_color(rgb(tokens::PRIMARY))
                        .child(tr::pair_short()),
                )
                .into_any_element()
        });
        std::iter::once(title.into_any_element()).chain(rows).collect()
    }
}

/// A device paired by IP address is known by another key, so compare addresses.
fn already_paired(key: &str, ticket: &str, paired: &[PairedHostRecord]) -> bool {
    let addresses: Vec<_> = deskpane_iroh::parse_ticket(ticket)
        .map(|addr| addr.ip_addrs().map(|a| a.ip().to_canonical()).collect())
        .unwrap_or_default();
    paired.iter().any(|host| {
        host.cert_fingerprint == key
            || host.address.trim().parse::<IpAddr>().is_ok_and(|ip| addresses.contains(&ip))
    })
}

#[cfg(all(test, target_os = "macos"))]
#[path = "online_preview_tests.rs"]
mod online_preview_tests;

#[cfg(test)]
mod tests {
    // Not `*`: GPUI exports a `test` attribute of its own.
    use super::{Answers, BTreeSet, HostLink, HostStatus, PairedHostRecord, Reach, already_paired};
    use crate::model::{link::LinkQuality, state::TransportKind};

    #[test]
    fn every_state_has_its_own_words_and_the_connection_comes_first() {
        let connected = HostLink::Connected {
            transport: TransportKind::Iroh,
            quality: LinkQuality::default(),
        };
        let idle = HostLink::Disconnected;
        let cases = [
            (&connected, true, Some(Reach::NotFound), HostStatus::Connected),
            (&HostLink::Connecting, true, Some(Reach::Online), HostStatus::Connecting),
            (&idle, true, Some(Reach::Online), HostStatus::Failed),
            (&idle, false, Some(Reach::Online), HostStatus::Online),
            (&idle, false, Some(Reach::NotFound), HostStatus::NotFound),
            (&idle, false, Some(Reach::Unknown), HostStatus::Unknown),
            (&idle, false, None, HostStatus::Checking),
        ];
        let mut labels = BTreeSet::new();
        for (link, failed, reach, expected) in cases {
            let status = HostStatus::new(link, failed, reach);
            assert_eq!(status, expected);
            labels.insert(status.label());
        }
        assert_eq!(labels.len(), cases.len());
        let dots = [HostStatus::Connected, HostStatus::Online, HostStatus::NotFound]
            .map(|s| s.colors().2);
        assert!(dots[0] != dots[1] && dots[1] != dots[2] && dots[0] != dots[2]);
    }

    #[test]
    fn one_missed_answer_is_checked_again_before_it_is_shown() {
        let mut answers = Answers::default();
        let mut after = |reach| {
            answers.record("a".into(), reach);
            (answers.0["a"].0, answers.doubtful())
        };
        use Reach::*;
        assert_eq!(after(NotFound), (NotFound, false));
        assert_eq!(after(Online), (Online, false));
        assert_eq!(after(NotFound), (Online, true));
        assert_eq!(after(Online), (Online, false));
        assert_eq!(after(NotFound), (Online, true));
        assert_eq!(after(NotFound), (NotFound, false));
        assert_eq!(after(Online), (Online, false));
        // Losing the network is known at once.
        assert_eq!(after(Unknown), (Unknown, false));
    }

    #[test]
    fn nearby_leaves_out_devices_paired_by_key_or_by_address() {
        let id = deskpane_iroh::SecretKey::generate().public();
        let addr = deskpane_iroh::EndpointAddr::new(id)
            .with_ip_addr("192.168.1.20:39450".parse().unwrap());
        let ticket = deskpane_iroh::EndpointTicket::new(addr).to_string();
        let host = |address: &str, fingerprint: &str| PairedHostRecord {
            host_id: "h".into(),
            host_name: "Same name".into(),
            address: address.into(),
            port: 39450,
            cert_fingerprint: fingerprint.into(),
            auth_token: String::new(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        };
        let key = id.to_string();
        assert!(!already_paired(&key, &ticket, &[]));
        assert!(!already_paired(&key, &ticket, &[host("192.168.1.21", "ab")]));
        assert!(already_paired(&key, &ticket, &[host("iroh:ticket", &key)]));
        assert!(already_paired(&key, &ticket, &[host("192.168.1.20", "ab")]));
    }
}
