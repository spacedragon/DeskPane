//! A virtual display for the visitor with control: one more display next to
//! the others, mirroring the main display or extending the desktop.
//!
//! The Host adds one display to the console session, streams it and removes
//! it again. It only ever enables, changes and disables the display adapter
//! that DeskPane installed itself, see `docs/virtual-display.md`. It never
//! changes the resolution, refresh rate or position of other displays, nor
//! which display is the main display. What Windows or the user does to the
//! displays afterwards, the Host follows and reports, and never undoes.
//!
//! The display is found again by its adapter, never by its `DISPLAYn` name,
//! which Windows renumbers when the display reappears. The requested mode is
//! restored when Windows resets it while the display extends the desktop.

pub mod mock;
#[cfg(windows)]
pub mod windows;

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_protocol::{
    ActualDisplayMode, DisplayMode, VirtualDisplayLayout, VirtualDisplayState, VirtualDisplayStatus,
};

/// Stable diagnostic IDs. Clients localize them, see `deskpane_i18n`.
pub mod reason {
    pub const DRIVER_MISSING: &str = "deskpane:vd_driver_missing";
    pub const DRIVER_FOREIGN: &str = "deskpane:vd_driver_foreign";
    pub const DRIVER_BROKEN: &str = "deskpane:vd_driver_broken";
    pub const SERVICE_REQUIRED: &str = "deskpane:vd_service_required";
    pub const CONTROLLER_ONLY: &str = "deskpane:vd_controller_only";
    pub const MODE_UNSUPPORTED: &str = "deskpane:vd_mode_unsupported";
    pub const MODE_FAILED: &str = "deskpane:vd_mode_failed";
    pub const TIMEOUT: &str = "deskpane:vd_timeout";
    pub const IN_USE: &str = "deskpane:vd_in_use";
    pub const BUSY: &str = "deskpane:vd_busy";
    /// Removing the display failed; it is retried and can be removed again.
    pub const CLEANUP_PENDING: &str = "deskpane:vd_cleanup_pending";
    /// Not removed: it is the only display, and removing it would leave the
    /// computer without any.
    pub const ONLY_DISPLAY: &str = "deskpane:vd_only_display";
    /// Windows could not mirror the main display without changing it, so the
    /// display extends the desktop instead.
    pub const MIRROR_UNAVAILABLE: &str = "deskpane:vd_mirror_unavailable";
    /// Trying to mirror changed another display, and Windows did not take the
    /// previous configuration back completely.
    pub const RESTORE_FAILED: &str = "deskpane:vd_restore_failed";
    /// Windows took the display off the desktop. It stays added and is shown
    /// again as soon as Windows puts it back.
    pub const DETACHED: &str = "deskpane:vd_detached";
    pub const FAILED: &str = "deskpane:vd_failed";
    pub const INVALID: &str = "deskpane:invalid_request";
}

/// How long a display outlives the connection of its visitor. A reconnect
/// within this time finds the same display in the same mode. Afterwards it is
/// removed, whether or not there are other displays.
pub const GRACE: Duration = Duration::from_secs(60);
/// The display must appear this soon after its adapter starts.
pub const APPEAR_TIMEOUT: Duration = Duration::from_secs(15);
const RESTORE_INTERVAL: Duration = Duration::from_secs(2);
const MAX_RESTORES: u32 = 5;
/// How soon a removal that failed is tried again.
pub const CLEANUP_RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub reason: &'static str,
    /// English, for the log only.
    pub detail: String,
}

impl Failure {
    pub fn new(reason: &'static str, detail: impl Into<String>) -> Self {
        Self { reason, detail: detail.into() }
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::new(reason::FAILED, e.to_string())
    }
}

/// The state of the display adapter DeskPane installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adapter {
    /// No adapter of DeskPane. The driver can be installed on this computer.
    Missing,
    /// Another program set up the same driver. DeskPane leaves it alone.
    Foreign,
    /// The adapter exists but Windows reports a problem other than disabled.
    Broken,
    Disabled,
    Enabled,
}

/// See `Output::placement`.
pub(crate) type Placement<'a> = (&'a str, i32, i32, u32, u32, u32, u32, bool);

/// One active display path, read back from Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// The GDI name without `\\.\`, the same as `DisplayInfo::id`. It can
    /// change whenever the display reappears. A display that mirrors another
    /// shares its name.
    pub id: String,
    /// The monitor device path. Stable for the same connector.
    pub device_path: String,
    /// Driven by the adapter of DeskPane.
    pub ours: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
    /// The size of text and apps, in percent. 0 if unknown.
    pub scale: u32,
    pub primary: bool,
    /// Shows the same picture as another path, so it mirrors a display.
    pub cloned: bool,
}

impl Output {
    pub fn actual(&self) -> ActualDisplayMode {
        ActualDisplayMode {
            width: self.width,
            height: self.height,
            refresh_millihz: self.refresh_millihz,
        }
    }

    /// Backed by a monitor Windows detected, real or virtual. Without any,
    /// Windows may still show a fallback output without a device path, which
    /// disappears as soon as any monitor appears, the virtual display
    /// included. It is no display anyone could use or mirror.
    pub fn is_monitor(&self) -> bool {
        !self.device_path.is_empty()
    }

