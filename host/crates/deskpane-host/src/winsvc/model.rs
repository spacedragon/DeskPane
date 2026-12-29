//! Service, session and installer decisions. The snapshot and the requests
//! shared with the application live in `crate::local`.
#[cfg(windows)]
pub use crate::local::*;

pub fn pairing_hint(s: &crate::local::Snapshot) -> String {
    use deskpane_i18n as tr;
    if let Some(panel) = &s.access {
        if let Some(message) = panel.receipt().or_else(|| panel.blocker().map(str::to_owned)) {
            return message;
        }
        if s.seconds > 0 { return panel.purpose.title().into(); }
        if let Some(number) = &panel.number { return number.clone(); }
    }
    s.retry_seconds.map(tr::code_retry).unwrap_or_else(|| {
        if s.seconds > 0 {
            tr::code_still_valid().into()
        } else if let Some(name) = &s.paired {
            tr::paired_with(name)
        } else if s.devices.len() >= crate::local::MAX_DEVICES {
            tr::pairing_device_limit().into()
        } else {
            "------".into()
        }
    })
}

#[test]
fn pairing_receipt_uses_the_code_area_during_a_visit() {
    let s = crate::local::Snapshot {
        controller: Some("Current".into()),
        paired: Some("New".into()),
        ..Default::default()
    };
    assert_eq!(pairing_hint(&s), deskpane_i18n::paired_with("New"));
}

// Ignore only session zero and listener entries (which have no user).
// A disconnected interactive session can still contribute to the mix.
pub fn sole_audio_session(id: u32, sessions: impl Iterator<Item = (u32, bool)>) -> bool {
    let mut found = false;
    for (session, active) in sessions {
        if session == 0 {
            continue;
        }
        if session != id || !active {
            return false;
        }
        found = true;
    }
    found
}

pub fn pin_audio_logon(initial: &mut Option<(i32, u32)>, user: (i32, u32)) -> bool {
    *initial.get_or_insert(user) == user
}

#[test]
fn audio_excludes_disconnected_users_and_cannot_adopt_a_new_logon() {
    let allowed = |list: &[(u32, bool)]| sole_audio_session(4, list.iter().copied());
    assert!(allowed(&[(0, false), (4, true)]));
    assert!(!allowed(&[]));
    assert!(!allowed(&[(4, false)]));
    assert!(!allowed(&[(4, true), (5, false)]));
    assert!(!allowed(&[(4, true), (5, true)]));
    let mut user = None;
    assert!(pin_audio_logon(&mut user, (0, 10)));
    assert!(pin_audio_logon(&mut user, (0, 10)));
    assert!(!pin_audio_logon(&mut user, (0, 11)));
    assert!(pin_audio_logon(&mut None, (0, 11))); // fresh agent
}

pub fn valid_audio_source(session: u32, active: u32, child: u32, peer: u32, alive: bool) -> bool {
    session != 0 && session != u32::MAX && session == active && child != 0 && child == peer && alive
}

#[test]
fn only_the_live_console_probe_can_publish_audio() {
    assert!(valid_audio_source(4, 4, 123, 123, true));
    for (session, active, child, peer, alive) in [
        (0, 0, 123, 123, true),
        (u32::MAX, u32::MAX, 123, 123, true),
        (4, 5, 123, 123, true),
        (4, 4, 123, 124, true),
        (4, 4, 0, 0, true),
        (4, 4, 123, 123, false),
    ] {
        assert!(!valid_audio_source(session, active, child, peer, alive));
    }
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Keep,
    Retire,
    Spawn(u32),
}

pub fn reconcile(
    console: u32,
    agent: Option<u32>,
    exited: bool,
    logon_changed: bool,
    stopping: bool,
) -> Action {
    let desired = (!stopping && console != 0 && console != u32::MAX).then_some(console);
    if agent.is_some() && (exited || logon_changed || agent != desired) {
        Action::Retire
    } else if let (None, Some(id)) = (agent, desired) {
        Action::Spawn(id)
    } else {
        Action::Keep
    }
}

/// Another tray already owns the mutex. Only a user's normal quit returns zero.
pub(crate) const TRAY_ALREADY_RUNNING: u32 = 2;

/// A service start gets a fresh record. Fast user switching can bring
/// back an existing logon, and Windows may recycle its console session ID.
pub(crate) struct TrayStarts<P> {
    checked: Option<u32>,
    sessions: std::collections::HashMap<u32, TrayStart<P>>,
}

struct TrayStart<P> {
    logon: (i32, u32),
    // None means the tray already exited cleanly for this logon.
    process: Option<P>,
}

impl<P> TrayStarts<P> {
    pub(crate) fn new() -> Self {
        Self { checked: None, sessions: std::collections::HashMap::new() }
    }

    pub(crate) fn update<U>(
        &mut self,
        id: u32,
        changed: bool,
        agent: &Action,
        user: impl FnOnce() -> Option<((i32, u32), U)>,
        exited: impl Fn(&P) -> Option<u32>,
        launch: impl FnOnce(U) -> Option<P>,
    ) {
        if id == 0 || id == u32::MAX {
            self.checked = None;
            return;
        }
        if self.checked == Some(id) && !changed && *agent != Action::Retire {
            return;
        }
        self.checked = None;
        // Keep the existing crash recovery cadence. Only reconsider a
        // launched tray on a console change or when retiring the agent.
        self.sessions.retain(|_, start| {
            match start.process.as_ref().and_then(&exited) {
                Some(0) => start.process = None,
                Some(_) => return false,
                None => (),
            }
            true
        });
        let Some((logon, token)) = user() else { return };
        if self.sessions.get(&id).is_none_or(|start| start.logon != logon) {
            let Some(process) = launch(token) else { return };
            self.sessions.insert(id, TrayStart { logon, process: Some(process) });
        }
        self.checked = Some(id);
    }
}

/// Only unwind resources this invocation created. Never remove a binary if
/// the SCM entry could still refer to it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Files,
    Service,
    Firewall,
    Start,
}

