//! A dedicated extended display for the visitor with control.
//!
//! The Host adds one display to the console session, streams it and removes
//! it again. It only ever enables, changes and disables the display adapter
//! that DeskPane installed itself, see `docs/virtual-display.md`. Displays of
//! other programs, the main display and the existing arrangement are never
//! changed: if adding the display moves any of them, the display is removed.
//!
//! The display is found again by its adapter, never by its `DISPLAYn` name,
//! which Windows renumbers when the display reappears. The requested mode is
//! restored when Windows resets it.

pub mod mock;
#[cfg(windows)]
pub mod windows;

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_protocol::{ActualDisplayMode, DisplayMode, VirtualDisplayState, VirtualDisplayStatus};

/// Stable diagnostic IDs. Clients localize them, see `deskpane_i18n`.
pub mod reason {
    pub const DRIVER_MISSING: &str = "deskpane:vd_driver_missing";
    pub const DRIVER_FOREIGN: &str = "deskpane:vd_driver_foreign";
    pub const DRIVER_BROKEN: &str = "deskpane:vd_driver_broken";
    pub const SERVICE_REQUIRED: &str = "deskpane:vd_service_required";
    pub const CONTROLLER_ONLY: &str = "deskpane:vd_controller_only";
    pub const MODE_UNSUPPORTED: &str = "deskpane:vd_mode_unsupported";
    pub const MODE_FAILED: &str = "deskpane:vd_mode_failed";
    pub const LAYOUT_CHANGED: &str = "deskpane:vd_layout_changed";
    pub const TIMEOUT: &str = "deskpane:vd_timeout";
    pub const LOST: &str = "deskpane:vd_lost";
    pub const IN_USE: &str = "deskpane:vd_in_use";
    pub const BUSY: &str = "deskpane:vd_busy";
    /// Removing the display failed; it is retried and can be removed again.
    pub const CLEANUP_PENDING: &str = "deskpane:vd_cleanup_pending";
    /// Not removed: it is the only display, and removing it would leave the
    /// computer without any.
    pub const ONLY_DISPLAY: &str = "deskpane:vd_only_display";
    pub const FAILED: &str = "deskpane:vd_failed";
    pub const INVALID: &str = "deskpane:invalid_request";
}

/// How long a display outlives the connection of its visitor. A reconnect
/// within this time finds the same display in the same mode.
pub const GRACE: Duration = Duration::from_secs(60);
/// The display must appear this soon after its adapter starts.
pub const APPEAR_TIMEOUT: Duration = Duration::from_secs(15);
/// A display that vanished while in use is given up after this long.
pub const LOST_AFTER: Duration = Duration::from_secs(30);
const RESTORE_INTERVAL: Duration = Duration::from_secs(2);
const MAX_RESTORES: u32 = 5;
/// How soon a removal that failed is tried again.
pub const CLEANUP_RETRY: Duration = Duration::from_secs(5);
/// Whether Windows shows a monitor must hold this long before it counts:
/// switching inputs or replugging a monitor briefly leaves no monitor.
pub const PRESENCE_CONFIRM: Duration = Duration::from_secs(5);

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

/// One active display path, read back from Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// The GDI name without `\\.\`, the same as `DisplayInfo::id`. It can
    /// change whenever the display reappears.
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
    pub primary: bool,
    /// Shares its source with another path, so it duplicates a display.
    pub cloned: bool,
    /// Driven by a hardware adapter (PCI, USB) rather than a software one,
    /// such as the virtual displays of DeskPane, GameViewer and similar
    /// programs, which Windows creates under `ROOT`. `None` if unknown.
    /// Windows reports their connector type as HDMI too, so it does not
    /// tell them apart.
    pub hardware: Option<bool>,
}

impl Output {
    pub fn actual(&self) -> ActualDisplayMode {
        ActualDisplayMode {
            width: self.width,
            height: self.height,
            refresh_millihz: self.refresh_millihz,
        }
    }