    /// Everything the user would notice if it changed.
    fn placement(&self) -> Placement<'_> {
        (
            self.device_path.as_str(),
            self.x,
            self.y,
            self.width,
            self.height,
            self.refresh_millihz,
            self.scale,
            self.primary,
        )
    }
}

/// The system side. Every method blocks, so callers run it off async tasks.
pub trait Backend: Send {
    fn adapter(&mut self) -> Result<Adapter, Failure>;
    /// Starts or stops the adapter of DeskPane, which adds or removes its
    /// display. Never touches any other device.
    fn set_enabled(&mut self, enabled: bool) -> Result<(), Failure>;
    fn outputs(&mut self) -> Result<Vec<Output>, Failure>;
    /// Modes the display with this ID offers now.
    fn modes(&mut self, id: &str) -> Result<Vec<DisplayMode>, Failure>;
    /// Changes the mode of this display only, without saving it for others.
    /// Only for a display with its own part of the desktop: a mirroring
    /// display shares the mode of the display it mirrors.
    fn set_mode(&mut self, id: &str, mode: DisplayMode) -> Result<(), Failure>;
    /// Lets DeskPane's display mirror the main display, or gives it its own
    /// part of the desktop to the right of the others. Every other display
    /// keeps its mode, position and scale: if Windows changes one anyway, the
    /// previous configuration is put back and this fails. To mirror, the
    /// display must have the size of the main display already. Not saved for
    /// later.
    fn set_layout(&mut self, layout: VirtualDisplayLayout) -> Result<(), Failure>;
    /// Adds a mode to the driver configuration, but only if DeskPane created
    /// that configuration and nobody changed it since. `Ok(false)` otherwise.
    /// The adapter must restart to offer the mode.
    fn add_mode(&mut self, mode: DisplayMode) -> Result<bool, Failure>;
    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Remembers across crashes that DeskPane started its adapter, so that the
/// next agent can remove a display that nobody uses any more.
pub trait Ledger: Send {
    /// Whether DeskPane's display was left on. An error means the record
    /// cannot tell, which never counts as off.
    fn enabled(&mut self) -> io::Result<bool>;
    fn record(&mut self, enabled: bool) -> io::Result<()>;
}

/// `virtual_display.json` in the protected state directory of the service.
pub struct FileLedger(pub PathBuf);

impl Ledger for FileLedger {
    fn enabled(&mut self) -> io::Result<bool> {
        let bytes = match std::fs::read(&self.0) {
            Ok(b) => b,
            // Never written: no display was ever started.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let v: serde_json::Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        v["enabled"]
            .as_bool()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no enabled field"))
    }

    fn record(&mut self, enabled: bool) -> io::Result<()> {
        let tmp = self.0.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::json!({ "enabled": enabled }).to_string())?;
        std::fs::rename(tmp, &self.0)
    }
}

#[derive(Default)]
pub struct MemoryLedger(pub bool);

impl Ledger for MemoryLedger {
    fn enabled(&mut self) -> io::Result<bool> {
        Ok(self.0)
    }

