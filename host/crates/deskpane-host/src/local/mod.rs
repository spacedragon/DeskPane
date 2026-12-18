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
    pub devices: Vec<Device>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub terminal: bool,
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

/// The agent's monotonic session clock restarts only on a new controller.
/// Polling, reopening the tray or a missed IPC sample cannot extend this notice.
pub const NOTICE_SECONDS: u64 = 3;

pub fn show_control_notice(active: bool, elapsed_secs: u64) -> bool {
    active && elapsed_secs < NOTICE_SECONDS
}

#[test]
fn control_notice_expires_without_renewal_on_refresh() {
    assert!(!show_control_notice(false, 0));
    for t in [0, 0, 1, 2] {
        assert!(show_control_notice(true, t));
    }
    for t in [3, 4, 12, 3600, u64::MAX] {
        assert!(!show_control_notice(true, t));
    }
    assert!(!show_control_notice(false, 1));
    assert!(show_control_notice(true, 0));
}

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
    DisconnectDesktop {},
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
    AllowTerminal {
        id: String,
    },
    DenyTerminal {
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
            Self::SetClipboard { .. } | Self::Disconnect {} | Self::DisconnectDesktop {} => {
                Channel::Operator
            }
            Self::Status {} => Channel::Status,
            Self::Review { .. }
            | Self::Generate {}
            | Self::Pause {}
            | Self::Deny { .. }
            | Self::DenyTerminal { .. }
            | Self::Revoke { .. } => Channel::Operator,
            Self::Approve { .. } | Self::Resume {} | Self::AllowTerminal { .. } => Channel::Admin,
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
                    terminal: true,
                };
                MAX_DEVICES
            ],
            ..Snapshot::default()
        };
        assert!(serde_json::to_vec(&full).unwrap().len() + 3000 < MAX_REPLY);
    }

    #[test]
    fn isolate_clipboard_and_disconnect_from_status_and_admin() {
        for request in [
            Request::Clipboard {},
            Request::Disconnect {},
            Request::DisconnectDesktop {},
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
