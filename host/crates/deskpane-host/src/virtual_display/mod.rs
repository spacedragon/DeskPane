//! A virtual display for the visitor with control. It takes the place of the
//! other displays while the visit lasts, extends the desktop next to them, or
//! mirrors the main display.
//!
//! The Host adds one display to the console session, streams it and removes
//! it again. It only ever enables, changes and disables the display adapter
//! that DeskPane installed itself, see `docs/virtual-display.md`. Taking the
//! place of other displays or mirroring changes them for the visit. How they
//! were is recorded first, and put back before the virtual display goes, also
//! by the next run after a crash. What Windows or the user does to the
//! displays meanwhile, the Host follows and reports, and never undoes.
//!
//! The display is found again by its adapter, never by its `DISPLAYn` name,
//! which Windows renumbers when the display reappears. The requested mode is
//! restored when Windows resets it while the display does not mirror.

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
use serde::{Deserialize, Serialize};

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
    pub const BUSY: &str = "deskpane:vd_busy";
    /// Removing the display failed; it is retried and can be removed again.
    pub const CLEANUP_PENDING: &str = "deskpane:vd_cleanup_pending";
    /// Not removed: it is the only display, and removing it would leave the
    /// computer without any.
    pub const ONLY_DISPLAY: &str = "deskpane:vd_only_display";
    /// The original primary could not be identified or turned off safely.
    pub const REPLACE_UNAVAILABLE: &str = "deskpane:vd_replace_unavailable";
    /// Windows could not mirror the main display, so the display extends the
    /// desktop instead.
    pub const MIRROR_UNAVAILABLE: &str = "deskpane:vd_mirror_unavailable";
    /// Other displays are not back as they were before the visit. The virtual
    /// display stays, so that there is a picture, and the Host tries again.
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
/// How long no display may be seen before the Host says that there is none. A
/// monitor that was woken up needs a few seconds to report itself again.
pub const SETTLE: Duration = Duration::from_secs(5);
const LOOK_INTERVAL: Duration = Duration::from_millis(500);
/// Without a clear answer by then, the Host says nothing.
const LOOK_LIMIT: Duration = Duration::from_secs(30);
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// A display as it was before the visit changed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDisplay {
    pub output: Output,
    /// What else the backend needs to put it back, such as its signal.
    #[serde(default)]
    pub native: serde_json::Value,
}

/// The displays the visit changed. Recorded before anything changes, so that
/// a crash or a restart in between still puts them back. Nothing of this is
/// ever saved to the display database of Windows, which keeps the user's own
/// layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    /// The layout being applied, including temporary protection during mode recovery.
    pub layout: VirtualDisplayLayout,
    pub displays: Vec<SavedDisplay>,
    /// The other displays right after the change. Whoever changes one later
    /// is right. Absent while the change was not finished.
    #[serde(default)]
    pub applied: Option<Vec<Output>>,
    /// The last incomplete restore, used only to recognize subsequent edits.
    /// Unlike `applied`, this never commits a pending layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Vec<Output>>,
    /// If all readbacks failed, save the first usable layout even after a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_observation: bool,
    /// Last confirmed independent extension. Its name and size can change
    /// between physical readbacks, including while a retry is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_extension_id: Option<String>,
    /// Windows may reuse a source name while resetting its resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_extension_size: Option<(u32, u32)>,
}

/// How to end the change that a `Saved` describes.
#[derive(Debug, PartialEq, Eq)]
enum Restore {
    /// The user or Windows arranged the displays since, or nothing changed.
    Leave,
    Put(Vec<SavedDisplay>),
    /// New monitors must be included in any restore.
    TopologyChanged,
}

/// Which layout to check after the last virtual mode change.
#[derive(PartialEq, Eq)]
enum Restored {
    Original,
    Current,
}

impl Saved {
    fn observe(&mut self, all: &[Output]) {
        self.awaiting_observation = false;
        self.fallback = Some(others(all).cloned().collect());
        let extension = all.iter().find(|o| o.ours && !o.primary && !o.cloned);
        self.fallback_extension_id = extension.map(|o| o.id.clone());
        self.fallback_extension_size = extension.map(|o| (o.width, o.height));
    }

    /// Track the virtual source without absorbing edits to the physical displays.
    fn update_extension(&mut self, all: &[Output]) -> bool {
        let Some(previous) = &self.fallback else { return false };
        let Some(found) = all.iter().find(|o| o.ours && !o.cloned) else { return false };
        let size = (found.width, found.height);
        let unchanged = self.fallback_extension_id.as_ref() == Some(&found.id)
            && self.fallback_extension_size == Some(size);
        let physical_primary = others(all).any(|o| o.primary);
        if !found.primary && physical_primary && !unchanged {
            self.fallback_extension_id = Some(found.id.clone());
            self.fallback_extension_size = Some(size);
        } else if found.primary && !physical_primary && unchanged && previous.iter().any(|before| {
            before.primary && others(all).any(|o| o.device_path == before.device_path)
        }) {
            // We saw the same source become primary before any mode reset.
            // A later resize cannot turn that choice into a driver restart.
            self.fallback_extension_id = None;
            self.fallback_extension_size = None;
        } else {
            return false;
        }
        true
    }

    fn clear_observation(&mut self) {
        self.awaiting_observation = false;
        self.fallback = None;
        self.fallback_extension_id = None;
        self.fallback_extension_size = None;
    }

    fn primaries(&self) -> impl Iterator<Item = &Output> {
        self.displays.iter().map(|d| &d.output).filter(|o| o.primary)
    }

    fn primary_path(&self) -> Option<&str> {
        let mut primary = self.primaries();
        let path = primary.next()?.device_path.as_str();
        (!path.is_empty() && primary.next().is_none()).then_some(path)
    }

    /// During activation Windows can promote our display and move the old
    /// primary. Only the original snapshot identifies which output must go.
    fn replaced(&self, ours: &Output, all: &[Output], before_resize: Option<&[Output]>) -> bool {
        let Some(path) = self.primary_path() else { return false };
        ours.primary
            && !ours.cloned
            && (ours.x, ours.y) == (0, 0)
            && all.iter().filter(|o| !o.ours).all(|o| o.is_monitor() && !o.device_path.eq_ignore_ascii_case(path))
            && match before_resize {
                Some(before) => placements(before) == placements(all),
                None => self.displays.iter()
                    .filter(|d| !d.output.primary)
                    .all(|d| others(all).any(|o| o.placement() == d.output.placement())),
            }
    }

    /// `all` is what Windows shows now, `connected` the monitors it could.
    fn plan(&self, all: &[Output], connected: &[String]) -> Restore {
        // Extend protects a mode change only while it is pending. Once the
        // restored positions are recorded, only ledger cleanup remains.
        if self.layout == VirtualDisplayLayout::Extend && self.applied.is_some() {
            return Restore::Leave;
        }
        let shown: Vec<&Output> = others(all).collect();
        let find = |path: &str| shown.iter().find(|o| o.device_path == path).map(|o| o.placement());
        let is_connected = |d: &&SavedDisplay| connected.contains(&d.output.device_path);
        // A pending operation may already match after merging later edits.
        if (self.applied.is_none() || self.fallback.is_some())
            && self.displays.iter().all(|d| find(&d.output.device_path) == Some(d.output.placement()))
        {
            return Restore::Leave;
        }
        let touched = match self.fallback.as_ref().or(self.applied.as_ref()) {
            None => false,
            // A monitor that was unplugged is not a decision about the rest.
            Some(applied) => self.displays.iter().filter(is_connected).any(|d| {
                let path = &d.output.device_path;
                let then = applied.iter().find(|o| o.device_path == *path).map(Output::placement);
                find(path) != then
            }),
        };
        if touched && !shown.is_empty() {
            return Restore::Leave;
        }
        if self.has_additions(all) {
            return Restore::TopologyChanged;
        }
        let still = self.remaining(connected);
        if still.is_empty() {
            return if connected.is_empty() { Restore::Leave } else { Restore::TopologyChanged };
        }
        Restore::Put(still)
    }

    fn has_additions(&self, all: &[Output]) -> bool {
        others(all).any(|o| self.displays.iter().all(|d| d.output.device_path != o.device_path))
    }