    fn record(&mut self, enabled: bool) -> io::Result<()> {
        self.0 = enabled;
        Ok(())
    }
}

struct Lease {
    client: String,
    desired: DisplayMode,
    output: Output,
    /// No other display at the last reading.
    alone: bool,
    /// Why the display does not mirror although the visitor chose it.
    note: Option<&'static str>,
    released: Option<Instant>,
    missing_since: Option<Instant>,
    restores: u32,
    next_restore: Instant,
    /// The session responsible for the display: the one that set it up or
    /// last took it back. Only its end starts the grace period.
    session: u64,
    /// Whether that session has control right now, as the session reports
    /// it. Without control, Windows' display state is not changed on the
    /// visitor's behalf, so the requested mode is not restored. `None` for
    /// callers without sessions, which always have control.
    control: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl Lease {
    fn controlled(&self) -> bool {
        self.released.is_none()
            && self.control.as_ref().is_none_or(|c| c.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// The current display and who asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    /// The visitor whose display it is.
    pub owner: Option<String>,
    /// The visitor whose request produced this status, if any.
    pub requester: Option<String>,
    pub status: VirtualDisplayStatus,
}

impl Update {
    /// Whether the session of `client` should see this status.
    pub fn concerns(&self, client: &str) -> bool {
        match (&self.owner, &self.requester) {
            (Some(owner), _) if owner == client => true,
            (_, Some(requester)) => requester == client,
            (None, None) => true,
            (Some(_), None) => false,
        }
    }
}

pub struct Manager {
    backend: Box<dyn Backend>,
    ledger: Box<dyn Ledger>,
    lease: Option<Lease>,
    /// A removal failed: the ledger still holds the display, and it is
    /// tried again at this time.
    cleanup_retry: Option<Instant>,
    pub grace: Duration,
    pub appear_timeout: Duration,
}

fn status(state: VirtualDisplayState, reason: Option<&str>) -> VirtualDisplayStatus {
    VirtualDisplayStatus {
        state,
        requested: None,
        actual: None,
        display_id: None,
        reason: reason.map(str::to_owned),
        modes: Vec::new(),
        layout: None,
        alone: false,
    }
}

/// No display besides DeskPane's: nothing to mirror, and removing it would
/// leave Windows without any.
pub fn alone(all: &[Output]) -> bool {
    !all.iter().any(|o| !o.ours && o.is_monitor())
}

/// The other displays as the user sees them, in a fixed order.
pub(crate) fn placements(all: &[Output]) -> Vec<Placement<'_>> {
    let mut p: Vec<_> = all.iter().filter(|o| !o.ours && o.is_monitor()).map(Output::placement).collect();
    p.sort();
    p
}

impl Manager {
    pub fn new(backend: Box<dyn Backend>, ledger: Box<dyn Ledger>) -> Self {
        Self {
            backend,
            ledger,
            lease: None,
            cleanup_retry: None,
            grace: GRACE,
            appear_timeout: APPEAR_TIMEOUT,
        }
    }

    pub fn owner(&self) -> Option<&str> {
        self.lease.as_ref().map(|l| l.client.as_str())
    }

    /// Removes a display left behind by an agent that ended without cleanup.
    pub fn recover(&mut self) -> Result<bool, Failure> {
        let recorded = self.ledger.enabled();
        if matches!(recorded, Ok(false)) {
            return Ok(false);
        }
        tracing::warn!("removing the virtual display of an earlier run");
        if let Err(f) = self.teardown_as(recorded) {
            self.cleanup_retry = Some(Instant::now() + CLEANUP_RETRY);
            return Err(f);
        }
        Ok(true)
    }

    /// What a new visitor can expect, without changing anything.
    pub fn current(&mut self) -> VirtualDisplayStatus {
        if let Some(lease) = &self.lease {
            return self.active(lease);
        }
        if self.cleanup_retry.is_some() {
            return self.pending();
        }
        match self.backend.adapter() {
            Ok(Adapter::Missing) => status(VirtualDisplayState::Unavailable, Some(reason::DRIVER_MISSING)),
            Ok(Adapter::Foreign) => status(VirtualDisplayState::Unavailable, Some(reason::DRIVER_FOREIGN)),
            Ok(Adapter::Broken) => status(VirtualDisplayState::Unavailable, Some(reason::DRIVER_BROKEN)),
            Ok(Adapter::Disabled) => status(VirtualDisplayState::Off, None),
            // Started by hand, so it is not a display of this application.
            Ok(Adapter::Enabled) if !matches!(self.ledger.enabled(), Ok(true)) => {
                status(VirtualDisplayState::Unavailable, Some(reason::IN_USE))
            }
            Ok(Adapter::Enabled) => status(VirtualDisplayState::Off, None),
            Err(f) => status(VirtualDisplayState::Unavailable, Some(f.reason)),
        }
    }

    /// The display as Windows showed it at the last reading. One that Windows
    /// took off the desktop is reported without an ID until it is back.
    fn active(&self, lease: &Lease) -> VirtualDisplayStatus {
        let shown = lease.missing_since.is_none();
        let layout = if lease.output.cloned { VirtualDisplayLayout::Mirror } else { VirtualDisplayLayout::Extend };
        VirtualDisplayStatus {
            state: VirtualDisplayState::Active,
            requested: Some(lease.desired),
            actual: shown.then(|| lease.output.actual()),
            display_id: shown.then(|| lease.output.id.clone()),
            reason: if shown { lease.note.map(str::to_owned) } else { Some(reason::DETACHED.to_owned()) },
            modes: Vec::new(),
            layout: shown.then_some(layout),
            alone: lease.alone,
        }
    }

    /// A removal that failed and is retried: the display, if Windows still
    /// shows it, so its visitor can ask to remove it again.
    fn pending(&mut self) -> VirtualDisplayStatus {
        let mut s = status(VirtualDisplayState::Failed, Some(reason::CLEANUP_PENDING));
        if let Ok(Some(o)) = self.backend.outputs().map(|all| all.into_iter().find(|o| o.ours)) {
            s.actual = Some(o.actual());
            s.display_id = Some(o.id);
        }
        s
    }

    /// Removes the display. A failure keeps it recorded and schedules a retry.
    fn remove(&mut self, ok: VirtualDisplayStatus) -> VirtualDisplayStatus {
        match self.teardown() {
            Ok(()) => ok,
            Err(f) => {
                tracing::warn!("virtual display removal failed, retrying later: {}", f.detail);
                self.cleanup_retry = Some(Instant::now() + CLEANUP_RETRY);
                self.pending()
            }
        }
    }

    fn teardown_or_retry(&mut self) {
        if let Err(e) = self.teardown() {
            tracing::error!("virtual display cleanup failed, retrying later: {}", e.detail);
            self.cleanup_retry = Some(Instant::now() + CLEANUP_RETRY);
        }
    }

    /// Carries out a request of the visitor with control, for a display that
    /// extends the desktop. `None` removes the display. The caller has
    /// checked that `client` has control.
    pub fn request(&mut self, client: &str, mode: Option<DisplayMode>, now: Instant) -> VirtualDisplayStatus {
        self.request_in(client, 0, mode, VirtualDisplayLayout::Extend, now)
    }

    /// Like `request`, for the session `session` of the visitor and in
    /// `layout`.
    pub fn request_in(
        &mut self,
        client: &str,
        session: u64,
        mode: Option<DisplayMode>,
        layout: VirtualDisplayLayout,
        now: Instant,
    ) -> VirtualDisplayStatus {
        let Some(mode) = mode else {
            if let Some(lease) = &self.lease {
                let only = self.backend.outputs().is_ok_and(|all| all.iter().any(|o| o.ours) && alone(&all));
                if only {
                    tracing::info!("not removing the virtual display: it is the only display");
                    let mut s = self.active(lease);
                    s.state = VirtualDisplayState::Failed;
                    s.reason = Some(reason::ONLY_DISPLAY.to_owned());
                    return s;
                }
            }
            return self.remove(status(VirtualDisplayState::Off, None));
        };
        if mode.validate().is_err() {
            let mut s = status(VirtualDisplayState::Failed, Some(reason::INVALID));
            s.requested = Some(mode);
            return s;
        }
        match self.apply(client, session, mode, layout, now) {
            Ok(s) => s,
            Err((f, modes)) => {
                tracing::warn!(%mode, reason = f.reason, "virtual display request failed: {}", f.detail);
                let mut s = match &self.lease {
                    // The display of the visit stays as it was.
                    Some(lease) => {
                        let mut s = self.active(lease);
                        s.state = VirtualDisplayState::Failed;
                        s
                    }
                    // Removing the display failed too: it can be removed again.
                    None if self.cleanup_retry.is_some() => return self.pending(),
                    None => status(VirtualDisplayState::Failed, None),
                };
                s.reason = Some(f.reason.to_owned());
                s.requested = Some(mode);
                s.modes = modes;
                s
            }
        }
    }

    fn apply(
        &mut self,
        client: &str,
        session: u64,
        mode: DisplayMode,
        layout: VirtualDisplayLayout,
        now: Instant,
    ) -> Result<VirtualDisplayStatus, (Failure, Vec<DisplayMode>)> {
        let plain = |f: Failure| (f, Vec::new());
        let recorded = self.ledger.enabled().map_err(|e| plain(e.into()))?;
        let existing = self.lease.is_some() && recorded;
        if !existing {
            match self.backend.adapter().map_err(plain)? {
                Adapter::Missing => return Err(plain(Failure::new(reason::DRIVER_MISSING, "no adapter"))),
                Adapter::Foreign => return Err(plain(Failure::new(reason::DRIVER_FOREIGN, "foreign adapter"))),
                Adapter::Broken => return Err(plain(Failure::new(reason::DRIVER_BROKEN, "adapter problem"))),
                Adapter::Enabled if !recorded => {
                    return Err(plain(Failure::new(reason::IN_USE, "adapter started outside DeskPane")))
                }
                Adapter::Enabled | Adapter::Disabled => {}
            }
        }
        let created = !existing;
        if created {
            // Recorded first, so a crash in between still cleans up.
            self.ledger.record(true).map_err(|e| plain(e.into()))?;
            if let Err(f) = self.backend.set_enabled(true) {
                self.teardown_or_retry();
                return Err(plain(f));
            }
        }
        // A display that existed before stays, in its previous state.
        let undo = |this: &mut Self, f: Failure, modes: Vec<DisplayMode>| {
            if created {
                this.teardown_or_retry();
            }
            (f, modes)
        };
        if let Err(f) = self.wait_for_output() {
            return Err(undo(self, f, Vec::new()));
        }
        let (mut output, note) = match self.arrange(layout) {
            Ok(r) => r,
            Err(f) => return Err(undo(self, f, Vec::new())),
        };
        let mut offered = Vec::new();
        // A mirroring display shows the main display at its resolution, which
        // is never changed for it.
        if !output.cloned {
            offered = self.backend.modes(&output.id).unwrap_or_default();
            if !offered.contains(&mode) {
                match self.backend.add_mode(mode) {
                    Ok(true) => {
                        tracing::info!(%mode, "restarting the virtual display to offer a new mode");
                        let restarted = self
                            .restart()
                            .and_then(|()| self.arrange(VirtualDisplayLayout::Extend));
                        // Why it does not mirror still holds.
                        output = match restarted {
                            Ok((o, _)) => o,
                            Err(f) => return Err(undo(self, f, Vec::new())),
                        };
                        offered = self.backend.modes(&output.id).unwrap_or_default();
                    }
                    Ok(false) => {}
                    Err(f) => tracing::warn!("cannot add a mode: {}", f.detail),
                }
            }
            if !offered.contains(&mode) {
                let f = Failure::new(reason::MODE_UNSUPPORTED, format!("{mode} is not offered"));
                return Err(undo(self, f, offered));
            }
            if let Err(f) = self.backend.set_mode(&output.id, mode) {
                return Err(undo(self, Failure::new(reason::MODE_FAILED, f.detail), offered));
            }
        }
        // One fresh reading decides what is reported.
        let all = match self.backend.outputs() {
            Ok(all) => all,
            Err(f) => return Err(undo(self, f, offered)),
        };
        let found = all.iter().find(|o| o.ours).cloned();
        output = match found {
            Some(o) => o,
            None => {
                let f = Failure::new(reason::MODE_FAILED, "the display disappeared after the change");
                let r = undo(self, f, offered);
                // A display kept from an earlier request is not reported
                // under its old name; `tick` finds it again.
                if let Some(lease) = self.lease.as_mut() {
                    lease.missing_since.get_or_insert(now);
                }
                return Err(r);
            }
        };
        if !output.cloned && !output.actual().matches(&mode) {
            let f = Failure::new(reason::MODE_FAILED, format!("read back {:?}", output.actual()));
            return Err(undo(self, f, offered));
        }
        if let Some(previous) = self.lease.as_ref().filter(|l| l.client != client) {
            tracing::info!(from = %previous.client, to = %client, "virtual display handed to the new controller");
        }
        self.lease = Some(Lease {
            client: client.to_owned(),
            desired: mode,
            alone: alone(&all),
            note,
            output,
            released: None,
            missing_since: None,
            restores: 0,
            next_restore: now,
            session,
            control: None,
        });
        self.cleanup_retry = None;
        let mut s = self.active(self.lease.as_ref().expect("lease"));
        s.modes = offered;
        Ok(s)
    }

    /// Restarts the adapter so that it offers a mode just added. If that
    /// fails, the display is gone, also one of an earlier request.
    fn restart(&mut self) -> Result<(), Failure> {
        let restarted = self
            .backend
            .set_enabled(false)
            .and_then(|()| self.backend.set_enabled(true))
            .and_then(|()| self.wait_for_output());
        if restarted.is_err() {
            self.teardown_or_retry();
        }
        restarted.map(|_| ())
    }

    /// Puts the display in `layout` where possible. Mirroring needs another
    /// display, and must leave every other display as it was: if Windows
    /// changed one, the display extends the desktop instead. Returns the
    /// display and why it does not mirror as asked, if so.
    fn arrange(&mut self, layout: VirtualDisplayLayout) -> Result<(Output, Option<&'static str>), Failure> {
        let all = self.backend.outputs()?;
        if layout == VirtualDisplayLayout::Extend || alone(&all) {
            return self.extend().map(|o| (o, None));
        }
        if all.iter().any(|o| o.ours && o.cloned) {
            return self.ours().map(|o| (o, None));
        }
        let seen = |all: &[Output]| placements(all).into_iter().map(|p| format!("{p:?}")).collect::<Vec<_>>();
        let before = seen(&all);
        let mut note = reason::MIRROR_UNAVAILABLE;
        match self.match_main(&all).and_then(|()| self.backend.set_layout(VirtualDisplayLayout::Mirror)) {
            Ok(()) => {
                let after = self.backend.outputs()?;
                let mirrored = after.iter().any(|o| o.ours && o.cloned);
                if before == seen(&after) && mirrored {
                    return self.ours().map(|o| (o, None));
                }
                tracing::warn!(?before, after = ?seen(&after), mirrored, "mirroring changed other displays, extending instead");
            }
            Err(f) => tracing::warn!("cannot mirror the main display: {}", f.detail),
        }
        let ours = self.extend()?;
        let after = seen(&self.backend.outputs()?);
        if before != after {
            tracing::error!(?before, ?after, "the other displays are not as they were");
            note = reason::RESTORE_FAILED;
        }
        Ok((ours, Some(note)))
    }

    /// Gives the display its own part of the desktop.
    fn extend(&mut self) -> Result<Output, Failure> {
        if self.ours()?.cloned {
            self.backend.set_layout(VirtualDisplayLayout::Extend)?;
        }
        self.ours()
    }

    /// Gives the display the size of the main display before it mirrors it.
    /// Displays with one picture share its size, and Windows would rather
    /// shrink the main display than enlarge the virtual one.
    fn match_main(&mut self, all: &[Output]) -> Result<(), Failure> {
        let main = all
            .iter()
            .find(|o| !o.ours && o.primary && o.is_monitor())
            .ok_or_else(|| Failure::new(reason::FAILED, "no main display to mirror"))?;
        let size = (main.width, main.height);
        let hz = (main.refresh_millihz + 500) / 1000;
        let mut ours = self.ours()?;
        if (ours.width, ours.height) == size {
            return Ok(());
        }
        // The refresh rate need not be the same, but close is smoother.
        let closest = |modes: Vec<DisplayMode>| {
            modes.into_iter().filter(|m| (m.width, m.height) == size).min_by_key(|m| m.refresh_hz.abs_diff(hz))
        };
        let mut mode = closest(self.backend.modes(&ours.id)?);
        if mode.is_none() {
            let wanted = DisplayMode::new(size.0, size.1, 60);
            if wanted.validate().is_ok() && self.backend.add_mode(wanted)? {
                self.restart()?;
                ours = self.ours()?;
                mode = closest(self.backend.modes(&ours.id)?);
            }
        }
        let mode = mode.ok_or_else(|| {
            Failure::new(reason::MODE_UNSUPPORTED, format!("the driver does not offer {}x{}", size.0, size.1))
        })?;
        self.backend.set_mode(&ours.id, mode)?;
        let ours = self.ours()?;
        if (ours.width, ours.height) == size {
            Ok(())
        } else {
            Err(Failure::new(reason::MODE_FAILED, format!("read back {:?}", ours.actual())))
        }
    }

    fn ours(&mut self) -> Result<Output, Failure> {
        let all = self.backend.outputs()?;
        all.into_iter()
            .find(|o| o.ours)
            .ok_or_else(|| Failure::new(reason::MODE_FAILED, "the display is not on the desktop"))
    }

    fn wait_for_output(&mut self) -> Result<Output, Failure> {
        let deadline = Instant::now() + self.appear_timeout;
        loop {
            let outputs = self.backend.outputs()?;
            let ours: Vec<_> = outputs.into_iter().filter(|o| o.ours).collect();
            match ours.as_slice() {
                [one] => return Ok(one.clone()),
                [] => {}
                _ => return Err(Failure::new(reason::FAILED, "more than one display on the adapter")),
            }
            if Instant::now() >= deadline {
                return Err(Failure::new(reason::TIMEOUT, "the display did not appear"));
            }
            self.backend.pause(Duration::from_millis(250));
        }
    }

    /// Stops DeskPane's adapter if it may still run a display of DeskPane,
    /// and records that it is off. Done only once both succeeded; until then
    /// the caller keeps the cleanup pending.
    fn teardown(&mut self) -> Result<(), Failure> {
        let recorded = self.ledger.enabled();
        self.teardown_as(recorded)
    }

    /// `teardown` with the record as just read.
    fn teardown_as(&mut self, recorded: io::Result<bool>) -> Result<(), Failure> {
        let held = self.lease.take().is_some();
        let (stop, rewrite) = match recorded {
            Ok(recorded) => (held || recorded, held || recorded),
            Err(e) => {
                // An unreadable record never shows that the display is off.
                // The adapter does: only one that is plainly off, absent or
                // not DeskPane's is left as it is. The record is rewritten
                // either way, so it can be read again.
                tracing::warn!("cannot read the virtual display record, cleaning up to be safe: {e}");
                let off = matches!(
                    self.backend.adapter(),
                    Ok(Adapter::Disabled | Adapter::Missing | Adapter::Foreign)
                );
                (held || !off, true)
            }
        };
        if stop {
            self.backend.set_enabled(false)?;
        }
        if rewrite {
            self.ledger.record(false)?;
        }
        self.cleanup_retry = None;
        Ok(())
    }

    /// Session `session` reports whether it has control through `control`.
    /// Only matters while that session is responsible for the display.
    pub fn watch_control(&mut self, session: u64, control: Arc<std::sync::atomic::AtomicBool>) {
        if let Some(lease) = self.lease.as_mut().filter(|l| l.session == session) {
            lease.control = Some(control);
        }
    }

    /// The visitor disconnected. Its display stays for `grace`.
    pub fn release(&mut self, client: &str, now: Instant) {
        if let Some(lease) = self.lease.as_mut().filter(|l| l.client == client) {
            lease.released.get_or_insert(now);
        }
    }

    /// Like `release`, from the end of session `session`. Ignored unless
    /// that session is the one responsible for the display, so the end of an
    /// older session never cuts short a reconnect that took it back.
    pub fn release_session(&mut self, client: &str, session: u64, now: Instant) {
        if self.lease.as_ref().is_some_and(|l| l.session == session) {
            self.release(client, now);
        }
    }

    /// The same visitor is back in session `session`, which becomes
    /// responsible for the display. Returns its display, if any.
    ///
    /// The status comes from one fresh reading, never from what the display
    /// was before: a display that Windows took off the desktop meanwhile is
    /// reported without a display ID until it is back.
    pub fn resume(&mut self, client: &str, session: u64, now: Instant) -> Option<VirtualDisplayStatus> {
        let lease = self.lease.as_mut().filter(|l| l.client == client)?;
        lease.released = None;
        lease.session = session;
        match self.backend.outputs() {
            Ok(all) => {
                self.follow(&all, now);
            }
            Err(f) => {
                tracing::warn!("cannot read displays on reconnect: {}", f.detail);
                self.lease.as_mut()?.missing_since.get_or_insert(now);
            }
        }
        Some(self.active(self.lease.as_ref()?))
    }

    /// Takes in a reading. Returns whether anything a visitor sees changed.
    fn follow(&mut self, all: &[Output], now: Instant) -> bool {
        let Some(lease) = self.lease.as_mut() else {
            return false;
        };
        let was = (lease.alone, lease.missing_since.is_some());
        lease.alone = alone(all);
        let Some(found) = all.iter().find(|o| o.ours) else {
            lease.missing_since.get_or_insert(now);
            return was != (lease.alone, true);
        };
        if lease.missing_since.take().is_some() {
            lease.restores = 0;
        }
        if found.id != lease.output.id {
            tracing::info!(from = %lease.output.id, to = %found.id, "the virtual display has a new name");
        }
        let changed = was != (lease.alone, false) || *found != lease.output;
        lease.output = found.clone();
        changed
    }

    /// Follows the display when Windows renumbers, resets or rearranges it,
    /// restores the requested mode and removes displays nobody came back
    /// for. Returns the new status if anything changed.
    pub fn tick(&mut self, now: Instant) -> Option<VirtualDisplayStatus> {
        let lease = match self.lease.as_ref() {
            Some(lease) => lease,
            None => {
                let due = self.cleanup_retry.is_some_and(|at| now >= at);
                return due.then(|| {
                    tracing::info!("trying again to remove the virtual display");
                    self.remove(status(VirtualDisplayState::Off, None))
                });
            }
        };
        if lease.released.is_some_and(|at| now.saturating_duration_since(at) >= self.grace) {
            tracing::info!(client = %lease.client, "removing the virtual display after the visitor left");
            return Some(self.remove(status(VirtualDisplayState::Off, None)));
        }
        let all = match self.backend.outputs() {
            Ok(all) => all,
            Err(f) => {
                tracing::debug!("cannot read displays: {}", f.detail);
                return None;
            }
        };
        let mut changed = self.follow(&all, now);
        let lease = self.lease.as_mut()?;
        // Only a display with its own part of the desktop has a mode of its
        // own. Windows resets it when the display reappears.
        if lease.missing_since.is_none()
            && !lease.output.cloned
            && !lease.output.actual().matches(&lease.desired)
            && lease.controlled()
            && lease.restores < MAX_RESTORES
            && now >= lease.next_restore
        {
            lease.restores += 1;
            lease.next_restore = now + RESTORE_INTERVAL;
            let (id, desired) = (lease.output.id.clone(), lease.desired);
            tracing::info!(%desired, "restoring the mode of the virtual display");
            match self.backend.set_mode(&id, desired) {
                Ok(()) => {
                    if let Ok(all) = self.backend.outputs() {
                        changed |= self.follow(&all, now);
                    }
                }
                Err(f) => tracing::warn!("restoring the mode failed: {}", f.detail),
            }
        }
        changed.then(|| self.active(self.lease.as_ref().expect("lease")))
    }

    /// The agent stops: its display goes, whatever else is on the desktop.
    pub fn shutdown(&mut self) {
        if let Err(f) = self.teardown() {
            tracing::error!("virtual display cleanup at shutdown failed: {}", f.detail);
        }
    }
}

/// The manager shared by all sessions of one Host, with updates for them.
pub struct VirtualDisplays {
    manager: Arc<Mutex<Manager>>,
    updates: tokio::sync::watch::Sender<Update>,
}

impl VirtualDisplays {
    pub fn new(mut manager: Manager) -> Arc<Self> {
        if let Err(f) = manager.recover() {
            tracing::error!("cannot remove an earlier virtual display, retrying: {}", f.detail);
        }
        let first = Update { owner: None, requester: None, status: manager.current() };
        Arc::new(Self {
            manager: Arc::new(Mutex::new(manager)),
            updates: tokio::sync::watch::channel(first).0,
        })
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Update> {
        self.updates.subscribe()
    }

    async fn run<T: Send + 'static>(&self, work: impl FnOnce(&mut Manager) -> T + Send + 'static) -> T {
        let manager = self.manager.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = manager.lock().unwrap_or_else(|p| p.into_inner());
            work(&mut guard)
        })
        .await
        .expect("virtual display task panicked")
    }

