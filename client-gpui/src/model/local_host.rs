//! What incoming connections to this computer mean for the one main window.
//!
//! The application is a client and a Host at once. These rules decide when the
//! Host side takes over the window and guarantee that the client side, which is
//! never touched here, is what the user returns to.

use deskpane_i18n as tr;
use deskpane_host::local::{Channel, Reach, Request, Snapshot, Use};

/// Use of this computer by others, from least to most intrusive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Incoming {
    /// A running Host that nobody uses is not "being controlled".
    #[default]
    Idle,
    /// Terminals never show or control the desktop.
    Terminals,
    Viewing,
    Controlled,
}

impl Incoming {
    pub fn of(snapshot: &Snapshot) -> Self {
        match (&snapshot.controller, snapshot.viewing) {
            (Some(_), false) => Self::Controlled,
            (Some(_), true) => Self::Viewing,
            (None, _) if snapshot.terminals > 0 => Self::Terminals,
            (None, _) => Self::Idle,
        }
    }

    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Terminals => Some(tr::terminals_in_use()),
            Self::Viewing => Some(tr::being_viewed()),
            Self::Controlled => Some(tr::being_controlled()),
        }
    }
}

/// Missed samples tolerated before a session is considered over. One slow
/// answer must not flash the client back while someone still has control.
const MAX_MISSES: u8 = 3;

/// Whether the Host page covers the client. The client keeps its own state
/// underneath, so there is nothing to save and nothing to get wrong.
#[derive(Debug, Default)]
pub struct RoleRouter {
    incoming: Incoming,
    open: bool,
    dismissed: bool,
    controller: Option<String>,
    elapsed: u64,
    misses: u8,
}

impl RoleRouter {
    pub fn incoming(&self) -> Incoming {
        self.incoming
    }

    pub fn shows_host(&self) -> bool {
        self.open
    }

    /// Applies one status sample. Returns whether a visitor just took control,
    /// which is when the window should come to the user's attention.
    pub fn observe(&mut self, snapshot: Option<&Snapshot>) -> bool {
        self.sample(snapshot, true)
    }

    /// Windows has a separate, non-activating connection notice. Leave the
    /// current page alone until the local user chooses to inspect the visit.
    pub fn observe_quietly(&mut self, snapshot: Option<&Snapshot>) -> bool {
        self.sample(snapshot, false)
    }

    fn sample(&mut self, snapshot: Option<&Snapshot>, take_over: bool) -> bool {
        let Some(snapshot) = snapshot else {
            self.misses = self.misses.saturating_add(1);
            if self.misses >= MAX_MISSES {
                self.end();
            }
            return false;
        };
        self.misses = 0;
        let before = self.incoming;
        // The session clock restarts with every session, so this also sees a
        // visitor who left and returned between two samples.
        let another = snapshot.controller != self.controller || snapshot.elapsed < self.elapsed;
        self.incoming = Incoming::of(snapshot);
        self.controller = snapshot.controller.clone();
        self.elapsed = snapshot.elapsed;
        if another {
            self.dismissed = false;
        }
        if self.controller.is_none() {
            self.open = false;
            self.dismissed = false;
            return false;
        }
        let took_control =
            self.incoming == Incoming::Controlled && (another || before != Incoming::Controlled);
        // Only control takes over the window. A viewer gets a visible notice.
        if take_over && took_control && !self.dismissed {
            self.open = true;
        }
        took_control
    }

    fn end(&mut self) {
        let misses = self.misses;
        *self = Self {
            misses,
            ..Self::default()
        };
    }

    /// Back to the client. The visitor stays connected and stays visible.
    pub fn dismiss(&mut self) {
        self.open = false;
        self.dismissed = true;
    }

    pub fn reopen(&mut self) {
        if self.incoming >= Incoming::Viewing {
            self.open = true;
            self.dismissed = false;
        }
    }
}

/// Who runs the Host on this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOwner {
    /// No desktop backend exists for this system.
    Unsupported,
    /// The installed Windows service, and whether it runs.
    Service(bool),
    /// This application, with the user's own rights. The flag tells if it runs.
    Application(bool),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    /// Windows must ask the user. The argument selects the helper's task.
    Elevate(String),
    Refuse,
}

/// The only place that decides how a local request reaches the Host.
pub fn route(owner: HostOwner, request: &Request) -> Route {
    if matches!(request, Request::OpenPrivacy { .. })
        && !matches!(owner, HostOwner::Application(true))
    {
        return Route::Refuse;
    }
    match owner {
        HostOwner::Application(true) => Route::Direct,
        HostOwner::Service(true) if request.channel() != Channel::Admin => Route::Direct,
        HostOwner::Service(true) => match request {
            Request::ReplaceCode { purpose, expected, audio: false } =>
                Route::Elevate(deskpane_host::role::Role::ReplaceCode(*purpose, *expected).argument()),
            Request::CreateCode { purpose, audio: false } => {
                use deskpane_host::{local::Use, role::Role};
                Route::Elevate(match purpose {
                    Use::Temporary => Role::TemporaryCode,
                    Use::Pair => Role::PairCode,
                }.argument())
            }
            Request::ChangeNumber {} => Route::Elevate(deskpane_host::role::Role::ChangeNumber.argument()),
            Request::OfferSession {} => {
                Route::Elevate(deskpane_host::role::Role::SessionKey.argument())
            }
            Request::Approve { id } => Route::Elevate(format!("--review={id}")),
            Request::Resume {} => Route::Elevate("--resume".into()),
            _ => Route::Refuse,
        },
        _ => Route::Refuse,
    }
}