    /// Use the same origin for planning and checking a partial reconnect.
    fn remaining(&self, connected: &[String]) -> Vec<SavedDisplay> {
        let mut still: Vec<_> = self.displays.iter()
            .filter(|d| connected.contains(&d.output.device_path))
            .cloned()
            .collect();
        // Windows needs a display at the origin, the main one. If that one is
        // gone, the first of the others takes its place.
        if !still.is_empty() && !still.iter().any(|d| (d.output.x, d.output.y) == (0, 0)) {
            let (x, y) = (still[0].output.x, still[0].output.y);
            for o in still.iter_mut().map(|d| &mut d.output) {
                (o.x, o.y) = (o.x - x, o.y - y);
                o.primary = (o.x, o.y) == (0, 0);
            }
        }
        still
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
    /// Changes the mode of a display that is not DeskPane's, to mirror it.
    /// Not saved for later. Only called with the display recorded.
    fn set_main_mode(&mut self, id: &str, mode: DisplayMode) -> Result<(), Failure>;
    /// Turns the other displays off (`Replace`), lets DeskPane's display show
    /// the main display (`Mirror`, once both have the same size), or gives it
    /// its own part of the desktop to the right of the others (`Extend`).
    /// Windows gets every mode and may adjust none, and nothing is saved for
    /// later. Success only means that Windows accepted it: callers read back.
    /// For ReplaceOnly the recorded monitor path is the sole removal target.
    fn set_layout(&mut self, layout: VirtualDisplayLayout, primary: Option<&str>) -> Result<(), Failure>;
    /// The device paths of all monitors Windows could show, on or off,
    /// without DeskPane's.
    fn connected(&mut self) -> Result<Vec<String>, Failure>;
    /// The other displays on the desktop, with all it takes to put them back.
    fn capture(&mut self) -> Result<Vec<SavedDisplay>, Failure>;
    /// Shows exactly `displays` as they were, and DeskPane's display to their
    /// right if `keep` and it is on the desktop. Callers read back.
    fn restore(&mut self, displays: &[SavedDisplay], keep: bool) -> Result<(), Failure>;
    /// Lets Windows apply the layout the user last saved for the monitors
    /// that are connected.
    fn restore_database(&mut self) -> Result<(), Failure>;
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
    /// `false` also forgets what `save` stored.
    fn record(&mut self, enabled: bool) -> io::Result<()>;
    /// The other displays as they were before the visit changed them.
    fn saved(&mut self) -> io::Result<Option<Saved>>;
    /// On disk when it returns: what it describes changes right afterwards.
    fn save(&mut self, saved: Option<&Saved>) -> io::Result<()>;
}

/// `virtual_display.json` in the protected state directory of the service.
pub struct FileLedger(pub PathBuf);

impl FileLedger {
    fn read(&self) -> io::Result<Option<serde_json::Value>> {
        match std::fs::read(&self.0) {
            Ok(b) => serde_json::from_slice(&b).map(Some).map_err(io::Error::other),
            // Never written: no display was ever started.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn write(&self, enabled: bool, saved: Option<&Saved>) -> io::Result<()> {
        use std::io::Write;
        let mut v = serde_json::json!({ "enabled": enabled });
        if let Some(saved) = saved {
            v["saved"] = serde_json::to_value(saved).map_err(io::Error::other)?;
        }
        let tmp = self.0.with_extension("json.tmp");
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(v.to_string().as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(tmp, &self.0)
    }
}

impl Ledger for FileLedger {
    fn enabled(&mut self) -> io::Result<bool> {
        match self.read()? {
            None => Ok(false),
            Some(v) => v["enabled"]
                .as_bool()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no enabled field")),
        }
    }

    fn record(&mut self, enabled: bool) -> io::Result<()> {
        // An unreadable record is rewritten; there is nothing left to keep.
        let saved = if enabled { self.saved().unwrap_or_default() } else { None };
        self.write(enabled, saved.as_ref())
    }

    fn saved(&mut self) -> io::Result<Option<Saved>> {
        match self.read()?.and_then(|mut v| v.get_mut("saved").map(serde_json::Value::take)) {
            None => Ok(None),
            Some(v) => serde_json::from_value(v).map_err(io::Error::other),
        }
    }

    fn save(&mut self, saved: Option<&Saved>) -> io::Result<()> {
        let enabled = self.enabled()?;
        self.write(enabled, saved)
    }
}

/// Whether the display is on, and the displays it changed.
#[derive(Default)]
pub struct MemoryLedger(pub bool, pub Option<Saved>);

impl Ledger for MemoryLedger {
    fn enabled(&mut self) -> io::Result<bool> {
        Ok(self.0)
    }

    fn record(&mut self, enabled: bool) -> io::Result<()> {
        self.0 = enabled;
        if !enabled {
            self.1 = None;
        }
        Ok(())
    }

    fn saved(&mut self) -> io::Result<Option<Saved>> {
        Ok(self.1.clone())
    }

    fn save(&mut self, saved: Option<&Saved>) -> io::Result<()> {
        self.1 = saved.cloned();
        Ok(())
    }
}

struct Lease {
    client: String,
    desired: DisplayMode,
    /// A failed replacement can leave an extension at the negotiated mirror
    /// mode. Keep the original request for status and reconcile to this mode.
    rollback_mode: Option<DisplayMode>,
    requested_layout: VirtualDisplayLayout,
    output: Output,
    /// No other monitor at the last reading, on or off.
    alone: bool,
    /// How the display was part of the desktop at the last reading.
    layout: VirtualDisplayLayout,
    /// Why it is not in the layout the visitor chose.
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
    fn recovery_mode(&self) -> DisplayMode {
        self.rollback_mode.unwrap_or(self.desired)
    }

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

/// No desktop changes remain. Only these ledger operations may be retried.
enum LedgerCleanup {
    Checkpoint(Saved),
    Clear,
}

pub struct Manager {
    backend: Box<dyn Backend>,
    ledger: Box<dyn Ledger>,
    /// Valid only while a queued request holds the manager lock.
    request: Option<RequestState>,
    lease: Option<Lease>,
    /// The other displays as they were, while they are changed for the visit.
    /// The same as in the ledger, which gets it first.
    saved: Option<Saved>,
    /// Retry a failed observation even if the extension stops changing.
    observation_write_pending: bool,
    /// The desktop is restored. Only the stale ledger entry needs removal.
    clear_pending: Option<LedgerCleanup>,
    /// Putting the other displays back failed while the visit goes on: tried
    /// again at this time.
    restore_retry: Option<Instant>,
    /// A removal failed: the ledger still holds the display, and it is
    /// tried again at this time.
    cleanup_retry: Option<Instant>,
    pub grace: Duration,
    pub appear_timeout: Duration,
    pub settle: Duration,
}

fn status(state: VirtualDisplayState, reason: Option<&str>) -> VirtualDisplayStatus {
    VirtualDisplayStatus {
        state,
        requested: None,
        requested_layout: None,
        actual: None,
        display_id: None,
        reason: reason.map(str::to_owned),
        modes: Vec::new(),
        layout: None,
        alone: false,
    }
}

/// The other displays Windows shows.
fn others(all: &[Output]) -> impl Iterator<Item = &Output> {
    all.iter().filter(|o| !o.ours && o.is_monitor())
}

/// Whether `all` contains no active monitor other than DeskPane's virtual display.
pub fn alone(all: &[Output]) -> bool {
    others(all).next().is_none()
}

/// The other displays as the user sees them, in a fixed order.
pub(crate) fn placements(all: &[Output]) -> Vec<Placement<'_>> {
    let mut p: Vec<_> = others(all).map(Output::placement).collect();
    p.sort();
    p
}

impl Manager {
    pub fn new(backend: Box<dyn Backend>, ledger: Box<dyn Ledger>) -> Self {
        Self {
            backend,
            ledger,
            request: None,
            lease: None,
            saved: None,
            observation_write_pending: false,
            clear_pending: None,
            restore_retry: None,
            cleanup_retry: None,
            grace: GRACE,
            appear_timeout: APPEAR_TIMEOUT,
            settle: SETTLE,
        }
    }

    /// A backend read or write may block while the visitor loses control.
    /// Check again before each new change. Rollback and teardown must still run.
    fn check_control(&self) -> Result<(), Failure> {
        if self.request.as_ref().is_some_and(|r| !r.valid()) {
            return Err(Failure::new(reason::CONTROLLER_ONLY, "display control ended"));
        }
        Ok(())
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
            // Also if it was turned on outside DeskPane: a request takes over.
            Ok(Adapter::Disabled | Adapter::Enabled) => status(VirtualDisplayState::Off, None),
            Err(f) => status(VirtualDisplayState::Unavailable, Some(f.reason)),
        }
    }

    /// What to tell `client` if one fresh reading shows no display at all:
    /// no monitor on or off, real or of another program, only at most the
    /// placeholder of Windows. `None` if there is a display.
    pub fn without_display(&mut self, client: &str) -> Result<Option<VirtualDisplayStatus>, Failure> {
        let all = self.poll_outputs()?;
        if !alone(&all) || !self.backend.connected()?.is_empty() {
            return Ok(None);
        }
        let mut s = match &self.lease {
            // Its visitor left, as there is one at a time. It goes within a
            // minute unless the next one takes it over.
            Some(lease) if lease.client != client => status(VirtualDisplayState::Off, None),
            None if !all.iter().any(|o| o.ours) => self.current(),
            _ => return Ok(None),
        };
        s.alone = true;
        Ok(Some(s))
    }

    /// The display as Windows showed it at the last reading. One that Windows
    /// took off the desktop is reported without an ID until it is back.
    fn active(&self, lease: &Lease) -> VirtualDisplayStatus {
        let shown = lease.missing_since.is_none();
        VirtualDisplayStatus {
            state: VirtualDisplayState::Active,
            requested: Some(lease.desired),
            requested_layout: Some(lease.requested_layout),
            actual: shown.then(|| lease.output.actual()),
            display_id: shown.then(|| lease.output.id.clone()),
            reason: if shown { lease.note.map(str::to_owned) } else { Some(reason::DETACHED.to_owned()) },
            modes: Vec::new(),
            layout: shown.then_some(lease.layout),
            alone: lease.alone,
        }
    }

    /// A removal that failed and is retried: the display, if Windows still
    /// shows it, so its visitor can ask to remove it again.
    fn pending(&mut self) -> VirtualDisplayStatus {
        let why = if self.saved.is_some() { reason::RESTORE_FAILED } else { reason::CLEANUP_PENDING };
        let mut s = status(VirtualDisplayState::Failed, Some(why));
        if let Ok(Some(o)) = self.poll_outputs().map(|all| all.into_iter().find(|o| o.ours)) {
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
            // Displays that are off for the visit come back first, so only a
            // Host without any other monitor would be left without a picture.
            let shown = self.poll_outputs().unwrap_or_default();
            let only = shown.iter().any(|o| o.ours) && self.alone(&shown);
            if let Some(lease) = &self.lease {
                if only {
                    tracing::info!("not removing the virtual display: it is the only display");
                    let mut s = self.active(lease);
                    s.state = VirtualDisplayState::Failed;
                    s.reason = Some(reason::ONLY_DISPLAY.to_owned());
                    return s;
                }
            }
            if self.check_control().is_err() {
                return status(VirtualDisplayState::Failed, Some(reason::CONTROLLER_ONLY));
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
                    None if self.cleanup_retry.is_some() => {
                        // Keep the cleanup reason and visible display, but
                        // identify the start that failed, unlike a tick.
                        let mut pending = self.pending();
                        pending.requested = Some(mode);
                        return pending;
                    }
                    None => status(VirtualDisplayState::Failed, None),
                };
                s.reason = Some(f.reason.to_owned());
                s.requested = Some(mode);
                s.modes = modes;
                s
            }
        }
    }

