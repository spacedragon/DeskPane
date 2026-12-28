//! Local control surface. Only the new requests opt into this wire format.
//! The code is projected from the current offer, never kept in this model.
use super::{label, Snapshot};
use crate::{
    config::HostState,
    directory::now,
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
    Failed,
    Unknown,
}

impl From<Update> for NumberChange {
    fn from(update: Update) -> Self {
        match update {
            Update::Changed(_) => Self::Changed,
            Update::ChangeLimited { retry_ms } => Self::Limited(retry_ms.div_ceil(1000)),
            Update::ChangeFailed => Self::Failed,
            Update::None => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reach {
    #[default]
    Waiting,
    Ready,
    Stale,
    RelayOff,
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
    pub status: OfferStatus,
    pub blocked: Option<Block>,
    pub visitors: Vec<Visitor>,
}

impl AccessPanel {
    pub fn link_available(&self) -> bool {
        self.number.is_some()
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
            number: codes.number.map(|n| n.grouped()),
            reach: if codes.endpoint.is_none() {
                Reach::LocalOnly
            } else if relay_off {
                Reach::RelayOff
            } else if offline {
                Reach::Offline
            } else if codes.number.is_none() {
                Reach::Waiting
            } else if codes.number_stale {
                Reach::Stale
            } else {
                Reach::Ready
            },
            change: codes.change,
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
    pub fn display_code(&self) -> Option<String> {
        let code = self.code.as_deref()?;
        if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
            Some(format!("{} {}", &code[..3], &code[3..]))
        } else {
            Some(code.into())
        }
    }

    pub fn invitation(&self, link: bool) -> Option<String> {
        let panel = self.access.as_ref()?;
        let code = self.code.as_ref()?;
        if panel.purpose == Use::Legacy {
            return (!link).then(|| self.pairing_info());
        }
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
            Reach::Waiting => tr::number_wait(),
            Reach::Stale => tr::number_stale(),
            Reach::RelayOff => tr::number_off(),
            Reach::Offline => tr::number_offline(),
            Reach::LocalOnly => tr::number_local(),
            Reach::Ready => return None,
        })
    }

    pub fn result(&self) -> Option<String> {
        Some(match self.change {
            NumberChange::Idle => return None,
            NumberChange::Waiting => tr::number_working().into(),
            NumberChange::Changed => tr::number_done().into(),
            NumberChange::Limited(seconds) => tr::number_limited(seconds),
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
            OfferStatus::Withdrawn => tr::offer_withdrawn().into(),
            OfferStatus::GuestJoined => tr::offer_guest().into(),
            OfferStatus::Exhausted => tr::offer_exhausted().into(),
        })
    }
}

impl super::Device {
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