pub fn install<E>(mut run: impl FnMut(Step, bool) -> Result<(), E>) -> Result<(), E> {
    let steps = [Step::Files, Step::Service, Step::Firewall, Step::Start];
    for (i, &step) in steps.iter().enumerate() {
        if let Err(mut error) = run(step, false) {
            for &done in steps[..i].iter().rev() {
                if let Err(rollback) = run(done, true) {
                    error = rollback;
                    if done == Step::Service {
                        break;
                    }
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

/// What an update of an installed service does. `upgrade` decides the order
/// and the recovery, the installer only carries the steps out.
pub trait UpgradeOps {
    type Error;
    /// Refuses before anything changes, for example for DeskPane in another
    /// user's session.
    fn preflight(&mut self) -> Result<(), Self::Error>;
    /// Copies the new program beside the installed one.
    fn stage(&mut self) -> Result<(), Self::Error>;
    fn unstage(&mut self) -> Result<(), Self::Error>;
    /// Returns once the service has stopped. A request that timed out can
    /// still take effect later.
    fn stop(&mut self) -> Result<(), Self::Error>;
    /// Whether this update stopped the service instance that ran last: its
    /// stop request was accepted while the service ran, even if waiting for
    /// it timed out, or the replacement it started failed on its own. Only
    /// then is the service started again: a stop by anyone else, also of the
    /// replacement while it is verified, is their decision.
    fn stopped_running(&self) -> bool;
    /// Start the replacement and wait for its own agent to confirm readiness.
    /// Once the start request is accepted, or the replacement is seen
    /// running because someone else started it, `stopped_running` is about
    /// the replacement, and starts out false. A replacement that never
    /// started leaves it as it was.
    fn start_and_verify(&mut self) -> Result<(), Self::Error>;
    /// Ends the trays and applications that run from the installation.
    fn close(&mut self) -> Result<(), Self::Error>;
    /// Puts the staged program in place and keeps the previous ones aside.
    fn swap(&mut self) -> Result<(), Self::Error>;
    /// Puts back whatever `swap` moved, the service program first. Tries
    /// every program and keeps what it could not restore for another try.
    fn unswap(&mut self) -> Result<(), Self::Error>;
    /// Check the original service executable independently of client recovery.
    fn verify_previous(&mut self) -> Result<(), Self::Error>;
    fn restart_previous(&mut self) -> Result<(), Self::Error>;
    /// Removes the previous programs after a successful update.
    fn commit(&mut self) -> Result<(), Self::Error>;
}

/// Updates the installed service. If any step fails, the previous programs
/// return. Files are only moved back once the service is seen stopped,
/// since a late start could otherwise run a program while it moves.
///
/// The service runs again afterwards only if this update stopped it. A
/// service that was stopped, or that someone else stops while the update
/// runs, stays stopped after the update and after a rollback, so an update
/// never opens remote access on its own.
pub fn upgrade<O: UpgradeOps>(ops: &mut O) -> Result<(), Vec<O::Error>> {
    ops.preflight().map_err(|e| vec![e])?;
    ops.stage().map_err(|e| vec![e])?;
    if let Err(error) = ops
        .stop()
        .and_then(|()| ops.close())
        .and_then(|()| ops.swap())
    {
        // A failed swap may have moved some programs. Stop requests that time
        // out may still take effect, so restoring includes stopping.
        return Err(recover(ops, error));
    }
    if ops.stopped_running() {
        if let Err(error) = ops.start_and_verify() {
            return Err(recover(ops, error));
        }
    }
    ops.commit().map_err(|error| recover(ops, error))
}

fn recover<O: UpgradeOps>(ops: &mut O, error: O::Error) -> Vec<O::Error> {
    let mut errors = vec![error];
    // Never move programs under a service that may still run.
    if let Err(stop) = ops.stop() {
        errors.push(stop);
        return errors;
    }
    // A replacement that started may already have opened its tray, which
    // outlives the service and would keep the single instance from the
    // restored tray. Programs can still move if this fails.
    errors.extend(ops.close().err());
    errors.extend(ops.unswap().err());
    // A legacy client rename can fail independently of the service image.
    // Never start an unverified image, or discard the files needed for repair.
    if let Err(verify) = ops.verify_previous() {
        errors.push(verify);
        return errors;
    }
    errors.extend(ops.unstage().err());
    if ops.stopped_running() {
        errors.extend(ops.restart_previous().err());
    }
    errors
}

/// What setup does, decided under its lock with the service as it is then.
#[derive(Debug, PartialEq)]
pub enum Setup {
    /// Work on the installed service.
    Existing,
    /// Install a new service.
    Create,
    /// Nothing to do: uninstalling what is not installed.
    Done,
    /// The service this request was about is gone. Nothing is created.
    Missing,
}

pub fn setup(role: &crate::role::Role, installed: bool) -> Setup {
    use crate::role::Role;
    match (role, installed) {
        (_, true) => Setup::Existing,
        (Role::Install, false) => Setup::Create,
        (Role::Uninstall, false) => Setup::Done,
        (_, false) => Setup::Missing,
    }
}

/// The state of the service as the SCM reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ServiceState {
    Running,
    Stopped,
    Starting,
    Stopping,
    /// A pause or continue is in progress.
    Pending,
    /// Paused, which DeskPane never asks for.
    Other,
}

impl ServiceState {
    fn pending(self) -> bool {
        matches!(self, Self::Starting | Self::Stopping | Self::Pending)
    }
}

/// What one start or stop saw.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Transition {
    /// The SCM accepted this call's request.
    pub accepted: bool,
    /// Someone else changed the state meanwhile: the request was refused
    /// because of it, or a start or stop was in progress that this call did
    /// not ask for. Polls can miss a short running state; this cannot,
    /// unless nothing of it is left by the time this call looks.
    pub external: bool,
}

/// Whether the service runs, once a transition in progress has settled. A
/// stop in progress is the user's decision and ends stopped; an update must
/// not undo it. Only a service seen running is started again. A state that
/// does not settle within `ticks` stops the update before anything changes.
pub fn settled_running<E>(
    mut status: impl FnMut() -> Result<ServiceState, E>,
    mut tick: impl FnMut(),
    ticks: u32,
    unsettled: impl FnOnce(ServiceState) -> E,
) -> Result<bool, E> {
    let mut left = ticks;
    loop {
        match status()? {
            ServiceState::Running => return Ok(true),
            ServiceState::Stopped => return Ok(false),
            state if state.pending() && left > 0 => {
                left -= 1;
                tick();
            }
            state => return Err(unsettled(state)),
        }
    }
}

/// A pending SCM request can outlive the normal timeout. Give it a bounded
/// grace period, then fail without touching files while the state is unknown.
///
/// `request` returns whether the SCM accepted it. One refused because
/// someone else changed the state meanwhile is no error: the wait goes on,
/// and `seen` records that the result is theirs, not this call's.
///
/// A start never overrides someone else: once there is any sign of them, it
/// ends with `theirs` instead of asking the SCM to start the service.
pub fn switch_service<E>(
    start: bool,
    mut status: impl FnMut() -> Result<ServiceState, E>,
    mut request: impl FnMut() -> Result<bool, E>,
    mut tick: impl FnMut(),
    timeout: E,
    theirs: E,
    seen: &mut Transition,
) -> Result<(), E> {
    use ServiceState::*;
    let mut sent = false;
    let mut remaining = 100; // 15 seconds at 150 ms per tick
    let mut grace = 200;
    loop {
        let state = status()?;
        seen.external |= match (start, seen.accepted, state) {
            // Before this start: someone else started it, or stops what they
            // started.
            (true, false, Running | Starting | Stopping) => true,
            // After this start, or before or after this stop: a stop or start
            // nobody here asked for.
            (true, true, Stopping) | (false, _, Starting) => true,
            (false, false, Stopping) => true,
            _ => false,
        };
        if state == if start { Running } else { Stopped } {
            return Ok(());
        }
        if start && seen.external {
            return Err(theirs);
        }
        let pending = state.pending();
        if pending && grace > 0 {
            grace -= 1;
        } else if remaining == 0 {
            return Err(timeout);
        } else {
            remaining -= 1;
        }
        if !pending && !sent {
            if request()? {
                seen.accepted = true;
            } else {
                seen.external = true;
            }
            sent = true;
        }
        tick();
    }
}

/// Whether DeskPane itself put `name` into the installation directory, as a
/// file or as the `state` directory. Anything else was left there by hand
/// and is never deleted.
pub fn installed_file(name: &str, dir: bool) -> bool {
    let name = name.to_ascii_lowercase();
    if dir {
        return name == "state";
    }
    if matches!(name.as_str(), "deskpane.exe" | "deskpane-gpui.exe") {
        return true;
    }
    // Programs staged or kept aside by an update: "<program>.<uuid>.new|old".
    let Some(rest) = name
        .strip_suffix(".new")
        .or_else(|| name.strip_suffix(".old"))
    else {
        return false;
    };
    rest.rsplit_once('.').is_some_and(|(program, id)| {
        matches!(program, "deskpane.exe" | "deskpane-gpui.exe") && uuid::Uuid::parse_str(id).is_ok()
    })
}

/// Files of the service in `state`: identity, pairings, settings, and
/// transport configuration. Temporary names are ambiguous and stay intact.
pub fn state_file(name: &str) -> bool {
    matches!(
        name,
        "host_cert.pem"
            | "host_key.pem"
            | "host_state.json"
            | "host_state.lock"
            | "host_iroh.key"
            | "iroh.json"
            | "scene_preferences.json"
            | "display_driver.json"
            | "virtual_display.json"
    )
}

/// Process identifiers, growing the buffer until the list fits. `fill`
/// writes into the buffer and returns how many entries it wrote.
pub fn all_ids(mut fill: impl FnMut(&mut [u32]) -> Option<usize>) -> Option<Vec<u32>> {
    let mut ids = vec![0u32; 1024];
    loop {
        let n = fill(&mut ids)?;
        // A full buffer may have cut the list short.
        if n < ids.len() {
            ids.truncate(n);
            return Some(ids);
        }
        if ids.len() >= 1 << 20 {
            return None;
        }
        ids.resize(ids.len() * 2, 0);
    }
}

/// A process that runs the installed program.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Running {
    pub id: u32,
    /// `None` when Windows did not tell.
    pub session: Option<u32>,
    pub can_end: bool,
    /// Runs as LocalSystem: the service or its agent, which stop with the
    /// service.
    pub service: bool,
}

#[derive(Debug, PartialEq)]
pub enum CloseRefusal {
    /// DeskPane runs in another user's session, or one that is unknown.
    OtherSession(u32),
    /// This user's DeskPane cannot be ended.
    CannotEnd(u32),
    /// A process of the service still runs after the service stopped.
    ServiceRunning(u32),
}

/// Checks before the service stops: only the service's own processes may
/// run outside this session, they stop with it.
pub fn may_close(running: &[Running], own: u32) -> Result<(), CloseRefusal> {
    let users: Vec<Running> = running.iter().filter(|p| !p.service).copied().collect();
    to_close(&users, own).map(drop)
}

/// The processes to end once the service stopped, or why the update has to
/// stop instead.
pub fn to_close(running: &[Running], own: u32) -> Result<Vec<u32>, CloseRefusal> {
    if let Some(p) = running.iter().find(|p| p.service) {
        return Err(CloseRefusal::ServiceRunning(p.id));
    }
    for p in running {
        if p.session != Some(own) {
            return Err(CloseRefusal::OtherSession(p.id));
        }
    }
    for p in running {
        if !p.can_end {
            return Err(CloseRefusal::CannotEnd(p.id));
        }
    }
    Ok(running.iter().map(|p| p.id).collect())
}

/// Captured by the running agent, never supplied by a client. An Iroh
/// listener is optional only when the predecessor itself was TLS-only.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ServiceIdentity {
    pub console: u32,
    pub host: String,
    pub fingerprint: String,
    pub tls_port: u16,
    pub endpoint: Option<String>,
    pub fixed_quic_port: Option<u16>,
}

impl ServiceIdentity {
    pub fn accepts(&self, actual: &Self) -> bool {
        self.console == actual.console
            && !self.host.is_empty()
            && self.host == actual.host
            && !self.fingerprint.is_empty()
            && self.fingerprint == actual.fingerprint
            && self.tls_port == actual.tls_port
            && self
                .fixed_quic_port
                .is_none_or(|port| actual.fixed_quic_port == Some(port))
            && self
                .endpoint
                .as_ref()
                .is_none_or(|id| !id.is_empty() && actual.endpoint.as_ref() == Some(id))
    }
}

/// Only the live agent of the current console can confirm this service start.
pub fn agent_ready(console: u32, session: u32, alive: bool, answered: bool) -> bool {
    console != 0 && console != u32::MAX && console == session && alive && answered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_changes_and_transient_detach() {
        assert_eq!(reconcile(0, None, false, false, false), Action::Keep);
        assert_eq!(reconcile(u32::MAX, None, false, false, false), Action::Keep);
        assert_eq!(reconcile(9, None, false, false, false), Action::Spawn(9));
        assert_eq!(reconcile(9, Some(9), false, false, false), Action::Keep);
        for (console, exited, changed, stop) in [
            (11, false, false, false),
            (u32::MAX, false, false, false),
            (9, true, false, false),
            (9, false, true, false),
            (9, false, false, true),
        ] {
            assert_eq!(
                reconcile(console, Some(9), exited, changed, stop),
                Action::Retire
            );
        }
        assert_eq!(reconcile(9, None, false, false, true), Action::Keep);
    }

    type TrayProcess = std::rc::Rc<std::cell::Cell<Option<u32>>>;

    #[derive(Default)]
    struct Trays {
        starts: Vec<(u32, u32)>,
        processes: Vec<TrayProcess>,
    }

    impl Trays {
        fn tick(
            &mut self,
            service: &mut TrayStarts<TrayProcess>,
            id: u32,
            logon: u32,
            agent: Option<u32>,
            exited: bool,
            changed: bool,
        ) {
            let action = reconcile(id, agent, exited, changed, false);
            service.update(
                id, changed, &action,
                || Some(((0, logon), (id, logon))),
                |p| p.get(),
                |token| {
                    self.starts.push(token);
                    let process = std::rc::Rc::new(std::cell::Cell::new(None));
                    self.processes.push(process.clone());
                    Some(process)
                },
            );
        }
    }

    #[test]
    fn tray_quit_survives_two_agent_restarts_and_a_transient_detach() {
        let mut service = TrayStarts::new();
        let mut trays = Trays::default();
        trays.tick(&mut service, 9, 10, None, false, false);
        trays.processes[0].set(Some(0));
        for _ in 0..2 {
            trays.tick(&mut service, 9, 10, Some(9), true, false);
            trays.tick(&mut service, 9, 10, None, false, false);
        }
        trays.tick(&mut service, u32::MAX, 0, Some(9), false, false);
        trays.tick(&mut service, 9, 10, None, false, false);
        assert_eq!(trays.starts, [(9, 10)]);
    }

    #[test]
    fn tray_starts_for_a_new_logon_even_with_a_reused_session_id() {
        let mut service = TrayStarts::new();
        let mut trays = Trays::default();
        trays.tick(&mut service, 9, 10, None, false, false);
        trays.processes[0].set(Some(0));
        trays.tick(&mut service, 11, 11, Some(9), false, false);
        trays.tick(&mut service, 9, 10, Some(11), false, false);
        assert_eq!(trays.starts, [(9, 10), (11, 11)]);
        trays.tick(&mut service, 9, 12, None, false, true);
        assert_eq!(trays.starts, [(9, 10), (11, 11), (9, 12)]);
    }

    #[test]
    fn tray_retries_missing_tokens_and_failed_launches_without_an_agent_restart() {
        let mut service = TrayStarts::new();
        let mut trays = Trays::default();
        service.update(9, false, &Action::Spawn(9), || None::<(_, ())>, |_| None, |_| panic!());
        service.update(9, false, &Action::Keep, || Some(((0, 10), ())), |_| None, |_| None);
        trays.tick(&mut service, 9, 10, Some(9), false, false);
        assert_eq!(trays.starts, [(9, 10)]);
    }

    #[test]
    fn tray_starts_after_service_restart_for_the_same_logon() {
        let mut trays = Trays::default();
        let mut service = TrayStarts::new();
        trays.tick(&mut service, 9, 10, None, false, false);
        trays.processes[0].set(Some(0));
        drop(service);
        trays.tick(&mut TrayStarts::new(), 9, 10, None, false, false);
        assert_eq!(trays.starts, [(9, 10), (9, 10)]);
    }

    #[test]
    fn tray_inherited_from_a_previous_service_can_be_replaced_after_a_crash() {
        let mut trays = Trays::default();
        trays.tick(&mut TrayStarts::new(), 9, 10, None, false, false);
        let original = trays.processes[0].clone();
        let mut service = TrayStarts::new();
        trays.tick(&mut service, 9, 10, None, false, false);
        for attempted in 2..=4 {
            assert_eq!(trays.starts.len(), attempted);
            trays.processes.last().unwrap().set(Some(TRAY_ALREADY_RUNNING));
            trays.tick(&mut service, 9, 10, Some(9), false, false);
            assert_eq!(trays.starts.len(), attempted);
            assert_eq!(trays.processes.iter().filter(|p| p.get().is_none()).count(), 1);
            if attempted == 4 {
                original.set(Some(1));
            }
            trays.tick(&mut service, 9, 10, Some(9), true, false);
        }
        assert_eq!(trays.starts.len(), 5);
        assert_eq!(trays.processes[4].get(), None);
        trays.tick(&mut service, 9, 10, Some(9), true, false);
        assert_eq!(trays.starts.len(), 5);
    }

    #[test]
    fn tray_running_through_agent_restart_is_not_duplicated_but_a_crash_is_retried() {
        let mut service = TrayStarts::new();
        let mut trays = Trays::default();
        trays.tick(&mut service, 9, 10, None, false, false);
        trays.tick(&mut service, 9, 10, Some(9), true, false);
        trays.tick(&mut service, 9, 10, None, false, false);
        assert_eq!(trays.starts.len(), 1);
        trays.processes[0].set(Some(1));
        trays.tick(&mut service, 9, 10, Some(9), false, false);
        assert_eq!(trays.starts.len(), 1);
        trays.tick(&mut service, 9, 10, Some(9), true, false);
        assert_eq!(trays.starts.len(), 2);
    }

    #[test]
    fn rollback_only_owned_resources_in_reverse_order() {
        use Step::*;
        for (failed, expected) in [
            (Files, vec![]),
            (Service, vec![Files]),
            (Firewall, vec![Service, Files]),
            (Start, vec![Firewall, Service, Files]),
        ] {
            let mut rollback = vec![];
            let result = install(|step, undo| {
                if undo {
                    rollback.push(step);
                }
                if step == failed {
                    Err(())
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err());
            assert_eq!(rollback, expected);
        }
        assert!(install(|step, undo| {
            assert_ne!((step, undo), (Files, true));
            if (step, undo) == (Start, false) || (step, undo) == (Service, true) {
                Err(())
            } else {
                Ok(())
            }
        })
        .is_err());
    }

    /// A service whose requests may take effect after the call gave up, and
    /// the programs of the installation.
    #[derive(Default)]
    struct Fake {
        running: Option<&'static str>,
        late: Option<Option<&'static str>>,
        installed: &'static str,
        legacy: bool,
        staged: bool,
        aside: Vec<&'static str>,
        fail: Vec<&'static str>,
        late_stop: bool,
        late_start: bool,
        unswaps: u32,
        stops: u32,
        committed: bool,
        checked_previous: bool,
        /// The tray a started service opened, until it is closed.
        tray: Option<&'static str>,
        tray_at_unswap: Option<&'static str>,
        closes: u32,
        stopped_running: bool,
        start_accepted: bool,
        /// The replacement is running or ran.
        replacement: bool,
        /// Someone else stops the replacement while it is verified.
        stopped_while_verified: bool,
        /// Someone else starts the replacement right after the swap.
        started_meanwhile: bool,
        start_requests: u32,
        /// The replacement exits with an error while it is verified.
        crashes: bool,
        crashed: bool,
        /// Someone else stops the service while the update stages.
        stopped_meanwhile: bool,
        // (console session, child answered) on successive supervisor polls.
        startup: Vec<(u32, bool)>,
        remote: Option<(ServiceIdentity, ServiceIdentity)>,
    }

    impl Fake {
        fn old() -> Self {
            Fake {
                running: Some("old"),
                installed: "old",
                legacy: true,
                startup: vec![(4, true)],
                ..Default::default()
            }
        }
        fn start(&mut self) -> Result<(), &'static str> {
            self.settle();
            if std::mem::take(&mut self.late_start) {
                // Accepted, but it takes effect after the wait.
                self.start_accepted = true;
                self.late = Some(Some(self.installed));
                return Err("start timed out");
            }
            self.start_requests += 1;
            self.step("start")?;
            if self.running.is_some() {
                // Already running: the SCM refuses the request.
                return Ok(());
            }
            self.start_accepted = true;
            self.running = Some(self.installed);
            // The worst case: the tray opens before readiness is confirmed.
            self.tray = Some(self.installed);
            Ok(())
        }
        fn settle(&mut self) {
            if let Some(state) = self.late.take() {
                self.running = state;
            }
        }
        fn step(&mut self, name: &'static str) -> Result<(), &'static str> {
            self.settle();
            if let Some(i) = self.fail.iter().position(|f| *f == name) {
                self.fail.remove(i);
                return Err(name);
            }
            Ok(())
        }
    }

    impl UpgradeOps for Fake {
        type Error = &'static str;
        fn preflight(&mut self) -> Result<(), &'static str> {
            self.step("preflight")
        }
        fn stage(&mut self) -> Result<(), &'static str> {
            self.step("stage")?;
            if self.stopped_meanwhile {
                self.running = None;
            }
            self.staged = true;
            Ok(())
        }
        fn unstage(&mut self) -> Result<(), &'static str> {
            self.staged = false;
            Ok(())
        }
        fn stop(&mut self) -> Result<(), &'static str> {
            self.settle();
            let was_running = self.running.is_some();
            if std::mem::take(&mut self.late_stop) {
                // Accepted, but it takes effect after the wait.
                self.stopped_running |= was_running;
                self.late = Some(None);
                return Err("stop timed out");
            }
            // "stop again" fails a stop requested by the recovery.
            self.stops += 1;
            self.step(if self.stops > 1 { "stop again" } else { "stop" })?;
            self.stopped_running |= was_running || (self.replacement && self.crashed);
            self.running = None;
            Ok(())
        }
        fn stopped_running(&self) -> bool {
            self.stopped_running
        }
        fn close(&mut self) -> Result<(), &'static str> {
            // "close again" fails a close requested by the recovery.
            self.closes += 1;
            self.step(if self.closes > 1 { "close again" } else { "close" })?;
            self.tray = None;
            Ok(())
        }
        fn swap(&mut self) -> Result<(), &'static str> {
            self.step("swap")?;
            self.aside.push(self.installed);
            self.installed = "new";
            self.staged = false;
            if self.legacy {
                self.legacy = false;
                self.aside.push("legacy");
            }
            self.step("swap legacy")?;
            if self.started_meanwhile {
                self.running = Some(self.installed);
            }
            Ok(())
        }
        fn unswap(&mut self) -> Result<(), &'static str> {
            assert_eq!(self.running, None, "programs moved under a running service");
            self.tray_at_unswap = self.tray;
            self.unswaps += 1;
            let mut result = Ok(());
            for program in std::mem::take(&mut self.aside) {
                match program {
                    "legacy" if self.fail.contains(&"restore legacy") => {
                        self.aside.push(program);
                        result = Err("restore legacy");
                    }
                    "legacy" => self.legacy = true,
                    "old" if self.fail.contains(&"restore service") => {
                        self.aside.push(program);
                        result = Err("restore service");
                    }
                    old => {
                        self.installed = old;
                        self.staged = true;
                    }
                }
            }
            result
        }
        fn verify_previous(&mut self) -> Result<(), &'static str> {
            (self.installed == "old").then_some(()).ok_or("wrong image")
        }
        fn restart_previous(&mut self) -> Result<(), &'static str> {
            self.start()?;
            self.checked_previous = true;
            self.step("previous health")
        }
        fn start_and_verify(&mut self) -> Result<(), &'static str> {
            let started = self.start();
            if std::mem::take(&mut self.start_accepted) || self.running.is_some() {
                self.stopped_running = false;
                self.replacement = true;
            }
            started?;
            if self.stopped_while_verified {
                self.running = None;
                return Err("stopped while verified");
            }
            if self.crashes {
                self.running = None;
                self.crashed = true;
                return Err("crashed");
            }
            self.step("ready")?;
            for &(console, answered) in &self.startup {
                assert!(!self.committed && self.aside.contains(&"old"));
                let transport = self.remote.as_ref().is_none_or(|(old, new)| old.accepts(new));
                if agent_ready(console, 4, true, answered && transport) {
                    return Ok(());
                }
            }
            Err("agent timeout")
        }
        fn commit(&mut self) -> Result<(), Self::Error> {
            self.step("commit")?;
            self.aside.clear();
            self.committed = true;
            Ok(())
        }
    }

    fn previous_service_runs(f: &Fake) {
        f.aside
            .is_empty()
            .then_some(())
            .expect("programs left aside");
        assert_eq!(
            (f.installed, f.legacy, f.running),
            ("old", true, Some("old"))
        );
        assert!(!f.staged && !f.committed && f.checked_previous);
    }

    #[test]
    fn an_update_replaces_the_program_and_removes_the_old_ones() {
        let mut f = Fake::old();
        assert_eq!(upgrade(&mut f), Ok(()));
        assert_eq!(
            (f.installed, f.legacy, f.running),
            ("new", false, Some("new"))
        );
        assert!(f.committed && f.aside.is_empty() && !f.staged);
    }

    #[test]
    fn healthy_ipc_cannot_commit_a_lost_transport_or_different_identity() {
        let old = ServiceIdentity {
            console: 4,
            host: "paired".into(),
            fingerprint: "tls".into(),
            tls_port: 39450,
            endpoint: Some("quic".into()),
            fixed_quic_port: Some(39450),
        };
        let tls = ServiceIdentity {
            endpoint: None,
            fixed_quic_port: None,
            ..old.clone()
        };
        for new in [
            tls.clone(),
            ServiceIdentity {
                tls_port: 39451,
                ..old.clone()
            },
            ServiceIdentity {
                fixed_quic_port: None,
                ..old.clone()
            },
            ServiceIdentity {
                endpoint: Some("different".into()),
                ..old.clone()
            },
            ServiceIdentity {
                fingerprint: "other".into(),
                ..old.clone()
            },
            ServiceIdentity {
                host: "other".into(),
                ..old.clone()
            },
            ServiceIdentity {
                console: 5,
                ..old.clone()
            },
        ] {
            let mut f = Fake::old();
            f.remote = Some((old.clone(), new));
            assert_eq!(upgrade(&mut f), Err(vec!["agent timeout"]));
            previous_service_runs(&f);
        }
        let mut lost = Fake::old();
        lost.remote = Some((old.clone(), old.clone()));
        lost.fail.push("commit");
        assert_eq!(upgrade(&mut lost), Err(vec!["commit"]));
        previous_service_runs(&lost);
        for new in [old, tls] {
            let mut f = Fake::old();
            f.remote = Some((new.clone(), new));
            assert_eq!(upgrade(&mut f), Ok(()));
            assert!(f.committed);
        }
    }

    #[test]
    fn delayed_initialization_keeps_the_old_images_and_no_console_rolls_back() {
        let mut delayed = Fake::old();
        delayed.startup = vec![(u32::MAX, false), (4, false), (4, true)];
        assert_eq!(upgrade(&mut delayed), Ok(()));
        assert!(delayed.committed);

        for startup in [vec![(0, false), (u32::MAX, false)], vec![(4, false); 60]] {
            let mut absent = Fake::old();
            absent.startup = startup;
            assert_eq!(upgrade(&mut absent), Err(vec!["agent timeout"]));
            previous_service_runs(&absent);
        }
    }

    #[test]
    fn a_failed_update_runs_the_previous_service_again() {
        for step in ["stop", "close", "swap", "swap legacy", "start", "ready"] {
            let mut f = Fake::old();
            f.fail = vec![step];
            assert_eq!(upgrade(&mut f), Err(vec![step]));
            previous_service_runs(&f);
        }
        let mut f = Fake::old();
        f.fail = vec!["preflight"];
        assert_eq!(upgrade(&mut f), Err(vec!["preflight"]));
        assert!(!f.staged && f.unswaps == 0);
    }

    #[test]
    fn requests_that_complete_late_do_not_race_the_recovery() {
        // The new service starts after the request timed out. It is stopped
        // before the old programs move back.
        let mut f = Fake::old();
        f.late_start = true;
        assert_eq!(upgrade(&mut f), Err(vec!["start timed out"]));
        previous_service_runs(&f);
        // The service stops after the request timed out. It runs again.
        let mut f = Fake::old();
        f.late_stop = true;
        assert_eq!(upgrade(&mut f), Err(vec!["stop timed out"]));
        previous_service_runs(&f);
    }

    #[test]
    fn the_service_program_returns_even_if_the_old_client_does_not() {
        let mut f = Fake::old();
        f.fail = vec!["ready", "restore legacy"];
        assert_eq!(upgrade(&mut f), Err(vec!["ready", "restore legacy"]));
        assert_eq!(
            (f.installed, f.legacy, f.running),
            ("old", false, Some("old"))
        );
        assert!(f.checked_previous && !f.staged);
        assert_eq!(f.aside, vec!["legacy"]);
    }

    #[test]
    fn recovery_preserves_all_errors_and_never_starts_a_wrong_image() {
        let mut f = Fake::old();
        f.fail = vec!["ready", "restore service"];
        assert_eq!(
            upgrade(&mut f),
            Err(vec!["ready", "restore service", "wrong image"])
        );
        assert_eq!(f.running, None);
        assert_eq!(f.aside, vec!["old"]);

        let mut f = Fake::old();
        f.fail = vec!["ready", "restore legacy", "previous health"];
        assert_eq!(
            upgrade(&mut f),
            Err(vec!["ready", "restore legacy", "previous health"])
        );
        assert!(f.checked_previous);
    }

    #[test]
    fn pending_transitions_get_bounded_time_to_settle() {
        use ServiceState::*;
        for (delay, result, requests) in [(175, Ok(()), 1), (400, Err("timeout"), 0)] {
            let mut polls = 0;
            let mut sent = 0;
            let mut seen = Transition::default();
            let actual = switch_service(
                false,
                || {
                    polls += 1;
                    Ok(match polls {
                        p if p <= delay => Pending,
                        p if p == delay + 1 => Running,
                        _ => Stopped,
                    })
                },
                || {
                    sent += 1;
                    Ok(true)
                },
                || {},
                "timeout",
                "theirs",
                &mut seen,
            );
            assert_eq!(actual, result);
            assert_eq!(sent, requests);
            assert_eq!(seen.accepted, requests == 1);
        }
    }

    /// Runs one transition over the states the SCM reports, one per poll,
    /// the last repeated. `answer` is how the SCM takes the request.
    /// Also returns how many requests were sent.
    fn transition(
        start: bool,
        states: &[ServiceState],
        answer: Result<bool, &'static str>,
    ) -> (Result<(), &'static str>, Transition, u32) {
        let mut polls = 0;
        let mut requests = 0;
        let mut seen = Transition::default();
        let result = switch_service(
            start,
            || {
                polls += 1;
                Ok(states[(polls - 1).min(states.len() - 1)])
            },
            || {
                requests += 1;
                answer
            },
            || {},
            "timeout",
            "theirs",
            &mut seen,
        );
        (result, seen, requests)
    }

    #[test]
    fn a_stop_by_someone_else_in_between_is_theirs() {
        use ServiceState::*;
        // Seen running, but someone else's stop is in progress by the time
        // this request arrives: the SCM refuses it, and the service stops.
        let (result, seen, _) = transition(false, &[Running, Stopped], Ok(false));
        assert_eq!((result, seen.accepted, seen.external), (Ok(()), false, true));
        // A stop already in progress is theirs as well.
        let (result, seen, _) = transition(false, &[Stopping, Stopped], Ok(true));
        assert_eq!((result, seen.accepted, seen.external), (Ok(()), false, true));
        // This call's own stop.
        let (result, seen, _) = transition(false, &[Running, Stopping, Stopped], Ok(true));
        assert_eq!((result, seen.accepted, seen.external), (Ok(()), true, false));
    }

    #[test]
    fn a_missed_running_state_still_counts_as_someone_elses() {
        use ServiceState::*;
        // Someone else started the replacement and stopped it again between
        // two polls: only the refused request is left of it.
        // The SCM refused the request, so nothing was started by this call,
        // and it does not ask again.
        let (result, seen, requests) = transition(true, &[Stopped], Ok(false));
        assert_eq!((result, seen.accepted, seen.external), (Err("theirs"), false, true));
        assert_eq!(requests, 1);
        // Their start or stop in progress, before this start: no request at
        // all, and the service stays stopped.
        for state in [Starting, Stopping] {
            let (result, seen, requests) = transition(true, &[state, Stopped], Ok(true));
            assert_eq!((result, seen.external, requests), (Err("theirs"), true, 0), "{state:?}");
        }
        // A stop in progress after this start was accepted: never asked again.
        let (result, seen, requests) =
            transition(true, &[Stopped, Starting, Stopping, Stopped], Ok(true));
        assert_eq!((result, seen.accepted, seen.external), (Err("theirs"), true, true));
        assert_eq!(requests, 1);
        // This call's own start.
        let (result, seen, _) = transition(true, &[Stopped, Starting, Running], Ok(true));
        assert_eq!((result, seen.accepted, seen.external), (Ok(()), true, false));
        // Never started, without anyone else: the request failed and nothing
        // changed, so recovery still owns the decision.
        let (result, seen, _) = transition(true, &[Stopped], Err("refused"));
        assert_eq!((result, seen), (Err("refused"), Transition::default()));
    }

    #[test]
    fn the_tray_of_a_failed_replacement_is_closed_before_the_rollback() {
        let mut f = Fake::old();
        f.fail = vec!["ready"];
        assert_eq!(upgrade(&mut f), Err(vec!["ready"]));
        previous_service_runs(&f);
        assert_eq!((f.tray_at_unswap, f.tray), (None, Some("old")));
        // A tray that cannot be closed is reported, the programs still return.
        let mut f = Fake::old();
        f.fail = vec!["ready", "close again"];
        assert_eq!(upgrade(&mut f), Err(vec!["ready", "close again"]));
        assert_eq!((f.installed, f.legacy, f.running), ("old", true, Some("old")));
    }

    #[test]
    fn a_stop_in_progress_is_respected_on_success_and_rollback() {
        use ServiceState::*;
        let settle = |states: &[ServiceState]| {
            let mut states = states.iter().copied();
            settled_running(|| Ok(states.next().unwrap()), || (), 3, |s| s)
        };
        assert_eq!(settle(&[Stopping, Stopping, Stopped]), Ok(false));
        assert_eq!(settle(&[Starting, Running]), Ok(true));
        assert_eq!(settle(&[Running]), Ok(true));
        // Never settles, or paused: nothing is changed.
        assert_eq!(settle(&[Pending; 5]), Err(Pending));
        assert_eq!(settle(&[Other]), Err(Other));

        // A stop that settles to stopped stays stopped after the update...
        let mut f = Fake {
            running: None,
            ..Fake::old()
        };
        assert_eq!(upgrade(&mut f), Ok(()));
        assert_eq!((f.installed, f.running, f.tray), ("new", None, None));
        // ...and after a rollback.
        let mut f = Fake {
            running: None,
            ..Fake::old()
        };
        f.fail = vec!["swap"];
        assert_eq!(upgrade(&mut f), Err(vec!["swap"]));
        assert_eq!((f.installed, f.running, f.tray), ("old", None, None));
        assert!(!f.checked_previous);
    }

    #[test]
    fn a_replacement_stopped_by_someone_else_while_verified_stays_stopped() {
        let mut f = Fake {
            stopped_while_verified: true,
            ..Fake::old()
        };
        assert_eq!(upgrade(&mut f), Err(vec!["stopped while verified"]));
        // The previous program is back, and not started against that stop:
        // the replacement's own start is the only start request.
        assert_eq!((f.installed, f.legacy, f.running), ("old", true, None));
        assert_eq!(f.start_requests, 1);
        assert!(f.aside.is_empty() && !f.staged && !f.checked_previous);
    }

    #[test]
    fn a_replacement_started_and_stopped_by_someone_else_stays_stopped() {
        let mut f = Fake {
            started_meanwhile: true,
            stopped_while_verified: true,
            ..Fake::old()
        };
        assert_eq!(upgrade(&mut f), Err(vec!["stopped while verified"]));
        assert_eq!((f.installed, f.legacy, f.running), ("old", true, None));
        assert!(f.aside.is_empty() && !f.staged && !f.checked_previous);
    }

    #[test]
    fn a_replacement_that_fails_on_its_own_brings_the_previous_service_back() {
        let mut f = Fake {
            crashes: true,
            ..Fake::old()
        };
        assert_eq!(upgrade(&mut f), Err(vec!["crashed"]));
        previous_service_runs(&f);
        // A start request that is refused never hands over: the update still
        // owns the stop, and the previous service runs again.
        let mut f = Fake::old();
        f.fail = vec!["start"];
        assert_eq!(upgrade(&mut f), Err(vec!["start"]));
        previous_service_runs(&f);
    }

    #[test]
    fn a_service_stopped_by_someone_else_during_the_update_stays_stopped() {
        let meanwhile = || Fake {
            stopped_meanwhile: true,
            ..Fake::old()
        };
        let mut f = meanwhile();
        assert_eq!(upgrade(&mut f), Ok(()));
        assert_eq!((f.installed, f.running, f.tray), ("new", None, None));
        assert!(f.committed);

        let mut f = meanwhile();
        f.fail = vec!["swap"];
        assert_eq!(upgrade(&mut f), Err(vec!["swap"]));
        assert_eq!((f.installed, f.legacy, f.running), ("old", true, None));
        assert!(!f.checked_previous);
    }

    #[test]
    fn an_update_never_installs_a_service_that_is_gone() {
        use crate::role::Role;
        assert_eq!(setup(&Role::ServiceUpdate, false), Setup::Missing);
        assert_eq!(setup(&Role::ServiceUpdate, true), Setup::Existing);
        assert_eq!(setup(&Role::Upgrade, false), Setup::Missing);
        assert_eq!(setup(&Role::Start, false), Setup::Missing);
        assert_eq!(setup(&Role::Install, false), Setup::Create);
        assert_eq!(setup(&Role::Uninstall, false), Setup::Done);
        assert_eq!(setup(&Role::Upgrade, true), Setup::Existing);
    }

    #[test]
    fn a_stopped_service_stays_stopped() {
        let stopped = || Fake {
            running: None,
            ..Fake::old()
        };
        let mut f = stopped();
        assert_eq!(upgrade(&mut f), Ok(()));
        assert_eq!((f.installed, f.legacy, f.running), ("new", false, None));
        assert!(f.committed && f.aside.is_empty() && !f.staged);

        let mut f = stopped();
        f.fail = vec!["swap legacy"];
        assert_eq!(upgrade(&mut f), Err(vec!["swap legacy"]));
        assert_eq!((f.installed, f.legacy, f.running), ("old", true, None));
        assert!(f.aside.is_empty() && !f.staged && !f.committed && !f.checked_previous);
        assert_eq!(f.tray, None);
    }

    #[test]
    fn nothing_moves_back_while_the_service_cannot_be_stopped() {
        let mut f = Fake::old();
        f.fail = vec!["ready", "stop again"];
        assert_eq!(upgrade(&mut f), Err(vec!["ready", "stop again"]));
        assert_eq!((f.installed, f.running, f.unswaps), ("new", Some("new"), 0));
    }

    #[test]
    fn only_files_of_deskpane_are_removed() {
        for name in [
            "deskpane.exe",
            "DeskPane.EXE",
            "deskpane-gpui.exe",
            "deskpane.exe.0f7c4a52-8a6e-4f0e-9d55-5b8f8f4b2a11.new",
            "deskpane-gpui.exe.0f7c4a52-8a6e-4f0e-9d55-5b8f8f4b2a11.old",
        ] {
            assert!(installed_file(name, false), "{name}");
            // A directory with the name of a program is not one.
            assert!(!installed_file(name, true), "{name}");
        }
        assert!(installed_file("state", true));
        assert!(!installed_file("state", false));
        // What was found on a computer after hand-made updates.
        for name in [
            "deskpane.exe.9b6b756.previous",
            "deskpane.exe.pre-9b6b756.bak",
            "deskpane.exe.9b6b756.log",
            "deskpane.109.rollback",
            "deskpane.exe.9b6b756.new",
            "notes.txt.0f7c4a52-8a6e-4f0e-9d55-5b8f8f4b2a11.old",
            "state.old",
        ] {
            assert!(
                !installed_file(name, false) && !installed_file(name, true),
                "{name}"
            );
        }
        for name in ["host_cert.pem", "host_state.json", "host_state.lock"] {
            assert!(state_file(name), "{name}");
        }
        for name in [
            ".tmpA1b2C3",
            ".tmp-backup",
            "host_state.json.bak",
            "backup",
            "HOST_CERT.PEM.old",
        ] {
            assert!(!state_file(name), "{name}");
        }
    }

    #[test]
    fn process_lists_are_complete_and_other_sessions_stop_the_update() {
        let all: Vec<u32> = (1..=5000).collect();
        let ids = all_ids(|buf| {
            let n = all.len().min(buf.len());
            buf[..n].copy_from_slice(&all[..n]);
            Some(n)
        });
        assert_eq!(ids, Some(all));
        assert_eq!(all_ids(|_| None), None);

        let mine = |id, can_end| Running { id, session: Some(3), can_end, service: false };
        assert_eq!(to_close(&[mine(1, true), mine(2, true)], 3), Ok(vec![1, 2]));
        assert_eq!(to_close(&[], 3), Ok(vec![]));
        let other = Running { id: 9, session: Some(4), can_end: true, service: false };
        assert_eq!(to_close(&[mine(1, true), other], 3), Err(CloseRefusal::OtherSession(9)));
        let unknown = Running { id: 8, session: None, can_end: true, service: false };
        assert_eq!(to_close(&[unknown], 3), Err(CloseRefusal::OtherSession(8)));
        // Seen, but without the right to end it.
        assert_eq!(to_close(&[mine(1, false)], 3), Err(CloseRefusal::CannotEnd(1)));
        // The service runs in session 0 and its agent maybe in another
        // session, neither can be ended by an administrator. They only have
        // to be gone once the service stopped.
        let service = Running { id: 4, session: Some(0), can_end: false, service: true };
        let agent = Running { id: 5, session: Some(4), can_end: false, service: true };
        assert_eq!(may_close(&[service, agent, mine(1, true)], 3), Ok(()));
        assert_eq!(may_close(&[service, other], 3), Err(CloseRefusal::OtherSession(9)));
        assert_eq!(to_close(&[mine(1, true), agent], 3), Err(CloseRefusal::ServiceRunning(5)));
    }

    #[test]
    fn only_a_live_initialized_agent_in_the_current_console_confirms_startup() {
        for console in [0, u32::MAX, 7] {
            assert!(!agent_ready(console, 4, true, true));
        }
        assert!(!agent_ready(4, 4, false, true));
        assert!(!agent_ready(4, 4, true, false));
        assert!(agent_ready(4, 4, true, true));
    }
}