    fn capture_topology(&mut self, layout: VirtualDisplayLayout) -> Result<Saved, Failure> {
        let all = self.backend.outputs()?;
        let saved = Saved {
            layout,
            displays: self.backend.capture()?,
            applied: None,
            fallback: None,
            awaiting_observation: false,
            fallback_extension_id: None,
            fallback_extension_size: None,
        };
        // A cloned source has one primary path per target. Extending keeps
        // them all, but replacement must identify exactly one to detach.
        let primary_known = if layout == VirtualDisplayLayout::Extend {
            saved.primaries().next().is_some()
        } else {
            saved.primary_path().is_some()
        };
        let valid = primary_known
            && saved.displays.len() == all.iter().filter(|o| !o.ours).count()
            && saved.displays.iter().all(|d| {
                let mut matches = others(&all).filter(|o| o.device_path.eq_ignore_ascii_case(&d.output.device_path));
                matches.next().is_some_and(|o| o.placement() == d.output.placement()) && matches.next().is_none()
            });
        tracing::info!(
            valid, displays = saved.displays.len(), ours_primary = all.iter().any(|o| o.ours && o.primary),
            "virtual display original primary snapshot"
        );
        if !valid {
            return Err(Failure::new(reason::REPLACE_UNAVAILABLE, "cannot identify the original primary"));
        }
        Ok(saved)
    }

