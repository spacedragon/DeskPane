//! What a local user may see and do about the Host on this computer.
//!
//! The same state and requests serve three owners: the SYSTEM agent behind
//! authenticated pipes, the Windows tray, and the DeskPane application, which
//! either talks to that agent or runs its own unprivileged Host.

mod foreground;
mod host;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod windows;

pub use foreground::{ForegroundHost, ForegroundOptions};
pub use host::{lan_route, start_iroh, LocalHost};

use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub elapsed: u64,
    /// Only returned for TrayStatus. Legacy readers reject unknown fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopVisit>,
    /// A device just got a still picture. Only for TrayStatus as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<PictureTaken>,
    pub clipboard_allowed: bool,
    pub clipboard_active: bool,
    pub input_error: Option<String>,
    pub enabled: bool,
    pub host: String,
    pub fingerprint: String,
    pub addresses: crate::session::HostAddresses,
    pub iroh: Option<crate::iroh_server::IrohStatus>,
    pub code: Option<String>,
    pub seconds: u64,
    pub controller: Option<String>,
    pub pending: Option<(String, String)>,
    pub comparison: Option<String>,
    pub peer_key: Option<String>,
    pub approval_seconds: u64,
    /// The graphical session only watches. Older agents do not report this.
    #[serde(default)]
    pub viewing: bool,
    /// Independent terminals with a running shell.
    pub terminals: usize,
    /// Active independent file transfer sessions.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub file_transfers: usize,
    pub devices: Vec<Device>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub gamepad: bool,
    pub terminal: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file_transfer: bool,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl Device {
    /// Names come from the visitor and may repeat. This does not.
    pub fn short_id(&self) -> String {
        short_hex(self.id.trim_start_matches("iroh:"))
    }
}

pub fn short_hex(id: &str) -> String {
    match (id.get(..8), id.get(id.len().saturating_sub(6)..)) {
        (Some(start), Some(end)) if id.len() >= 18 => format!("{start}…{end}"),
        _ if id.is_empty() => "—".to_owned(),
        _ => id.to_owned(),
    }
}

/// Keeps a snapshot within MAX_REPLY.
pub const MAX_DEVICES: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopVisit {
    pub id: String,
    pub acquisition: u64,
    pub control_seconds: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PictureTaken {
    pub number: u64,
    pub name: String,
    /// `Device::short_id`, since names may repeat.
    pub device: String,
    pub seconds: u64,
}

/// What the active tray shows at the top of the screen for a moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub name: String,
    pub elapsed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Control { id: String, acquisition: u64 },
    Picture { number: u64, device: String },
}

impl Notice {
    /// Seconds left on the Host's monotonic clock.
    pub fn remaining(&self) -> u64 {
        let total = match self.kind {
            NoticeKind::Control { .. } => NOTICE_SECONDS,
            NoticeKind::Picture { .. } => PICTURE_SECONDS,
        };
        total.saturating_sub(self.elapsed)
    }

