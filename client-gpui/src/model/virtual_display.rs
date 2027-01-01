//! Choices and status text for the Host's dedicated virtual display.

use deskpane_i18n as tr;
use deskpane_protocol::{DisplayMode, VirtualDisplayLayout, VirtualDisplayRequest, VirtualDisplayState, VirtualDisplayStatus};

use super::state::{ControlState, SessionCommand, SessionLifecycle};
use super::store::VirtualDisplayPreference;

/// Sizes offered in the session panel. The Host accepts any valid mode; the
/// panel offers chips so typed keys never compete with keyboard forwarding.
pub const SIZES: [(u32, u32, &str); 8] = [
    (1920, 1080, "1920×1080"),
    (2560, 1440, "2560×1440"),
    (3440, 1440, "3440×1440"),
    (3840, 2160, "3840×2160"),
    (1280, 720, "1280×720"),
    (2560, 1080, "2560×1080"),
    (3840, 1600, "3840×1600"),
    (5120, 1440, "5120×1440"),
];

/// Display refresh rates offered in the session panel, in Hz.
pub const RATES: [(u32, &str); 6] = [
    (60, "60"),
    (75, "75"),
    (100, "100"),
    (120, "120"),
    (144, "144"),
    (165, "165"),
];

/// Chosen size and refresh rate, as indexes into [`SIZES`] and [`RATES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Choice {
    pub size: usize,
    pub rate: usize,
}

impl Choice {
    pub fn mode(self) -> DisplayMode {
        let (width, height, _) = SIZES[self.size.min(SIZES.len() - 1)];
        let (hz, _) = RATES[self.rate.min(RATES.len() - 1)];
        DisplayMode::new(width, height, hz)
    }

    /// Picks the chips matching the mode the Host last reported, if offered.
    pub fn from_mode(mode: &DisplayMode) -> Option<Self> {
        let size = SIZES
            .iter()
            .position(|(w, h, _)| *w == mode.width && *h == mode.height)?;
        let rate = RATES.iter().position(|(hz, _)| *hz == mode.refresh_hz)?;
        Some(Self { size, rate })
    }
}

const RESTORE_FAILED: &str = "deskpane:vd_restore_failed";
const CLEANUP_PENDING: &str = "deskpane:vd_cleanup_pending";

/// Whether the panel offers Remove: while the display is being added or is
/// there, including after a failed mode change that left it attached.
pub fn removable(status: Option<&VirtualDisplayStatus>) -> bool {
    status.is_some_and(|s| {
        matches!(s.state, VirtualDisplayState::Active | VirtualDisplayState::Starting)
            || s.display_id.is_some()
            // A removal the Host could not finish yet can be asked for again.
            || s.reason.as_deref() == Some(CLEANUP_PENDING)
    })
}

/// Decide on removal before exit clears the connection and control state.
pub fn on_exit(
    session: &mut SessionLifecycle,
    reason: &'static str,
    host_allows_changes: bool,
    status: Option<&VirtualDisplayStatus>,
) -> (Option<SessionCommand>, bool) {
    let remove = host_allows_changes && session.host_link.is_connected()
        && session.desired_control_state == ControlState::Controlling && removable(status);
    (session.exit_session(reason), remove)
}

/// Whether the Host currently has an active extended virtual display (capacity 1).
pub fn is_extended(status: Option<&VirtualDisplayStatus>) -> bool {
    status.is_some_and(|s| {
        s.state == VirtualDisplayState::Active
            && s.display_id.is_some()
            && s.layout == Some(VirtualDisplayLayout::Extend)
    })
}

/// Whether the Host explicitly reports virtual displays unavailable (missing/foreign/broken driver, etc.).
pub fn is_unavailable(status: Option<&VirtualDisplayStatus>) -> bool {
    status.is_some_and(|s| s.state == VirtualDisplayState::Unavailable)
}

/// What a connection does by itself about the virtual display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnConnect {
    /// Nothing yet: the Host has not said enough, or control is missing.
    Wait,
    /// Nothing any more in this connection.
    Done,
    /// Ask for the display once, in this layout.
    Start(VirtualDisplayLayout),
}

/// A confirmed headless Host always gets an extension. Otherwise use the
/// saved layout only when automatic activation is enabled.
pub fn on_connect(
    status: Option<&VirtualDisplayStatus>,
    pref: VirtualDisplayPreference,
    can_manage: bool,
) -> OnConnect {
    let Some(status) = status else { return OnConnect::Wait };
    match status.state {
        VirtualDisplayState::Unavailable | VirtualDisplayState::Failed => OnConnect::Done,
        VirtualDisplayState::Off if can_manage && status.alone => OnConnect::Start(VirtualDisplayLayout::Extend),
        VirtualDisplayState::Off if can_manage && pref.enabled => OnConnect::Start(pref.layout),
        // A reconnect may keep an extension even if the original request
        // asked for replacement while the Host had no physical monitor.
        VirtualDisplayState::Active if can_manage && pref.enabled && status.display_id.is_some()
            && !status.alone && !accepts_layout(pref.layout, status) => OnConnect::Start(pref.layout),
        VirtualDisplayState::Active | VirtualDisplayState::Starting | VirtualDisplayState::Off => OnConnect::Wait,
    }
}

/// Compare the visible layout, allowing the Host's documented fallbacks.
/// A detached display or an unknown layout gives no evidence of a mismatch.
fn accepts_layout(wanted: VirtualDisplayLayout, status: &VirtualDisplayStatus) -> bool {
    use VirtualDisplayLayout::{Extend, Mirror, Replace};
    match status.layout {
        None => true,
        Some(layout) if wanted == layout => true,
        Some(Mirror) => wanted == Replace,
        Some(Extend) => status.alone || (wanted == Mirror
            && matches!(status.reason.as_deref(), Some("deskpane:vd_mirror_unavailable" | "deskpane:vd_restore_failed"))),
        _ => false,
    }
}

/// Older Hosts can omit the mode when rolling back a failed start.
#[derive(Debug, Default, PartialEq, Eq)]
enum LegacyRestore {
    #[default]
    None,
    Retry,
    AwaitingOff,
    CleanedUp,
}

/// The settled headless report can precede or follow a replacement refusal.
#[derive(Debug, Default, PartialEq, Eq)]
enum AutoReplacement {
    #[default]
    Inactive,
    Waiting,
    Headless,
}