    fn record_topology(&mut self, saved: Saved) -> Result<(), Failure> {
        self.check_control()?;
        self.ledger.save(Some(&saved))
            .map_err(|_| Failure::new(reason::REPLACE_UNAVAILABLE, "cannot save the original layout"))?;
        self.saved = Some(saved);
        Ok(())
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
                // The backend only reports an adapter with DeskPane's mark and
                // record as enabled. Whoever turned it on, it is DeskPane's to
                // use and to turn off; refusing would leave the user stuck.
                Adapter::Enabled if !recorded => {
                    tracing::info!("taking over DeskPane's adapter, which was turned on outside DeskPane");
                }
                Adapter::Enabled | Adapter::Disabled => {}
            }
        }
        let created = !existing;
        let fresh_replace = created && layout == VirtualDisplayLayout::ReplaceOnly;
        if created {
            // Even enabling the adapter can change which monitor is primary.
            let original = if fresh_replace {
                if self.cleanup_retry.is_some() {
                    return Err(plain(Failure::new(reason::CLEANUP_PENDING, "previous cleanup pending")));
                }
                Some(self.capture_topology(VirtualDisplayLayout::ReplaceOnly).map_err(plain)?)
            } else {
                None
            };
            // Recorded first, so a crash in between still cleans up.
            self.check_control().map_err(plain)?;
            self.ledger.record(true).map_err(|e| plain(e.into()))?;
            let ready = original.map_or(Ok(()), |saved| self.record_topology(saved));
            if let Err(f) = ready.and_then(|()| self.check_control()) {
                // No start was attempted, so undo only our own record.
                if !recorded {
                    self.ledger.record(false).map_err(|e| plain(e.into()))?;
                    self.saved = None;
                }
                return Err(plain(f));
            }
            if let Err(f) = self.backend.set_enabled(true) {
                self.teardown_or_retry();
                return Err(plain(f));
            }
        }
        let mut offered = Vec::new();
        let mut before_resize = None;
        let arranged = self.arrange(mode, layout, &mut offered, fresh_replace, &mut before_resize);
        let undo = |this: &mut Self, mut f: Failure, modes: Vec<DisplayMode>| {
            if created {
                this.teardown_or_retry();
            } else if this.lease.is_some() && this.restore_retry.is_none()
                && this.saved.as_ref().is_some_and(|s| s.applied.is_none())
            {
                if let Err(rf) = this.retry_restore() {
                    this.restore_retry = Some(now + CLEANUP_RETRY);
                    f = Failure::new(reason::RESTORE_FAILED, rf.detail);
                }
            }
            if this.lease.is_some() {
                // Report what survived the rollback, including a renamed or
                // detached output, without replacing the previous lease.
                let all = this.poll_outputs().unwrap_or_default();
                this.follow(&all, now);
            }
            (f, modes)
        };
        let note = match arranged {
            Ok(note) => note,
            Err(f) => return Err(undo(self, f, offered)),
        };
        // One fresh reading decides what is reported.
        let all = match self.backend.outputs() {
            Ok(all) => all,
            Err(f) => return Err(undo(self, f, offered)),
        };
        let found = all.iter().find(|o| o.ours).cloned();
        let output = match found {
            Some(o) => o,
            None => {
                let f = Failure::new(reason::MODE_FAILED, "the display disappeared after the change");
                return Err(undo(self, f, offered));
            }
        };
        if layout == VirtualDisplayLayout::ReplaceOnly {
            let valid = self.saved.as_ref().is_some_and(|s| {
                s.layout == layout && s.replaced(&output, &all, before_resize.as_deref())
            });
            tracing::info!(valid, displays = all.len(), ours_primary = output.primary, "virtual display final replacement check");
            if !valid {
                return Err(undo(self, Failure::new(reason::REPLACE_UNAVAILABLE, "final replacement check failed"), offered));
            }
        }
        if !output.cloned && !output.actual().matches(&mode) {
            let f = Failure::new(reason::MODE_FAILED, format!("read back {:?}", output.actual()));
            return Err(undo(self, f, offered));
        }
        if let Some(previous) = self.lease.as_ref().filter(|l| l.client != client) {
            tracing::info!(from = %previous.client, to = %client, "virtual display handed to the new controller");
        }
        let requested_layout = layout;
        let (alone, layout) = (self.alone(&all), self.layout_of(&output, &all));
        if let Err(f) = self.check_control() {
            return Err(undo(self, f, offered));
        }
        // Keep the crash record pending through the final layout, mode and
        // control checks. Only a committed layout can identify later edits.
        if let Some(pending) = self.saved.as_ref().filter(|s| {
            self.restore_retry.is_none() && s.layout == layout && s.applied.is_none()
        }) {
            let mut committed = pending.clone();
            committed.applied = Some(others(&all).cloned().collect());
            if let Err(e) = self.ledger.save(Some(&committed)) {
                let reason = if layout == VirtualDisplayLayout::ReplaceOnly {
                    reason::REPLACE_UNAVAILABLE
                } else {
                    reason::FAILED
                };
                return Err(undo(self, Failure::new(reason, e.to_string()), offered));
            }
            self.saved = Some(committed);
        }
        self.lease = Some(Lease {
            client: client.to_owned(),
            desired: mode,
            rollback_mode: None,
            requested_layout,
            alone,
            layout,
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

    /// No monitor besides DeskPane's display, on or off: there is no display
    /// to take the place of or to mirror, and removing it would leave none.
    fn alone(&mut self, all: &[Output]) -> bool {
        others(all).next().is_none() && self.backend.connected().is_ok_and(|c| c.is_empty())
    }

    /// How `ours` is part of the desktop that `all` describes.
    fn layout_of(&self, ours: &Output, all: &[Output]) -> VirtualDisplayLayout {
        if ours.cloned {
            return VirtualDisplayLayout::Mirror;
        }
        if let Some(saved) = self.saved.as_ref().filter(|s| {
            matches!(s.layout, VirtualDisplayLayout::Replace | VirtualDisplayLayout::ReplaceOnly)
        }) {
            let saved_primary = saved.displays.iter().find(|d| d.output.primary).map(|d| d.output.device_path.as_str());
            let primary_off = match saved_primary {
                Some(path) => others(all).all(|o| o.device_path != path),
                None => others(all).next().is_none(),
            };
            if primary_off {
                return saved.layout;
            }
        }
        VirtualDisplayLayout::Extend
    }

    /// True if the main display supports the requested mode exactly.
    fn primary_supports_exact(&mut self, main: &Output, wanted: DisplayMode) -> bool {
        if main.actual().matches(&wanted) {
            return true;
        }
        self.backend
            .modes(&main.id)
            .is_ok_and(|modes| modes.iter().any(|m| m.validate().is_ok() && *m == wanted))
    }

    /// Puts the display in `mode` and `layout`.
    ///
    /// - `Replace` (default): mirrors the original primary if it supports the
    ///   exact requested mode and Windows accepts it cleanly; otherwise
    ///   temporarily turns off the original primary and runs the virtual
    ///   display as main at the exact requested mode. Never silently downgrades
    ///   or switches to `Extend`.
    /// - `ReplaceOnly`: always temporarily turns off the original primary.
    /// - `Mirror`: explicitly mirrors the main display (closest shared mode),
    ///   falling back to `Extend` with `MIRROR_UNAVAILABLE` if impossible.
    /// - `Extend`: extends the desktop beside existing displays.
    ///
    /// `offered` gets the modes of the display.
    fn arrange(
        &mut self,
        mode: DisplayMode,
        layout: VirtualDisplayLayout,
        offered: &mut Vec<DisplayMode>,
        fresh_replace: bool,
        before_resize: &mut Option<Vec<Output>>,
    ) -> Result<Option<&'static str>, Failure> {
        use VirtualDisplayLayout::{Extend, Mirror, Replace, ReplaceOnly};
        // A partially restored layout can already look like the new request.
        // Finish the previous rollback before taking any fast path.
        if self.restore_retry.is_some() {
            self.retry_restore().map_err(|f| Failure::new(reason::RESTORE_FAILED, f.detail))?;
        }
        let ours = self.wait_for_output()?;
        let all = self.backend.outputs()?;
        *offered = self.backend.modes(&ours.id).unwrap_or_default();
        let mut note = None;
        let mut want = if layout != ReplaceOnly && self.alone(&all) { Extend } else { layout };
        let now = self.layout_of(&ours, &all);

        if want == Mirror && now == Mirror && self.lease.as_ref().is_some_and(|l| l.desired == mode) {
            return Ok(None);
        }
        if want == Replace && now == Replace
            && offered.contains(&mode)
            && self.lease.as_ref().is_some_and(|l| l.desired == mode)
        {
            return Ok(None);
        }
        if !fresh_replace && want == ReplaceOnly && now == ReplaceOnly && offered.contains(&mode) {
            // Secondary displays may have moved or left since activation.
            // Keep this operation's baseline separate from the recovery record.
            *before_resize = Some(all);
            if !ours.actual().matches(&mode) {
                self.set_own_mode(mode)?;
            }
            return Ok(None);
        }

        // A mode that is not possible is refused before anything changes.
        let restart = want != Mirror && self.offer(mode, offered)?;
        // A fresh replacement already recorded the original layout. Keep
        // that snapshot across any driver restart needed to add a mode.
        if fresh_replace {
            self.unmirror()?;
        } else {
            // Only a live mirror negotiates a different mode. A restarted
            // extension can temporarily show the driver's default mode.
            if let Some(lease) = self.lease.as_mut().filter(|_| ours.cloned) {
                let previous = offered.iter().copied().find(|m| ours.actual().matches(m))
                    .unwrap_or_else(|| lease.recovery_mode());
                lease.rollback_mode = Some(previous);
            }
            self.extend()?;
            if want == ReplaceOnly {
                let saved = self.capture_topology(ReplaceOnly)?;
                self.record_topology(saved)?;
            } else if want == Extend && self.lease.is_some() && !self.ours()?.primary {
                // Resizing an existing extension can also promote our display.
                // Protect the current desktop, including the user's edits.
                let saved = self.capture_topology(Extend)?;
                self.record_topology(saved)?;
            }
        }
        if restart {
            self.restart(offered)?;
        }

        if want == Extend {
            let changed = self.set_own_mode(mode);
            if self.saved.is_some() {
                if changed.is_err() {
                    // The virtual output may have vanished. Restore only the
                    // physical layout and preserve the original mode error.
                    self.restore_physical(None)?;
                    self.clear_restored()?;
                } else {
                    self.extend()?;
                }
            }
            changed?;
            return Ok(None);
        }

        if want == Replace {
            self.set_own_mode(mode)?;
            let all = self.backend.outputs()?;
            let can_mirror = others(&all)
                .find(|o| o.primary)
                .cloned()
                .is_some_and(|main| self.primary_supports_exact(&main, mode));
            if can_mirror {
                match self.take_over(Mirror, Some(mode)) {
                    Ok(()) => return Ok(None),
                    Err(f) => {
                        // If saving/capturing the original layout failed before any
                        // display changed, abort without falling through to detach.
                        if self.saved.is_none() {
                            tracing::warn!("cannot record original displays for replacement: {}", f.detail);
                            return Err(Failure::new(reason::REPLACE_UNAVAILABLE, f.detail));
                        }
                        tracing::warn!("primary replacement mirror failed, detaching primary instead: {}", f.detail);
                        if let Err(rf) = self.extend() {
                            tracing::error!("cannot restore displays after failed mirror attempt: {}", rf.detail);
                            self.restore_retry = Some(Instant::now() + CLEANUP_RETRY);
                            return Err(Failure::new(reason::RESTORE_FAILED, rf.detail));
                        }
                        if !self.ours()?.actual().matches(&mode) {
                            self.set_own_mode(mode)?;
                        }
                    }
                }
            }
            return match self.take_over(Replace, None) {
                Ok(()) => Ok(None),
                Err(f) => {
                    tracing::warn!("primary replacement detach failed: {}", f.detail);
                    if let Err(rf) = self.extend() {
                        tracing::error!("the other displays are not back: {}", rf.detail);
                        self.restore_retry = Some(Instant::now() + CLEANUP_RETRY);
                        return Err(Failure::new(reason::RESTORE_FAILED, rf.detail));
                    }
                    Err(Failure::new(reason::REPLACE_UNAVAILABLE, f.detail))
                }
            };
        }

        if want == ReplaceOnly {
            self.set_own_mode(mode)?;
            // Let apply undo both the layout and the mode together on failure.
            self.take_over(ReplaceOnly, None)
                .map_err(|f| Failure::new(reason::REPLACE_UNAVAILABLE, f.detail))?;
            return Ok(None);
        }

        // Explicit Mirror: try closest shared mode; fall back to Extend with MIRROR_UNAVAILABLE.
        let mut main = None;
        match self.common_mode(mode, offered) {
            Ok((of_main, own)) => {
                self.set_own_mode(own)?;
                main = Some(of_main);
            }
            Err(f) if self.ours().is_err() => return Err(f),
            Err(f) => {
                tracing::warn!("cannot mirror the main display: {}", f.detail);
                (want, note) = (Extend, Some(reason::MIRROR_UNAVAILABLE));
            }
        }
        if want == Mirror {
            let Err(f) = self.take_over(Mirror, main) else { return Ok(None) };
            tracing::warn!("extending instead: {}", f.detail);
            note = Some(reason::MIRROR_UNAVAILABLE);
            if let Err(f) = self.extend() {
                tracing::error!("the other displays are not back: {}", f.detail);
                self.restore_retry = Some(Instant::now() + CLEANUP_RETRY);
                note = Some(reason::RESTORE_FAILED);
            }
        }
        if !self.ours()?.actual().matches(&mode) {
            if self.offer(mode, offered)? {
                self.restart(offered)?;
            }
            self.set_own_mode(mode)?;
        }
        Ok(note)
    }

    /// Makes sure the driver offers `mode`. True if the adapter must restart
    /// for it.
    fn offer(&mut self, mode: DisplayMode, offered: &[DisplayMode]) -> Result<bool, Failure> {
        if offered.contains(&mode) {
            return Ok(false);
        }
        self.check_control()?;
        match self.backend.add_mode(mode) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(f) => tracing::warn!("cannot add a mode: {}", f.detail),
        }
        Err(Failure::new(reason::MODE_UNSUPPORTED, format!("{mode} is not offered")))
    }

    /// Restarts the adapter so that it offers a mode just added. The other
    /// displays must be on. If the restart fails, the display is gone, also
    /// one of an earlier request.
    fn restart(&mut self, offered: &mut Vec<DisplayMode>) -> Result<(), Failure> {
        tracing::info!("restarting the virtual display to offer a new mode");
        self.check_control()?;
        let restarted = self
            .backend
            .set_enabled(false)
            .and_then(|()| self.check_control())
            .and_then(|()| self.backend.set_enabled(true))
            .and_then(|()| self.wait_for_output());
        match restarted {
            Ok(ours) => {
                *offered = self.backend.modes(&ours.id).unwrap_or_default();
                self.unmirror()
            }
            Err(f) => {
                self.teardown_or_retry();
                Err(f)
            }
        }
    }

    /// Sets the mode of DeskPane's display and checks it.
    fn set_own_mode(&mut self, mode: DisplayMode) -> Result<(), Failure> {
        let id = self.ours()?.id;
        self.check_control()?;
        let protect = self.saved.as_ref().is_some_and(|s| s.layout == VirtualDisplayLayout::Extend && s.applied.is_none());
        self.apply_own_mode(&id, mode, protect)
    }

    fn apply_own_mode(&mut self, id: &str, mode: DisplayMode, protect: bool) -> Result<(), Failure> {
        let failed = |detail: String| Failure::new(reason::MODE_FAILED, detail);
        let changed = self.backend.set_mode(id, mode).map_err(|f| failed(f.detail));
        if !protect && changed.is_err() {
            return changed;
        }
        let after = self.backend.outputs();
        if protect {
            // Even a refused mode change can move the physical monitors.
            // Keep their first observed positions before another output or
            // connection query can fail. The snapshot remains the target.
            match &after {
                Ok(all) => self.record_fallback(all)?,
                Err(_) => self.observe_failed_restore()?,
            }
        }
        changed?;
        let ours = after.as_ref().ok().and_then(|all| all.iter().find(|o| o.ours))
            .ok_or_else(|| failed("the display disappeared after the change".into()))?;
        if !ours.actual().matches(&mode) {
            return Err(failed(format!("read back {:?}", ours.actual())));
        }
        Ok(())
    }