    pub fn target(&self) -> Option<DisconnectTarget> {
        match &self.kind {
            NoticeKind::Control { id, .. } => Some(DisconnectTarget::Desktop(id.clone())),
            NoticeKind::Picture { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectTarget {
    Desktop(String),
    All,
}

impl Snapshot {
    pub fn disconnect_target(&self) -> Option<DisconnectTarget> {
        if self.controller.is_some() {
            self.desktop
                .as_ref()
                .map(|d| DisconnectTarget::Desktop(d.id.clone()))
        } else {
            (self.terminals > 0).then_some(DisconnectTarget::All)
        }
    }

    /// Control matters more than a picture taken before it.
    pub fn notice(&self) -> Option<Notice> {
        self.control_notice().or_else(|| self.picture_notice())
    }

    fn control_notice(&self) -> Option<Notice> {
        let desktop = self.desktop.as_ref().filter(|_| !self.viewing)?;
        let notice = Notice {
            kind: NoticeKind::Control {
                id: desktop.id.clone(),
                acquisition: desktop.acquisition,
            },
            name: self.controller.clone()?,
            elapsed: desktop.control_seconds?,
        };
        (notice.remaining() > 0).then_some(notice)
    }

    fn picture_notice(&self) -> Option<Notice> {
        let picture = self.picture.as_ref()?;
        let notice = Notice {
            kind: NoticeKind::Picture {
                number: picture.number,
                device: picture.device.clone(),
            },
            name: picture.name.clone(),
            elapsed: picture.seconds,
        };
        (notice.remaining() > 0).then_some(notice)
    }
}

impl DisconnectTarget {
    /// The menu's original selection must still describe a live target.
    pub fn request(&self, latest: Option<&Snapshot>) -> Option<Request> {
        if latest?.disconnect_target().as_ref() != Some(self) {
            return None;
        }
        Some(match self {
            Self::Desktop(id) => Request::DisconnectDesktop { id: id.clone() },
            Self::All => Request::Disconnect {},
        })
    }
}

/// Both trays use the agent's monotonic control clock, independent of session age.
pub const NOTICE_SECONDS: u64 = 3;
/// Nobody asked for this one, so it stays a little longer. It must end before
/// the Host takes another picture, see `snapshot.rs`.
pub const PICTURE_SECONDS: u64 = 5;

/// Device identities cross a command line and a pipe, so only the forms that
/// pairing produces are accepted there.
pub fn valid_device_id(id: &str) -> bool {
    (1..=96).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Channel {
    Audio,
    Clipboard,
    Status,
    Operator,
    Admin,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "action", deny_unknown_fields)]
pub enum Request {
    Clipboard {},
    SetClipboard {
        allowed: bool,
    },
    Disconnect {},
    /// End the visitor's desktop without cancelling independent terminals.
    DisconnectDesktop {
        id: String,
    },
    TrayStatus {},
    Status {},
    Generate {},
    Pause {},
    Review {
        id: String,
    },
    Deny {
        id: String,
    },
    Approve {
        id: String,
    },
    Resume {},
    AllowGamepad { id: String },
    DenyGamepad { id: String },
    AllowTerminal {
        id: String,
    },
    DenyTerminal {
        id: String,
    },
    AllowFileTransfer {
        id: String,
    },
    DenyFileTransfer {
        id: String,
    },
    /// Forgets a paired device and ends its sessions.
    Revoke {
        id: String,
    },
}

impl Request {
    pub fn channel(&self) -> Channel {
        match self {
            Self::Clipboard {} => Channel::Clipboard,
            Self::SetClipboard { .. } | Self::Disconnect {} | Self::DisconnectDesktop { .. } => {
                Channel::Operator
            }
            Self::Status {} | Self::TrayStatus {} => Channel::Status,
            Self::Review { .. }
            | Self::Generate {}
            | Self::Pause {}
            | Self::Deny { .. }
            | Self::DenyGamepad { .. }
            | Self::DenyTerminal { .. }
            | Self::DenyFileTransfer { .. }
            | Self::Revoke { .. } => Channel::Operator,
            Self::Approve { .. }
            | Self::Resume {}
            | Self::AllowGamepad { .. }
            | Self::AllowTerminal { .. }
            | Self::AllowFileTransfer { .. } => Channel::Admin,
        }
    }
}

pub const MAX_REQUEST: usize = 256;
pub const MAX_REPLY: usize = 16384;

pub fn authorize(
    bytes: &[u8],
    pipe: Channel,
    active: Option<u32>,
    peer: u32,
    admin: bool,
) -> Option<Request> {
    if bytes.len() > MAX_REQUEST || active != Some(peer) || peer == 0 || peer == u32::MAX {
        return None;
    }
    let req = serde_json::from_slice::<Request>(bytes).ok()?;
    (req.channel() == pipe && (pipe != Channel::Admin || admin)).then_some(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_cross_session_cross_channel_and_malformed() {
        let admin = br#"{"action":"Approve","id":"nonce"}"#;
        assert!(authorize(admin, Channel::Admin, Some(4), 4, true).is_some());
        for (channel, session, peer, elevated) in [
            (Channel::Operator, Some(4), 4, true),
            (Channel::Status, Some(4), 4, true),
            (Channel::Admin, Some(4), 4, false),
            (Channel::Admin, Some(4), 3, true),
            (Channel::Admin, None, 4, true),
        ] {
            assert!(authorize(admin, channel, session, peer, elevated).is_none());
        }
        for invalid in [
            &br#"{"action":"Pause","exe":"bad"}"#[..],
            br#"{"action":"Run"}"#,
            &[b' '; MAX_REQUEST + 1],
        ] {
            assert!(authorize(invalid, Channel::Operator, Some(4), 4, false).is_none());
        }
        assert!(authorize(
            br#"{"action":"Pause"}"#,
            Channel::Operator,
            Some(4),
            4,
            false
        )
        .is_some());
        let status = serde_json::to_vec(&Snapshot::default()).unwrap();
        assert!(status.len() < MAX_REPLY);
        assert!(!String::from_utf8(status).unwrap().contains("auth_token"));

        let with_iroh = Snapshot {
            addresses: crate::session::HostAddresses {
                lan: Some("192.0.2.10:39450".into()),
                ticket: Some("endpoint_example_ticket".into()),
            },
            iroh: Some(crate::iroh_server::IrohStatus {
                endpoint_id: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .into(),
                ticket: Some("endpoint_example_ticket".into()),
                relay_url: Some("https://relay.example.invalid/".into()),
                mdns: true,
            }),
            ..Snapshot::default()
        };
        let encoded = serde_json::to_vec(&with_iroh).unwrap();
        assert!(encoded.len() < MAX_REPLY);
        let text = String::from_utf8(encoded.clone()).unwrap();
        assert!(!text.contains("auth_token"));
        let decoded: Snapshot = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.addresses, with_iroh.addresses);
        assert_eq!(decoded.iroh, with_iroh.iroh);
    }

    #[test]
    fn only_administrators_grant_terminals_and_replies_stay_bounded() {
        let id = format!("iroh:{}", "f".repeat(64));
        assert!(valid_device_id(&id));
        for bad in [
            "",
            "a b",
            "a\"b",
            "a&b",
            "\u{8bbe}\u{5907}",
            &"x".repeat(97),
        ] {
            assert!(!valid_device_id(bad), "{bad:?}");
        }
        let allow = serde_json::to_vec(&Request::AllowTerminal { id: id.clone() }).unwrap();
        assert!(authorize(&allow, Channel::Admin, Some(3), 3, true).is_some());
        assert!(authorize(&allow, Channel::Admin, Some(3), 3, false).is_none());
        assert!(authorize(&allow, Channel::Operator, Some(3), 3, true).is_none());
        let deny = serde_json::to_vec(&Request::DenyTerminal { id: "x".repeat(96) }).unwrap();
        assert!(deny.len() <= MAX_REQUEST);
        assert!(authorize(&deny, Channel::Operator, Some(3), 3, false).is_some());
        // Taking access away never needs an administrator.
        let revoke = serde_json::to_vec(&Request::Revoke { id: "x".repeat(96) }).unwrap();
        assert!(revoke.len() <= MAX_REQUEST);
        assert!(authorize(&revoke, Channel::Operator, Some(3), 3, false).is_some());
        assert!(authorize(&revoke, Channel::Status, Some(3), 3, true).is_none());

        let full = Snapshot {
            devices: vec![
                Device {
                    id: "x".repeat(96),
                    name: "\u{8bbe}".repeat(48),
                    gamepad: true,
                    terminal: true,
                    file_transfer: true,
                };
                MAX_DEVICES
            ],
            ..Snapshot::default()
        };
        assert!(serde_json::to_vec(&full).unwrap().len() + 3000 < MAX_REPLY);
    }

    #[test]
    fn both_trays_time_control_independently_from_a_long_viewing_session() {
        let mut snapshot = Snapshot {
            controller: Some("Visitor".into()),
            elapsed: 90,
            viewing: true,
            desktop: Some(DesktopVisit {
                id: "same-session".into(),
                acquisition: 0,
                control_seconds: None,
            }),
            ..Snapshot::default()
        };
        assert!(snapshot.control_notice().is_none());
        snapshot.viewing = false;
        for acquisition in 1..=2 {
            for seconds in [0, 1, 2, 3, 10] {
                let visit = snapshot.desktop.as_mut().unwrap();
                visit.acquisition = acquisition;
                visit.control_seconds = Some(seconds);
                let notice = snapshot.control_notice();
                assert_eq!(notice.is_some(), seconds < NOTICE_SECONDS);
                if let Some(notice) = notice {
                    let id = "same-session".to_owned();
                    assert_eq!(notice.kind, NoticeKind::Control { id, acquisition });
                    assert_eq!(notice.elapsed, seconds);
                }
            }
        }
        snapshot.desktop = None;
        snapshot.terminals = 1;
        assert!(snapshot.disconnect_target().is_none());
        assert!(snapshot.control_notice().is_none());
        let legacy = serde_json::to_string(&snapshot).unwrap();
        assert!(!legacy.contains("\"desktop\""));
    }

    #[test]
    fn a_picture_is_announced_for_a_moment_but_never_instead_of_control() {
        let mut snapshot = Snapshot {
            picture: Some(PictureTaken {
                number: 7,
                name: "Laptop".into(),
                device: "12345678…abcdef".into(),
                seconds: 0,
            }),
            ..Snapshot::default()
        };
        let notice = snapshot.notice().unwrap();
        assert_eq!((notice.name.as_str(), notice.remaining()), ("Laptop", PICTURE_SECONDS));
        assert!(notice.target().is_none(), "there is nothing to disconnect");
        snapshot.controller = Some("Visitor".into());
        snapshot.desktop = Some(DesktopVisit {
            id: "visit".into(),
            acquisition: 1,
            control_seconds: Some(0),
        });
        assert!(snapshot.notice().unwrap().target().is_some());
        snapshot.desktop = None;
        snapshot.picture.as_mut().unwrap().seconds = PICTURE_SECONDS;
        assert!(snapshot.notice().is_none());
    }

    #[test]
    fn isolate_clipboard_and_disconnect_from_status_and_admin() {
        for request in [
            Request::Clipboard {},
            Request::TrayStatus {},
            Request::Disconnect {},
            Request::DisconnectDesktop { id: "visit".into() },
            Request::SetClipboard { allowed: false },
        ] {
            let bytes = serde_json::to_vec(&request).unwrap();
            for channel in [
                Channel::Status,
                Channel::Operator,
                Channel::Admin,
                Channel::Clipboard,
                Channel::Audio,
            ] {
                assert_eq!(
                    authorize(&bytes, channel, Some(3), 3, false).is_some(),
                    channel == request.channel()
                );
                assert!(authorize(&bytes, channel, Some(3), 2, true).is_none());
            }
        }
    }
}
