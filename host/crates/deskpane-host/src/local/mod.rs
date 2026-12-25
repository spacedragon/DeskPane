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
pub use host::{lan_route, paired_devices, start_iroh, LocalHost};

use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub elapsed: u64,
    /// Only returned for TrayStatus. Legacy readers reject unknown fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopVisit>,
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
    /// Only a Linux Host in the application reports this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_sharing: Option<DesktopSharing>,
}

/// Sharing the desktop through the consent of the Linux desktop portal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopSharing {
    pub unavailable: Option<SharingUnavailable>,
    /// A visitor waits for the local user to answer the desktop's own dialog.
    /// Nothing is shared yet.
    pub waiting: bool,
    /// Why the last request ended without a desktop.
    pub failed: Option<SharingFailure>,
    /// Whether KDE shares without asking again. None if that is not offered.
    #[serde(default)]
    pub always: Option<bool>,
    /// Why KDE cannot be told to share without asking.
    #[serde(default)]
    pub unidentified: Option<Unidentified>,
    /// The user wants to be asked again, but not every earlier consent is
    /// removed yet. Nothing is shared until it is.
    #[serde(default)]
    pub withdrawing: bool,
}

/// Why the portal does not know this application by its identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unidentified {
    /// It does not accept the desktop entry of the identity.
    Refused,
    /// It is too old to be told.
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharingUnavailable {
    GamingMode,
    X11,
    OtherDesktop,
    Root,
    /// Another Host shares on demand from the same state directory.
    InUse,
    /// Other users could change the state directory.
    Storage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharingFailure {
    Denied,
    TimedOut,
    /// Python GI, GStreamer or FFmpeg is missing.
    Components,
    /// The saved consent of the device could not be read or replaced.
    Storage,
    Other,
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
    /// Linux only. Elsewhere pairing includes the desktop.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub desktop_view: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub desktop_input: bool,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl Device {
    /// Video needs iroh. Devices paired over TLS alone have terminals only.
    pub fn over_iroh(&self) -> bool {
        self.id.starts_with(deskpane_iroh::PREFIX)
    }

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlNotice {
    pub id: String,
    pub acquisition: u64,
    pub name: String,
    pub elapsed: u64,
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

    pub fn control_notice(&self) -> Option<ControlNotice> {
        let desktop = self.desktop.as_ref()?;
        let elapsed = desktop.control_seconds?;
        if self.viewing || elapsed >= NOTICE_SECONDS {
            return None;
        }
        Some(ControlNotice {
            id: desktop.id.clone(),
            acquisition: desktop.acquisition,
            name: self.controller.clone()?,
            elapsed,
        })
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
    /// Images only, so that a large one never holds up text.
    ClipboardImage,
    Status,
    Operator,
    Admin,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "action", deny_unknown_fields)]
pub enum Request {
    Clipboard {},
    ClipboardImage {},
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
    AllowDesktopView {
        id: String,
    },
    /// Also takes away keyboard and mouse.
    DenyDesktopView {
        id: String,
    },
    /// Also allows the view.
    AllowDesktopInput {
        id: String,
    },
    DenyDesktopInput {
        id: String,
    },
    /// Lets KDE share with every device that has a grant without asking again.
    AlwaysShareDesktop {},
    AskToShareDesktop {},
    /// Forgets a paired device and ends its sessions.
    Revoke {
        id: String,
    },
}

impl Request {
    pub fn channel(&self) -> Channel {
        match self {
            Self::Clipboard {} => Channel::Clipboard,
            Self::ClipboardImage {} => Channel::ClipboardImage,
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
            | Self::DenyDesktopView { .. }
            | Self::DenyDesktopInput { .. }
            | Self::AskToShareDesktop {}
            | Self::Revoke { .. } => Channel::Operator,
            Self::Approve { .. }
            | Self::Resume {}
            | Self::AllowGamepad { .. }
            | Self::AllowTerminal { .. }
            | Self::AllowFileTransfer { .. }
            | Self::AllowDesktopView { .. }
            | Self::AllowDesktopInput { .. }
            | Self::AlwaysShareDesktop {} => Channel::Admin,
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
                    desktop_view: false,
                    desktop_input: false,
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
                    assert_eq!((notice.acquisition, notice.elapsed), (acquisition, seconds));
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
    fn isolate_clipboard_and_disconnect_from_status_and_admin() {
        for request in [
            Request::Clipboard {},
            Request::ClipboardImage {},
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
                Channel::ClipboardImage,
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