    /// The modes in which the main display and DeskPane's show one picture,
    /// as close to `wanted` as both support. Restarts the adapter if DeskPane
    /// may add the size to its driver configuration.
    fn common_mode(
        &mut self,
        wanted: DisplayMode,
        offered: &mut Vec<DisplayMode>,
    ) -> Result<(DisplayMode, DisplayMode), Failure> {
        let missing = |what: &str| Failure::new(reason::FAILED, what);
        let all = self.backend.outputs()?;
        let main = others(&all).find(|o| o.primary).ok_or_else(|| missing("no main display to mirror"))?;
        let modes = self.backend.modes(&main.id)?;
        let size = |m: &DisplayMode| (m.width, m.height);
        let closest = |fits: &dyn Fn(&DisplayMode) -> bool| {
            let distance = |m: &DisplayMode| {
                let size = m.width.abs_diff(wanted.width) + m.height.abs_diff(wanted.height);
                (size, m.refresh_hz.abs_diff(wanted.refresh_hz))
            };
            modes.iter().filter(|m| m.validate().is_ok() && fits(m)).min_by_key(|m| distance(m)).copied()
        };
        let mut best = closest(&|_| true).ok_or_else(|| missing("the main display lists no mode"))?;
        if !offered.iter().any(|m| size(m) == size(&best)) {
            match self.offer(best, offered) {
                Ok(true) => self.restart(offered)?,
                _ => {
                    best = closest(&|m| offered.iter().any(|o| size(o) == size(m)))
                        .ok_or_else(|| missing("no size that both displays support"))?;
                }
            }
        }
        let own = offered
            .iter()
            .filter(|m| size(m) == size(&best))
            .min_by_key(|m| m.refresh_hz.abs_diff(best.refresh_hz))
            .copied()
            .ok_or_else(|| missing("the new size is not offered after the restart"))?;
        Ok((best, own))
    }

    /// Changes the other displays for the visit: turns them off, or mirrors
    /// the main one in the mode `main`. They are recorded first. On an error
    /// `extend` puts them back.
    fn take_over(&mut self, layout: VirtualDisplayLayout, main: Option<DisplayMode>) -> Result<(), Failure> {
        let before = self.backend.outputs()?;
        let own = self.ours()?.actual();
        if self.saved.is_none() {
            let saved = Saved {
                layout, displays: self.backend.capture()?, applied: None, fallback: None,
                awaiting_observation: false, fallback_extension_id: None, fallback_extension_size: None,
            };
            let recorded = |o: &Output| saved.displays.iter().any(|d| d.output.placement() == o.placement());
            if !others(&before).all(recorded) {
                return Err(Failure::new(reason::FAILED, "a display could not be recorded, so none is changed"));
            }
            self.check_control()?;
            self.ledger.save(Some(&saved))?;
            self.saved = Some(saved);
        }
        if let Some(mode) = main {
            let main = others(&before)
                .find(|o| o.primary)
                .ok_or_else(|| Failure::new(reason::FAILED, "no main display to mirror"))?;
            if !main.actual().matches(&mode) {
                self.check_control()?;
                self.backend.set_main_mode(&main.id, mode)?;
            }
            // Match the verified clone2 sequence: let Windows settle after
            // ChangeDisplaySettingsExW before re-querying virtual-mode-aware paths.
            self.backend.pause(Duration::from_millis(700));
        }
        self.check_control()?;
        let original = self.saved.as_ref().filter(|_| layout == VirtualDisplayLayout::ReplaceOnly);
        self.backend.set_layout(layout, original.and_then(Saved::primary_path))?;
        // Accepted does not mean done: measured, Windows reported success for
        // a mirror and gave both displays another size. Look at once, and again
        // when late changes such as the scale have arrived.
        for wait in [0, 700] {
            self.backend.pause(Duration::from_millis(wait));
            let after = self.backend.outputs()?;
            let ours = after.iter().find(|o| o.ours).filter(|o| (o.width, o.height) == (own.width, own.height));
            let as_asked_mirror = |b: &Output| {
                others(&after).find(|a| a.device_path == b.device_path).is_some_and(|a| {
                    if b.primary {
                        a.primary && (a.width, a.height) == (own.width, own.height)
                    } else {
                        // Windows may move the rest next to it, no more.
                        a.actual() == b.actual() && a.scale == b.scale
                    }
                })
            };
            let as_asked_replace = |b: &Output| {
                if b.primary {
                    others(&after).all(|a| a.device_path != b.device_path)
                } else {
                    others(&after)
                        .find(|a| a.device_path == b.device_path)
                        .is_some_and(|a| a.placement() == b.placement())
                }
            };
            let done = ours.is_some_and(|ours| match layout {
                VirtualDisplayLayout::ReplaceOnly => {
                    ours.actual() == own && original.is_some_and(|s| s.replaced(ours, &after, None))
                }
                VirtualDisplayLayout::Replace => {
                    ours.primary
                        && (ours.x, ours.y) == (0, 0)
                        && ours.actual() == own
                        && others(&before).all(as_asked_replace)
                }
                _ => ours.cloned && others(&before).all(as_asked_mirror),
            });
            if !done {
                return Err(Failure::new(reason::FAILED, "Windows did not apply the requested layout"));
            }
        }
        self.check_control()
    }

    /// Ends whatever the visit changed about the other displays, and gives
    /// DeskPane's display its own part of the desktop.
    fn extend(&mut self) -> Result<(), Failure> {
        self.restore_extension(None)
    }

    /// Only an unfinished replacement owns a mode rollback. Finish clearing
    /// older records before a driver reset can require a fresh snapshot.
    fn retry_restore(&mut self) -> Result<(), Failure> {
        let replacing = self.saved.as_ref().is_some_and(|s| {
            s.layout == VirtualDisplayLayout::ReplaceOnly && s.applied.is_none()
        });
        let mode = self.lease.as_ref().filter(|_| replacing).map(Lease::recovery_mode);
        self.restore_extension(mode)
    }

    /// After physical restoration, only the live lease needs the old mode.
    /// If control is lost, let reconciliation protect the desktop as it
    /// looks when control returns. A restart only has to remove the adapter.
    fn require_rollback_control(&mut self, mode: DisplayMode, observed: &[Output]) -> Result<(), Failure> {
        let controlled = self.request.as_ref().map_or_else(
            || self.lease.as_ref().is_some_and(Lease::controlled),
            RequestState::valid,
        );
        if controlled {
            return Ok(());
        }
        if let Some(lease) = self.lease.as_mut() {
            lease.rollback_mode = Some(mode);
            lease.restores = 0;
        }
        // Keep the observed positions through a transient write failure.
        // The next tick can finish cleanup without replaying the old layout.
        if let Some(mut saved) = self.saved.take() {
            saved.layout = VirtualDisplayLayout::Extend;
            saved.applied = Some(others(observed).cloned().collect());
            saved.clear_observation();
            self.clear_pending = Some(LedgerCleanup::Checkpoint(saved));
            for attempt in 0..3 {
                match self.checkpoint_restored() {
                    Ok(()) => break,
                    Err(f) if attempt == 2 => return Err(f),
                    Err(_) => self.backend.pause(Duration::from_millis(100)),
                }
            }
        }
        Err(Failure::new(reason::CONTROLLER_ONLY, "mode recovery requires control"))
    }

    /// Use the reading that confirmed physical restoration. The virtual
    /// display can disappear or become unreadable on the very next query.
    fn restore_physical(&mut self, rollback_mode: Option<DisplayMode>) -> Result<(Restored, Vec<Output>), Failure> {
        let (restored, observed) = self.give_back(true)?;
        if let Some(mode) = rollback_mode {
            self.require_rollback_control(mode, &observed)?;
        }
        // While a virtual change is still possible this is an edit
        // baseline, not a completed layout. Invalidate it only when the
        // next change is ready to run.
        // When we left a user's layout alone, keep the evidence that it
        // differs from the old target until a fresh snapshot replaces it.
        if self.saved.as_ref().is_some_and(|s| {
            s.applied.is_none() && (restored == Restored::Original || s.fallback.is_none())
        }) {
            self.record_fallback(&observed)?;
        }
        Ok((restored, observed))
    }

    /// Keep the original layout until both the monitors and the previous
    /// video mode have survived the last change made during rollback.
    fn restore_extension(&mut self, rollback_mode: Option<DisplayMode>) -> Result<(), Failure> {
        if self.clear_pending.is_some() {
            return self.clear_restored();
        }
        if self.saved.is_none() {
            self.saved = self.ledger.saved()?;
        }
        let (mut restored, observed) = self.restore_physical(rollback_mode)?;
        self.unmirror()?;
        if let Some(mode) = rollback_mode {
            let mut ours = self.ours()?;
            if !ours.actual().matches(&mode) {
                // Protect the layout just restored or edited, not the earlier
                // database result. Our own mode change must not look like an edit.
                if !ours.primary && self.saved.as_ref().is_some_and(|s| s.fallback.is_some()) {
                    self.require_rollback_control(mode, &observed)?;
                    let snapshot = self.capture_topology(VirtualDisplayLayout::ReplaceOnly)?;
                    // Keep the baseline through the last fallible read.
                    ours = self.ours()?;
                    self.record_topology(snapshot)?;
                }
                // The user may have chosen our extension as primary after
                // the last readback. Retire the superseded target before
                // resizing, so our own mode change cannot revive it.
                if ours.primary && restored == Restored::Current
                    && observed.iter().any(|o| o.ours && o.primary && !o.cloned)
                {
                    self.require_rollback_control(mode, &observed)?;
                    self.clear_restored()?;
                }
                // Control can be revoked during capture, persistence or readback.
                self.require_rollback_control(mode, &observed)?;
                // Even a mode change that fails verification can promote our display.
                let changed = self.apply_own_mode(&ours.id, mode, true);
                restored = self.restore_physical(rollback_mode)?.0;
                changed?;
            }
        }
        if rollback_mode.is_some() || self.saved.as_ref().is_some_and(|s| s.layout == VirtualDisplayLayout::Extend) {
            let all = self.backend.outputs()?;
            let visible = all.iter().any(|o| {
                o.ours && !o.cloned && rollback_mode.is_none_or(|mode| o.actual().matches(&mode))
            });
            if !visible {
                return Err(Failure::new(reason::RESTORE_FAILED, "extension rollback did not settle"));
            }
            if restored == Restored::Original {
                self.verify_restored(&all)?;
            }
        }
        self.clear_restored()
    }