/// The service may force termination only after the agent signals that it
/// has closed admission and drained withdrawals.
#[derive(Default)]
pub(crate) struct Retirement(Option<std::time::Instant>);

impl Retirement {
    pub(crate) fn overdue(&mut self, ready: bool, now: std::time::Instant) -> bool {
        ready && now.duration_since(*self.0.get_or_insert(now)) >= std::time::Duration::from_secs(5)
    }
}

/// The retirement gate has already stopped new admissions. The save
/// barrier stays outside this timeout, even when closing a listener hangs.
pub(crate) async fn close_listeners(retiring: bool, close: impl std::future::Future<Output = ()>) {
    if retiring {
        if tokio::time::timeout(std::time::Duration::from_secs(3), close).await.is_err() {
            tracing::warn!("Listener shutdown timed out during agent retirement");
        }
    } else {
        close.await;
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_listener_cannot_skip_or_delay_the_withdrawal_barrier() {
    use tokio::time::{advance, Duration};
    let (saved, save) = tokio::sync::oneshot::channel();
    let (waiting, barrier) = tokio::sync::oneshot::channel();
    let retirement = tokio::spawn(async move {
        close_listeners(true, std::future::pending()).await;
        waiting.send(()).unwrap();
        save.await.unwrap();
    });
    tokio::task::yield_now().await;
    advance(Duration::from_secs(3)).await;
    barrier.await.unwrap();
    advance(Duration::from_secs(60)).await;
    assert!(!retirement.is_finished());
    saved.send(()).unwrap();
    retirement.await.unwrap();
}

/// A capture task may be blocked forever in a driver. The agent owns this
/// process and has already completed all durable work.
pub(crate) fn exit_agent(runtime: tokio::runtime::Runtime, success: bool) -> ! {
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    std::process::exit(if success { 0 } else { 1 })
}

#[test]
fn retirement_requires_a_signal_and_gives_the_agent_time_to_exit() {
    use std::time::{Duration, Instant};
    let mut retirement = Retirement::default();
    let now = Instant::now();
    assert!(!retirement.overdue(false, now));
    let signal = now + Duration::from_secs(600);
    assert!(!retirement.overdue(true, signal));
    assert!(!retirement.overdue(true, signal + Duration::from_secs(4)));
    assert!(retirement.overdue(true, signal + Duration::from_secs(5)));
    assert_eq!(reconcile(3, Some(3), true, false, false), Action::Retire);
    assert_eq!(reconcile(3, None, false, false, false), Action::Spawn(3));
}

#[test]
fn blocked_capture_worker_does_not_keep_the_agent_process_alive() {
    use std::{process::Command, sync::mpsc, time::Duration};
    const CHILD: &str = "DESKPANE_TEST_AGENT_EXIT";
    if std::env::var_os(CHILD).is_some() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
        let (began, started) = mpsc::channel();
        runtime.spawn_blocking(move || {
            began.send(()).unwrap();
            loop { std::thread::park(); }
        });
        started.recv().unwrap();
        exit_agent(runtime, true);
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "winsvc_model::blocked_capture_worker_does_not_keep_the_agent_process_alive"])
        .env(CHILD, "1").spawn().unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if std::time::Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("blocked worker prevented exit");
        }
        std::thread::park_timeout(Duration::from_millis(20));
    }
}