/// Per-connection state for automatic virtual display activation:
/// - Applies saved `pref.enabled` at most once on connect.
/// - Recovers when the Host reports `alone: true` mid-session after physical
///   outputs disappear, at most once per headless episode.
/// - Never retries a failed layout or overrides a manual removal.
#[derive(Debug, Default)]
pub struct AutoApply {
    connect_done: bool,
    checked_active: bool,
    alone_done: bool,
    manual_closed: bool,
    blocked: bool,
    auto_replace: AutoReplacement,
    // Starting and Failed may both omit the ID of an existing lease.
    leased: bool,
    // One outstanding operation and the latest explicit intent behind it.
    pending: Option<VirtualDisplayRequest>,
    // Older Hosts may omit the requested mode during cleanup, or the
    // requested layout when a monitor comes back during a start.
    restore: LegacyRestore,
    ambiguous_layout: bool,
    queued: Option<VirtualDisplayRequest>,
}

impl AutoApply {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn manual_request(&mut self, mode: Option<DisplayMode>, layout: VirtualDisplayLayout) {
        self.auto_replace = AutoReplacement::Inactive;
        self.connect_done = true;
        self.manual_closed = mode.is_none();
        // On an older Host the same Active can mean a late report or a
        // completed fallback. Only a fresh user action may supersede it.
        // Likewise, a first rollback followed by Off permits a new
        // Apply, but cannot by itself acknowledge an unrelated start.
        if self.ambiguous_layout || (mode.is_some() && self.restore == LegacyRestore::CleanedUp) {
            self.pending = None;
            self.restore = LegacyRestore::None;
            self.ambiguous_layout = false;
        }
        let request = VirtualDisplayRequest { mode, layout, exit: false };
        // An explicit reopen can withdraw a queued close. Reverting to
        // the request already in flight needs no second round trip.
        self.queued = (self.pending.as_ref() != Some(&request)).then_some(request);
    }

    pub fn manually_closed(&self) -> bool {
        self.manual_closed
    }

    /// Settings edits may update a pending start, but never reopen a
    /// display the visitor just closed. Keep a temporary Extend layout.
    pub fn edit_layout(
        &self,
        status: Option<&VirtualDisplayStatus>,
        pref: VirtualDisplayPreference,
    ) -> Option<VirtualDisplayLayout> {
        if self.manual_closed {
            return None;
        }
        if let Some(request) = self.queued.as_ref().or(self.pending.as_ref()) {
            return Some(request.layout);
        }
        status.filter(|s| s.display_id.is_some() || s.reason.as_deref() == Some("deskpane:vd_detached"))
            .map(|_| layout_for_mode(status, pref))
    }

    /// An Active report describes the resulting layout, which is not
    /// necessarily the one requested. Mirror may explicitly fall back to
    /// Extend, Replace can mirror, and a headless Host can only extend.
    fn matches_active(request: &VirtualDisplayRequest, status: &VirtualDisplayStatus) -> bool {
        if request.mode.is_none() || request.mode != status.requested {
            return false;
        }
        if let Some(layout) = status.requested_layout {
            return layout == request.layout;
        }
        // Older Hosts report only the actual layout.
        accepts_layout(request.layout, status)
    }

    /// Whether this status can advance the queue. An ID-less failure
    /// after a mode change leaves us waiting for a visible display or
    /// renewed control. An unsuccessful first start leaves no lease.
    pub fn observe_status(&mut self, status: &VirtualDisplayStatus) -> bool {
        use VirtualDisplayState::{Active, Failed, Off, Starting, Unavailable};
        self.ambiguous_layout = false;
        if status.state == Unavailable {
            self.auto_replace = AutoReplacement::Inactive;
            self.pending = None;
            self.queued = None;
            self.leased = false;
            self.blocked = true;
            return false;
        }
        if let Some(request) = &self.pending {
            let complete = match status.state {
                Active => {
                    self.auto_replace = AutoReplacement::Inactive;
                    let matched = Self::matches_active(request, status);
                    self.ambiguous_layout = !matched && status.requested_layout.is_none()
                        && request.mode.is_some() && request.mode == status.requested;
                    matched
                }
                Failed => {
                    let reason = status.reason.as_deref();
                    let rollback = status.requested.is_none() && reason == Some(RESTORE_FAILED);
                    if rollback && self.restore == LegacyRestore::None && !self.leased
                        && request.mode.is_some() && request.layout != VirtualDisplayLayout::Extend
                    {
                        self.restore = LegacyRestore::AwaitingOff;
                    }
                    request.mode == status.requested
                        || (status.requested.is_none() && reason == Some(CLEANUP_PENDING))
                        || (rollback && self.restore == LegacyRestore::Retry)
                        || (request.mode.is_none() && reason == Some("deskpane:vd_only_display"))
                }
                Off => {
                    // Off does not acknowledge a start. Remember the latest
                    // topology even while the request is still outstanding.
                    if self.auto_replace != AutoReplacement::Inactive {
                        self.auto_replace = if status.alone {
                            AutoReplacement::Headless
                        } else {
                            AutoReplacement::Waiting
                        };
                    }
                    if self.restore == LegacyRestore::AwaitingOff {
                        self.restore = LegacyRestore::CleanedUp;
                    }
                    request.mode.is_none()
                }
                Starting | Unavailable => false,
            };
            if !complete {
                return false;
            }
            self.pending = None;
            self.restore = LegacyRestore::None;
        }
        match status.state {
            Failed => {
                if self.leased || status.display_id.is_some()
                    || status.reason.as_deref() != Some("deskpane:vd_replace_unavailable")
                {
                    self.auto_replace = AutoReplacement::Inactive;
                }
                self.blocked = self.auto_replace != AutoReplacement::Headless;
                self.leased |= removable(Some(status));
                if self.manual_closed && !removable(Some(status)) {
                    if !self.leased {
                        self.queued = None;
                        return false;
                    }
                    // A refusal inherits Starting's missing ID. Control
                    // may already be back by the time the failure arrives.
                    // Recheck permission now, without waiting for Active.
                    // A vanished output still waits for a new observation.
                    return status.reason.as_deref() == Some("deskpane:vd_controller_only");
                }
            }
            Active | Off => {
                if self.auto_replace != AutoReplacement::Inactive && status.state == Off && status.alone {
                    // Only a confirmed absence permits an extension after
                    // the saved replacement failed. Never retry replacement.
                    self.blocked = false;
                }
                self.auto_replace = AutoReplacement::Inactive;
                self.leased = status.state == Active;
                if !self.leased && self.manual_closed {
                    self.queued = None;
                }
                if !status.alone {
                    self.alone_done = false;
                }
            }
            _ => {}
        }
        true
    }