    /// Record the restored extension before clearing an unfinished change.
    /// Keep the same readback through write failures, even if a user moves a
    /// monitor between retries.
    fn checkpoint_restored(&mut self) -> Result<(), Failure> {
        let Some(LedgerCleanup::Checkpoint(saved)) = &mut self.clear_pending else { return Ok(()) };
        if saved.applied.is_none() {
            let all = self.backend.outputs()?;
            saved.layout = VirtualDisplayLayout::Extend;
            saved.clear_observation();
            saved.applied = Some(others(&all).cloned().collect());
        }
        self.ledger.save(Some(saved))?;
        self.clear_pending = Some(LedgerCleanup::Clear);
        Ok(())
    }

    fn clear_restored(&mut self) -> Result<(), Failure> {
        if let Some(saved) = self.saved.take() {
            self.clear_pending = Some(if saved.applied.is_none() {
                LedgerCleanup::Checkpoint(saved)
            } else {
                LedgerCleanup::Clear
            });
        }
        if self.clear_pending.is_some() {
            if let Err(f) = self.checkpoint_restored() {
                tracing::warn!("cannot record restored display positions: {}", f.detail);
            }
            if let Err(e) = self.ledger.save(None) {
                // Close the crash window immediately if both writes failed.
                // A longer outage leaves the checkpoint queued for cleanup.
                for _ in 0..2 {
                    match self.checkpoint_restored() {
                        Ok(()) => break,
                        Err(f) => tracing::warn!("retrying the restored display record failed: {}", f.detail),
                    }
                }
                self.restore_retry = Some(Instant::now() + CLEANUP_RETRY);
                return Err(e.into());
            }
            self.clear_pending = None;
        }
        self.restore_retry = None;
        Ok(())
    }

    fn unmirror(&mut self) -> Result<(), Failure> {
        if self.ours()?.cloned {
            self.check_control()?;
            self.backend.set_layout(VirtualDisplayLayout::Extend, None)?;
            if self.ours()?.cloned {
                return Err(Failure::new(reason::FAILED, "the display still mirrors"));
            }
        }
        Ok(())
    }

    /// A working primary alone does not prove the other monitors kept their
    /// positions, modes and scale. Ignore disconnected targets and new screens.
    fn verify_restored(&mut self, all: &[Output]) -> Result<(), Failure> {
        let Some(saved) = self.saved.as_ref() else { return Ok(()) };
        let matches = |d: &SavedDisplay| others(all).any(|o| o.placement() == d.output.placement());
        if saved.displays.iter().all(matches) {
            return Ok(());
        }
        let connected = self.restored_connections(all)?;
        if self.saved.as_ref().is_some_and(|s| s.remaining(&connected).iter().all(matches)) {
            return Ok(());
        }
        self.record_fallback(all)?;
        Err(Failure::new(reason::RESTORE_FAILED, "the original displays were not fully restored"))
    }

    /// An active-path reading is still a valid baseline if the separate
    /// query for connected monitors fails during a display transition.
    fn restored_connections(&mut self, all: &[Output]) -> Result<Vec<String>, Failure> {
        if let Ok(connected) = self.backend.connected() {
            return Ok(connected);
        }
        self.backend.pause(Duration::from_millis(100));
        self.backend.connected().or_else(|f| {
            self.record_fallback(all)?;
            Err(f)
        })
    }

    /// Retry persistence of the same observation. A fresh reading here
    /// could already include a later edit the next restore must preserve.
    fn record_fallback(&mut self, all: &[Output]) -> Result<(), Failure> {
        if let Some(saved) = self.saved.as_mut() {
            saved.observe(all);
        }
        self.persist_observation()
    }

    fn persist_observation(&mut self) -> Result<(), Failure> {
        if let Some(saved) = self.saved.as_ref() {
            for _ in 0..2 {
                if self.ledger.save(Some(saved)).is_ok() {
                    return Ok(());
                }
                self.backend.pause(Duration::from_millis(100));
            }
            self.ledger.save(Some(saved))?;
        }
        Ok(())
    }

    /// Before the first call, cancellation leaves the observed layout intact.
    /// After any attempt even a refusal can have moved the physical displays.
    fn check_restore_control(&mut self, before: Option<&[Output]>) -> Result<(), Failure> {
        if let Err(f) = self.check_control() {
            if let Some(all) = before {
                self.record_fallback(all)?;
            } else {
                self.observe_failed_restore()?;
            }
            return Err(f);
        }
        Ok(())
    }

    fn observe_failed_restore(&mut self) -> Result<(), Failure> {
        for _ in 0..30 {
            if let Ok(all) = self.backend.outputs() {
                return self.record_fallback(&all);
            }
            self.backend.pause(Duration::from_millis(100));
        }
        self.await_observation()?;
        Err(Failure::new(reason::RESTORE_FAILED, "cannot read displays after restoration"))
    }

    fn await_observation(&mut self) -> Result<(), Failure> {
        if let Some(saved) = self.saved.as_mut() {
            saved.awaiting_observation = true;
        }
        self.persist_observation()
    }

    /// A status poll or reconnect can see the desktop before the next retry.
    /// Keep reporting what is visible even if the ledger is unavailable.
    fn poll_outputs(&mut self) -> Result<Vec<Output>, Failure> {
        let all = self.backend.outputs()?;
        if let Err(f) = self.observe_pending(&all) {
            tracing::warn!("cannot save the first available layout: {}", f.detail);
        }
        Ok(all)
    }

    fn observe_pending(&mut self, all: &[Output]) -> Result<(), Failure> {
        let Some(saved) = self.saved.as_mut() else { return Ok(()) };
        if saved.awaiting_observation {
            saved.observe(all);
        } else if !self.observation_write_pending || saved.fallback.is_none() {
            return Ok(());
        }
        let result = self.persist_observation();
        self.observation_write_pending = result.is_err();
        result
    }

    /// An edit to one secondary after fallback does not settle the others.
    /// Only merge changes to existing secondary outputs. A different primary
    /// or an explicit activation change still takes precedence as a layout.
    fn merge_secondary_edits(&mut self, saved: &mut Saved, all: &[Output], connected: &[String]) -> Result<(), Failure> {
        let Some(previous) = &saved.fallback else { return Ok(()) };
        // Windows can move the physical primary away from the origin when
        // our extension restarts. A user-selected physical primary or an
        // unchanged virtual source must still win over the saved layout.
        // If resize and promotion are first observed together, we cannot
        // distinguish a manual change from a driver reset. Prefer recovery
        // only when the ledger contains evidence of a name or size change.
        let promoted = all.iter().find(|o| o.ours && o.primary && !o.cloned).is_some_and(|o| {
            let renamed = saved.fallback_extension_id.as_ref().is_some_and(|id| *id != o.id);
            let resized = saved.fallback_extension_size.is_some_and(|size| size != (o.width, o.height));
            (renamed || resized) && !others(all).any(|o| o.primary)
        });
        let mut displaced = false;
        let mut edits = Vec::new();
        for (index, display) in saved.displays.iter().enumerate() {
            let path = &display.output.device_path;
            if !connected.contains(path) {
                continue;
            }
            let before = previous.iter().find(|o| o.device_path == *path);
            let now = others(all).find(|o| o.device_path == *path);
            if before.map(Output::placement) == now.map(Output::placement) {
                continue;
            }
            let (Some(before), Some(now)) = (before, now) else { return Ok(()) };
            if promoted && display.output.primary && before.primary && !now.primary {
                // Keep the primary's restore target but continue collecting
                // independent edits to secondary monitors.
                displaced = true;
                continue;
            }
            if display.output.primary || before.primary || now.primary {
                return Ok(());
            }
            edits.push((index, now));
        }
        if edits.is_empty() && !displaced {
            return Ok(());
        }
        let captured = if edits.is_empty() { Vec::new() } else { self.backend.capture()? };
        for (index, now) in edits {
            let current = captured.iter().find(|d| d.output.placement() == now.placement())
                .ok_or_else(|| Failure::new(reason::RESTORE_FAILED, "secondary changed during capture"))?;
            saved.displays[index] = current.clone();
        }
        saved.observe(all);
        self.ledger.save(Some(saved))?;
        self.saved = Some(saved.clone());
        Ok(())
    }