/// Keep only one background query. A command invalidates the outstanding
/// response without blocking the window on a pipe or a service timeout.
pub(crate) struct TrayPoll<T> {
    pending: Option<std::sync::mpsc::Receiver<T>>,
    stale: bool,
}

impl<T: Send + 'static> TrayPoll<T> {
    pub(crate) const fn new() -> Self {
        Self { pending: None, stale: false }
    }

    pub(crate) fn start(&mut self, query: impl FnOnce() -> T + Send + 'static, ready: impl FnOnce() + Send + 'static) -> bool {
        if self.pending.is_some() { return false; }
        let (send, receive) = std::sync::mpsc::channel();
        self.pending = Some(receive);
        self.stale = false;
        std::thread::spawn(move || {
            let _ = send.send(query());
            ready();
        });
        true
    }

    pub(crate) fn pending(&self) -> bool { self.pending.is_some() }

    pub(crate) fn invalidate(&mut self) { self.stale = true; }

    pub(crate) fn take(&mut self) -> Option<T> {
        let reply = self.pending.take()?.try_recv().ok()?;
        (!self.stale).then_some(reply)
    }
}

#[test]
fn slow_service_poll_never_overlaps_or_undoes_an_action() {
    let mut poll = TrayPoll::new();
    let (release, wait) = std::sync::mpsc::channel();
    let (done, finished) = std::sync::mpsc::channel();
    assert!(poll.start(move || wait.recv().unwrap(), move || done.send(()).unwrap()));
    assert!(poll.pending());
    assert!(!poll.start(|| 2, || {}));
    poll.invalidate();
    release.send(1).unwrap();
    finished.recv().unwrap();
    assert_eq!(poll.take(), None);
    let (done, finished) = std::sync::mpsc::channel();
    assert!(poll.start(|| 3, move || done.send(()).unwrap()));
    finished.recv().unwrap();
    assert_eq!(poll.take(), Some(3));
}