    /// Hold the next change until the current operation finishes and
    /// this session still has permission. Never retry a failed removal.
    pub fn next_request(
        &mut self,
        status: Option<&VirtualDisplayStatus>,
        pref: VirtualDisplayPreference,
        can_manage: bool,
    ) -> Option<VirtualDisplayRequest> {
        if !can_manage || self.pending.is_some() || is_unavailable(status)
            || status.is_some_and(|s| s.state == VirtualDisplayState::Starting)
        {
            return None;
        }
        // A mode-less restoration failure can also be an unsolicited
        // cleanup tick. Only accept it for a retry made during restoration.
        self.restore = if status.is_some_and(|s| s.state == VirtualDisplayState::Failed
            && s.reason.as_deref() == Some(RESTORE_FAILED))
        {
            LegacyRestore::Retry
        } else {
            LegacyRestore::None
        };
        if let Some(request) = self.queued.take() {
            if request.mode.is_none() && !self.leased && !removable(status) {
                return None;
            }
            self.pending = Some(request);
        } else {
            self.next(status, pref, can_manage);
        }
        self.pending.clone()
    }

    fn next(
        &mut self,
        status: Option<&VirtualDisplayStatus>,
        pref: VirtualDisplayPreference,
        can_manage: bool,
    ) -> OnConnect {
        if self.manual_closed || self.blocked {
            return OnConnect::Done;
        }
        if self.pending.is_some() || self.alone_done {
            return OnConnect::Wait;
        }
        let pref = VirtualDisplayPreference { enabled: pref.enabled && !self.connect_done, ..pref };
        // Check a resumed display once, without overriding later Windows
        // changes. Keep Off eligible if a previous visitor's lease expires.
        if can_manage && status.is_some_and(|s| s.state == VirtualDisplayState::Active && s.display_id.is_some()) {
            if self.checked_active {
                return OnConnect::Wait;
            }
            self.checked_active = true;
        }
        // The Host reports absence once. Consume it only when control
        // permits the recovery, without waiting for a duplicate Off.
        let recover = self.auto_replace == AutoReplacement::Headless
            && status.is_some_and(|s| s.state == VirtualDisplayState::Failed);
        let action = if recover && can_manage {
            OnConnect::Start(VirtualDisplayLayout::Extend)
        } else {
            on_connect(status, pref, can_manage)
        };
        match action {
            OnConnect::Start(layout) => {
                self.auto_replace = if layout == VirtualDisplayLayout::ReplaceOnly && !self.leased {
                    AutoReplacement::Waiting
                } else {
                    AutoReplacement::Inactive
                };
                self.connect_done = true;
                self.alone_done = recover || status.is_some_and(|s| s.alone);
                self.pending = Some(VirtualDisplayRequest { mode: Some(pref.mode), layout, exit: false });
            }
            OnConnect::Done => self.blocked = true,
            OnConnect::Wait => {}
        }
        action
    }
}

/// Why the Host, which said that it has no display, cannot get one either.
pub fn no_display_warning(status: &VirtualDisplayStatus) -> Option<String> {
    (status.alone && is_unavailable(Some(status)))
        .then(|| format!("{} {}", tr::vd_no_display(), status_line(Some(status))))
}

/// Shown in place of the picture of a Host that lists no display.
pub fn no_display_note(status: Option<&VirtualDisplayStatus>, can_manage: bool) -> String {
    let more = match status.map(|s| s.state) {
        Some(VirtualDisplayState::Unavailable | VirtualDisplayState::Failed) => status_line(status),
        Some(VirtualDisplayState::Active) if status.is_some_and(|s| s.reason.is_some()) => status_line(status),
        Some(VirtualDisplayState::Starting | VirtualDisplayState::Active) => tr::vd_starting().to_owned(),
        _ if !can_manage => tr::vd_controller_hint().to_owned(),
        _ => return tr::vd_no_display().to_owned(),
    };
    format!("{} {more}", tr::vd_no_display())
}

/// The layout for a new resolution. A display added without the saved switch
/// extends the desktop and keeps doing so.
pub fn layout_for_mode(status: Option<&VirtualDisplayStatus>, pref: VirtualDisplayPreference) -> VirtualDisplayLayout {
    match status {
        Some(s) if !pref.enabled && s.reason.is_none() && s.layout == Some(VirtualDisplayLayout::Extend) => {
            VirtualDisplayLayout::Extend
        }
        _ => pref.layout,
    }
}

/// Whether the visitor can activate or apply virtual display changes right now.
pub fn can_activate(
    connected: bool,
    host_supported: bool,
    status: Option<&VirtualDisplayStatus>,
    can_manage: bool,
) -> bool {
    connected
        && host_supported
        && can_manage
        && !is_unavailable(status)
        && status.map(|s| s.state) != Some(VirtualDisplayState::Starting)
}

/// Enabled state and localized tooltip for the session titlebar `+` button.
pub fn add_extend_button(
    connected: bool,
    host_supported: bool,
    status: Option<&VirtualDisplayStatus>,
    can_manage: bool,
) -> (bool, String) {
    if !connected || !host_supported {
        return (false, tr::vd_unavailable().to_owned());
    }
    if is_unavailable(status) {
        let msg = status
            .and_then(|s| s.reason.as_deref())
            .map(|r| tr::peer_message(r).to_owned())
            .unwrap_or_else(|| tr::vd_unavailable().to_owned());
        return (false, msg);
    }
    if status.map(|s| s.state) == Some(VirtualDisplayState::Starting) {
        return (false, tr::vd_applying().to_owned());
    }
    if !can_manage {
        return (false, tr::vd_controller_hint().to_owned());
    }
    if is_extended(status) {
        return (false, tr::vd_capacity_reached().to_owned());
    }
    (true, tr::vd_add_extend().to_owned())
}

/// The layout the panel marks: the one the display really has, or the user's
/// preference while there is none. The preference itself never changes, so a
/// mirror that had to extend is tried again next time.
pub fn shown_layout(status: Option<&VirtualDisplayStatus>, preferred: VirtualDisplayLayout) -> VirtualDisplayLayout {
    status
        .filter(|s| s.display_id.is_some())
        .and_then(|s| s.layout)
        // Legacy Hosts report Mirror when mirroring succeeded and Replace
        // when the original display was detached.
        .map(|layout| match layout {
            VirtualDisplayLayout::Replace => VirtualDisplayLayout::ReplaceOnly,
            other => other,
        })
        .unwrap_or(preferred)
}