    /// Include each newly active monitor with its current signal and position.
    /// If the combined layout is ambiguous, let Windows select a safe layout.
    fn with_additions(&mut self, saved: &Saved, all: &[Output], connected: &[String]) -> Option<Vec<SavedDisplay>> {
        let mut displays = saved.remaining(connected);
        if displays.is_empty() {
            return None;
        }
        let captured = self.backend.capture().ok()?;
        for new in others(all).filter(|o| saved.displays.iter().all(|d| d.output.device_path != o.device_path)) {
            if new.primary {
                return None;
            }
            let display = captured.iter().find(|d| d.output.placement() == new.placement())?;
            displays.push(display.clone());
        }
        Some(displays)
    }

    /// Puts the other displays back as recorded and checks them. `keep`:
    /// DeskPane's display stays on the desktop. An incomplete restore keeps
    /// the record for retry.
    fn give_back(&mut self, keep: bool) -> Result<(Restored, Vec<Output>), Failure> {
        let Some(saved) = self.saved.as_ref() else { return Ok((Restored::Current, Vec::new())) };
        // A completed extension needs only ledger cleanup on restart. Do
        // not depend on another successful display query to recognize it.
        if !keep && saved.layout == VirtualDisplayLayout::Extend && saved.applied.is_some() {
            return Ok((Restored::Current, Vec::new()));
        }
        let all = self.backend.outputs()?;
        // The connection query can fail even after output reads recover.
        self.observe_pending(&all)?;
        let mut saved = self.saved.clone().expect("pending restore");
        let connected = self.backend.connected()?;
        self.merge_secondary_edits(&mut saved, &all, &connected)?;
        let plan = match saved.plan(&all, &connected) {
            // Rejoin the primary to the live layout, preserving user edits.
            Restore::Leave if saved.layout == VirtualDisplayLayout::ReplaceOnly
                && saved.applied.is_some() && saved.fallback.is_none()
                && saved.primary_path().is_some_and(|path| {
                    connected.iter().any(|p| p.eq_ignore_ascii_case(path))
                        && others(&all).all(|o| !o.primary && !o.device_path.eq_ignore_ascii_case(path))
                }) => {
                    let mut primary = saved.clone();
                    primary.displays.retain(|d| d.output.primary);
                    let target = self.with_additions(&primary, &all, &connected)
                        .ok_or_else(|| Failure::new(reason::RESTORE_FAILED, "cannot capture edited displays"))?;
                    // Keep edits to original monitors durable. Newcomers stay
                    // in the live plan, so a retry still recognizes additions.
                    saved.displays = target.iter().filter(|d| saved.displays.iter()
                        .any(|old| old.output.device_path == d.output.device_path))
                        .cloned().collect();
                    Restore::Put(target)
                }
            plan => plan,
        };
        let changed = plan == Restore::TopologyChanged || saved.has_additions(&all);
        let displays = match plan {
            Restore::Leave => {
                tracing::info!("the other displays stay as they are now");
                let restored = if saved.fallback.is_some() { Restored::Current } else { Restored::Original };
                return Ok((restored, all));
            }
            Restore::Put(displays) => Some(displays),
            Restore::TopologyChanged => self.with_additions(&saved, &all, &connected),
        };
        // Once Windows starts changing outputs, a previous readback can no
        // longer identify user edits. Persist the pending target first so a
        // failed read or write (even followed by a crash) cannot revive it.
        if keep {
            self.check_control()?;
        }
        if saved.fallback.is_some() || (saved.layout == VirtualDisplayLayout::ReplaceOnly && saved.applied.is_some()) {
            saved.applied = None;
            saved.clear_observation();
            self.ledger.save(Some(&saved))?;
            self.saved = Some(saved.clone());
        }
        let mut before = Some(all.as_slice());
        if let Some(displays) = displays {
            let wanted: Vec<Output> = displays.iter().map(|d| d.output.clone()).collect();
            for _ in 0..2 {
                if keep {
                    self.check_restore_control(before.take())?;
                }
                match self.backend.restore(&displays, keep) {
                    Ok(()) => {
                        if let Some(after) = self.settled(&wanted) {
                            return Ok((Restored::Original, after));
                        }
                        tracing::warn!("the other displays are not as before");
                    }
                    Err(f) => tracing::warn!("cannot put the other displays back: {}", f.detail),
                }
            }
        }
        tracing::warn!("using the layout saved in Windows for the other displays");
        let dark = |detail: String| Failure::new(reason::RESTORE_FAILED, detail);
        if keep {
            self.check_restore_control(before)?;
        }
        if let Err(f) = self.backend.restore_database() {
            if keep {
                self.restore_retry = Some(Instant::now() + CLEANUP_RETRY);
            }
            self.observe_failed_restore()?;
            return Err(dark(f.detail));
        }
        let mut last = None;
        for _ in 0..30 {
            let Ok(after) = self.backend.outputs() else {
                self.backend.pause(Duration::from_millis(100));
                continue;
            };
            if others(&after).next().is_some() {
                if changed {
                    // New monitors can make the old coordinates impossible.
                    // Require every remaining original and newcomer to be lit.
                    let connected = self.restored_connections(&after)?;
                    let visible = |o: &Output| !connected.contains(&o.device_path)
                        || others(&after).any(|a| a.device_path == o.device_path);
                    if others(&all).chain(saved.displays.iter().map(|d| &d.output)).all(visible) {
                        return Ok((Restored::Current, after));
                    }
                } else {
                    let result = self.verify_restored(&after);
                    if keep && result.is_err() {
                        self.restore_retry = Some(Instant::now() + CLEANUP_RETRY);
                    }
                    return result.map(|()| (Restored::Original, after));
                }
            }
            last = Some(after);
            self.backend.pause(Duration::from_millis(100));
        }
        if let Some(after) = last {
            self.record_fallback(&after)?;
        } else {
            // Windows accepted the database layout, but we never saw it.
            self.await_observation()?;
        }
        Err(dark("the connected displays did not return".into()))
    }

    /// Waits until the other displays are as `wanted`, their scale included,
    /// which Windows changes a moment after the mode.
    fn settled(&mut self, wanted: &[Output]) -> Option<Vec<Output>> {
        for _ in 0..30 {
            let after = self.backend.outputs().ok().filter(|all| placements(all) == placements(wanted));
            if after.is_some() {
                return after;
            }
            self.backend.pause(Duration::from_millis(100));
        }
        None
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
            self.check_control()?;
            // A new request can see the desktop before a pending cleanup retries.
            let outputs = self.poll_outputs()?;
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
        if self.saved.is_none() && self.clear_pending.is_none() {
            // Left by an earlier run. If it cannot be read, the check after
            // the stop still makes sure that there is a picture.
            self.saved = self.ledger.saved().unwrap_or_default();
        }
        if stop {
            // The others first, so there is a picture at every moment.
            self.give_back(false)?;
            if let Err(e) = self.clear_restored() {
                tracing::warn!("cannot clear the record of the other displays: {}", e.detail);
            }
            let shown = self.backend.outputs().unwrap_or_default();
            self.backend.set_enabled(false)?;
            self.keep_picture(&shown);
        }
        if rewrite {
            self.ledger.record(false)?;
        }
        self.saved = None;
        self.clear_pending = None;
        self.restore_retry = None;
        self.cleanup_retry = None;
        Ok(())
    }