/// Choices apply only to the next offer. A terminal receipt must not
/// carry a privileged selection over to a later visit to this page.
#[derive(Default)]
pub struct OfferControls {
    pub purpose: Use,
    pub audio: bool,
    last: Option<(u64, bool)>,
    revision: u64,
}

impl OfferControls {
    /// A disabled temporary visit must never become a long-term grant by default.
    pub fn choice(&self, reach: Reach) -> Option<Use> {
        (reach != Reach::LocalOnly || self.purpose != Use::Temporary).then_some(self.purpose)
    }

    pub fn reset(&mut self) {
        self.purpose = Use::Temporary;
        self.audio = false;
    }

    pub fn revision(&self) -> u64 { self.revision }

    pub fn invalidate(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }

    pub fn observe(&mut self, revision: u64, snapshot: Option<&Snapshot>) -> bool {
        if self.revision != revision { return false; }
        let current = snapshot.and_then(|s| s.access.as_ref().map(|a| (a.generation, s.seconds > 0)));
        if current != self.last && current.is_none_or(|(_, active)| !active) {
            self.reset();
        }
        self.last = current;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(name: &str, elapsed: u64, viewing: bool) -> Snapshot {
        Snapshot {
            controller: Some(name.into()),
            elapsed,
            viewing,
            enabled: true,
            ..Default::default()
        }
    }
    fn idle() -> Snapshot {
        Snapshot {
            enabled: true,
            elapsed: 900,
            ..Default::default()
        }
    }

    #[test]
    fn local_only_requires_an_explicit_pairing_choice() {
        use deskpane_host::local::AccessPanel;
        let mut controls = OfferControls::default();
        let mut snapshot = Snapshot {
            access: Some(AccessPanel { reach: Reach::LocalOnly, ..Default::default() }),
            ..idle()
        };
        let observe = |controls: &mut OfferControls, snapshot: &Snapshot| {
            assert!(controls.observe(controls.revision(), Some(snapshot)));
            controls.choice(snapshot.access.as_ref().unwrap().reach)
        };
        assert_eq!(observe(&mut controls, &snapshot), None);
        controls.purpose = Use::Pair;
        assert_eq!(observe(&mut controls, &snapshot), Some(Use::Pair));
        snapshot.seconds = 30;
        snapshot.access.as_mut().unwrap().purpose = Use::Pair;
        snapshot.code = Some("ABC-DEF".into());
        assert_eq!(observe(&mut controls, &snapshot), Some(Use::Pair));
        // A network change affects only the next offer.
        snapshot.access.as_mut().unwrap().reach = Reach::Ready;
        controls.purpose = Use::Temporary;
        assert_eq!(observe(&mut controls, &snapshot), Some(Use::Temporary));
        snapshot.access.as_mut().unwrap().reach = Reach::LocalOnly;
        assert_eq!(observe(&mut controls, &snapshot), None);
        assert_eq!(snapshot.access.as_ref().unwrap().purpose, Use::Pair);
        assert_eq!(snapshot.code.as_deref(), Some("ABC-DEF"));
        controls.purpose = Use::Pair;
        snapshot.seconds = 0;
        snapshot.code = None;
        assert_eq!(observe(&mut controls, &snapshot), None);
        assert_eq!(controls.choice(Reach::Ready), Some(Use::Temporary));
    }

    #[test]
    fn a_running_host_is_not_a_controlled_one() {
        let mut r = RoleRouter::default();
        assert!(!r.observe(Some(&idle())));
        assert_eq!((r.incoming(), r.shows_host()), (Incoming::Idle, false));
        assert_eq!(r.incoming().label(), None);
    }

    #[test]
    fn control_takes_over_and_its_end_returns_to_the_client() {
        let mut r = RoleRouter::default();
        r.observe(Some(&idle()));
        assert!(r.observe(Some(&session("a", 0, false))));
        assert!(r.shows_host());
        assert!(!r.observe(Some(&session("a", 1, false))), "announced once");
        assert!(!r.observe(Some(&idle())));
        assert!(!r.shows_host());
        assert_eq!(r.incoming(), Incoming::Idle);
    }

    #[test]
    fn returning_to_the_client_keeps_the_notice_for_this_visitor_only() {
        let mut r = RoleRouter::default();
        r.observe(Some(&session("a", 0, false)));
        r.dismiss();
        // Pausing and resuming input is the same visit.
        r.observe(Some(&session("a", 5, true)));
        r.observe(Some(&session("a", 6, false)));
        assert!(!r.shows_host());
        assert_eq!(r.incoming(), Incoming::Controlled, "still visible");
        r.reopen();
        assert!(r.shows_host());
        r.dismiss();
        // Another visitor, or the same one again, is news.
        assert!(r.observe(Some(&session("b", 7, false))));
        assert!(r.shows_host());
        r.dismiss();
        assert!(r.observe(Some(&session("b", 0, false))));
        assert!(r.shows_host());
    }

    #[test]
    fn terminals_and_viewers_are_visible_without_taking_over() {
        let mut r = RoleRouter::default();
        let terminals = Snapshot {
            terminals: 2,
            ..idle()
        };
        assert!(!r.observe(Some(&terminals)));
        assert_eq!((r.incoming(), r.shows_host()), (Incoming::Terminals, false));
        r.reopen();
        assert!(!r.shows_host(), "there is no desktop session to show");
        assert!(!r.observe(Some(&session("a", 0, true))));
        assert_eq!((r.incoming(), r.shows_host()), (Incoming::Viewing, false));
        assert!(r.observe(Some(&session("a", 3, false))), "control started");
        assert!(r.shows_host());
        // Control given back: stay until the visitor leaves or the user does.
        r.observe(Some(&session("a", 4, true)));
        assert!(r.shows_host());
    }

    #[test]
    fn background_visits_never_replace_the_selected_page() {
        let mut r = RoleRouter::default();
        for (name, elapsed, viewing) in [
            ("a", 0, false),
            ("a", 1, true),
            ("a", 2, false),
            ("a", 0, false),
            ("b", 0, false),
        ] {
            r.observe_quietly(Some(&session(name, elapsed, viewing)));
            assert!(!r.shows_host());
        }
        r.reopen();
        r.observe_quietly(Some(&session("b", 5, false)));
        assert!(r.shows_host());
        r.dismiss();
        for _ in 0..MAX_MISSES {
            r.observe_quietly(None);
        }
        r.observe_quietly(Some(&session("b", 8, false)));
        assert!(!r.shows_host());
        assert_eq!(r.incoming(), Incoming::Controlled);
    }

    #[test]
    fn missed_samples_do_not_hide_a_visitor_at_once() {
        let mut r = RoleRouter::default();
        r.observe(Some(&session("a", 0, false)));
        assert!(!r.observe(None) && !r.observe(None));
        assert!(r.shows_host());
        assert!(!r.observe(Some(&session("a", 3, false))));
        for _ in 0..MAX_MISSES {
            r.observe(None);
        }
        assert_eq!((r.incoming(), r.shows_host()), (Incoming::Idle, false));
    }

    #[test]
    fn the_application_never_uses_administrator_rights_of_the_service() {
        let id = "client".to_string();
        let grants = [
            Request::Approve { id: id.clone() },
            Request::Resume {},
            Request::ReplaceCode {
                purpose: deskpane_host::local::Use::Pair,
                audio: false,
                expected: deskpane_host::local::OfferId {
                    purpose: deskpane_host::local::Use::Temporary,
                    generation: 1,
                },
            },
            Request::CreateCode { purpose: deskpane_host::local::Use::Pair, audio: false },
            Request::CreateCode { purpose: deskpane_host::local::Use::Temporary, audio: false },
            Request::ChangeNumber {},
            Request::OfferSession {},
        ];
        let reductions = [
            Request::AccessStatus {},
            Request::VoidCode { expected: deskpane_host::local::OfferId { purpose: deskpane_host::local::Use::Temporary, generation: 1 } },
            Request::EndVisit { id: id.clone() },
            Request::WithdrawKey {},
            Request::EndSession {},
            Request::Status {},
            Request::Disconnect {},
            Request::Pause {},
            Request::Deny { id: id.clone() },
            Request::Revoke { id },
        ];
        for request in &grants {
            assert!(matches!(
                route(HostOwner::Service(true), request),
                Route::Elevate(_)
            ));
            assert_eq!(route(HostOwner::Application(true), request), Route::Direct);
        }
        assert_eq!(
            route(HostOwner::Application(true), &Request::SetUpSharing {}),
            Route::Direct
        );
        assert_eq!(
            route(HostOwner::Service(true), &Request::SetUpSharing {}),
            Route::Refuse
        );
        for request in &reductions {
            assert_eq!(route(HostOwner::Service(true), request), Route::Direct);
        }
        let privacy = Request::OpenPrivacy {
            pane: deskpane_host::local::PrivacyPane::ScreenRecording,
        };
        assert_eq!(route(HostOwner::Application(true), &privacy), Route::Direct);
        assert_eq!(route(HostOwner::Service(true), &privacy), Route::Refuse);
        assert_eq!(privacy.channel(), Channel::Operator);
        for owner in [
            HostOwner::Unsupported,
            HostOwner::Service(false),
            HostOwner::Application(false),
        ] {
            for request in grants
                .iter()
                .chain(&reductions)
                .chain(std::iter::once(&Request::SetUpSharing {}))
                .chain(std::iter::once(&privacy))
            {
                assert_eq!(route(owner, request), Route::Refuse);
            }
        }
    }
}