/// One-line status for the panel.
pub fn status_line(status: Option<&VirtualDisplayStatus>) -> String {
    let Some(status) = status else {
        return tr::vd_off().to_owned();
    };
    match status.state {
        VirtualDisplayState::Active => match &status.actual {
            Some(actual) => {
                let hz = f64::from(actual.refresh_millihz) / 1000.0;
                let hz = if (hz - hz.round()).abs() < 0.05 {
                    format!("{}", hz.round() as u32)
                } else {
                    format!("{hz:.2}")
                };
                tr::vd_actual(actual.width, actual.height, hz)
            }
            None if status.reason.as_deref() == Some(DETACHED) => tr::peer_message(DETACHED).to_owned(),
            None => tr::vd_applying().to_owned(),
        },
        VirtualDisplayState::Starting => tr::vd_applying().to_owned(),
        VirtualDisplayState::Off => tr::vd_off().to_owned(),
        VirtualDisplayState::Unavailable | VirtualDisplayState::Failed => {
            let text = status
                .reason
                .as_deref()
                .map(|reason| tr::peer_message(reason).to_owned())
                .unwrap_or_else(|| tr::vd_failed().to_owned());
            // Say what the Host can do instead of picking something else.
            if status.reason.as_deref() == Some(MODE_UNSUPPORTED) && !status.modes.is_empty() {
                format!("{text} {}", tr::vd_modes_available(mode_list(&status.modes)))
            } else {
                text
            }
        }
    }
}

const MODE_UNSUPPORTED: &str = "deskpane:vd_mode_unsupported";
const DETACHED: &str = "deskpane:vd_detached";

/// How the display is part of the Host's desktop, when that needs saying: it
/// mirrors at the main display's resolution, has nothing to mirror, could not
/// mirror, or Windows took it off the desktop.
pub fn note(status: Option<&VirtualDisplayStatus>) -> Option<String> {
    let status = status.filter(|s| s.state == VirtualDisplayState::Active)?;
    if let Some(reason) = status.reason.as_deref() {
        return Some(tr::peer_message(reason).to_owned());
    }
    match (status.layout, &status.actual) {
        (Some(VirtualDisplayLayout::Mirror), Some(actual)) => Some(tr::vd_mirroring(actual.width, actual.height)),
        (Some(VirtualDisplayLayout::Replace | VirtualDisplayLayout::ReplaceOnly), _) => {
            Some(tr::vd_replacing().to_owned())
        }
        _ if status.alone => Some(tr::vd_alone().to_owned()),
        _ => None,
    }
}