    /// Windows arranges the displays again when the adapter stops. Whatever
    /// it does, a connected monitor must show a picture afterwards.
    fn keep_picture(&mut self, before: &[Output]) {
        if others(before).next().is_some() && self.settled(before).is_some() {
            return;
        }
        let dark = self.backend.outputs().is_ok_and(|all| others(&all).next().is_none());
        if dark && self.backend.connected().is_ok_and(|c| !c.is_empty()) {
            tracing::warn!("no monitor shows a picture, using the layout saved in Windows");
            if let Err(f) = self.backend.restore_database() {
                tracing::error!("no monitor shows a picture: {}", f.detail);
            }
        }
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
        match self.poll_outputs() {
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
        if self.lease.is_none() {
            return false;
        }
        self.follow_extension(all);
        let alone = self.alone(all);
        let layout = all.iter().find(|o| o.ours).map(|o| self.layout_of(o, all));
        let lease = self.lease.as_mut().expect("lease");
        let was = (lease.alone, lease.missing_since.is_some(), lease.layout);
        lease.alone = alone;
        lease.layout = layout.unwrap_or(lease.layout);
        let Some(found) = all.iter().find(|o| o.ours) else {
            lease.missing_since.get_or_insert(now);
            return was != (lease.alone, true, lease.layout);
        };
        if lease.missing_since.take().is_some() {
            lease.restores = 0;
        }
        if found.id != lease.output.id {
            tracing::info!(from = %lease.output.id, to = %found.id, "the virtual display has a new name");
        }
        let changed = was != (lease.alone, false, lease.layout) || *found != lease.output;
        lease.output = found.clone();
        changed
    }

    fn follow_extension(&mut self, all: &[Output]) {
        let Some(saved) = self.saved.as_mut().filter(|s| s.fallback.is_some()) else { return };
        // Retry a failed checkpoint even when the display is now primary.
        if !saved.update_extension(all) && !self.observation_write_pending {
            return;
        }
        let result = self.persist_observation();
        self.observation_write_pending = result.is_err();
        if let Err(f) = result {
            tracing::warn!("cannot save the current extension source: {}", f.detail);
        }
    }

    /// Reapplying a mode after a driver restart can promote the virtual
    /// display. Protect the current desktop, including any recent user edits.
    fn reconcile_mode(&mut self, id: &str, mode: DisplayMode, now: Instant) -> Result<(), Failure> {
        let protect = self.saved.is_none() && self.lease.as_ref().is_some_and(|lease| {
            lease.layout == VirtualDisplayLayout::Extend && !lease.output.primary && !lease.alone
        });
        if protect {
            let saved = self.capture_topology(VirtualDisplayLayout::Extend)?;
            self.record_topology(saved)?;
        }
        // Control can change while the driver or the ledger is busy.
        let result = if !self.lease.as_ref().is_some_and(Lease::controlled) {
            Ok(())
        } else if protect {
            self.apply_own_mode(id, mode, true)
        } else {
            self.backend.set_mode(id, mode)
        };
        if protect {
            // Even a refused mode change may have moved another display.
            if let Err(f) = self.extend() {
                self.restore_retry = Some(now + CLEANUP_RETRY);
                return Err(f);
            }
        }
        result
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
        let mut changed = false;
        if self.restore_retry.is_some_and(|at| now >= at) {
            match self.retry_restore() {
                Ok(()) => {
                    tracing::info!("the other displays are back");
                    let lease = self.lease.as_mut().expect("lease");
                    changed = lease.note.take().is_some();
                }
                Err(f) => {
                    tracing::warn!("the other displays are still not back: {}", f.detail);
                    self.restore_retry = Some(now + CLEANUP_RETRY);
                }
            }
        }
        let all = match self.poll_outputs() {
            Ok(all) => all,
            Err(f) => {
                tracing::debug!("cannot read displays: {}", f.detail);
                return changed.then(|| self.active(self.lease.as_ref().expect("lease")));
            }
        };
        changed |= self.follow(&all, now);
        let lease = self.lease.as_mut()?;
        let target = lease.recovery_mode();
        // A display that mirrors has no mode of its own. Windows resets it when the display reappears.
        if self.restore_retry.is_none()
            && lease.missing_since.is_none()
            && !lease.output.cloned
            && !lease.output.actual().matches(&target)
            && lease.controlled()
            && lease.restores < MAX_RESTORES
            && now >= lease.next_restore
        {
            lease.restores += 1;
            lease.next_restore = now + RESTORE_INTERVAL;
            let (id, desired) = (lease.output.id.clone(), target);
            tracing::info!(%desired, "restoring the mode of the virtual display");
            if let Err(f) = self.reconcile_mode(&id, desired, now) {
                tracing::warn!("restoring the mode failed: {}", f.detail);
            }
            if let Ok(all) = self.poll_outputs() {
                changed |= self.follow(&all, now);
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

    /// End a reported absence only on positive evidence. An error or an
    /// owned display is not evidence that a monitor has returned.
    pub async fn display_returned(&self) -> Option<VirtualDisplayStatus> {
        self.run(|m| {
            if m.lease.is_some() {
                return None;
            }
            let outputs = m.poll_outputs().ok()?;
            if alone(&outputs) && m.backend.connected().ok()?.is_empty() {
                return None;
            }
            Some(m.current())
        }).await
    }

    /// Looks until it is certain whether the Host has any display, and returns
    /// what to tell `client` if it has none. A monitor that sleeps can look
    /// unplugged, so `wake` turns the displays on before the answer counts.
    pub async fn without_display(&self, client: String, wake: impl FnOnce()) -> Option<VirtualDisplayStatus> {
        let started = Instant::now();
        let mut since = None;
        let mut wake = Some(wake);
        while started.elapsed() < LOOK_LIMIT {
            let reader = client.clone();
            let (seen, settle) = self.run(move |m| (m.without_display(&reader), m.settle)).await;
            match seen {
                Ok(None) => return None,
                Ok(Some(status)) => {
                    let since = *since.get_or_insert_with(|| {
                        if let Some(wake) = wake.take() {
                            wake();
                        }
                        Instant::now()
                    });
                    if since.elapsed() >= settle {
                        tracing::info!("the Host has no display");
                        return Some(status);
                    }
                }
                Err(f) => {
                    tracing::debug!("cannot tell whether there is a display: {}", f.detail);
                    since = None;
                }
            }
            let interval = if settle.is_zero() {
                LOOK_INTERVAL
            } else {
                LOOK_INTERVAL.min(settle / 4).max(Duration::from_millis(20))
            };
            tokio::time::sleep(interval).await;
        }
        None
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
        state: RequestState,
    ) {
        let requester = client.clone();
        let done = self
            .run(move |m| {
                if !state.valid() {
                    return None;
                }
                m.request = Some(state.clone());
                let s = m.request_in(&client, session, mode, layout, Instant::now());
                m.request = None;
                m.watch_control(session, state.control.clone());
                if !state.valid() {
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

#[derive(Clone)]
struct RequestState {
    epoch: Arc<std::sync::atomic::AtomicU64>,
    control: Arc<std::sync::atomic::AtomicBool>,
    at: u64,
}

impl RequestState {
    fn valid(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.control.load(Ordering::SeqCst) && self.epoch.load(Ordering::SeqCst) == self.at
    }
}

/// Shared with the desktop revoke hook so a handoff cancels queued work
/// immediately, even if the session has not yet read the ownership notice.
#[derive(Clone, Default)]
pub(crate) struct DisplayGrant {
    control: Arc<std::sync::atomic::AtomicBool>,
    epoch: Arc<std::sync::atomic::AtomicU64>,
}

impl DisplayGrant {
    pub(crate) fn active(&self) -> bool {
        self.control.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn set(&self, active: bool) {
        use std::sync::atomic::Ordering;
        if self.control.swap(active, Ordering::SeqCst) && !active {
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
    }
}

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
    grant: DisplayGrant,
    /// Set when the session ends, before its release.
    closed: Arc<std::sync::atomic::AtomicBool>,
    /// Only the final exit message bypasses reconnect grace.
    exiting: bool,
    queue: tokio::sync::mpsc::Sender<(u64, Option<DisplayMode>, VirtualDisplayLayout)>,
    worker: tokio::task::JoinHandle<()>,
}

static SESSIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl SessionRequests {
    pub fn new(vd: Arc<VirtualDisplays>, client: String) -> Self {
        Self::with_grant(vd, client, DisplayGrant::default())
    }

    pub(crate) fn with_grant(vd: Arc<VirtualDisplays>, client: String, grant: DisplayGrant) -> Self {
        use std::sync::atomic::Ordering;
        let session = SESSIONS.fetch_add(1, Ordering::SeqCst);
        let (queue, mut rx) = tokio::sync::mpsc::channel::<(u64, Option<DisplayMode>, VirtualDisplayLayout)>(QUEUE);
        let worker = {
            let (vd, client, epoch, control) = (vd.clone(), client.clone(), grant.epoch.clone(), grant.control.clone());
            tokio::spawn(async move {
                while let Some((at, mode, layout)) = rx.recv().await {
                    if epoch.load(Ordering::SeqCst) != at {
                        vd.refuse(&client, mode);
                        continue;
                    }
                    vd.request_at(
                        client.clone(),
                        session,
                        (mode, layout),
                        RequestState {
                            at,
                            epoch: epoch.clone(),
                            control: control.clone(),
                        },
                    )
                    .await;
                }
            })
        };
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        Self { vd, client, session, grant, closed, exiting: false, queue, worker }
    }

    /// Takes back the visitor's display after a reconnect. From then on this session's end starts its grace
    /// period, also if the session is cancelled while this runs.
    pub async fn resume(&self) -> Option<VirtualDisplayStatus> {
        self.vd
            .resume_in(self.client.clone(), self.session, self.closed.clone(), self.grant.control.clone())
            .await
    }

    /// Queues a request of the visitor, who has control right now. False if
    /// too many are waiting.
    pub fn submit(&self, mode: Option<DisplayMode>, layout: VirtualDisplayLayout) -> bool {
        let at = self.grant.epoch.load(std::sync::atomic::Ordering::SeqCst);
        if self.queue.try_send((at, mode, layout)).is_err() {
            return false;
        }
        self.vd.starting(&self.client, mode);
        true
    }

    /// Control was lost or paused: nothing that is still waiting may run,
    /// including a queued explicit removal.
    pub fn invalidate(&self) {
        self.grant.epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn control(&self, active: bool) {
        self.grant.set(active);
    }

    /// Consumes the session so no panel request can leave exit intent behind.
    pub fn exit(mut self) {
        self.exiting = true;
    }
}

impl Drop for SessionRequests {
    fn drop(&mut self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        let explicit_remove = self.grant.control.swap(false, std::sync::atomic::Ordering::SeqCst) && self.exiting;
        self.invalidate();
        self.worker.abort();
        // A request already running finishes, then sees the new epoch and
        // releases its display itself. A resume already running finishes
        // first and makes this session responsible. This covers the rest.
        let (vd, manager, client, session) = (self.vd.clone(), self.vd.manager.clone(), self.client.clone(), self.session);
        let finish = move || {
            let mut m = manager.lock().unwrap_or_else(|p| p.into_inner());
            if explicit_remove
                && m.lease
                    .as_ref()
                    .is_some_and(|l| l.session == session && l.client == client)
            {
                let status = m.remove(status(VirtualDisplayState::Off, None));
                let owner = m.owner().map(str::to_owned);
                drop(m);
                vd.publish(owner, Some(client), status);
            } else {
                m.release_session(&client, session, Instant::now());
            }
        };
        // Never block a runtime thread on work that holds the manager.
        if explicit_remove {
            std::thread::spawn(finish);
        } else {
            match self.vd.manager.try_lock() {
                Ok(mut m) => m.release_session(&self.client, session, Instant::now()),
                Err(_) => {
                    std::thread::spawn(finish);
                }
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