    fn publish(&self, owner: Option<String>, requester: Option<String>, status: VirtualDisplayStatus) {
        self.updates.send_replace(Update { owner, requester, status });
    }

    pub async fn current(&self) -> VirtualDisplayStatus {
        self.run(|m| m.current()).await
    }

    /// A request that extends the desktop, see `Manager::request`.
    pub async fn request(&self, client: String, mode: Option<DisplayMode>) -> VirtualDisplayStatus {
        let requester = client.clone();
        let (owner, status) = self
            .run(move |m| {
                let s = m.request(&client, mode, Instant::now());
                (m.owner().map(str::to_owned), s)
            })
            .await;
        self.publish(owner, Some(requester), status.clone());
        status
    }

    /// Runs a queued request unless the session lost control meanwhile,
    /// checked again once the manager is free. A session that ended while
    /// its request ran gets its grace period at once.
    async fn request_at(
        &self,
        client: String,
        session: u64,
        (mode, layout): (Option<DisplayMode>, VirtualDisplayLayout),
        epoch: Arc<std::sync::atomic::AtomicU64>,
        at: u64,
        control: Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::atomic::Ordering;
        let requester = client.clone();
        let done = self
            .run(move |m| {
                if epoch.load(Ordering::SeqCst) != at {
                    return None;
                }
                let s = m.request_in(&client, session, mode, layout, Instant::now());
                m.watch_control(session, control);
                if epoch.load(Ordering::SeqCst) != at {
                    m.release_session(&client, session, Instant::now());
                }
                Some((m.owner().map(str::to_owned), s))
            })
            .await;
        match done {
            Some((owner, status)) => self.publish(owner, Some(requester), status),
            None => self.refuse(&requester, mode),
        }
    }

