//! Local control surface. Only the new requests opt into this wire format.
//! The code is projected from the current offer, never kept in this model.
use super::{label, Snapshot};
use crate::{
    config::HostState,
    directory::{now, DirectoryAccess},
    pairing::PairingCodes,
    short_id::{display_name, key},
};
use deskpane_host_core::{directory::Update, Receipt};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Use {
    #[default]
    Temporary,
    Pair,
    Legacy,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OfferStatus {
    #[default]
    Empty,
    Open,
    LanOnly,
    Used(String),
    Expired,
    Withdrawing,
    RemovalFailed,
    Withdrawn,
    GuestJoined,
    Exhausted,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NumberChange {
    #[default]
    Idle,
    Waiting,
    Changed,
    Limited(u64),
    Daily(u64),
    Failed,
    Unknown,
}

impl From<Update> for NumberChange {
    fn from(update: Update) -> Self {
        match update {
            Update::Changed(_) => Self::Changed,
            Update::ChangeLimited { retry_ms } => Self::Limited(retry_ms.div_ceil(1000)),
            Update::DailyLimit { retry_ms } => Self::Daily(retry_ms.div_ceil(1000)),
            Update::ChangeFailed => Self::Failed,
            Update::None => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reach {
    #[default]
    NotRequested,
    WaitingForNetwork,
    Fetching,
    Waiting,
    Ready,
    Stale,
    // Older panels already understand this as no short number or link.
    #[serde(rename = "RelayOff")]
    NumbersOff,
    Offline,
    LocalOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Block {
    Guest,
    Cleaning,
    Stalled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Visitor {
    pub id: String,
    pub name: String,
    pub connected: bool,
    pub seconds: u64,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessPanel {
    pub number: Option<String>,
    pub reach: Reach,
    pub change: NumberChange,
    pub purpose: Use,
    pub generation: u64,
    pub audio: bool,
    // Keep the service wire key for readers that already hide custom relay links.
    #[serde(rename = "custom_relay")]
    pub app_only: bool,
    pub status: OfferStatus,
    pub blocked: Option<Block>,
    pub visitors: Vec<Visitor>,
}

/// Public identity of an offer, independent of the secret. An empty
/// panel also has a generation, so concurrent first offers cannot race.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferId {
    pub purpose: Use,
    pub generation: u64,
}

impl AccessPanel {
    pub fn offer_id(&self) -> OfferId {
        OfferId { purpose: self.purpose, generation: self.generation }
    }
}

impl PairingCodes {
    pub(crate) fn offer_id(&self) -> OfferId {
        let purpose = if self.legacy_status.is_some() {
            Use::Legacy
        } else if self.current.is_some() && self.long_term {
            Use::Pair
        } else {
            Use::Temporary
        };
        OfferId { purpose, generation: self.offer_generation }
    }

    pub(crate) fn check_replacement(&self, expected: Option<OfferId>) -> Result<(), &'static str> {
        if expected.is_some_and(|id| id != self.offer_id()) {
            return Err("deskpane:menu_changed");
        }
        if self.withdrawing() {
            return Err(if self.current == self.removal_failed {
                "deskpane:offer_retry"
            } else {
                "deskpane:offer_pending"
            });
        }
        Ok(())
    }

    pub(crate) fn number_change(&self) -> NumberChange {
        match (self.change, self.change_at) {
            (NumberChange::Limited(seconds) | NumberChange::Daily(seconds), Some(at)) => {
                match seconds.saturating_sub(at.elapsed().as_secs()) {
                    0 => NumberChange::Idle,
                    left if matches!(self.change, NumberChange::Daily(_)) => NumberChange::Daily(left),
                    left => NumberChange::Limited(left),
                }
            }
            (state, _) => state,
        }
    }
}

impl NumberChange {
    pub fn blocked(self) -> bool {
        matches!(self, Self::Waiting | Self::Limited(_) | Self::Daily(_))
    }
}

impl AccessPanel {
    pub fn link_available(&self) -> bool {
        !self.app_only && self.number.is_some()
            && matches!(self.reach, Reach::Ready | Reach::Stale)
            && self.purpose == Use::Temporary
            && self.status == OfferStatus::Open
    }

    pub(crate) fn read(
        codes: &mut PairingCodes,
        state: &HostState,
        active: Option<&str>,
        elapsed: u64,
        relay_off: bool,
        offline: bool,
        private: bool,
    ) -> (Self, Option<String>, u64) {
        let time = now();
        codes.host.tick(time);
        let mut panel = Self {
            number: codes
                .number
                .filter(|_| codes.endpoint.is_some() && !relay_off && !offline
                    && codes.directory != DirectoryAccess::Off)
                .map(|n| n.grouped()),
            reach: if codes.endpoint.is_none() {
                Reach::LocalOnly
            } else if relay_off {
                Reach::NumbersOff
            } else if offline {
                Reach::Offline
            } else if codes.directory == DirectoryAccess::Off {
                Reach::NumbersOff
            } else if codes.number.is_none() {
                if codes.waiting_for_relay && codes.created {
                    Reach::WaitingForNetwork
                } else if codes.number_fetching || codes.created {
                    Reach::Fetching
                } else if codes.number_failed {
                    Reach::Waiting
                } else {
                    Reach::NotRequested
                }
            } else if codes.number_stale {
                Reach::Stale
            } else {
                Reach::Ready
            },
            change: codes.number_change(),
            generation: codes.offer_generation,
            audio: codes.offer_audio,
            // With relays on, a private or disabled directory requires the app.
            app_only: !relay_off && codes.directory != DirectoryAccess::Public,
            blocked: match codes.pairing_blocker() {
                Some("deskpane:desktop_cleanup_stalled") => Some(Block::Stalled),
                Some("deskpane:desktop_cleaning") => Some(Block::Cleaning),
                Some(_) => Some(Block::Guest),
                None => None,
            },
            ..Default::default()
        };
        for client in &state.temporary {
            let id = key(&client.client_id);
            let connected = active == Some(&client.client_id);
            let seconds = if connected {
                elapsed
            } else if let Some(guest) = codes.host.guest(id) {
                guest.disconnected_since().map_or(0, |since| {
                    300_000u64
                        .saturating_sub(time.elapsed(since))
                        .div_ceil(1000)
                })
            } else if codes.guests.contains(&id) {
                continue;
            } else {
                // An old session key has a separate, shorter expiry.
                0
            };
            panel.visitors.push(Visitor {
                id: client.client_id.clone(),
                name: display_name(client, &state.temporary),
                connected,
                seconds,
            });
        }
        if let Some(status) = &codes.legacy_status {
            panel.purpose = Use::Legacy;
            let seconds = codes.active.as_ref().map_or(0, |w| w.remaining_secs());
            panel.status = if *status == OfferStatus::Open && seconds == 0 {
                OfferStatus::Expired
            } else {
                status.clone()
            };
            let text = codes
                .active
                .as_ref()
                .filter(|_| seconds > 0 && private)
                .map(|w| w.code.clone());
            return (panel, text, seconds);
        }
        if codes.current.is_none() {
            return (panel, None, 0);
        }
        panel.purpose = if codes.long_term {
            Use::Pair
        } else {
            Use::Temporary
        };
        if let Some(id) = codes.current {
            if codes.host.revoking(id) || codes.removing.iter().any(|(code, _)| *code == id) {
                panel.status = if codes.removal_failed == Some(id) {
                    OfferStatus::RemovalFailed
                } else {
                    OfferStatus::Withdrawing
                };
                return (panel, None, 0);
            }
        }
        let (receipt, offer) = codes.host.offer(time);
        if let Some((code, seconds, local)) = offer {
            panel.status = if local {
                OfferStatus::LanOnly
            } else {
                OfferStatus::Open
            };
            return (panel, private.then(|| code.grouped().to_string()), seconds);
        }
        panel.status = match receipt {
            Receipt::Used(id) => OfferStatus::Used(
                state
                    .temporary
                    .iter()
                    .chain(&state.paired_clients)
                    .find(|c| key(&c.client_id) == id)
                    .map(|c| label(&c.client_name))
                    .unwrap_or_default(),
            ),
            Receipt::Expired => OfferStatus::Expired,
            Receipt::Exhausted => OfferStatus::Exhausted,
            Receipt::GuestJoined => OfferStatus::GuestJoined,
            Receipt::Withdrawn | Receipt::Open => OfferStatus::Withdrawn,
            Receipt::Empty => OfferStatus::Empty,
        };
        (panel, None, 0)
    }
}

impl Snapshot {
    pub fn allows_code(&self, purpose: Use) -> bool {
        if self.access.as_ref().is_some_and(|a| matches!(a.status,
            OfferStatus::Withdrawing | OfferStatus::RemovalFailed)) {
            return false;
        }
        self.enabled && match purpose {
            Use::Legacy => self.retry_seconds.is_none() && self.access.as_ref().is_none_or(|a| a.blocked.is_none()),
            Use::Temporary => self.access.as_ref().is_some_and(|a| a.reach != Reach::LocalOnly),
            Use::Pair => self.access.as_ref().is_some_and(|a| a.blocked.is_none()),
        }
    }

    /// Pin the choice from the open menu, including which service schema
    /// supplied it. A failed refresh must never reinterpret that choice.
    pub fn selected_code(&self, purpose: Use, latest: &Self) -> Option<super::Request> {
        if self.offer_id() != latest.offer_id()
            || !self.allows_code(purpose) || !latest.allows_code(purpose) {
            return None;
        }
        Some(match self.offer_id() {
            Some(expected) => super::Request::ReplaceCode { purpose, audio: false, expected },
            None => super::Request::Generate {},
        })
    }

    pub fn offer_id(&self) -> Option<OfferId> {
        self.access.as_ref().map(AccessPanel::offer_id)
    }

    #[cfg(any(windows, test))]
    pub(crate) fn review_request(&self, purpose: Use, expected: Option<OfferId>) -> Option<super::Request> {
        match expected.or_else(|| self.offer_id()) {
            Some(expected) => Some(super::Request::ReplaceCode { purpose, expected, audio: false }),
            None if purpose == Use::Legacy => Some(super::Request::Generate {}),
            None => None,
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn review_current(&self, latest: &Self) -> bool {
        latest.enabled && latest.code == self.code && latest.offer_id() == self.offer_id()
    }

    fn number_state(&self) -> Option<(Option<&str>, Reach)> {
        self.access.as_ref().map(|a| (a.number.as_deref(), a.reach))
    }

    pub fn selected_number(&self, latest: &Self) -> Option<String> {
        let (Some(number), Reach::Ready | Reach::Stale) = self.number_state()? else { return None };
        (self.number_state() == latest.number_state()).then(|| number.to_owned())
    }

    pub fn selected_copy(&self, latest: &Self, link: bool, raw: bool) -> Option<String> {
        if self.offer_id() != latest.offer_id() || self.code != latest.code
            || self.seconds == 0 || latest.seconds == 0 || self.number_state() != latest.number_state() {
            return None;
        }
        if raw { return self.code.clone(); }
        let shown = self.invitation(link)?;
        (shown == latest.invitation(link)?).then_some(shown)
    }

    pub fn selected_void(&self, latest: &Self) -> Option<super::Request> {
        if self.offer_id() != latest.offer_id() { return None; }
        Some(match self.offer_id() {
            Some(expected) => super::Request::VoidCode { expected },
            None => super::Request::CancelCode {},
        })
    }

    pub fn display_code(&self) -> Option<String> {
        let code = self.code.as_deref()?;
        if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
            Some(format!("{} {}", &code[..3], &code[3..]))
        } else {
            Some(code.into())
        }
    }

    pub fn invitation(&self, link: bool) -> Option<String> {
        let code = self.code.as_ref()?;
        let Some(panel) = self.access.as_ref().filter(|a| a.purpose != Use::Legacy) else {
            // An older service only supplies the original pairing block.
            return (!link && self.has_pairing_address()).then(|| self.pairing_info());
        };
        if link {
            if !panel.link_available() {
                return None;
            }
            let number = panel.number.as_ref()?.replace(' ', "");
            let code = code.replace('-', "");
            return Some(format!("https://deskpane.app/#id={number}&key={code}"));
        }
        match (&panel.number, panel.reach, &panel.status) {
            (Some(n), Reach::Ready | Reach::Stale, OfferStatus::Open) => {
                Some(format!("{n}\n{code}"))
            }
            _ => Some(code.clone()),
        }
    }
}

use deskpane_i18n as tr;

impl Use {
    pub fn title(self) -> &'static str {
        match self {
            Self::Temporary => tr::use_temporary(),
            Self::Pair => tr::use_pair(),
            Self::Legacy => tr::use_digits(),
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Temporary => tr::temporary_hint(),
            Self::Pair => tr::pair_hint_new(),
            Self::Legacy => tr::legacy_hint(),
        }
    }

    pub fn request(self, audio: bool) -> super::Request {
        match self {
            Self::Legacy => super::Request::Generate {},
            _ => super::Request::CreateCode {
                purpose: self,
                audio: audio && self == Self::Temporary,
            },
        }
    }
}

impl AccessPanel {
    pub fn availability(&self) -> Option<&'static str> {
        Some(match self.reach {
            Reach::WaitingForNetwork => tr::number_network(),
            Reach::NotRequested => tr::number_idle(),
            Reach::Fetching => tr::number_fetching(),
            Reach::Ready | Reach::Stale if self.app_only => tr::custom_relay_hint(),
            Reach::Waiting => tr::number_wait(),
            Reach::Stale => tr::number_stale(),
            Reach::NumbersOff if self.app_only => tr::number_directory_off(),
            Reach::NumbersOff => tr::number_off(),
            Reach::Offline => tr::number_offline(),
            Reach::LocalOnly => tr::number_local(),
            Reach::Ready => return None,
        })
    }

    pub fn tray_notice(&self) -> Option<String> {
        if matches!(self.status, OfferStatus::Withdrawing | OfferStatus::RemovalFailed) {
            return self.receipt();
        }
        self.blocker().map(String::from)
            .or_else(|| {
                #[cfg(target_os = "linux")]
                match self.change {
                    NumberChange::Limited(s) if s > 60 => return Some(tr::number_limited(s.div_ceil(60) * 60)),
                    NumberChange::Daily(s) if s > 60 => return Some(tr::number_daily(s.div_ceil(60) * 60)),
                    _ => (),
                }
                self.result()
            })
            .or_else(|| self.receipt())
            .or_else(|| self.availability().map(String::from))
    }

    pub fn result(&self) -> Option<String> {
        Some(match self.change {
            NumberChange::Idle => return None,
            NumberChange::Waiting => tr::number_working().into(),
            NumberChange::Changed => tr::number_done(self.number.as_deref()?),
            NumberChange::Limited(seconds) => tr::number_limited(seconds),
            NumberChange::Daily(seconds) => tr::number_daily(seconds),
            NumberChange::Failed => tr::number_failed().into(),
            NumberChange::Unknown => tr::number_unsure().into(),
        })
    }

    pub fn blocker(&self) -> Option<&'static str> {
        self.blocked.map(|b| match b {
            Block::Guest => tr::pair_guest_active(),
            Block::Cleaning => tr::desktop_cleaning(),
            Block::Stalled => tr::desktop_cleanup_stalled(),
        })
    }

    pub fn receipt(&self) -> Option<String> {
        Some(match &self.status {
            OfferStatus::Empty | OfferStatus::Open => return None,
            OfferStatus::LanOnly => tr::offer_local().into(),
            OfferStatus::Used(name) if name.is_empty() => tr::offer_spent().into(),
            OfferStatus::Used(name) => tr::offer_used(name),
            OfferStatus::Expired => tr::offer_expired().into(),
            OfferStatus::Withdrawing => tr::offer_saving().into(),
            OfferStatus::RemovalFailed => tr::offer_retry().into(),
            OfferStatus::Withdrawn => tr::offer_withdrawn().into(),
            OfferStatus::GuestJoined => tr::offer_guest().into(),
            OfferStatus::Exhausted => tr::offer_exhausted().into(),
        })
    }
}

impl super::Device {
    /// Older services can supply identical names after fitting the type
    /// prefix. The unpair confirmation has no separate device type column.
    pub fn removal_name(&self, devices: &[Self]) -> String {
        let name = self.description().1;
        let peers = devices.iter().filter(|d| d.description().1 == name);
        if !peers.clone().any(|d| d.id != self.id) {
            return name.to_owned();
        }
        let tag = |d: &Self| {
            let [a, b, ..] = key(&d.id);
            format!("{a:02x}{b:02x}")
        };
        let suffix = tag(self);
        let same = peers.filter(|d| tag(d) == suffix);
        if same.clone().nth(1).is_some() {
            let rank = same.filter(|d| d.id < self.id).count() + 1;
            format!("{name} · {suffix}-{rank}")
        } else {
            format!("{name} · {suffix}")
        }
    }

    /// Compatibility display tags on the old pipe are never used to grant access.
    pub fn description(&self) -> (&'static str, &str) {
        for (prefix, kind) in [("Browser", tr::browser_kind()), ("App", tr::app_kind())] {
            if let Some(name) = self
                .name
                .strip_prefix(prefix)
                .and_then(|v| v.strip_prefix(" · "))
            {
                return (kind, name);
            }
            if let Some(id) = self.id.strip_prefix("iroh:").and_then(|id| id.get(..8)) {
                if let Some(name) = self.name.strip_prefix(&format!("{prefix} {id} · ")) {
                    return (kind, name);
                }
            }
        }
        (tr::app_kind(), &self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_code::{Number, Purpose};
    use std::time::{Duration, Instant};

    #[test]
    fn copies_keep_the_displayed_payload_or_leave_the_clipboard_untouched() {
        let shown = Snapshot {
            seconds: 30,
            code: Some("ABC-DEF".into()),
            access: Some(AccessPanel {
                number: Some("482 913 053".into()),
                reach: Reach::Ready,
                status: OfferStatus::Open,
                ..Default::default()
            }),
            ..Default::default()
        };
        let copies = |latest: &Snapshot| [
            shown.selected_number(latest),
            shown.selected_copy(latest, false, false),
            shown.selected_copy(latest, true, false),
            shown.selected_copy(latest, false, true),
        ];
        let mut fresh = shown.clone();
        fresh.seconds -= 1;
        assert!(copies(&fresh).iter().all(Option::is_some));
        for (number, reach) in [(Some("100 000 006"), Reach::Ready), (None, Reach::Offline)] {
            let panel = fresh.access.as_mut().unwrap();
            panel.number = number.map(String::from);
            panel.reach = reach;
            let mut clipboard = String::from("unchanged");
            for text in copies(&fresh).into_iter().flatten() { clipboard = text; }
            assert_eq!(clipboard, "unchanged");
        }
        let mut lan = shown.clone();
        lan.access.as_mut().unwrap().status = OfferStatus::LanOnly;
        assert!(shown.selected_copy(&lan, false, false).is_none());
        assert!(shown.selected_copy(&lan, true, false).is_none());
        assert!(lan.selected_copy(&shown, false, false).is_none());
    }

    fn online_offer() -> PairingCodes {
        let mut codes = PairingCodes::default();
        codes.endpoint = crate::pairing::CodeEndpoint::from_sockets(
            deskpane_iroh::SecretKey::generate().public(),
            &["127.0.0.1:1".parse().unwrap()],
        );
        codes.current = Some(codes.host.create(now(), Purpose::Temporary, false).unwrap().0);
        codes.created = true;
        codes
    }

    #[test]
    fn public_links_require_the_public_directory_and_default_relays() {
        let mut codes = online_offer();
        codes.number = Some(Number::parse("482913053").unwrap());
        for (base, default_relay, public) in [
            ("https://ID.DESKPANE.APP:443/", true, true),
            ("https://id.deskpane.app", false, false),
            ("https://directory.example.org", true, false),
            ("https://id.deskpane.app/custom", true, false),
            ("https://id.deskpane.app:8443", true, false),
        ] {
            codes.directory = crate::directory::report_url(base, default_relay).unwrap().1;
            let (panel, code, seconds) = AccessPanel::read(
                &mut codes, &HostState::default(), None, 0, false, false, true,
            );
            assert_eq!(panel.link_available(), public, "{base}");
            let app = format!("482 913 053\n{}", code.as_ref().unwrap());
            let snapshot = Snapshot { access: Some(panel), code, seconds, ..Default::default() };
            assert_eq!(snapshot.invitation(true).is_some(), public, "{base}");
            assert_eq!(snapshot.invitation(false), Some(app));
        }
    }

    #[test]
    fn disabled_directory_does_not_wait_for_a_lookup_after_creation() {
        let mut codes = online_offer();
        assert!(crate::directory::report_url("off", true).is_none());
        let read = |codes: &mut PairingCodes| {
            AccessPanel::read(codes, &HostState::default(), None, 0, false, false, true).0
        };
        let panel = read(&mut codes);
        assert_eq!(panel.reach, Reach::NumbersOff);
        assert_eq!(panel.availability(), Some(tr::number_directory_off()));
        let wire = serde_json::to_value(&panel).unwrap();
        assert_eq!(wire["reach"], "RelayOff");
        assert_eq!(wire["custom_relay"], true);
        let relay_off = AccessPanel::read(&mut codes, &HostState::default(), None, 0, true, false, true).0;
        assert_eq!(relay_off.availability(), Some(tr::number_off()));
        codes.directory = DirectoryAccess::Public;
        assert_eq!(read(&mut codes).reach, Reach::Fetching);
    }

    #[test]
    fn reachability_preserves_local_codes_and_limits_links() {
        let state = HostState::default();
        let read = |codes: &mut PairingCodes, off, offline| {
            AccessPanel::read(codes, &state, None, 0, off, offline, false)
        };
        assert_eq!(read(&mut PairingCodes::default(), false, false).0.reach, Reach::LocalOnly);
        let mut codes = online_offer();
        codes.created = false;
        codes.directory = DirectoryAccess::Public;
        let (mut panel, secret, seconds) = read(&mut codes, false, false);
        assert!(secret.is_none() && seconds > 0);
        assert_eq!(panel.reach, Reach::NotRequested);
        codes.created = true;
        codes.waiting_for_relay = true;
        let waiting = read(&mut codes, false, false).0;
        assert_eq!(waiting.reach, Reach::WaitingForNetwork);
        assert_eq!(waiting.availability(), Some(tr::number_network()));
        codes.created = false;
        codes.waiting_for_relay = false;
        codes.number_fetching = true;
        assert_eq!(read(&mut codes, false, false).0.reach, Reach::Fetching);
        codes.number_fetching = false;
        codes.number_failed = true;
        assert_eq!(read(&mut codes, false, false).0.reach, Reach::Waiting);
        assert!(!panel.link_available());
        codes.number = Some(Number::parse("482913053").unwrap());
        for (off, offline, stale, expected) in [
            (true, false, false, Reach::NumbersOff),
            (false, true, false, Reach::Offline),
            (false, false, true, Reach::Stale),
            (false, false, false, Reach::Ready),
        ] {
            codes.number_stale = stale;
            panel = read(&mut codes, off, offline).0;
            assert_eq!(panel.reach, expected);
            assert_eq!(panel.number.is_some(), !off && !offline);
            assert_eq!(panel.status, OfferStatus::Open);
            assert_eq!(panel.availability().is_none(), expected == Reach::Ready);
            assert_eq!(
                panel.link_available(),
                matches!(expected, Reach::Ready | Reach::Stale)
            );
        }
        codes.directory = DirectoryAccess::AppOnly;
        let custom = read(&mut codes, false, false).0;
        assert!(!custom.link_available());
        assert_eq!(custom.availability(), Some(tr::custom_relay_hint()));
        let mut late = now();
        late.mono_ms += 600_000;
        codes.host.tick(late);
        let (panel, secret, seconds) = read(&mut codes, false, false);
        assert!(secret.is_none() && seconds == 0);
        assert_eq!(panel.status, OfferStatus::Expired);
        assert!(!panel.link_available());
    }

    #[test]
    fn number_change_messages_and_retry_window_follow_the_directory_result() {
        let mut codes = PairingCodes::default();
        let update = Update::Changed(Number::parse("482913053").unwrap());
        for (reply, expected) in [
            (update, NumberChange::Changed),
            (
                Update::ChangeLimited { retry_ms: 60_001 },
                NumberChange::Limited(61),
            ),
            (Update::ChangeFailed, NumberChange::Failed),
            (Update::None, NumberChange::Unknown),
        ] {
            let panel = AccessPanel {
                change: reply.into(),
                number: Some("482 913 053".into()),
                ..Default::default()
            };
            assert_eq!(panel.change, expected);
            assert!(panel.result().is_some_and(|s| !s.is_empty()));
        }
        assert!(NumberChange::Waiting.blocked());
        codes.change = NumberChange::Limited(61);
        codes.change_at = Some(Instant::now());
        assert!(codes.number_change().blocked());
        codes.change_at = Some(Instant::now() - Duration::from_secs(62));
        assert_eq!(codes.number_change(), NumberChange::Idle);
    }

    #[test]
    fn every_closed_offer_and_blocker_has_an_explanation() {
        let mut panel = AccessPanel {
            number: Some("482 913 053".into()),
            reach: Reach::Ready,
            ..Default::default()
        };
        for status in [
            OfferStatus::Expired,
            OfferStatus::LanOnly,
            OfferStatus::Used(String::new()),
            OfferStatus::Used("Example".into()),
            OfferStatus::Exhausted,
            OfferStatus::GuestJoined,
            OfferStatus::Withdrawn,
        ] {
            panel.status = status;
            assert!(panel.receipt().is_some_and(|s| !s.is_empty()));
            assert!(!panel.link_available());
        }
        for block in [Block::Guest, Block::Cleaning, Block::Stalled] {
            panel.blocked = Some(block);
            assert!(panel.blocker().is_some_and(|s| !s.is_empty()));
        }
    }
}
