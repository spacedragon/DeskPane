//! What a local user may see and do about the Host on this computer.
//!
//! The same state and requests serve three owners: the SYSTEM agent behind
//! authenticated pipes, the Windows tray, and the DeskPane application, which
//! either talks to that agent or runs its own unprivileged Host.

mod access;
pub use access::{AccessPanel, Block, NumberChange, OfferId, OfferStatus, Reach, Use, Visitor};
mod foreground;
mod host;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod windows;

pub use foreground::{ForegroundHost, ForegroundOptions};
#[cfg(target_os = "linux")]
pub use host::earlier_devices;
pub(crate) use host::label;
pub use host::{lan_route, revoke_offline, saved_devices, start_iroh, LocalHost};

use serde::{Deserialize, Serialize};

/// In-process evidence for the application update watchdog. This never
/// crosses the service pipe, whose legacy readers reject unknown fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundBinding {
    pub host_id: String,
    pub fingerprint: String,
    pub endpoint: Option<String>,
    pub fixed_quic_port: Option<u16>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessPanel>,
    #[serde(skip)]
    pub foreground: Option<ForegroundBinding>,
    pub elapsed: u64,
    /// Only returned for TrayStatus. Legacy readers reject unknown fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopVisit>,
    /// Always true since pairing alone decides, like the flags in `Device`.
    /// Older applications still require these fields, and older services
    /// still report what they withhold.
    pub clipboard_allowed: bool,
    pub clipboard_active: bool,
    pub input_error: Option<String>,
    pub enabled: bool,
    pub host: String,
    pub fingerprint: String,
    pub addresses: crate::session::HostAddresses,
    pub iroh: Option<crate::iroh_server::IrohStatus>,
    /// Only new panel requests receive the short-lived success notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<String>,
    pub code: Option<String>,
    /// Remaining validity, even on a panel that cannot read the code.
    pub seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_seconds: Option<u64>,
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
    /// Only the Host in the Linux application has this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_sharing: Option<SystemSharing>,
    /// Over a pipe, only for the requests about it. Earlier readers reject it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporary: Option<TemporarySession>,
}

/// Access for one browser that is not paired.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemporarySession {
    /// Only in the answer to `OfferSession`, to be copied and never shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// How long the unused key is still valid.
    pub seconds: u64,
    /// The browser that used the key, for as long as it may come back.
    pub visitor: Option<String>,
}

/// Linux lets nobody see its desktop until the user has allowed it once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemSharing {
    pub setup: SharingSetup,
    /// A device asked for the desktop, but it was not set up.
    pub wanted: bool,
    /// It is set up, but the last attempt to share did not work.
    pub failed: bool,
    #[serde(default)]
    pub retry_revoke: bool,
    pub busy: bool,
    /// Why the user could not set it up, in their language.
    pub problem: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharingSetup {
    /// The system has not answered yet.
    Unknown,
    Missing,
    Done,
    // The rest cannot be set up here.
    GamingMode,
    X11,
    OtherDesktop,
    Root,
    /// The desktop portal cannot be told to share without asking.
    OldPortal,
}

impl SharingSetup {
    pub fn supported(self) -> bool {
        matches!(self, Self::Unknown | Self::Missing | Self::Done)
    }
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
    /// Video needs iroh. A device paired by address alone has no desktop where
    /// that is the only picture, as on Linux.
    pub fn over_iroh(&self) -> bool {
        self.id.starts_with(deskpane_iroh::PREFIX)
    }