    /// Answers a request that may no longer run.
    fn refuse(&self, client: &str, mode: Option<DisplayMode>) {
        let current = self.updates.borrow().clone();
        let mut s = current.status;
        s.state = VirtualDisplayState::Failed;
        s.requested = mode;
        s.reason = Some(reason::CONTROLLER_ONLY.to_owned());
        self.publish(current.owner, Some(client.to_owned()), s);
    }

    /// Tells everyone a request is being carried out.
    pub fn starting(&self, client: &str, mode: Option<DisplayMode>) {
        let mut s = status(VirtualDisplayState::Starting, None);
        s.requested = mode;
        let owner = self.updates.borrow().owner.clone();
        self.publish(owner, Some(client.to_owned()), s);
    }

    pub async fn release(&self, client: String) {
        self.run(move |m| m.release(&client, Instant::now())).await;
    }

    async fn resume_in(
        &self,
        client: String,
        session: u64,
        closed: Arc<std::sync::atomic::AtomicBool>,
        control: Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<VirtualDisplayStatus> {
        let requester = client.clone();
        let (owner, status) = self
            .run(move |m| {
                // A session that already ended never takes the display back:
                // its end released it, or will once the manager is free.
                if closed.load(std::sync::atomic::Ordering::SeqCst) {
                    return (m.owner().map(str::to_owned), None);
                }
                let s = m.resume(&client, session, Instant::now());
                m.watch_control(session, control);
                (m.owner().map(str::to_owned), s)
            })
            .await;
        if let Some(s) = status.as_ref().filter(|s| s.state != VirtualDisplayState::Active && s.state != VirtualDisplayState::Starting) {
            self.publish(owner, Some(requester), s.clone());
        }
        status
    }

    /// Call about once a second for the lifetime of the Host.
    pub async fn tick(&self) {
        if let Some((owner, status)) = self
            .run(|m| m.tick(Instant::now()).map(|s| (m.owner().map(str::to_owned), s)))
            .await
        {
            self.publish(owner, None, status);
        }
    }

    pub async fn shutdown(&self) {
        self.run(|m| m.shutdown()).await;
        self.publish(None, None, status(VirtualDisplayState::Off, None));
    }

    /// Runs `tick` until the returned task is aborted.
    pub fn spawn_ticker(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(1));
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                every.tick().await;
                this.tick().await;
            }
        })
    }
}