/// Distinct modes, largest first, shortened for one line.
fn mode_list(modes: &[DisplayMode]) -> String {
    let mut modes = modes.to_vec();
    modes.sort_by_key(|m| std::cmp::Reverse((m.width * m.height, m.refresh_hz)));
    modes.dedup();
    const SHOWN: usize = 8;
    let mut text = modes
        .iter()
        .take(SHOWN)
        .map(|m| format!("{}×{} @ {} Hz", m.width, m.height, m.refresh_hz))
        .collect::<Vec<_>>()
        .join(", ");
    if modes.len() > SHOWN {
        text.push_str(", …");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_protocol::ActualDisplayMode;

    fn status(state: VirtualDisplayState) -> VirtualDisplayStatus {
        VirtualDisplayStatus {
            state,
            requested: None,
            requested_layout: None,
            actual: None,
            display_id: None,
            reason: None,
            modes: Vec::new(),
            layout: None,
            alone: false,
        }
    }

    fn none(state: VirtualDisplayState) -> VirtualDisplayStatus {
        VirtualDisplayStatus { alone: true, ..status(state) }
    }

    #[test]
    fn explicit_exit_requests_removal_of_the_only_display_while_in_control() {
        use crate::model::state::TransportKind;
        let display = none(VirtualDisplayState::Active);
        for (control, allowed) in [(true, true), (false, true), (true, false)] {
            let mut session = SessionLifecycle::new();
            if control {
                session.enter_desktop(Some("pc"));
            } else {
                session.enter_view_only_with_host(Some("pc"), true);
            }
            session.on_host_connected("pc", TransportKind::Iroh);
            let (cmd, remove) = on_exit(&mut session, "exit", allowed, Some(&display));
            assert!(matches!(cmd, Some(SessionCommand::DisconnectHost { .. })));
            assert_eq!(remove, control && allowed);
            assert_eq!(on_exit(&mut session, "exit", true, Some(&display)), (None, false));
        }
    }

    #[test]
    fn only_a_host_without_any_display_gets_one_by_itself() {
        use VirtualDisplayLayout::{Extend, Mirror};
        use VirtualDisplayState::{Active, Failed, Off, Starting, Unavailable};
        let off = VirtualDisplayPreference::default();
        assert!(!off.enabled && off.layout == Mirror);
        // The Host has not reported yet, or has a display, whatever kind.
        assert_eq!(on_connect(None, off, true), OnConnect::Wait);
        assert_eq!(on_connect(Some(&status(Off)), off, true), OnConnect::Wait);
        // It has none: once there is control, and never over another display.
        assert_eq!(on_connect(Some(&none(Off)), off, false), OnConnect::Wait);
        assert_eq!(on_connect(Some(&none(Off)), off, true), OnConnect::Start(Extend));
        // Never again after a failure, or without a driver.
        for state in [Unavailable, Failed] {
            assert_eq!(on_connect(Some(&none(state)), off, true), OnConnect::Done);
        }
        // Back within the grace period: the display is still there.
        for state in [Active, Starting] {
            assert_eq!(on_connect(Some(&none(state)), off, true), OnConnect::Wait);
        }
        // Only a Host with another display can mirror it.
        let on = VirtualDisplayPreference { enabled: true, ..off };
        assert_eq!(on_connect(Some(&status(Off)), on, true), OnConnect::Start(Mirror));
        assert_eq!(on_connect(Some(&none(Off)), on, true), OnConnect::Start(Extend));
        assert_eq!(on_connect(Some(&status(Off)), on, false), OnConnect::Wait);
        assert_eq!(on_connect(Some(&status(Active)), on, true), OnConnect::Wait);
    }

    #[test]
    fn headless_reconnect_extends_once_even_with_saved_replacement() {
        use VirtualDisplayLayout::{Extend, ReplaceOnly};
        use VirtualDisplayState::{Failed, Off};
        let pref = VirtualDisplayPreference { enabled: true, layout: ReplaceOnly, ..Default::default() };
        let headless = none(Off);
        let failed = VirtualDisplayStatus {
            requested: Some(pref.mode),
            reason: Some("deskpane:vd_replace_unavailable".into()),
            ..status(Failed)
        };
        let mut auto = AutoApply::default();
        for delayed in [false, true] {
            auto.reset();
            if delayed {
                let initial = status(Off);
                auto.observe_status(&initial);
                assert_eq!(auto.next_request(Some(&initial), pref, true).unwrap().layout, ReplaceOnly);
                assert!(auto.observe_status(&failed));
                assert!(auto.next_request(Some(&failed), pref, true).is_none());
            }
            auto.observe_status(&headless);
            let request = auto.next_request(Some(&headless), pref, true).unwrap();
            assert_eq!((request.layout, request.mode), (Extend, Some(pref.mode)));
            assert!(auto.next_request(Some(&headless), pref, true).is_none());
        }
        auto.reset();
        auto.manual_request(Some(pref.mode), ReplaceOnly);
        assert_eq!(auto.next_request(Some(&headless), pref, true).unwrap().layout, ReplaceOnly);
        assert!(auto.observe_status(&failed));
        auto.observe_status(&headless);
        assert!(auto.next_request(Some(&headless), pref, true).is_none());
    }

    #[test]
    fn headless_report_during_auto_replace_survives_until_refusal_only_while_valid() {
        use VirtualDisplayLayout::{Extend, ReplaceOnly};
        use VirtualDisplayState::{Failed, Off, Starting};
        let pref = VirtualDisplayPreference { enabled: true, layout: ReplaceOnly, ..Default::default() };
        let initial = status(Off);
        let headless = none(Off);
        let failed = VirtualDisplayStatus {
            requested: Some(pref.mode),
            reason: Some("deskpane:vd_replace_unavailable".into()),
            ..status(Failed)
        };
        for event in ["none", "monitor returns", "manual close", "return before control", "other failure"] {
            let mut auto = AutoApply::default();
            auto.observe_status(&initial);
            assert_eq!(auto.next_request(Some(&initial), pref, true).unwrap().layout, ReplaceOnly);
            assert!(!auto.observe_status(&headless));
            assert!(auto.next_request(Some(&headless), pref, true).is_none());
            assert!(!auto.observe_status(&status(Starting)));
            let mut reply = failed.clone();
            match event {
                "monitor returns" => { auto.observe_status(&initial); }
                "manual close" => auto.manual_request(None, Extend),
                "other failure" => reply.reason = Some("deskpane:vd_mode_failed".into()),
                _ => {}
            }
            auto.observe_status(&reply);
            assert!(auto.next_request(Some(&reply), pref, false).is_none());
            let latest = if event == "return before control" {
                auto.observe_status(&initial);
                &initial
            } else {
                &reply
            };
            let request = auto.next_request(Some(latest), pref, true);
            if event == "none" {
                assert_eq!(request, Some(VirtualDisplayRequest { mode: Some(pref.mode), layout: Extend, exit: false }));
            } else {
                assert!(request.is_none(), "{event}");
            }
            assert!(auto.next_request(Some(latest), pref, true).is_none());
        }
    }

    #[test]
    fn a_missing_driver_is_explained_only_if_the_host_has_no_display() {
        let mut missing = status(VirtualDisplayState::Unavailable);
        missing.reason = Some("deskpane:vd_driver_missing".into());
        assert_eq!(no_display_warning(&missing), None);
        missing.alone = true;
        let text = no_display_warning(&missing).unwrap();
        assert!(text.starts_with(tr::vd_no_display()) && text.ends_with(tr::vd_driver_missing()), "{text}");
        assert_eq!(no_display_note(Some(&missing), true), text);
        assert_eq!(no_display_warning(&none(VirtualDisplayState::Off)), None);
    }

    #[test]
    fn a_host_without_a_picture_says_what_happens() {
        assert_eq!(no_display_note(None, true), tr::vd_no_display());
        assert!(no_display_note(None, false).ends_with(tr::vd_controller_hint()));
        assert!(no_display_note(Some(&status(VirtualDisplayState::Starting)), true).ends_with(tr::vd_starting()));
    }

    #[test]
    fn a_new_resolution_does_not_turn_off_a_monitor_next_to_an_added_display() {
        use VirtualDisplayLayout::{Extend, Mirror, ReplaceOnly};
        let pref = VirtualDisplayPreference::default();
        let mut s = status(VirtualDisplayState::Active);
        s.layout = Some(Extend);
        assert_eq!(layout_for_mode(Some(&s), pref), Extend);
        // The saved switch asks for its own layout, as does a mirror that
        // had to extend.
        assert_eq!(layout_for_mode(Some(&s), VirtualDisplayPreference { enabled: true, ..pref }), Mirror);
        s.reason = Some("deskpane:vd_mirror_unavailable".into());
        assert_eq!(layout_for_mode(Some(&s), VirtualDisplayPreference { layout: Mirror, ..pref }), Mirror);
        assert_eq!(layout_for_mode(None, pref), Mirror);
        assert_eq!(layout_for_mode(None, VirtualDisplayPreference { layout: ReplaceOnly, ..pref }), ReplaceOnly);
    }

    #[test]
    fn every_chip_is_a_valid_mode() {
        for size in 0..SIZES.len() {
            for rate in 0..RATES.len() {
                let mode = Choice { size, rate }.mode();
                assert!(mode.validate().is_ok(), "{mode}");
                assert_eq!(Choice::from_mode(&mode), Some(Choice { size, rate }));
            }
        }
    }

    #[test]
    fn the_required_modes_are_offered() {
        for text in ["1920x1080@60", "2560x1440@120", "3440x1440@100", "3840x2160@60"] {
            let mode = DisplayMode::parse(text).unwrap();
            assert!(Choice::from_mode(&mode).is_some(), "{text}");
        }
    }

    #[test]
    fn status_shows_the_refresh_rate_windows_reports() {
        let mut active = status(VirtualDisplayState::Active);
        active.actual = Some(ActualDisplayMode {
            width: 2560,
            height: 1440,
            refresh_millihz: 119_998,
        });
        let line = status_line(Some(&active));
        assert!(line.contains("2560") && line.contains("120"), "{line}");
        active.actual = Some(ActualDisplayMode {
            width: 1920,
            height: 1080,
            refresh_millihz: 59_940,
        });
        assert!(status_line(Some(&active)).contains("59.94"));
    }

    #[test]
    fn failures_show_the_host_reason() {
        let mut failed = status(VirtualDisplayState::Failed);
        failed.reason = Some("deskpane:vd_mode_unsupported".into());
        assert_eq!(status_line(Some(&failed)), tr::vd_mode_unsupported());
        assert_eq!(status_line(None), tr::vd_off());
    }

    #[test]
    fn an_unsupported_mode_lists_what_the_host_offers() {
        let mut failed = status(VirtualDisplayState::Failed);
        failed.reason = Some("deskpane:vd_mode_unsupported".into());
        failed.modes = vec![DisplayMode::new(1920, 1080, 60), DisplayMode::new(2560, 1440, 60)];
        let line = status_line(Some(&failed));
        assert!(line.starts_with(tr::vd_mode_unsupported()), "{line}");
        assert!(line.contains("2560×1440 @ 60 Hz, 1920×1080 @ 60 Hz"), "{line}");
    }

    #[test]
    fn the_note_says_how_the_display_joins_the_desktop() {
        let mut active = status(VirtualDisplayState::Active);
        active.actual = Some(ActualDisplayMode { width: 3840, height: 2160, refresh_millihz: 60_000 });
        assert_eq!(note(Some(&active)), None);
        active.layout = Some(VirtualDisplayLayout::Mirror);
        assert_eq!(note(Some(&active)), Some(tr::vd_mirroring(3840, 2160)));
        active.layout = Some(VirtualDisplayLayout::Extend);
        active.alone = true;
        assert_eq!(note(Some(&active)).as_deref(), Some(tr::vd_alone()));
        active.alone = false;
        active.reason = Some("deskpane:vd_mirror_unavailable".into());
        assert_eq!(note(Some(&active)).as_deref(), Some(tr::vd_mirror_unavailable()));
        // Off the desktop: said in the status line and the note.
        let mut detached = status(VirtualDisplayState::Active);
        detached.reason = Some(DETACHED.into());
        assert_eq!(status_line(Some(&detached)), tr::vd_detached());
        assert_eq!(note(Some(&detached)).as_deref(), Some(tr::vd_detached()));
        // Failures are the status line's.
        let mut failed = status(VirtualDisplayState::Failed);
        failed.reason = Some("deskpane:vd_only_display".into());
        assert_eq!(note(Some(&failed)), None);
        // Replaced primary explains that original main display is temporarily off.
        active.reason = None;
        active.layout = Some(VirtualDisplayLayout::Replace);
        assert_eq!(note(Some(&active)).as_deref(), Some(tr::vd_replacing()));
        active.layout = Some(VirtualDisplayLayout::ReplaceOnly);
        assert_eq!(note(Some(&active)).as_deref(), Some(tr::vd_replacing()));
    }

    #[test]
    fn add_extend_button_gates_on_capability_control_busy_and_capacity() {
        assert!(!add_extend_button(false, true, None, true).0);
        assert!(!add_extend_button(true, false, None, true).0);
        let mut unavail = status(VirtualDisplayState::Unavailable);
        unavail.reason = Some("deskpane:vd_driver_missing".into());
        let (enabled, tip) = add_extend_button(true, true, Some(&unavail), true);
        assert!(!enabled && tip == tr::vd_driver_missing());
        assert!(!add_extend_button(true, true, Some(&status(VirtualDisplayState::Starting)), true).0);
        assert!(!add_extend_button(true, true, Some(&status(VirtualDisplayState::Off)), false).0);
        assert!(add_extend_button(true, true, Some(&status(VirtualDisplayState::Off)), true).0);
        // Extended active hits driver capacity (1).
        let mut ext = status(VirtualDisplayState::Active);
        ext.display_id = Some("DISPLAY57".into());
        ext.layout = Some(VirtualDisplayLayout::Extend);
        let (enabled, tip) = add_extend_button(true, true, Some(&ext), true);
        assert!(!enabled && tip == tr::vd_capacity_reached());
        // Mirroring active can still switch to Extend via +.
        ext.layout = Some(VirtualDisplayLayout::Mirror);
        assert!(add_extend_button(true, true, Some(&ext), true).0);
    }

    #[test]
    fn the_marked_layout_is_the_one_the_display_really_has() {
        use VirtualDisplayLayout::{Extend, Mirror};
        assert_eq!(shown_layout(None, Mirror), Mirror);
        assert_eq!(shown_layout(Some(&status(VirtualDisplayState::Off)), Extend), Extend);
        // Mirroring failed, so the display extends the desktop.
        let mut s = status(VirtualDisplayState::Active);
        s.display_id = Some("DISPLAY84".into());
        s.layout = Some(Extend);
        s.reason = Some("deskpane:vd_mirror_unavailable".into());
        assert_eq!(shown_layout(Some(&s), Mirror), Extend);
        // Also after a later request failed and left the display as it was.
        s.state = VirtualDisplayState::Failed;
        assert_eq!(shown_layout(Some(&s), Mirror), Extend);
        s.layout = Some(Mirror);
        assert_eq!(shown_layout(Some(&s), Extend), Mirror);
        s.layout = Some(VirtualDisplayLayout::Replace);
        assert_eq!(shown_layout(Some(&s), Extend), VirtualDisplayLayout::ReplaceOnly);
    }

    #[test]
    fn remove_stays_available_while_a_display_is_attached() {
        assert!(!removable(None));
        assert!(removable(Some(&status(VirtualDisplayState::Active))));
        assert!(removable(Some(&status(VirtualDisplayState::Starting))));
        assert!(!removable(Some(&status(VirtualDisplayState::Off))));
        let mut failed = status(VirtualDisplayState::Failed);
        assert!(!removable(Some(&failed)), "nothing left to remove");
        // A mode change failed but the display is still there.
        failed.display_id = Some("DISPLAY84".into());
        assert!(removable(Some(&failed)));
        // A removal that failed, even with the display already off the desktop.
        let mut pending = status(VirtualDisplayState::Failed);
        pending.reason = Some(CLEANUP_PENDING.into());
        assert!(removable(Some(&pending)));
    }

    #[test]
    fn resumed_layout_uses_the_visible_result_once_control_is_available() {
        use VirtualDisplayLayout::{Extend, Replace, ReplaceOnly};
        let pref = VirtualDisplayPreference { enabled: true, layout: ReplaceOnly, ..Default::default() };
        // A headless start can echo the saved layout even though the
        // desktop still extends after the monitor comes back.
        for echo in [None, Some(Extend), Some(ReplaceOnly)] {
            let active = VirtualDisplayStatus {
                display_id: Some("DISPLAY59".into()), requested: Some(pref.mode),
                requested_layout: echo, layout: Some(Extend), ..status(VirtualDisplayState::Active)
            };
            let mut auto = AutoApply::default();
            assert!(auto.observe_status(&active));
            assert!(auto.next_request(Some(&active), pref, false).is_none());
            let request = auto.next_request(Some(&active), pref, true).unwrap();
            assert_eq!((request.mode, request.layout), (Some(pref.mode), ReplaceOnly));
            auto.observe_status(&active);
            assert!(auto.next_request(Some(&active), pref, true).is_none());
            let replaced = VirtualDisplayStatus {
                requested_layout: echo.map(|_| ReplaceOnly), layout: Some(ReplaceOnly), ..active.clone()
            };
            assert!(auto.observe_status(&replaced));
            assert!(auto.next_request(Some(&replaced), pref, true).is_none());
            assert_eq!(on_connect(Some(&active), VirtualDisplayPreference { layout: Replace, ..pref }, true),
                OnConnect::Start(Replace));
        }
    }

    #[test]
    fn resumed_display_preserves_fallbacks_and_later_monitor_changes() {
        use VirtualDisplayLayout::{Extend, Mirror, Replace, ReplaceOnly};
        let pref = VirtualDisplayPreference { enabled: true, layout: ReplaceOnly, ..Default::default() };
        let extended = VirtualDisplayStatus {
            display_id: Some("DISPLAY59".into()), requested: Some(pref.mode),
            layout: Some(Extend), ..status(VirtualDisplayState::Active)
        };
        assert_eq!(on_connect(Some(&extended), VirtualDisplayPreference::default(), true), OnConnect::Wait);
        for (layout, initial) in [
            (ReplaceOnly, VirtualDisplayStatus { alone: true, ..extended.clone() }),
            (ReplaceOnly, VirtualDisplayStatus { layout: Some(ReplaceOnly), ..extended.clone() }),
            (Replace, VirtualDisplayStatus { layout: Some(Mirror), ..extended.clone() }),
            (Mirror, VirtualDisplayStatus { reason: Some("deskpane:vd_mirror_unavailable".into()), ..extended.clone() }),
        ] {
            let pref = VirtualDisplayPreference { layout, ..pref };
            let mut auto = AutoApply::default();
            for report in [&initial, &extended] {
                assert!(auto.observe_status(report));
                assert!(auto.next_request(Some(report), pref, true).is_none());
            }
            // A different visitor's display can still expire after connect.
            let off = status(VirtualDisplayState::Off);
            assert!(auto.observe_status(&off));
            assert_eq!(auto.next_request(Some(&off), pref, true).unwrap().layout, layout);
        }
    }

    #[test]
    fn older_hosts_without_a_layout_echo_can_still_report_a_fallback() {
        use VirtualDisplayLayout::{Extend, Mirror, Replace, ReplaceOnly};
        let mode = Some(DisplayMode::new(1920, 1080, 60));
        let request = |layout| VirtualDisplayRequest { mode, layout, exit: false };
        let mut active = VirtualDisplayStatus {
            requested: mode, layout: Some(Extend), ..status(VirtualDisplayState::Active)
        };
        assert!(!AutoApply::matches_active(&request(ReplaceOnly), &active));
        assert!(!AutoApply::matches_active(&request(Mirror), &active));
        active.reason = Some("deskpane:vd_mirror_unavailable".into());
        assert!(AutoApply::matches_active(&request(Mirror), &active));
        active.reason = None;
        active.alone = true;
        assert!(AutoApply::matches_active(&request(ReplaceOnly), &active));
        active.alone = false;
        active.layout = Some(Mirror);
        assert!(AutoApply::matches_active(&request(Replace), &active));
    }

    #[test]
    fn only_a_fresh_manual_action_can_supersede_an_ambiguous_legacy_layout() {
        use VirtualDisplayLayout::{Extend, ReplaceOnly};
        let pref = VirtualDisplayPreference::default();
        let legacy = VirtualDisplayStatus {
            requested: Some(pref.mode), layout: Some(Extend), ..status(VirtualDisplayState::Active)
        };
        let mut auto = AutoApply::default();
        auto.observe_status(&legacy);
        auto.manual_request(Some(pref.mode), ReplaceOnly);
        assert_eq!(auto.next_request(Some(&legacy), pref, true).unwrap().layout, ReplaceOnly);
        auto.manual_request(Some(DisplayMode::new(2560, 1440, 120)), ReplaceOnly);
        for _ in 0..2 {
            assert!(!auto.observe_status(&legacy));
            assert!(auto.next_request(Some(&legacy), pref, true).is_none());
        }
        auto.manual_request(None, Extend);
        assert!(auto.next_request(Some(&legacy), pref, true).unwrap().mode.is_none());
        assert!(!auto.observe_status(&legacy));
        assert!(auto.next_request(Some(&legacy), pref, true).is_none());
    }

    #[test]
    fn late_reports_do_not_release_a_pending_replace() {
        use VirtualDisplayLayout::Replace;
        use VirtualDisplayState::{Active, Failed, Off};
        let pref = VirtualDisplayPreference::default();
        let off = status(Off);
        let rollback = VirtualDisplayStatus {
            reason: Some(RESTORE_FAILED.into()), ..status(Failed)
        };
        let other = VirtualDisplayStatus {
            requested: Some(DisplayMode::new(2560, 1440, 120)), ..rollback.clone()
        };
        for reports in [vec![&off], vec![&other, &off], vec![&rollback], vec![&off, &rollback]] {
            let mut auto = AutoApply::default();
            auto.manual_request(Some(pref.mode), Replace);
            auto.next_request(Some(&off), pref, true).unwrap();
            for report in &reports {
                assert!(!auto.observe_status(report));
            }
            auto.manual_request(Some(pref.mode), Replace);
            assert!(auto.next_request(reports.last().copied(), pref, true).is_none());
        }

        // Even a complete failure/Off sequence can belong to another
        // operation. Never drain a queued close until the real reply.
        let mut auto = AutoApply::default();
        auto.manual_request(Some(pref.mode), Replace);
        auto.next_request(Some(&off), pref, true).unwrap();
        auto.manual_request(None, Replace);
        for report in [&rollback, &off, &off] {
            assert!(!auto.observe_status(report));
            assert!(auto.next_request(Some(report), pref, true).is_none());
        }
        let active = VirtualDisplayStatus {
            requested: Some(pref.mode), requested_layout: Some(Replace), ..status(Active)
        };
        assert!(auto.observe_status(&active));
        assert!(auto.next_request(Some(&active), pref, true).unwrap().mode.is_none());
    }

    #[test]
    fn a_late_cleanup_failure_does_not_complete_an_unrelated_start() {
        use VirtualDisplayLayout::Extend;
        use VirtualDisplayState::{Active, Failed, Off};
        let pref = VirtualDisplayPreference::default();
        let mut auto = AutoApply::default();
        auto.manual_request(Some(pref.mode), Extend);
        assert!(auto.next_request(Some(&status(Off)), pref, true).is_some());
        auto.manual_request(None, Extend);
        for mode in [None, Some(DisplayMode::new(2560, 1440, 120))] {
            let failed = VirtualDisplayStatus {
                requested: mode, reason: Some(RESTORE_FAILED.into()), ..status(Failed)
            };
            assert!(!auto.observe_status(&failed));
            assert!(!auto.observe_status(&status(Off)));
            assert!(auto.next_request(Some(&status(Off)), pref, true).is_none());
        }
        let active = VirtualDisplayStatus { requested: Some(pref.mode), ..status(Active) };
        assert!(auto.observe_status(&active));
        assert!(auto.next_request(Some(&active), pref, true).unwrap().mode.is_none());
    }

    #[test]
    fn an_idless_failure_cannot_transfer_a_close_to_another_display() {
        use VirtualDisplayLayout::Extend;
        use VirtualDisplayState::{Active, Failed, Off};
        let pref = VirtualDisplayPreference::default();
        let old = VirtualDisplayStatus {
            requested: Some(pref.mode), layout: Some(Extend), display_id: Some("first".into()), ..status(Active)
        };
        let new_mode = DisplayMode::new(2560, 1440, 120);
        let failed = VirtualDisplayStatus { requested: Some(new_mode), ..status(Failed) };
        for boundary in ["first start", "off", "disconnect", "reopen"] {
            let mut auto = AutoApply::default();
            let initial = if boundary == "first start" { status(Off) } else { old.clone() };
            auto.observe_status(&initial);
            auto.manual_request(Some(new_mode), Extend);
            assert_eq!(auto.next_request(Some(&initial), pref, true).unwrap().mode, Some(new_mode));
            auto.manual_request(None, Extend);
            assert!(!auto.observe_status(&failed));
            match boundary {
                "off" => { auto.observe_status(&status(Off)); }
                "disconnect" => auto.reset(),
                "reopen" => {
                    auto.manual_request(Some(pref.mode), Extend);
                    assert_eq!(auto.next_request(Some(&failed), pref, true).unwrap().mode, Some(pref.mode));
                }
                _ => {}
            }
            auto.observe_status(&old);
            assert!(auto.next_request(Some(&old), pref, true).is_none(), "{boundary}");
        }
    }

    #[test]
    fn auto_apply_recovers_mid_session_without_duplicates_and_respects_manual_close() {
        use VirtualDisplayLayout::{Extend, ReplaceOnly};
        use VirtualDisplayState::{Active, Failed, Off, Starting, Unavailable};

        let off_pref = VirtualDisplayPreference::default();
        let mut auto = AutoApply::default();

        // Connect while physical display is present: waits without requesting.
        let normal_off = status(Off);
        auto.observe_status(&normal_off);
        assert_eq!(auto.next(Some(&normal_off), off_pref, true), OnConnect::Wait);

        // Mid-session physical display disappears: requests Extend exactly once.
        let alone_off = none(Off);
        auto.observe_status(&alone_off);
        assert_eq!(auto.next(Some(&alone_off), off_pref, true), OnConnect::Start(Extend));
        // Duplicate alone report before Starting never triggers a second request.
        assert_eq!(auto.next(Some(&alone_off), off_pref, true), OnConnect::Wait);
        assert_eq!(auto.next(Some(&none(Starting)), off_pref, true), OnConnect::Wait);
        assert_eq!(auto.next(Some(&none(Active)), off_pref, true), OnConnect::Wait);

        auto.observe_status(&VirtualDisplayStatus { requested: Some(off_pref.mode), ..none(Active) });
        // Physical display returns (alone = false) and VD goes off externally -> can recover again.
        auto.observe_status(&normal_off);
        assert_eq!(auto.next(Some(&normal_off), off_pref, true), OnConnect::Wait);
        auto.observe_status(&alone_off);
        assert_eq!(auto.next(Some(&alone_off), off_pref, true), OnConnect::Start(Extend));

        // Manual close blocks any further mid-session auto-apply in this connection.
        auto.manual_request(None, Extend);
        auto.observe_status(&normal_off);
        auto.observe_status(&alone_off);
        assert_eq!(auto.next(Some(&alone_off), off_pref, true), OnConnect::Done);

        // Reconnect resets state: resumed Active display waits (no duplicate), saved pref applies once.
        auto.reset();
        assert_eq!(auto.next(Some(&none(Active)), off_pref, true), OnConnect::Wait);
        let on_pref = VirtualDisplayPreference { enabled: true, layout: ReplaceOnly, ..off_pref };
        assert_eq!(auto.next(Some(&normal_off), on_pref, true), OnConnect::Start(ReplaceOnly));
        assert_eq!(auto.next(Some(&normal_off), on_pref, true), OnConnect::Wait);

        // The headless report raced the acknowledgment of the saved request.
        auto.observe_status(&alone_off);
        assert_eq!(auto.next(Some(&alone_off), on_pref, true), OnConnect::Wait);

        // Failed or Unavailable blocks auto-retry loops.
        for bad in [Failed, Unavailable] {
            auto.reset();
            let s = none(bad);
            auto.observe_status(&s);
            assert_eq!(auto.next(Some(&s), off_pref, true), OnConnect::Done);
            assert_eq!(auto.next(Some(&alone_off), off_pref, true), OnConnect::Done);
        }
    }
}