    /// Names come from the visitor and may repeat. This does not.
    pub fn short_id(&self) -> String {
        host::label(&short_hex(self.id.trim_start_matches("iroh:")))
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

/// Whether copied text gives access to this computer.
/// Also guard plain text on systems without a private clipboard format or
/// when a clipboard manager strips the marker and normalizes line endings.
pub fn is_pairing_info(text: &str) -> bool {
    let text = text.trim();
    // The Windows clipboard marker is checked upstream. Across platforms
    // recognize only the exact grouped form copied by the Host.
    let code = |s: &str| s.len() == 7 && deskpane_code::Code::parse(s)
        .is_ok_and(|c| c.grouped().as_str() == s);
    let mut lines = text.lines();
    let number_code = matches!((lines.next(), lines.next(), lines.next()),
        (Some(n), Some(c), None) if code(c) && deskpane_code::Number::parse(n).is_ok_and(|id| id.grouped() == n));
    let invitation = text.strip_prefix("https://deskpane.app/#id=")
        .and_then(|s| s.split_once("&key=")).is_some_and(|(n, c)| {
            deskpane_code::Number::canonical(n).is_ok() && c.len() == 6
                && deskpane_code::Code::parse(c).is_ok()
        });
    if invitation || number_code || code(text) || deskpane_protocol::session_key::is_session_key(text) {
        return true;
    }
    let mut lines = text.lines();
    lines.next().is_some_and(|code| {
        code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())
    }) && lines.next_back().and_then(|s| s.strip_prefix("SHA256 "))
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A line-terminated panel query opts into the extended reply. Both
/// generations of the service strictly reject unknown JSON fields. An
/// older reader accepts the trailing LF as JSON whitespace and answers
/// with its legacy schema on the same pipe. There is no retry on error.
#[cfg(any(windows, test))]
pub(crate) fn wire_request(request: &Request) -> serde_json::Result<Vec<u8>> {
    let panel = match request {
        Request::PrivateStatus {} => Request::CodeStatus {},
        Request::AccessStatus {} => Request::PanelStatus {},
        _ => return serde_json::to_vec(request),
    };
    let mut bytes = serde_json::to_vec(&panel)?;
    bytes.push(b'\n');
    Ok(bytes)
}

impl Snapshot {
    #[cfg(any(windows, test))]
    pub(crate) fn generation_error(&self) -> Option<&str> {
        // A diagnostic about an unrelated desktop cleanup can accompany a
        // successfully issued temporary code.
        if self.code.is_some() { return None; }
        let text = self.input_error.as_deref()?;
        ["deskpane:menu_changed", "deskpane:offer_pending", "deskpane:offer_retry", "deskpane:pair_guest_active", "deskpane:desktop_cleaning", "deskpane:desktop_cleanup_stalled"]
            .into_iter()
            .find(|id| text == *id || text == deskpane_i18n::session_diagnostic(id, false)
                || text == deskpane_i18n::peer_message(id))
            .map(deskpane_i18n::peer_message)
    }

    /// The client accepts this block in one paste. Preserve the ticket and
    /// certificate pin alongside the code so neither has to be retyped.
    pub fn pairing_info(&self) -> String {
        [
            self.code.clone(),
            self.addresses.lan.clone(),
            self.addresses.ticket.clone(),
            Some(format!("SHA256 {}", self.fingerprint)),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\r\n")
    }

    fn has_pairing_address(&self) -> bool {
        self.addresses.lan.iter().chain(&self.addresses.ticket).any(|s| !s.trim().is_empty())
    }

    /// Use only the private writer. A failed or stale copy must never look
    /// successful or fall back to publishing an unmarked secret.
    pub fn copy_pairing_info<E>(
        &self,
        write_private: impl FnOnce(String) -> Result<(), E>,
    ) -> Result<(), &'static str> {
        self.code.as_ref().ok_or_else(deskpane_i18n::copy_failed)?;
        if !self.has_pairing_address() {
            return Err(deskpane_i18n::pairing_no_address());
        }
        write_private(self.pairing_info()).map_err(|_| deskpane_i18n::copy_failed())
    }

    /// Whether the Host is an earlier version that still withholds something
    /// from a paired device.
    pub fn withholds(&self) -> bool {
        // The service pipe rejects new fields. Use the Host-generated
        // display label only for this compatibility hint, never for access.
        self.devices.iter().any(|d| {
            let browser = d.id.strip_prefix(deskpane_iroh::PREFIX)
                .and_then(|s| s.parse::<deskpane_iroh::EndpointId>().ok())
                .is_some_and(|id| d.name.starts_with("Browser · ") || d.name.starts_with(&format!("Browser {} · ", &id.to_string()[..8])));
            !browser && !(self.clipboard_allowed && d.gamepad && d.terminal && d.file_transfer)
        })
    }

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
    Disconnect {},
    /// End the visitor's desktop without cancelling independent terminals.
    DisconnectDesktop {
        id: String,
    },
    AccessStatus {},
    PrivateStatus {},
    CreateCode { purpose: Use, audio: bool },
    ReplaceCode { purpose: Use, audio: bool, expected: OfferId },
    VoidCode { expected: OfferId },
    ChangeNumber {},
    EndVisit { id: String },
    TrayStatus {},
    PanelStatus {},
    Status {},
    Generate {},
    /// Only administrators may see an unspent service code.
    CodeStatus {},
    CancelCode {},
    /// `PanelStatus` with the temporary session.
    SessionStatus {},
    /// Makes a key for one browser session. The answer contains it.
    OfferSession {},
    /// Local, single-use consent to share the default output mix on request.
    #[cfg(target_os = "linux")]
    OfferSessionWithAudio {},
    /// Takes back a key that nobody has used.
    WithdrawKey {},
    /// Ends the temporary session.
    EndSession {},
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
    /// Lets the Linux desktop be shared without asking each time.
    SetUpSharing {},
    RevokeSharing {},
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
            Self::AccessStatus {} | Self::Status {} | Self::TrayStatus {} | Self::PanelStatus {} | Self::SessionStatus {} => {
                Channel::Status
            }
            Self::VoidCode { .. } | Self::EndVisit { .. } | Self::Disconnect {}
            | Self::DisconnectDesktop { .. }
            | Self::Review { .. }
            | Self::CancelCode {}
            | Self::WithdrawKey {}
            | Self::EndSession {}
            | Self::Pause {}
            | Self::Deny { .. }
            | Self::Revoke { .. } => Channel::Operator,
            #[cfg(target_os = "linux")]
            Self::OfferSessionWithAudio {} => Channel::Admin,
            // Whatever opens this computer to others.
            Self::PrivateStatus {} | Self::ReplaceCode { .. } | Self::CreateCode { .. } | Self::ChangeNumber {} | Self::Generate {}
            | Self::OfferSession {}
            | Self::CodeStatus {}
            | Self::Approve { .. }
            | Self::Resume {}
            | Self::SetUpSharing {}
            | Self::RevokeSharing {} => Channel::Admin,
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
    let req = match req {
        Request::PanelStatus {} if bytes.ends_with(b"\n") => Request::AccessStatus {},
        Request::CodeStatus {} if bytes.ends_with(b"\n") => Request::PrivateStatus {},
        other => other,
    };
    (req.channel() == pipe && (pipe != Channel::Admin || admin)).then_some(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_invitations_are_excluded_from_clipboard_sync() {
        for text in ["ABC-123", "482 913 053\r\nABC-123", "https://deskpane.app/#id=482913053&key=ABC123"] {
            assert!(is_pairing_info(text));
        }
        for text in ["add-ons", "pre-set", "notes\nadd-ons", "notes\npre-set", "notes\nABC-123",
            "notes\n482 913 053\nABC-123", "unrelated deskpane.app/#id=foo&key=bar"] {
            assert!(!is_pairing_info(text));
        }
    }

    #[test]
    fn service_rejects_every_unprivileged_code_read_and_creation() {
        let expected = OfferId { purpose: Use::Pair, generation: 1 };
        for request in [Request::PrivateStatus {}, Request::ChangeNumber {},
            Request::ReplaceCode { purpose: Use::Legacy, expected, audio: false },
            Request::ReplaceCode { purpose: Use::Temporary, expected, audio: false },
            Request::ReplaceCode { purpose: Use::Pair, expected, audio: false },
            Request::CreateCode { purpose: Use::Temporary, audio: false },
            Request::CreateCode { purpose: Use::Pair, audio: false },
            Request::CreateCode { purpose: Use::Legacy, audio: false }] {
            let data = serde_json::to_vec(&request).unwrap();
            for channel in [Channel::Admin, Channel::Operator, Channel::Status] {
                assert!(authorize(&data, channel, Some(1), 1, false).is_none());
            }
            assert_eq!(authorize(&data, Channel::Admin, Some(1), 1, true), Some(request));
        }
    }

    #[test]
    fn pairing_copy_reports_a_busy_clipboard_and_never_retries_as_plain_text() {
        let mut s = Snapshot { code: Some("482913".into()), ..Default::default() };
        assert_eq!(s.copy_pairing_info::<()>(|_| panic!("no route")), Err(deskpane_i18n::pairing_no_address()));
        s.addresses.lan = Some("192.0.2.7:39450".into());
        let mut attempts = 0;
        let result = s.copy_pairing_info(|text| {
            attempts += 1;
            assert_eq!(text, s.pairing_info());
            Err("clipboard busy")
        });
        assert_eq!(result, Err(deskpane_i18n::copy_failed()));
        assert_eq!(attempts, 1);
        s.addresses.lan = None;
        s.addresses.ticket = Some("ticket".into());
        assert_eq!(s.copy_pairing_info(|_| Ok::<_, ()>(())), Ok(()));
        s.code = None;
        assert_eq!(s.copy_pairing_info::<()>(|_| panic!("stale code")), Err(deskpane_i18n::copy_failed()));
    }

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
    fn only_administrators_open_the_service_and_replies_stay_bounded() {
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
        for open in [
            Request::Generate {},
            Request::CodeStatus {},
            Request::Approve { id },
            Request::Resume {},
            Request::SetUpSharing {},
            Request::RevokeSharing {},
        ] {
            let open = serde_json::to_vec(&open).unwrap();
            assert!(authorize(&open, Channel::Admin, Some(3), 3, true).is_some());
            assert!(authorize(&open, Channel::Admin, Some(3), 3, false).is_none());
            assert!(authorize(&open, Channel::Operator, Some(3), 3, true).is_none());
            assert!(authorize(&open, Channel::Operator, Some(3), 3, false).is_none());
            assert!(authorize(&open, Channel::Admin, Some(3), 4, true).is_none());
            assert!(authorize(&open, Channel::Status, Some(3), 3, true).is_none());
        }
        // An application of an earlier version may still ask for these.
        for gone in [
            &br#"{"action":"AllowTerminal","id":"a"}"#[..],
            br#"{"action":"DenyTerminal","id":"a"}"#,
            br#"{"action":"SetClipboard","allowed":false}"#,
        ] {
            for channel in [Channel::Admin, Channel::Operator] {
                assert!(authorize(gone, channel, Some(3), 3, true).is_none());
            }
        }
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
    fn a_service_of_an_earlier_version_is_recognized_by_what_it_withholds() {
        let read = |clipboard: bool, device: &str| -> Snapshot {
            let mut json = serde_json::to_value(Snapshot::default()).unwrap();
            json["clipboard_allowed"] = clipboard.into();
            json["devices"] = serde_json::from_str(device).unwrap();
            serde_json::from_value(json).unwrap()
        };
        let full = r#"[{"id":"a","name":"A","gamepad":true,"terminal":true,"file_transfer":true}]"#;
        assert!(!read(true, full).withholds());
        assert!(read(false, full).withholds());
        // Before file transfer and the gamepad existed, neither was reported.
        assert!(read(true, r#"[{"id":"a","name":"A","terminal":true}]"#).withholds());
        assert!(!read(false, "[]").withholds(), "nobody to withhold it from");
        let key = deskpane_iroh::SecretKey::generate().public();
        let browser = serde_json::json!([{
            "id": deskpane_iroh::device_id(key),
            "name": format!("Browser {} · Test", &key.to_string()[..8]),
            "gamepad": false, "terminal": false, "file_transfer": false
        }]);
        assert!(!read(false, &browser.to_string()).withholds());
        let mut mixed = browser;
        mixed.as_array_mut().unwrap().push(serde_json::json!({"id":"a","name":"A","terminal":true}));
        assert!(read(true, &mixed.to_string()).withholds());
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
            Request::PanelStatus {},
            Request::CancelCode {},
            Request::Disconnect {},
            Request::DisconnectDesktop { id: "visit".into() },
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