/// Requests one session may have waiting. More are refused, not queued.
pub const QUEUE: usize = 4;

/// One session's channel to the display: requests run one after another in
/// the order they arrived, and only while the session still has control.
/// Losing control, pausing or ending the session invalidates everything
/// still waiting. Dropping it, also when the session ends through an error
/// or is cancelled, starts the grace period of the session's display.
pub struct SessionRequests {
    vd: Arc<VirtualDisplays>,
    client: String,
    /// Tells this session apart from the visitor's other sessions.
    session: u64,
    epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Set when the session ends, before its release.
    closed: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the session has control, for the manager, see `control`.
    control: Arc<std::sync::atomic::AtomicBool>,
    queue: tokio::sync::mpsc::Sender<(u64, Option<DisplayMode>, VirtualDisplayLayout)>,
    worker: tokio::task::JoinHandle<()>,
}

static SESSIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl SessionRequests {
    pub fn new(vd: Arc<VirtualDisplays>, client: String) -> Self {
        use std::sync::atomic::Ordering;
        let session = SESSIONS.fetch_add(1, Ordering::SeqCst);
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (queue, mut rx) = tokio::sync::mpsc::channel::<(u64, Option<DisplayMode>, VirtualDisplayLayout)>(QUEUE);
        let control = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = {
            let (vd, client, epoch, control) = (vd.clone(), client.clone(), epoch.clone(), control.clone());
            tokio::spawn(async move {
                while let Some((at, mode, layout)) = rx.recv().await {
                    if epoch.load(Ordering::SeqCst) != at {
                        vd.refuse(&client, mode);
                        continue;
                    }
                    vd.request_at(client.clone(), session, (mode, layout), epoch.clone(), at, control.clone()).await;
                }
            })
        };
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        Self { vd, client, session, epoch, closed, control, queue, worker }
    }

    /// Takes back the visitor's display after a reconnect. From then on this session's end starts its grace
    /// period, also if the session is cancelled while this runs.
    pub async fn resume(&self) -> Option<VirtualDisplayStatus> {
        self.vd
            .resume_in(self.client.clone(), self.session, self.closed.clone(), self.control.clone())
            .await
    }

    /// Queues a request of the visitor, who has control right now. False if
    /// too many are waiting.
    pub fn submit(&self, mode: Option<DisplayMode>, layout: VirtualDisplayLayout) -> bool {
        let at = self.epoch.load(std::sync::atomic::Ordering::SeqCst);
        if self.queue.try_send((at, mode, layout)).is_err() {
            return false;
        }
        self.vd.starting(&self.client, mode);
        true
    }

    /// Control was lost or paused: nothing that is still waiting may run.
    pub fn invalidate(&self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the session has control now. Without it, the display's mode
    /// is not restored. Waiting requests are voided by `invalidate`.
    pub fn control(&self, active: bool) {
        self.control.store(active, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for SessionRequests {
    fn drop(&mut self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.invalidate();
        self.worker.abort();
        // A request already running finishes, then sees the new epoch and
        // releases its display itself. A resume already running finishes
        // first and makes this session responsible. This covers the rest.
        let (manager, client, session) = (self.vd.manager.clone(), self.client.clone(), self.session);
        let release = move || {
            let mut m = manager.lock().unwrap_or_else(|p| p.into_inner());
            m.release_session(&client, session, Instant::now());
        };
        // Never block a runtime thread on work that holds the manager.
        match self.vd.manager.try_lock() {
            Ok(mut m) => m.release_session(&self.client, session, Instant::now()),
            Err(_) => {
                std::thread::spawn(release);
            }
        }
    }
}

/// The status a session reports before its visitor asks for anything.
pub fn unavailable(reason: &str) -> VirtualDisplayStatus {
    status(VirtualDisplayState::Unavailable, Some(reason))
}

#[cfg(test)]
mod tests;