    /// Backed by a monitor Windows detected. Without one, Windows may still
    /// show a fallback output without a device path, which disappears as
    /// soon as any monitor appears, the virtual display included.
    pub fn is_monitor(&self) -> bool {
        !self.device_path.is_empty()
    }

    /// Possibly a real monitor: everything with a monitor except DeskPane's
    /// display and known virtual displays.
    fn may_be_monitor(&self) -> bool {
        !self.ours && self.is_monitor() && self.hardware != Some(false)
    }

    /// Certainly a real monitor.
    fn is_hardware_monitor(&self) -> bool {
        !self.ours && self.is_monitor() && self.hardware == Some(true)
    }

    /// Everything the user would notice if it changed.
    fn placement(&self) -> (&str, i32, i32, u32, u32, u32, bool, bool) {
        (
            self.device_path.as_str(),
            self.x,
            self.y,
            self.width,
            self.height,
            self.refresh_millihz,
            self.primary,
            self.cloned,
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
    fn set_mode(&mut self, id: &str, mode: DisplayMode) -> Result<(), Failure>;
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
    released: Option<Instant>,
    missing_since: Option<Instant>,
    restores: u32,
    next_restore: Instant,
    /// The other displays as they were when the display was set up.
    baseline: Vec<Output>,
    /// The session responsible for the display: the one that set it up or
    /// last took it back. Only its end starts the grace period.
    session: u64,
    /// Whether that session has control right now, as the session reports
    /// it. Without control, Windows' display state is not changed on the
    /// visitor's behalf, so the requested mode is not restored. `None` for
    /// callers without sessions, which always have control.
    control: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Kept beyond the grace period because it is the only display, see
    /// `headless`.
    kept: bool,
    /// Set up, or kept, as the only display: no real monitor to protect.
    alone: bool,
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
    /// Whether Windows showed no monitor besides DeskPane's display at the
    /// last reading, and since when.
    presence: Option<(bool, Instant)>,
    pub grace: Duration,
    pub appear_timeout: Duration,
    pub presence_confirm: Duration,
}

fn status(state: VirtualDisplayState, reason: Option<&str>) -> VirtualDisplayStatus {
    VirtualDisplayStatus {
        state,
        requested: None,
        actual: None,
        display_id: None,
        reason: reason.map(str::to_owned),
        modes: Vec::new(),
    }
}

/// Nothing that may be a real monitor: Windows shows nothing, a fallback
/// output, or only virtual displays. Strict, for letting DeskPane's display
/// become the main display: an output of unknown kind counts as a monitor.
pub fn headless(outputs: &[Output]) -> bool {
    !outputs.iter().any(Output::may_be_monitor)
}

/// A real monitor is certainly there. Only this ends a display kept as the
/// only display: virtual displays of other programs and outputs of unknown
/// kind never remove it.
pub fn monitor_present(outputs: &[Output]) -> bool {
    outputs.iter().any(Output::is_hardware_monitor)
}

/// A monitor came back next to the display and Windows kept it as before:
/// the monitor is the main display and DeskPane's display only extends it.
fn beside_monitor(all: &[Output]) -> bool {
    let ours: Vec<&Output> = all.iter().filter(|o| o.ours).collect();
    matches!(ours.as_slice(), [o] if !o.primary && !o.cloned)
        && all.iter().any(|o| o.is_hardware_monitor() && o.primary)
}

/// `protect` for the layout `all`, read once.
/// `alone`: the display was set up, or kept, as the only display.
fn check_layout(all: &[Output], baseline: &[Output], alone: bool) -> Result<(), Failure> {
    let (ours, others): (Vec<&Output>, Vec<&Output>) = all.iter().partition(|o| o.ours);
    if ours.len() > 1 {
        return Err(Failure::new(reason::LAYOUT_CHANGED, "more than one display on the adapter"));
    }
    if alone {
        // Without a monitor there is no layout to keep: the display may be
        // the only, and so the main, display. It never mirrors. Virtual
        // displays of other programs may come and go; they are never
        // changed.
        // A monitor that appears is handled by `tick` once it stays.
        if let Some(o) = ours.iter().find(|o| o.cloned) {
            return Err(Failure::new(reason::LAYOUT_CHANGED, format!("{} mirrors another display", o.id)));
        }
        return Ok(());
    }
    if let Some(o) = ours.iter().find(|o| o.primary || o.cloned) {
        return Err(Failure::new(
            reason::LAYOUT_CHANGED,
            format!("the new display is primary={} cloned={}", o.primary, o.cloned),
        ));
    }
    let mut before: Vec<_> = baseline.iter().map(Output::placement).collect();
    let mut after: Vec<_> = others.iter().map(|o| o.placement()).collect();
    before.sort();
    after.sort();
    if before != after {
        return Err(Failure::new(reason::LAYOUT_CHANGED, format!("{before:?} became {after:?}")));
    }
    Ok(())
}

impl Manager {
    pub fn new(backend: Box<dyn Backend>, ledger: Box<dyn Ledger>) -> Self {
        Self {
            backend,
            ledger,
            lease: None,
            cleanup_retry: None,
            presence: None,
            grace: GRACE,
            appear_timeout: APPEAR_TIMEOUT,
            presence_confirm: PRESENCE_CONFIRM,
        }
    }

    pub fn owner(&self) -> Option<&str> {
        // A display taken over at startup belongs to nobody yet.
        self.lease.as_ref().map(|l| l.client.as_str()).filter(|c| !c.is_empty())
    }

    /// Removes a display left behind by an agent that ended without cleanup.
    pub fn recover(&mut self) -> Result<bool, Failure> {
        let recorded = self.ledger.enabled();
        match &recorded {
            Ok(false) => return Ok(false),
            Ok(true) => {
                if self.adopt() {
                    return Ok(false);
                }
                tracing::warn!("removing the virtual display of an earlier run");
            }
            Err(_) => {}
        }
        if let Err(f) = self.teardown_as(recorded) {
            self.cleanup_retry = Some(Instant::now() + CLEANUP_RETRY);
            return Err(f);
        }
        Ok(true)
    }

    /// Takes over a display an earlier run kept because it was the only
    /// display, if it still is. It then waits for the next visitor, and is
    /// removed once a monitor appears.
    fn adopt(&mut self) -> bool {
        if !matches!(self.backend.adapter(), Ok(Adapter::Enabled)) {
            return false;
        }
        let Ok(all) = self.backend.outputs() else {
            return false;
        };
        let ours: Vec<&Output> = all.iter().filter(|o| o.ours).collect();
        let [output] = ours.as_slice() else {
            return false;
        };
        if monitor_present(&all) || output.cloned {
            return false;
        }
        tracing::info!(display = %output.id, "keeping the virtual display of an earlier run: it is the only display");
        let actual = output.actual();
        let now = Instant::now();
        self.lease = Some(Lease {
            client: String::new(),
            desired: DisplayMode::new(actual.width, actual.height, (actual.refresh_millihz + 500) / 1000),
            output: (*output).clone(),
            released: Some(now),
            missing_since: None,
            restores: MAX_RESTORES,
            next_restore: now,
            baseline: all.iter().filter(|o| !o.ours).cloned().collect(),
            session: 0,
            control: None,
            kept: true,
            alone: true,
        });
        true
    }

    /// Notes whether `all` shows a monitor besides DeskPane's display.
    fn observe(&mut self, all: &[Output], now: Instant) {
        let h = !monitor_present(all);
        if self.presence.is_none_or(|(was, _)| was != h) {
            self.presence = Some((h, now));
        }
    }

    /// Whether the last readings showed no real monitor (`headless` true)
    /// or one (false) for `presence_confirm`.
    fn settled(&self, headless: bool, now: Instant) -> bool {
        self.presence
            .is_some_and(|(h, since)| h == headless && now.saturating_duration_since(since) >= self.presence_confirm)
    }

    /// DeskPane's display is the only display: removing it would leave
    /// Windows without any, and the Host without anything to show.
    fn only_display(all: &[Output]) -> bool {
        !monitor_present(all) && all.iter().filter(|o| o.ours).count() == 1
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

    fn active(&self, lease: &Lease) -> VirtualDisplayStatus {
        let missing = lease.missing_since.is_some();
        VirtualDisplayStatus {
            state: if missing { VirtualDisplayState::Starting } else { VirtualDisplayState::Active },
            requested: Some(lease.desired),
            actual: (!missing).then(|| lease.output.actual()),
            display_id: (!missing).then(|| lease.output.id.clone()),
            reason: None,
            modes: Vec::new(),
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

    /// Carries out a request of the visitor with control. `None` removes the
    /// display. The caller has checked that `client` has control.
    pub fn request(&mut self, client: &str, mode: Option<DisplayMode>, now: Instant) -> VirtualDisplayStatus {
        self.request_in(client, 0, mode, now)
    }

    /// Like `request`, for the session `session` of the visitor.
    pub fn request_in(&mut self, client: &str, session: u64, mode: Option<DisplayMode>, now: Instant) -> VirtualDisplayStatus {
        let Some(mode) = mode else {
            if let Some(lease) = &self.lease {
                if self.backend.outputs().is_ok_and(|all| Self::only_display(&all)) {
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
        match self.apply(client, session, mode, now) {
            Ok(s) => s,
            Err((f, modes)) => {
                tracing::warn!(%mode, reason = f.reason, "virtual display request failed: {}", f.detail);
                let mut s = match &self.lease {
                    // The display of the visit stays in its previous mode.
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
        // Everything that is not ours must look the same afterwards.
        let mut all = self.backend.outputs().map_err(plain)?;
        self.observe(&all, Instant::now());
        if headless(&all) && !self.settled(true, Instant::now()) {
            // No monitor may be a monitor that is switching inputs: only a
            // lasting absence lets the display be the only display.
            let deadline = Instant::now() + self.presence_confirm;
            loop {
                self.backend.pause(Duration::from_millis(250));
                all = self.backend.outputs().map_err(plain)?;
                self.observe(&all, Instant::now());
                if !headless(&all) || Instant::now() >= deadline {
                    break;
                }
            }
        }
        let baseline: Vec<Output> = all.into_iter().filter(|o| !o.ours).collect();
        let alone = headless(&baseline);
        let created = !existing;
        if created {
            // Recorded first, so a crash in between still cleans up.
            self.ledger.record(true).map_err(|e| plain(e.into()))?;
            if let Err(f) = self.backend.set_enabled(true) {
                self.teardown_or_retry();
                return Err(plain(f));
            }
        }
        let undo = |this: &mut Self, f: Failure, modes: Vec<DisplayMode>| {
            // A layout that no longer holds is never left in place, also for
            // the display of an earlier request. A display that stays is
            // checked again whatever failed, and removed if the layout cannot
            // be confirmed.
            let broken = if created || f.reason == reason::LAYOUT_CHANGED {
                None
            } else {
                this.protect(&baseline, alone).err()
            };
            if created || f.reason == reason::LAYOUT_CHANGED || broken.is_some() {
                this.teardown_or_retry();
            }
            match broken {
                Some(b) => {
                    tracing::warn!("the layout changed while {}: {}", f.detail, b.detail);
                    (Failure::new(reason::LAYOUT_CHANGED, b.detail), modes)
                }
                None => (f, modes),
            }
        };
        let mut output = match self.wait_for_output() {
            Ok(o) => o,
            Err(f) => return Err(undo(self, f, Vec::new())),
        };
        if let Err(f) = self.protect(&baseline, alone) {
            return Err(undo(self, f, Vec::new()));
        }
        let mut offered = self.backend.modes(&output.id).unwrap_or_default();
        if !offered.contains(&mode) {
            match self.backend.add_mode(mode) {
                Ok(true) => {
                    tracing::info!(%mode, "restarting the virtual display to offer a new mode");
                    let restarted = self
                        .backend
                        .set_enabled(false)
                        .and_then(|()| self.backend.set_enabled(true))
                        .and_then(|()| self.wait_for_output());
                    output = match restarted {
                        Ok(o) => o,
                        Err(f) => {
                            // The display of an earlier request is gone now too.
                            if !created {
                                self.teardown_or_retry();
                            }
                            return Err(undo(self, f, Vec::new()));
                        }
                    };
                    if let Err(f) = self.protect(&baseline, alone) {
                        if !created {
                            self.teardown_or_retry();
                        }
                        return Err(undo(self, f, Vec::new()));
                    }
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
        // One fresh reading decides the layout and what is reported.
        let all = match self.backend.outputs() {
            Ok(all) => all,
            Err(f) => return Err(undo(self, f, offered)),
        };
        // The layout first: a mode Windows did not apply can still have made
        // the display the main display.
        if let Err(f) = check_layout(&all, &baseline, alone) {
            return Err(undo(self, f, offered));
        }
        output = match all.into_iter().find(|o| o.ours) {
            Some(o) => o,
            None => {
                let f = Failure::new(reason::MODE_FAILED, "the display disappeared after the mode change");
                let r = undo(self, f, offered);
                // A display kept from an earlier request is not reported
                // under its old name; `tick` finds it again or gives it up.
                if let Some(lease) = self.lease.as_mut() {
                    lease.missing_since.get_or_insert(now);
                }
                return Err(r);
            }
        };
        if !output.actual().matches(&mode) {
            let f = Failure::new(reason::MODE_FAILED, format!("read back {:?}", output.actual()));
            return Err(undo(self, f, offered));
        }
        if let Some(previous) = self.lease.as_ref().filter(|l| l.client != client) {
            tracing::info!(from = %previous.client, to = %client, "virtual display handed to the new controller");
        }
        self.lease = Some(Lease {
            client: client.to_owned(),
            desired: mode,
            output,
            released: None,
            missing_since: None,
            restores: 0,
            next_restore: now,
            baseline,
            session,
            control: None,
            kept: false,
            alone,
        });
        self.cleanup_retry = None;
        let mut s = self.active(self.lease.as_ref().expect("lease"));
        s.modes = offered;
        Ok(s)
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

    /// The main display, the other displays and their arrangement are as
    /// before, and the new display only extends the desktop.
    fn protect(&mut self, baseline: &[Output], alone: bool) -> Result<(), Failure> {
        check_layout(&self.backend.outputs()?, baseline, alone)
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
    /// responsible for the display. Returns its display, if any, once the
    /// layout is confirmed; otherwise the display is removed.
    ///
    /// The status comes from one fresh reading of the layout, never from what
    /// the display was before: a display that disappeared meanwhile is
    /// reported as starting, without a display ID, until `tick` finds it
    /// again or gives it up.
    pub fn resume(&mut self, client: &str, session: u64, now: Instant) -> Option<VirtualDisplayStatus> {
        let lease = self.lease.as_mut().filter(|l| l.client == client)?;
        lease.released = None;
        lease.session = session;
        let (baseline, alone) = (lease.baseline.clone(), lease.alone);
        let all = match self.backend.outputs() {
            Ok(all) => all,
            Err(f) => {
                tracing::warn!("cannot read displays on reconnect: {}", f.detail);
                let lease = self.lease.as_mut()?;
                lease.missing_since.get_or_insert(now);
                return Some(self.active(self.lease.as_ref()?));
            }
        };
        if let Err(f) = check_layout(&all, &baseline, alone) {
            tracing::warn!("the virtual display changed the layout, removing it: {}", f.detail);
            return Some(self.remove(status(VirtualDisplayState::Failed, Some(reason::LAYOUT_CHANGED))));
        }
        let lease = self.lease.as_mut()?;
        // At most one, as the layout check confirmed.
        match all.into_iter().find(|o| o.ours) {
            Some(found) => {
                if found.id != lease.output.id {
                    tracing::info!(from = %lease.output.id, to = %found.id, "the virtual display has a new name");
                }
                if lease.missing_since.take().is_some() {
                    lease.restores = 0;
                }
                lease.output = found;
            }
            None => {
                tracing::info!("the virtual display is gone on reconnect, waiting for it");
                lease.missing_since.get_or_insert(now);
            }
        }
        Some(self.active(self.lease.as_ref()?))
    }

    /// Follows the display when Windows renumbers or resets it, restores the
    /// requested mode and removes displays nobody came back for. Returns the
    /// new status if anything changed.
    pub fn tick(&mut self, now: Instant) -> Option<VirtualDisplayStatus> {
        if self.lease.is_none() {
            let due = self.cleanup_retry.is_some_and(|at| now >= at);
            return due.then(|| {
                tracing::info!("trying again to remove the virtual display");
                self.remove(status(VirtualDisplayState::Off, None))
            });
        }
        let lease = self.lease.as_ref()?;
        let expired = lease.released.is_some_and(|at| now.saturating_duration_since(at) >= self.grace);
        let read = self.backend.outputs();
        if let Ok(all) = &read {
            self.observe(all, now);
        }
        if expired {
            let only = matches!(&read, Ok(all) if Self::only_display(all));
            if only && !self.settled(true, now) {
                // Possibly a monitor switching inputs: decided once it holds.
                return None;
            }
            if !only {
                let lease = self.lease.as_ref()?;
                tracing::info!(client = %lease.client, "removing the virtual display after the visitor left");
                return Some(self.remove(status(VirtualDisplayState::Off, None)));
            }
            // Kept while it is the only display, from now on under the rules
            // for a computer without a monitor.
            let others: Vec<Output> = read.as_ref().map(|a| a.iter().filter(|o| !o.ours).cloned().collect()).unwrap_or_default();
            let lease = self.lease.as_mut()?;
            if !lease.kept {
                tracing::info!("keeping the virtual display after the visitor left: it is the only display");
                lease.kept = true;
            }
            lease.baseline = others;
            lease.alone = true;
        }
        let outputs = match read {
            Ok(o) => o,
            Err(f) => {
                tracing::debug!("cannot read displays: {}", f.detail);
                return None;
            }
        };
        let lease = self.lease.as_ref()?;
        if lease.alone && monitor_present(&outputs) {
            if !self.settled(false, now) {
                // Wait until the monitor stays.
                return None;
            }
            if lease.controlled() && beside_monitor(&outputs) {
                // The visitor still uses the display and Windows put the
                // monitor back as the main display: the display stays, and
                // the layout with the monitor is protected from now on.
                tracing::info!("a monitor was connected, keeping the virtual display beside it");
                let lease = self.lease.as_mut()?;
                lease.baseline = outputs.iter().filter(|o| !o.ours).cloned().collect();
                lease.kept = false;
                lease.alone = false;
            } else {
                tracing::info!("a monitor was connected, removing the virtual display so Windows restores its layout");
                return Some(self.remove(status(VirtualDisplayState::Failed, Some(reason::LAYOUT_CHANGED))));
            }
        }
        let ours = outputs.into_iter().find(|o| o.ours);
        let lease = self.lease.as_mut()?;
        let Some(found) = ours else {
            let since = *lease.missing_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= LOST_AFTER {
                tracing::warn!("the virtual display did not come back");
                return Some(self.remove(status(VirtualDisplayState::Failed, Some(reason::LOST))));
            }
            return (since == now).then(|| {
                let lease = self.lease.as_ref().expect("lease");
                self.active(lease)
            });
        };
        let returned = lease.missing_since.take().is_some();
        let renamed = found.id != lease.output.id;
        if renamed {
            tracing::info!(from = %lease.output.id, to = %found.id, "the virtual display reappeared under a new name");
        }
        let mut changed = returned || renamed || found.actual() != lease.output.actual();
        lease.output = found;
        if returned {
            lease.restores = 0;
        }
        let (baseline, alone) = (lease.baseline.clone(), lease.alone);
        if returned || renamed {
            if let Some(s) = self.revalidate(&baseline, alone) {
                return Some(s);
            }
        }
        let lease = self.lease.as_mut()?;
        if !lease.output.actual().matches(&lease.desired)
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
                    if let Ok(Some(again)) = self.backend.outputs().map(|o| o.into_iter().find(|o| o.ours)) {
                        let lease = self.lease.as_mut()?;
                        lease.output = again;
                        changed = true;
                    }
                    if let Some(s) = self.revalidate(&baseline, alone) {
                        return Some(s);
                    }
                }
                Err(f) => tracing::warn!("restoring the mode failed: {}", f.detail),
            }
        }
        changed.then(|| {
            let lease = self.lease.as_ref().expect("lease");
            self.active(lease)
        })
    }

    /// Removes the display if the layout no longer matches `baseline`, after
    /// Windows brought the display back or its mode was restored.
    fn revalidate(&mut self, baseline: &[Output], alone: bool) -> Option<VirtualDisplayStatus> {
        let f = self.protect(baseline, alone).err()?;
        tracing::warn!("the virtual display changed the layout, removing it: {}", f.detail);
        Some(self.remove(status(VirtualDisplayState::Failed, Some(reason::LAYOUT_CHANGED))))
    }

    /// Whether a display of DeskPane is the only display at shutdown, also
    /// one this run only knows from the record. Without readings from
    /// `tick`, the absence of a monitor is confirmed here first.
    fn keep_at_shutdown(&mut self) -> bool {
        if self.lease.is_none() && !matches!(self.ledger.enabled(), Ok(true)) {
            return false;
        }
        let deadline = Instant::now() + self.presence_confirm;
        loop {
            let Ok(all) = self.backend.outputs() else {
                return false;
            };
            let now = Instant::now();
            self.observe(&all, now);
            if !Self::only_display(&all) {
                return false;
            }
            if self.settled(true, now) || now >= deadline {
                return true;
            }
            self.backend.pause(Duration::from_millis(250));
        }
    }

    /// The agent stops. Removes the display of this application, unless it
    /// is the only display.
    pub fn shutdown(&mut self) {
        if self.keep_at_shutdown() {
            // Stays recorded: the next start takes it over, or removes it if
            // a monitor appeared meanwhile.
            tracing::info!("keeping the virtual display at shutdown: it is the only display");
            self.lease = None;
            return;
        }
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
        mode: Option<DisplayMode>,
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
                let s = m.request_in(&client, session, mode, Instant::now());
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
    queue: tokio::sync::mpsc::Sender<(u64, Option<DisplayMode>)>,
    worker: tokio::task::JoinHandle<()>,
}

static SESSIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl SessionRequests {
    pub fn new(vd: Arc<VirtualDisplays>, client: String) -> Self {
        use std::sync::atomic::Ordering;
        let session = SESSIONS.fetch_add(1, Ordering::SeqCst);
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (queue, mut rx) = tokio::sync::mpsc::channel::<(u64, Option<DisplayMode>)>(QUEUE);
        let control = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = {
            let (vd, client, epoch, control) = (vd.clone(), client.clone(), epoch.clone(), control.clone());
            tokio::spawn(async move {
                while let Some((at, mode)) = rx.recv().await {
                    if epoch.load(Ordering::SeqCst) != at {
                        vd.refuse(&client, mode);
                        continue;
                    }
                    vd.request_at(client.clone(), session, mode, epoch.clone(), at, control.clone()).await;
                }
            })
        };
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        Self { vd, client, session, epoch, closed, control, queue, worker }
    }

    /// Takes back the visitor's display after a reconnect, once its layout
    /// is confirmed. From then on this session's end starts its grace
    /// period, also if the session is cancelled while this runs.
    pub async fn resume(&self) -> Option<VirtualDisplayStatus> {
        self.vd
            .resume_in(self.client.clone(), self.session, self.closed.clone(), self.control.clone())
            .await
    }

    /// Queues a request of the visitor, who has control right now. False if
    /// too many are waiting.
    pub fn submit(&self, mode: Option<DisplayMode>) -> bool {
        let at = self.epoch.load(std::sync::atomic::Ordering::SeqCst);
        if self.queue.try_send((at, mode)).is_err() {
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
