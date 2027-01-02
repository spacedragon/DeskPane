//! The virtual display on Windows. The adapter is the device recorded by the
//! installer in the protected state directory. Its display is found through
//! the adapter's device path, never through its `DISPLAYn` name.

use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::{null, null_mut};

use deskpane_protocol::{DisplayMode, VirtualDisplayLayout};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Devices::Display::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::USER_DEFAULT_SCREEN_DPI;

use super::{reason, Adapter, Backend, Failure, Output, SavedDisplay};
use crate::display_driver::{self, windows as driver, Ownership};
use crate::local::windows::wide;

pub struct WindowsBackend {
    state: PathBuf,
}

impl WindowsBackend {
    /// `state` is the protected state directory of the service.
    pub fn new(state: PathBuf) -> Self {
        Self { state }
    }

    /// The record, once the device it names is verified to still be ours.
    fn ownership(&self) -> Result<Ownership, Failure> {
        let owned = driver::load_ownership(&self.state);
        let devices = driver::devices().map_err(Failure::from)?;
        display_driver::install::verified(&devices, owned.as_ref()).map_err(|why| Failure::new(reason::DRIVER_MISSING, why))?;
        owned.ok_or_else(|| Failure::new(reason::DRIVER_MISSING, "no installation record"))
    }
}

/// `ROOT\MTTVDD\0000` appears in the adapter path as `ROOT#MTTVDD#0000#`.
pub fn adapter_path_matches(adapter_path: &str, instance_id: &str) -> bool {
    let wanted = format!(r"\\?\{}#", instance_id.replace('\\', "#")).to_ascii_uppercase();
    adapter_path.to_ascii_uppercase().starts_with(&wanted)
}

fn millihz(num: u32, den: u32) -> u32 {
    if den == 0 {
        0
    } else {
        ((u64::from(num) * 1000 + u64::from(den) / 2) / u64::from(den)) as u32
    }
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

fn fail(what: &str, code: u32) -> Failure {
    Failure::new(reason::FAILED, format!("{what} failed with {code}"))
}

/// A path whose mode indexes are split in two halves of 16 bits, see
/// `source_mode_index`. The name is from wingdi.h; windows-sys lacks it.
const PATH_SUPPORT_VIRTUAL_MODE: u32 = 0x8;
/// No clone group, and no mode, in such a half.
const HALF_INVALID: u32 = 0xffff;

/// Windows describes displays that show the same picture as one clone group,
/// also across adapters. Only callers aware of virtual modes see and set the
/// groups, so every query and every change here is.
fn has_virtual_mode(p: &DISPLAYCONFIG_PATH_INFO) -> bool {
    p.flags & PATH_SUPPORT_VIRTUAL_MODE != 0
}

/// Index of the source mode: the upper half on a path with virtual modes,
/// whose lower half is the clone group.
fn source_mode_index(p: &DISPLAYCONFIG_PATH_INFO) -> usize {
    let raw = unsafe { p.sourceInfo.Anonymous.modeInfoIdx };
    (if has_virtual_mode(p) { raw >> 16 } else { raw }) as usize
}

/// Index of the target mode: the upper half on a path with virtual modes,
/// whose lower half is the desktop image.
fn target_mode_index(p: &DISPLAYCONFIG_PATH_INFO) -> usize {
    let raw = unsafe { p.targetInfo.Anonymous.modeInfoIdx };
    (if has_virtual_mode(p) { raw >> 16 } else { raw }) as usize
}

fn has_valid_source_and_target(p: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> bool {
    let si = source_mode_index(p);
    let ti = target_mode_index(p);
    modes.get(si).is_some_and(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        && modes.get(ti).is_some_and(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
}

fn clone_group(p: &DISPLAYCONFIG_PATH_INFO) -> Option<u32> {
    let group = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } & HALF_INVALID;
    (has_virtual_mode(p) && group != HALF_INVALID).then_some(group)
}

/// Both show the same picture: on one source, in one clone group, or on
/// sources of two adapters at the same place. Windows does not report the
/// group of displays that are active, so the place is what usually tells.
fn same_picture(a: &DISPLAYCONFIG_PATH_INFO, b: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> bool {
    same_source(a, b)
        || clone_group(a).is_some_and(|g| clone_group(b) == Some(g))
        || source_rect(a, modes).is_some_and(|r| source_rect(b, modes) == Some(r))
}

type Config = (Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>);

/// The active paths and their modes.
fn query_active() -> Result<Config, Failure> {
    query(QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE)
}

/// The same without virtual modes: one source and one target mode for each
/// path, which is all it takes to describe a display and put it back.
fn query_plain() -> Result<Config, Failure> {
    query(QDC_ONLY_ACTIVE_PATHS)
}

fn query(what: u32) -> Result<Config, Failure> {
    unsafe {
        // The topology can change between the two calls.
        for _ in 0..3 {
            let (mut np, mut nm) = (0u32, 0u32);
            let r = GetDisplayConfigBufferSizes(what, &mut np, &mut nm);
            if r != ERROR_SUCCESS {
                return Err(fail("GetDisplayConfigBufferSizes", r));
            }
            if np == 0 {
                // No display at all, as without a monitor. QueryDisplayConfig
                // would reject the empty buffers.
                return Ok((Vec::new(), Vec::new()));
            }
            let mut paths = vec![zeroed::<DISPLAYCONFIG_PATH_INFO>(); np as usize];
            let mut modes = vec![zeroed::<DISPLAYCONFIG_MODE_INFO>(); nm as usize];
            let r = QueryDisplayConfig(what, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), null_mut());
            if r == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if r != ERROR_SUCCESS {
                return Err(fail("QueryDisplayConfig", r));
            }
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            return Ok((paths, modes));
        }
        Err(fail("QueryDisplayConfig", ERROR_INSUFFICIENT_BUFFER))
    }
}

/// The device path of the adapter that drives a path's target.
fn adapter_path(p: &DISPLAYCONFIG_PATH_INFO) -> String {
    unsafe {
        let mut adapter: DISPLAYCONFIG_ADAPTER_NAME = zeroed();
        adapter.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME;
        adapter.header.size = size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32;
        adapter.header.adapterId = p.targetInfo.adapterId;
        DisplayConfigGetDeviceInfo(&mut adapter.header);
        from_wide(&adapter.adapterDevicePath)
    }
}

/// The device path of the monitor on a path's target.
fn read_monitor_path(p: &DISPLAYCONFIG_PATH_INFO) -> Result<String, Failure> {
    unsafe {
        let mut target: DISPLAYCONFIG_TARGET_DEVICE_NAME = zeroed();
        target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        target.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
        target.header.adapterId = p.targetInfo.adapterId;
        target.header.id = p.targetInfo.id;
        let result = DisplayConfigGetDeviceInfo(&mut target.header);
        if result != ERROR_SUCCESS as i32 {
            return Err(fail("DisplayConfigGetDeviceInfo", result as u32));
        }
        Ok(from_wide(&target.monitorDevicePath))
    }
}

fn monitor_path(p: &DISPLAYCONFIG_PATH_INFO) -> String {
    read_monitor_path(p).unwrap_or_default()
}

/// Takes the displays of `instance_id` off the desktop. Desktop Window
/// Manager vetoes stopping an adapter whose display is still part of the
/// desktop, which leaves the device waiting for a restart. The change is not
/// saved to the display database, so the display joins the desktop again
/// the next time the adapter starts. Returns how many were detached.
///
/// The other displays keep their modes, also when the display mirrored one of
/// them. Windows may only rearrange them if it refuses to go without, as when
/// the user made the virtual display the main or the only one.
pub fn detach(instance_id: &str) -> Result<usize, Failure> {
    let (mut paths, mut modes) = query_active()?;
    let before = active_outputs(Some(instance_id))?;
    let ours: Vec<bool> = paths.iter().map(|p| adapter_path_matches(&adapter_path(p), instance_id)).collect();
    let detached = plan_detach(&mut paths, &ours);
    if detached == 0 {
        return Ok(0);
    }
    let mut r = set_config(&mut paths, &mut modes, SDC_VALIDATE);
    if r == ERROR_SUCCESS as i32 {
        r = set_config(&mut paths, &mut modes, SDC_APPLY);
    }
    if r != ERROR_SUCCESS as i32 {
        tracing::info!("Windows rearranges the displays to go without the virtual display: {r}");
        r = set_config(&mut paths, &mut modes, SDC_APPLY | SDC_ALLOW_CHANGES);
        return if r == ERROR_SUCCESS as i32 { Ok(detached) } else { Err(fail("SetDisplayConfig", r as u32)) };
    }
    if !settled(instance_id, &before) {
        tracing::warn!("other displays changed when the virtual display left, setting them again");
        let r = set_config(&mut paths, &mut modes, SDC_APPLY);
        if r != ERROR_SUCCESS as i32 || !settled(instance_id, &before) {
            tracing::error!("the other displays are not as before the virtual display left: {r}");
        }
    }
    Ok(detached)
}

/// Turns the paths marked in `ours` off, and leaves the others as they are.
fn plan_detach(paths: &mut [DISPLAYCONFIG_PATH_INFO], ours: &[bool]) -> usize {
    let mut detached = 0;
    for p in paths.iter_mut().zip(ours).filter_map(|(p, ours)| ours.then_some(p)) {
        p.flags &= !DISPLAYCONFIG_PATH_ACTIVE;
        p.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        p.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        detached += 1;
    }
    detached
}

/// Waits until the other displays are as in `before`, their scale included,
/// which Windows changes a moment after the mode. False if they are not.
fn settled(instance_id: &str, before: &[Output]) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if active_outputs(Some(instance_id)).is_ok_and(|now| super::placements(&now) == super::placements(before)) {
            return true;
        }
        if std::time::Instant::now() >= end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Stops DeskPane's adapter the way Windows allows: its display leaves the
/// desktop, then the adapter stops. A stop that Desktop Window Manager
/// vetoed is retried after detaching again.
pub fn stop_adapter(instance_id: &str) -> Result<(), Failure> {
    let mut last = None;
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        if let Err(f) = detach(instance_id) {
            tracing::warn!("cannot detach the virtual display: {}", f.detail);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline
            && active_outputs(Some(instance_id)).is_ok_and(|all| all.iter().any(|o| o.ours))
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        match driver::set_enabled(instance_id, false) {
            Ok(()) => return Ok(()),
            Err(e) => {
                tracing::warn!(attempt, "the adapter did not stop: {e}");
                last = Some(e);
            }
        }
    }
    Err(last.map(Failure::from).unwrap_or_else(|| Failure::new(reason::FAILED, "the adapter did not stop")))
}

/// A part of the desktop as applications see it.
struct Monitor {
    /// The GDI name, by which the stream captures it.
    name: String,
    x: i32,
    y: i32,
    /// In percent.
    scale: u32,
}

fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
        let mut info: MONITORINFOEXW = zeroed();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast()) != 0 {
            let (mut dpi, mut same) = (0, 0);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut same);
            let r = info.monitorInfo.rcMonitor;
            (*(out as *mut Vec<Monitor>)).push(Monitor {
                name: from_wide(&info.szDevice),
                x: r.left,
                y: r.top,
                scale: dpi * 100 / USER_DEFAULT_SCREEN_DPI,
            });
        }
        1
    }
    let mut all: Vec<Monitor> = Vec::new();
    unsafe {
        // Otherwise Windows answers in the scale of the calling process.
        let before = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        EnumDisplayMonitors(null_mut(), null(), Some(each), &mut all as *mut _ as LPARAM);
        if !before.is_null() {
            SetThreadDpiAwarenessContext(before);
        }
    }
    all
}

/// Every active path, with `ours` set for paths of `instance_id`.
pub fn active_outputs(instance_id: Option<&str>) -> Result<Vec<Output>, Failure> {
    let (paths, modes) = query_active()?;
    let monitors = monitors();
    unsafe {
        let mut out = Vec::with_capacity(paths.len());
        for (i, p) in paths.iter().enumerate() {
            let adapter = adapter_path(p);
            let ours = instance_id.is_some_and(|id| adapter_path_matches(&adapter, id));
            let twin = (0..paths.len()).find(|&j| j != i && same_picture(&paths[j], p, &modes));
            // DeskPane's display goes by the name of the display it mirrors:
            // that is the one the stream captures. On its own adapter it may
            // still have a source with another name.
            let named = twin.filter(|_| ours).map_or(p, |j| &paths[j]);
            let mut source: DISPLAYCONFIG_SOURCE_DEVICE_NAME = zeroed();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source.header.adapterId = named.sourceInfo.adapterId;
            source.header.id = named.sourceInfo.id;
            DisplayConfigGetDeviceInfo(&mut source.header);
            let (x, y, w, h) = source_rect(p, &modes).unwrap_or_default();
            let mut refresh = millihz(p.targetInfo.refreshRate.Numerator, p.targetInfo.refreshRate.Denominator);
            let ti = target_mode_index(p);
            if ti < modes.len() && modes[ti].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET {
                let v = modes[ti].Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq;
                refresh = millihz(v.Numerator, v.Denominator);
            }
            let mut gdi = from_wide(&source.viewGdiDeviceName);
            let mut shown = monitors.iter().filter(|m| (m.x, m.y) == (x, y));
            let scale = shown.clone().next().map_or(0, |m| m.scale);
            if ours && twin.is_some() && shown.clone().all(|m| m.name != gdi) {
                // Displays with one picture are one monitor to applications.
                // The stream finds it under whichever name that has.
                gdi = shown.next().map_or(gdi, |m| m.name.clone());
            }
            out.push(Output {
                id: gdi.trim_start_matches(r"\\.\").to_owned(),
                device_path: monitor_path(p),
                ours,
                x,
                y,
                width: w,
                height: h,
                refresh_millihz: refresh,
                scale,
                // The main display is the one at the origin.
                primary: (x, y) == (0, 0),
                cloned: twin.is_some(),
            });
        }
        Ok(out)
    }
}

fn same_luid(a: LUID, b: LUID) -> bool {
    a.LowPart == b.LowPart && a.HighPart == b.HighPart
}

fn same_source(a: &DISPLAYCONFIG_PATH_INFO, b: &DISPLAYCONFIG_PATH_INFO) -> bool {
    a.sourceInfo.id == b.sourceInfo.id && same_luid(a.sourceInfo.adapterId, b.sourceInfo.adapterId)
}

/// The mode of a path's source, if Windows reported it.
fn source_mode(p: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> Option<DISPLAYCONFIG_SOURCE_MODE> {
    let m = modes
        .get(source_mode_index(p))
        .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)?;
    Some(unsafe { m.Anonymous.sourceMode })
}

/// Position and size of a path's source.
fn source_rect(p: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> Option<(i32, i32, u32, u32)> {
    source_mode(p, modes).map(|m| (m.position.x, m.position.y, m.width, m.height))
}

/// Changes path `ours` so that it mirrors or extends. The other paths keep their
/// sources, targets and modes. Returns false if nothing needs to change.
///
/// Mirroring follows the verified cross-adapter `clone2` sequence: both paths
/// keep their own adapter, source ID, valid `sourceModeInfoIdx`, target mode
/// and desktop image info index. Only the source mode position of DeskPane's
/// display moves to the origin of the main display, once both displays are
/// already set to the same target width, height and refresh rate via
/// `ChangeDisplaySettingsExW`. Setting mode indices invalid is never used,
/// because Windows then shrinks the main display to a fallback mode.
/// In extend mode the source moves to the right of all others.
fn plan_layout(
    paths: &mut [DISPLAYCONFIG_PATH_INFO],
    modes: &mut Vec<DISPLAYCONFIG_MODE_INFO>,
    ours: usize,
    mirror: bool,
) -> Result<bool, Failure> {
    let others = |i: &usize| *i != ours;
    let mirroring = (0..paths.len()).filter(others).any(|i| same_picture(&paths[i], &paths[ours], modes));
    if mirroring == mirror {
        return Ok(false);
    }
    let own = source_mode(&paths[ours], modes).map(|m| (m.width, m.height));
    if mirror {
        let main_idx = (0..paths.len())
            .filter(others)
            .find(|&i| source_rect(&paths[i], modes).is_some_and(|(x, y, _, _)| (x, y) == (0, 0)))
            .ok_or_else(|| Failure::new(reason::FAILED, "no main display to mirror"))?;
        if !has_valid_source_and_target(&paths[main_idx], modes) {
            return Err(Failure::new(reason::FAILED, "main display is missing valid source or target mode"));
        }
        if !has_valid_source_and_target(&paths[ours], modes) {
            return Err(Failure::new(reason::FAILED, "virtual display is missing valid source or target mode"));
        }
        let main = source_mode(&paths[main_idx], modes).expect("validated main source mode");
        if own != Some((main.width, main.height)) {
            return Err(Failure::new(reason::FAILED, format!("{own:?} is not the size of the main display")));
        }
        if same_source(&paths[main_idx], &paths[ours]) {
            return Err(Failure::new(reason::FAILED, "cannot share the main display's source across adapters"));
        }
        let si = source_mode_index(&paths[ours]);
        // Preserve adapter, source id, valid sourceModeInfoIdx (including clone group),
        // target mode index and desktop image index; align only the source origin.
        modes[si].Anonymous.sourceMode.position = main.position;
        modes[si].Anonymous.sourceMode.width = main.width;
        modes[si].Anonymous.sourceMode.height = main.height;
        modes[si].Anonymous.sourceMode.pixelFormat = main.pixelFormat;
        return Ok(true);
    }
    let (width, height) = own.unwrap_or((1920, 1080));
    let right = (0..paths.len())
        .filter(others)
        .filter_map(|i| source_rect(&paths[i], modes))
        .map(|(x, _, w, _)| x + w as i32)
        .max()
        .unwrap_or(0);
    let shares_source = (0..paths.len()).filter(others).any(|i| same_source(&paths[i], &paths[ours]));
    let shares_group = clone_group(&paths[ours])
        .is_some_and(|g| (0..paths.len()).filter(others).any(|i| clone_group(&paths[i]) == Some(g)));
    let adapter = paths[ours].targetInfo.adapterId;
    let source_id = if shares_source { 0 } else { paths[ours].sourceInfo.id };
    let source_adapter = if shares_source { adapter } else { paths[ours].sourceInfo.adapterId };
    let mut mode: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
    mode.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
    mode.adapterId = source_adapter;
    mode.id = source_id;
    mode.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
        width,
        height,
        pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
        position: POINTL { x: right, y: 0 },
    };
    let index = match source_mode_index(&paths[ours]) {
        i if !shares_source
            && i < modes.len()
            && modes[i].id == source_id
            && same_luid(modes[i].adapterId, source_adapter)
            && modes[i].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE =>
        {
            modes[i] = mode;
            i
        }
        _ => {
            modes.push(mode);
            modes.len() - 1
        }
    };
    let p = &mut paths[ours];
    p.sourceInfo.adapterId = source_adapter;
    p.sourceInfo.id = source_id;
    if has_virtual_mode(p) {
        let group = if shares_group {
            HALF_INVALID
        } else {
            (unsafe { p.sourceInfo.Anonymous.modeInfoIdx }) & HALF_INVALID
        };
        p.sourceInfo.Anonymous.modeInfoIdx = (index as u32) << 16 | group;
    } else {
        p.sourceInfo.Anonymous.modeInfoIdx = index as u32;
    }
    Ok(true)
}

/// Applies or validates `paths` and `modes`, as `query_active` returns them.
fn set_config(paths: &mut [DISPLAYCONFIG_PATH_INFO], modes: &mut [DISPLAYCONFIG_MODE_INFO], flags: u32) -> i32 {
    set_plain(paths, modes, flags | SDC_VIRTUAL_MODE_AWARE)
}

/// The same for paths and modes as `query_plain` returns them.
fn set_plain(paths: &mut [DISPLAYCONFIG_PATH_INFO], modes: &mut [DISPLAYCONFIG_MODE_INFO], flags: u32) -> i32 {
    let flags = flags | SDC_USE_SUPPLIED_DISPLAY_CONFIG;
    unsafe { SetDisplayConfig(paths.len() as u32, paths.as_mut_ptr(), modes.len() as u32, modes.as_mut_ptr(), flags) }
}

/// Validates, then applies. Not saved to the display database, and without
/// SDC_ALLOW_CHANGES: Windows applies exactly this or refuses.
fn apply(
    (mut paths, mut modes): Config,
    set: fn(&mut [DISPLAYCONFIG_PATH_INFO], &mut [DISPLAYCONFIG_MODE_INFO], u32) -> i32,
) -> Result<(), Failure> {
    for (what, flags) in [("SetDisplayConfig validation", SDC_VALIDATE), ("SetDisplayConfig", SDC_APPLY)] {
        let r = set(&mut paths, &mut modes, flags);
        if r != ERROR_SUCCESS as i32 {
            return Err(fail(what, r as u32));
        }
    }
    Ok(())
}

/// Puts DeskPane's display in `layout`, see `Backend::set_layout`.
pub fn set_layout(instance_id: &str, layout: VirtualDisplayLayout, primary: Option<&str>) -> Result<(), Failure> {
    let ours = |paths: &[DISPLAYCONFIG_PATH_INFO]| {
        paths
            .iter()
            .position(|p| adapter_path_matches(&adapter_path(p), instance_id))
            .ok_or_else(|| Failure::new(reason::FAILED, "the display is not on the desktop"))
    };
    if matches!(layout, VirtualDisplayLayout::Replace | VirtualDisplayLayout::ReplaceOnly) {
        let (paths, modes) = query_plain()?;
        let ours = ours(&paths)?;
        let target = if layout == VirtualDisplayLayout::ReplaceOnly {
            let invalid = || Failure::new(reason::REPLACE_UNAVAILABLE, "cannot identify a unique original primary");
            let path = primary.filter(|p| !p.is_empty()).ok_or_else(invalid)?;
            let mut found = None;
            for (i, p) in paths.iter().enumerate() {
                if i == ours || !read_monitor_path(p)?.eq_ignore_ascii_case(path) {
                    continue;
                }
                if found.replace(i).is_some() {
                    return Err(invalid());
                }
            }
            Some(found.ok_or_else(invalid)?)
        } else {
            None
        };
        let plan = plan_replace_primary(&paths, &modes, ours, target)?;
        tracing::info!(
            ?layout, active = paths.len(), kept = plan.0.len(), matched = target.is_some(),
            ours_primary = source_rect(&paths[ours], &modes).is_some_and(|(x, y, _, _)| (x, y) == (0, 0)),
            "virtual display replacement plan"
        );
        return apply(plan, set_plain);
    }
    let (mut paths, mut modes) = query_active()?;
    let ours = ours(&paths)?;
    if plan_layout(&mut paths, &mut modes, ours, layout == VirtualDisplayLayout::Mirror)? {
        apply((paths, modes), set_config)?;
    }
    Ok(())
}

/// A configuration with `ours` as the primary display at `(0, 0)` in its
/// present mode. An explicit target removes only that path. Legacy Replace
/// removes the current primary and its clones, keeping unrelated secondary
/// displays and third-party virtual displays untouched with their own modes.
///
/// With a single physical monitor this emits only `ours` with source mode 0
/// and target mode 1, matching the verified `sole` probe sequence.
fn plan_replace_primary(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    ours_idx: usize,
    target_idx: Option<usize>,
) -> Result<Config, Failure> {
    let mode = |index: usize, kind| {
        modes
            .get(index)
            .filter(|m| m.infoType == kind)
            .copied()
            .ok_or_else(|| Failure::new(reason::FAILED, "Windows did not report the mode of the display"))
    };
    let ours = &paths[ours_idx];
    let mut own_source = mode(source_mode_index(ours), DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)?;
    let own_target = mode(target_mode_index(ours), DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)?;
    own_source.Anonymous.sourceMode.position = POINTL { x: 0, y: 0 };
    let mut own_path = *ours;
    own_path.sourceInfo.Anonymous.modeInfoIdx = 0;
    own_path.targetInfo.Anonymous.modeInfoIdx = 1;
    let mut out_paths = vec![own_path];
    let mut out_modes = vec![own_source, own_target];

    let primary_idx = target_idx.or_else(|| {
        paths.iter().enumerate()
            .filter(|(i, _)| *i != ours_idx)
            .find(|(_, p)| source_rect(p, modes).is_some_and(|(x, y, _, _)| (x, y) == (0, 0)))
            .map(|(i, _)| i)
    });

    for (i, p) in paths.iter().enumerate() {
        if i == ours_idx {
            continue;
        }
        if let Some(prim) = primary_idx {
            if i == prim || (target_idx.is_none() && same_picture(p, &paths[prim], modes)) {
                continue;
            }
        }
        let source = mode(source_mode_index(p), DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)?;
        let target = mode(target_mode_index(p), DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)?;
        // Preserve shared source mode for unrelated cloned secondary displays.
        let shared = out_modes.iter().position(|m| {
            m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && m.id == source.id
                && same_luid(m.adapterId, source.adapterId)
        });
        let si = shared.unwrap_or_else(|| {
            out_modes.push(source);
            out_modes.len() - 1
        });
        let ti = out_modes.len();
        out_modes.push(target);
        let mut kept = *p;
        kept.sourceInfo.Anonymous.modeInfoIdx = si as u32;
        kept.targetInfo.Anonymous.modeInfoIdx = ti as u32;
        out_paths.push(kept);
    }

    Ok((out_paths, out_modes))
}

/// A configuration with `ours` as the only display, in its present mode.
/// Displays that are not mentioned are turned off.
fn plan_replace(ours: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> Result<Config, Failure> {
    plan_replace_primary(std::slice::from_ref(ours), modes, 0, None)
}

/// What `Output` does not say about a display, to put it back. Kept without
/// the adapter's LUID, which is another one after a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Native {
    /// The source on the adapter. Displays with the same one are duplicates.
    source: u32,
    pixel_format: i32,
    technology: i32,
    rotation: i32,
    scaling: i32,
    refresh: (u32, u32),
    scan_line: i32,
    pixel_rate: u64,
    h_sync: (u32, u32),
    v_sync: (u32, u32),
    active: (u32, u32),
    total: (u32, u32),
    standard: u32,
    signal_scan_line: i32,
}

impl Native {
    fn of(p: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> Option<Self> {
        let source = source_mode(p, modes)?;
        let target = modes.get(target_mode_index(p)).filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)?;
        let signal = unsafe { target.Anonymous.targetMode.targetVideoSignalInfo };
        let ratio = |r: DISPLAYCONFIG_RATIONAL| (r.Numerator, r.Denominator);
        Some(Self {
            source: p.sourceInfo.id,
            pixel_format: source.pixelFormat,
            technology: p.targetInfo.outputTechnology,
            rotation: p.targetInfo.rotation,
            scaling: p.targetInfo.scaling,
            refresh: ratio(p.targetInfo.refreshRate),
            scan_line: p.targetInfo.scanLineOrdering,
            pixel_rate: signal.pixelRate,
            h_sync: ratio(signal.hSyncFreq),
            v_sync: ratio(signal.vSyncFreq),
            active: (signal.activeSize.cx, signal.activeSize.cy),
            total: (signal.totalSize.cx, signal.totalSize.cy),
            standard: unsafe { signal.Anonymous.videoStandard },
            signal_scan_line: signal.scanLineOrdering,
        })
    }

    fn target_mode(&self, adapter: LUID, id: u32) -> DISPLAYCONFIG_MODE_INFO {
        let ratio = |r: (u32, u32)| DISPLAYCONFIG_RATIONAL { Numerator: r.0, Denominator: r.1 };
        let mut m: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
        m.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_TARGET;
        m.adapterId = adapter;
        m.id = id;
        let mut signal: DISPLAYCONFIG_VIDEO_SIGNAL_INFO = unsafe { zeroed() };
        signal.pixelRate = self.pixel_rate;
        signal.hSyncFreq = ratio(self.h_sync);
        signal.vSyncFreq = ratio(self.v_sync);
        signal.activeSize = DISPLAYCONFIG_2DREGION { cx: self.active.0, cy: self.active.1 };
        signal.totalSize = DISPLAYCONFIG_2DREGION { cx: self.total.0, cy: self.total.1 };
        signal.Anonymous.videoStandard = self.standard;
        signal.scanLineOrdering = self.signal_scan_line;
        m.Anonymous.targetMode.targetVideoSignalInfo = signal;
        m
    }
}

/// A monitor Windows could show, by the target it is connected to now.
struct Target {
    adapter: LUID,
    id: u32,
    /// The monitor device path.
    path: String,
    ours: bool,
}

/// All connected monitors, on or off.
fn targets(instance_id: Option<&str>) -> Result<Vec<Target>, Failure> {
    let (paths, _) = query(QDC_ALL_PATHS)?;
    let mut found: Vec<Target> = Vec::new();
    for p in paths.iter().filter(|p| p.targetInfo.targetAvailable != 0) {
        let t = &p.targetInfo;
        if found.iter().any(|f| f.id == t.id && same_luid(f.adapter, t.adapterId)) {
            continue;
        }
        let ours = instance_id.is_some_and(|id| adapter_path_matches(&adapter_path(p), id));
        // A failed lookup is not evidence of a Windows placeholder.
        found.push(Target { adapter: t.adapterId, id: t.id, path: read_monitor_path(p)?, ours });
    }
    found.retain(|t| !t.path.is_empty());
    Ok(found)
}

/// Builds `SavedDisplay` entries from a single consistent `query_plain()`
/// snapshot so `output` geometry never mixes virtual-mode-aware coordinates
/// with non-virtual-mode-aware `Native` source/target modes.
fn capture_from(
    outputs: &[Output],
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Vec<SavedDisplay> {
    super::others(outputs)
        .filter_map(|o| {
            let p = paths.iter().find(|p| monitor_path(p) == o.device_path)?;
            let src = source_mode(p, modes)?;
            let native = serde_json::to_value(Native::of(p, modes)?).ok()?;
            let mut output = o.clone();
            output.x = src.position.x;
            output.y = src.position.y;
            output.width = src.width;
            output.height = src.height;
            output.primary = (output.x, output.y) == (0, 0);
            Some(SavedDisplay { output, native })
        })
        .collect()
}

/// The configuration that shows `displays` as recorded, on the targets they
/// are connected to now, and `keep` to the right of them.
fn plan_restore(
    displays: &[SavedDisplay],
    targets: &[Target],
    keep: Option<(DISPLAYCONFIG_PATH_INFO, Vec<DISPLAYCONFIG_MODE_INFO>)>,
) -> Result<Config, Failure> {
    let (mut paths, mut modes) = (Vec::new(), Vec::new());
    for d in displays {
        let o = &d.output;
        let broken = |what: &str| Failure::new(reason::FAILED, format!("{}: {what}", o.device_path));
        let native: Native = serde_json::from_value(d.native.clone()).map_err(|e| broken(&e.to_string()))?;
        let target =
            targets.iter().find(|t| t.path == o.device_path && !t.ours).ok_or_else(|| broken("not connected"))?;
        let mut source: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
        source.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
        source.adapterId = target.adapter;
        source.id = native.source;
        source.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
            width: o.width,
            height: o.height,
            pixelFormat: native.pixel_format,
            position: POINTL { x: o.x, y: o.y },
        };
        // Duplicated displays share one source and its mode.
        let shared = modes.iter().position(|m: &DISPLAYCONFIG_MODE_INFO| {
            m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && m.id == source.id && same_luid(m.adapterId, source.adapterId)
        });
        let source_index = shared.unwrap_or_else(|| {
            modes.push(source);
            modes.len() - 1
        });
        modes.push(native.target_mode(target.adapter, target.id));
        let mut p: DISPLAYCONFIG_PATH_INFO = unsafe { zeroed() };
        p.flags = DISPLAYCONFIG_PATH_ACTIVE;
        p.sourceInfo.adapterId = target.adapter;
        p.sourceInfo.id = native.source;
        p.sourceInfo.Anonymous.modeInfoIdx = source_index as u32;
        p.targetInfo.adapterId = target.adapter;
        p.targetInfo.id = target.id;
        p.targetInfo.Anonymous.modeInfoIdx = modes.len() as u32 - 1;
        p.targetInfo.outputTechnology = native.technology;
        p.targetInfo.rotation = native.rotation;
        p.targetInfo.scaling = native.scaling;
        p.targetInfo.refreshRate =
            DISPLAYCONFIG_RATIONAL { Numerator: native.refresh.0, Denominator: native.refresh.1 };
        p.targetInfo.scanLineOrdering = native.scan_line;
        p.targetInfo.targetAvailable = 1;
        paths.push(p);
    }
    if let Some((ours, own)) = keep {
        let (p, m) = plan_replace(&ours, &own)?;
        let (mut p, mut m) = (p[0], m);
        let right = displays.iter().map(|d| d.output.x + d.output.width as i32).max().unwrap_or(0);
        m[0].Anonymous.sourceMode.position = POINTL { x: right, y: 0 };
        // Its own source, also if Windows had it on another one.
        m[0].adapterId = p.targetInfo.adapterId;
        m[0].id = 0;
        p.sourceInfo.adapterId = p.targetInfo.adapterId;
        p.sourceInfo.id = 0;
        p.sourceInfo.Anonymous.modeInfoIdx = modes.len() as u32;
        p.targetInfo.Anonymous.modeInfoIdx = modes.len() as u32 + 1;
        paths.push(p);
        modes.extend(m);
    }
    Ok((paths, modes))
}

fn devmode() -> DEVMODEW {
    let mut dm: DEVMODEW = unsafe { zeroed() };
    dm.dmSize = size_of::<DEVMODEW>() as u16;
    dm
}

pub fn display_modes(id: &str) -> Vec<DisplayMode> {
    let name = wide(format!(r"\\.\{id}"));
    let mut found = Vec::new();
    for index in 0.. {
        let mut dm = devmode();
        if unsafe { EnumDisplaySettingsW(name.as_ptr(), index, &mut dm) } == 0 {
            break;
        }
        let mode = DisplayMode::new(dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency);
        if !found.contains(&mode) {
            found.push(mode);
        }
    }
    found
}

/// Changes the mode of one display on the desktop.
fn change_mode(id: &str, mode: DisplayMode) -> Result<(), Failure> {
    let mut dm = devmode();
    dm.dmPelsWidth = mode.width;
    dm.dmPelsHeight = mode.height;
    dm.dmDisplayFrequency = mode.refresh_hz;
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    let name = wide(format!(r"\\.\{id}"));
    // No CDS_UPDATEREGISTRY: the change is not saved as a preference.
    let r = unsafe { ChangeDisplaySettingsExW(name.as_ptr(), &dm, null_mut(), 0, null()) };
    if r != DISP_CHANGE_SUCCESSFUL {
        return Err(Failure::new(reason::MODE_FAILED, format!("ChangeDisplaySettingsExW returned {r}")));
    }
    Ok(())
}

impl Backend for WindowsBackend {
    fn adapter(&mut self) -> Result<Adapter, Failure> {
        let devices = driver::devices().map_err(Failure::from)?;
        let owned = driver::load_ownership(&self.state);
        // The recorded instance, carrying the recorded token: never a name.
        let ours = owned.as_ref().and_then(|o| {
            display_driver::install::find_ours(&devices, Some(o))
                .filter(|d| d.instance_id.eq_ignore_ascii_case(&o.instance_id))
        });
        // Another program's adapters next to ours are left alone. Without
        // ours, the page offers to add one on the installed driver.
        Ok(match ours {
            None if devices.iter().any(|d| d.present) => Adapter::Foreign,
            None => Adapter::Missing,
            Some(d) if d.problem == Some(display_driver::install::PROBLEM_DISABLED) => Adapter::Disabled,
            Some(d) if d.problem.is_none() => Adapter::Enabled,
            Some(_) => Adapter::Broken,
        })
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), Failure> {
        let owned = self.ownership()?;
        if enabled {
            driver::set_enabled(&owned.instance_id, true).map_err(Failure::from)
        } else {
            stop_adapter(&owned.instance_id)
        }
    }

    fn outputs(&mut self) -> Result<Vec<Output>, Failure> {
        let owned = driver::load_ownership(&self.state);
        active_outputs(owned.as_ref().map(|o| o.instance_id.as_str()))
    }

    fn modes(&mut self, id: &str) -> Result<Vec<DisplayMode>, Failure> {
        Ok(display_modes(id))
    }

    fn set_mode(&mut self, id: &str, mode: DisplayMode) -> Result<(), Failure> {
        // Only a display of the verified adapter, looked up again now.
        let owned = self.ownership()?;
        let outputs = active_outputs(Some(&owned.instance_id))?;
        if !outputs.iter().any(|o| o.ours && o.id == id) {
            return Err(Failure::new(reason::MODE_FAILED, format!("{id} is not a display of DeskPane's adapter")));
        }
        change_mode(id, mode)
    }

    fn set_main_mode(&mut self, id: &str, mode: DisplayMode) -> Result<(), Failure> {
        change_mode(id, mode)
    }

    fn connected(&mut self) -> Result<Vec<String>, Failure> {
        let owned = driver::load_ownership(&self.state);
        let all = targets(owned.as_ref().map(|o| o.instance_id.as_str()))?;
        Ok(all.into_iter().filter(|t| !t.ours).map(|t| t.path).collect())
    }

    fn capture(&mut self) -> Result<Vec<SavedDisplay>, Failure> {
        let owned = self.ownership()?;
        let outputs = active_outputs(Some(&owned.instance_id))?;
        let (paths, modes) = query_plain()?;
        Ok(capture_from(&outputs, &paths, &modes))
    }

    fn restore(&mut self, displays: &[SavedDisplay], keep: bool) -> Result<(), Failure> {
        let owned = driver::load_ownership(&self.state);
        let id = owned.as_ref().map(|o| o.instance_id.as_str());
        let mut ours = None;
        if keep {
            let (paths, modes) = query_plain()?;
            ours = paths
                .into_iter()
                .find(|p| id.is_some_and(|id| adapter_path_matches(&adapter_path(p), id)))
                .map(|p| (p, modes));
        }
        apply(plan_restore(displays, &targets(id)?, ours)?, set_plain)
    }

    fn restore_database(&mut self) -> Result<(), Failure> {
        let r = unsafe { SetDisplayConfig(0, null_mut(), 0, null_mut(), SDC_APPLY | SDC_USE_DATABASE_CURRENT) };
        if r != ERROR_SUCCESS as i32 {
            return Err(fail("SetDisplayConfig for the saved layout", r as u32));
        }
        Ok(())
    }

    fn set_layout(&mut self, layout: VirtualDisplayLayout, primary: Option<&str>) -> Result<(), Failure> {
        let owned = self.ownership()?;
        set_layout(&owned.instance_id, layout, primary)
    }

    fn add_mode(&mut self, mode: DisplayMode) -> Result<bool, Failure> {
        let mut owned = self.ownership()?;
        let state = self.state.clone();
        update_config(&mut owned, mode, |o| driver::save_ownership(&state, o))
    }
}

/// Uninstalling DeskPane: stops a display the service could not remove when
/// it stopped, before the service's records are deleted. Nothing else would
/// ever remove it. Errors are logged; the uninstallation goes on.
pub fn stop_recorded_display(state: &std::path::Path) {
    let mut ledger = super::FileLedger(state.join("virtual_display.json"));
    if !matches!(super::Ledger::enabled(&mut ledger), Ok(true)) {
        return;
    }
    tracing::info!("stopping the virtual display before uninstalling");
    // Puts displays that are off for a visit back first, like any other end.
    let mut manager = super::Manager::new(Box::new(WindowsBackend::new(state.to_owned())), Box::new(ledger));
    if let Err(f) = manager.recover() {
        tracing::warn!("cannot stop the virtual display: {}", f.detail);
    }
}

/// Adds `mode` to the configuration DeskPane wrote, then records its new
/// digest with `save`. The file and the record always agree afterwards: if
/// the record cannot be saved, the previous content is put back, so the
/// recorded digest still matches and later updates are not refused as
/// changes by someone else.
fn update_config(
    owned: &mut Ownership,
    mode: DisplayMode,
    save: impl FnOnce(&Ownership) -> std::io::Result<()>,
) -> Result<bool, Failure> {
    // Another program's configuration offers what it offers.
    if owned.shared {
        return Ok(false);
    }
    let Some(config) = owned.config.as_ref() else {
        return Ok(false);
    };
    let path = std::path::Path::new(&config.path).to_owned();
    let before = std::fs::read(&path).map_err(Failure::from)?;
    if display_driver::sha256_hex(&before) != config.sha256 {
        tracing::info!("the driver configuration was changed by someone else, leaving it alone");
        return Ok(false);
    }
    let text = std::str::from_utf8(&before).map_err(|_| Failure::new(reason::FAILED, "configuration is not UTF-8"))?;
    let Some(updated) = display_driver::add_mode(text, mode).map_err(|e| Failure::new(reason::FAILED, e.0))? else {
        return Ok(false);
    };
    replace_file(&path, updated.as_bytes()).map_err(Failure::from)?;
    let mut next = owned.clone();
    if let Some(c) = next.config.as_mut() {
        c.sha256 = display_driver::sha256_hex(updated.as_bytes());
    }
    if let Err(e) = save(&next) {
        tracing::warn!("cannot record the new configuration, restoring the previous one: {e}");
        if let Err(r) = replace_file(&path, &before) {
            tracing::error!("cannot restore the driver configuration {}: {r}", path.display());
        }
        return Err(Failure::from(e));
    }
    *owned = next;
    Ok(true)
}

/// Replaces `path` with `bytes` in one step: the file holds either the old
/// or the new content, also after a crash.
fn replace_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_adapter_is_recognized_by_its_instance_not_its_display_name() {
        let path = r"\\?\ROOT#MttVDD#0000#{5b45201d-f2f2-4f3b-85bb-30ff1f953599}";
        assert!(adapter_path_matches(path, r"ROOT\MTTVDD\0000"));
        assert!(!adapter_path_matches(path, r"ROOT\MTTVDD\0001"));
        assert!(!adapter_path_matches(path, r"ROOT\MTTVDD\000"));
        assert!(!adapter_path_matches(r"\\?\ROOT#DISPLAY#0000#{x}", r"ROOT\MTTVDD\0000"));
        assert!(!adapter_path_matches("", r"ROOT\MTTVDD\0000"));
    }

    fn owned_config(dir: &std::path::Path) -> Ownership {
        let path = dir.join("vdd_settings.xml");
        let template = "<?xml version='1.0' encoding='utf-8'?>\n<vdd_settings>\n    <monitors>\n        <count>1</count>\n    </monitors>\n    <global>\n        <g_refresh_rate>60</g_refresh_rate>\n    </global>\n    <resolutions>\n    </resolutions>\n</vdd_settings>\n";
        let text = display_driver::render_config(template).unwrap();
        std::fs::write(&path, &text).unwrap();
        Ownership {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            driver_version: "test".into(),
            config: Some(display_driver::OwnedConfig {
                path: path.display().to_string(),
                sha256: display_driver::sha256_hex(text.as_bytes()),
            }),
            shared: false,
            token: None,
        }
    }

    #[test]
    fn a_failed_record_of_a_new_mode_restores_the_configuration() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut owned = owned_config(dir);
        let path = PathBuf::from(&owned.config.as_ref().unwrap().path);
        let before = std::fs::read(&path).unwrap();
        let recorded = owned.clone();
        let mode = DisplayMode { width: 1366, height: 768, refresh_hz: 75 };

        let r = update_config(&mut owned, mode, |_| Err(std::io::Error::other("disk full")));
        assert!(r.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before, "the previous configuration is back");
        assert_eq!(owned, recorded, "the record is unchanged");
        assert_eq!(display_driver::sha256_hex(&before), owned.config.as_ref().unwrap().sha256);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1, "no temporary file is left");

        // The next attempt is not mistaken for someone else's change.
        let mut saved = None;
        assert_eq!(update_config(&mut owned, mode, |o| {
            saved = Some(o.clone());
            Ok(())
        }), Ok(true));
        let after = std::fs::read(&path).unwrap();
        assert_ne!(after, before);
        assert_eq!(saved.as_ref(), Some(&owned));
        assert_eq!(display_driver::sha256_hex(&after), owned.config.as_ref().unwrap().sha256);
    }

    fn luid(low: u32) -> LUID {
        LUID { LowPart: low, HighPart: 0 }
    }

    fn source(adapter: u32, x: i32, width: u32, height: u32) -> DISPLAYCONFIG_MODE_INFO {
        let mut m: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
        m.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
        m.adapterId = luid(adapter);
        m.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
            width,
            height,
            pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
            position: POINTL { x, y: 0 },
        };
        m
    }

    /// As Windows reports an active path to callers aware of virtual modes:
    /// without a group, also for displays with a picture of their own.
    fn path(adapter: u32, mode: u32) -> DISPLAYCONFIG_PATH_INFO {
        let mut p: DISPLAYCONFIG_PATH_INFO = unsafe { zeroed() };
        p.sourceInfo.adapterId = luid(adapter);
        p.targetInfo.adapterId = luid(adapter);
        p.targetInfo.id = 7;
        p.targetInfo.Anonymous.modeInfoIdx = 9 << 16 | 8;
        p.flags = DISPLAYCONFIG_PATH_ACTIVE | PATH_SUPPORT_VIRTUAL_MODE;
        p.sourceInfo.Anonymous.modeInfoIdx = mode << 16 | HALF_INVALID;
        p
    }

    fn grouped(mut p: DISPLAYCONFIG_PATH_INFO, group: u32) -> DISPLAYCONFIG_PATH_INFO {
        let raw = unsafe { p.sourceInfo.Anonymous.modeInfoIdx };
        p.sourceInfo.Anonymous.modeInfoIdx = raw & !HALF_INVALID | group;
        p
    }

    fn bytes<T>(v: &T) -> Vec<u8> {
        unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) }.to_vec()
    }

    #[test]
    fn mode_indexes_are_read_by_what_the_path_supports() {
        let mut p = grouped(path(1, 5), 3);
        assert_eq!((clone_group(&p), source_mode_index(&p), target_mode_index(&p)), (Some(3), 5, 9));
        p = path(1, 5);
        assert_eq!((clone_group(&p), source_mode_index(&p)), (None, 5));
        p.flags = DISPLAYCONFIG_PATH_ACTIVE;
        p.sourceInfo.Anonymous.modeInfoIdx = 2;
        p.targetInfo.Anonymous.modeInfoIdx = 4;
        assert_eq!((clone_group(&p), source_mode_index(&p), target_mode_index(&p)), (None, 2, 4));
    }

    fn target_mode(adapter: u32, id: u32) -> DISPLAYCONFIG_MODE_INFO {
        let mut m: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
        m.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_TARGET;
        m.adapterId = luid(adapter);
        m.id = id;
        m
    }

    #[test]
    fn mirroring_names_every_mode_and_leaves_the_other_displays_alone() {
        // Two displays on a GPU, the main one second, and DeskPane's adapter.
        let mut paths = vec![path(1, 0), path(1, 1), path(2, 2)];
        paths[1].sourceInfo.id = 1;
        paths[2].sourceInfo.id = 3; // Non-zero source id must be preserved.
        paths[0].targetInfo.Anonymous.modeInfoIdx = 3 << 16 | 8;
        paths[1].targetInfo.Anonymous.modeInfoIdx = 4 << 16 | 9;
        paths[2].targetInfo.Anonymous.modeInfoIdx = 5 << 16 | 10;
        let mut modes = vec![
            source(1, 3840, 1920, 1080),
            source(1, 0, 3840, 2160),
            source(2, 5760, 3840, 2160),
            target_mode(1, 7),
            target_mode(1, 7),
            target_mode(2, 7),
        ];
        modes[1].id = 1;
        modes[2].id = 3;
        let fixed = |paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO]| {
            (paths[..2].iter().map(bytes).collect::<Vec<_>>(), modes[..2].iter().map(bytes).collect::<Vec<_>>())
        };
        let before = fixed(&paths, &modes);
        assert!(!plan_layout(&mut paths, &mut modes, 2, false).unwrap(), "extends already");

        assert!(plan_layout(&mut paths, &mut modes, 2, true).unwrap());
        assert!(same_picture(&paths[1], &paths[2], &modes) && !same_picture(&paths[0], &paths[2], &modes));
        assert!(same_luid(paths[2].sourceInfo.adapterId, luid(2)), "the source stays on DeskPane's adapter");
        assert_eq!(paths[2].sourceInfo.id, 3, "the source id is preserved");
        assert_eq!(source_rect(&paths[2], &modes), Some((0, 0, 3840, 2160)), "the size and place of the main display");
        // Both target mode index and desktop image index are preserved (clone2).
        assert_eq!((source_mode_index(&paths[2]), target_mode_index(&paths[2])), (2, 5), "nothing left to pick");
        assert_eq!(unsafe { paths[2].targetInfo.Anonymous.modeInfoIdx } & HALF_INVALID, 10, "desktop image index kept");
        assert_eq!(modes.len(), 6, "no duplicate mode entries added");
        assert_eq!(fixed(&paths, &modes), before, "nothing of the other displays changes");
        assert!(!plan_layout(&mut paths, &mut modes, 2, true).unwrap(), "mirrors already");

        assert!(plan_layout(&mut paths, &mut modes, 2, false).unwrap());
        assert!(paths[..2].iter().all(|p| !same_picture(p, &paths[2], &modes)));
        assert_eq!(source_rect(&paths[2], &modes), Some((5760, 0, 3840, 2160)), "right of all others");
        assert_eq!(modes.len(), 6);
        assert_eq!(fixed(&paths, &modes), before);
    }

    #[test]
    fn mirroring_refuses_missing_target_modes() {
        let mut paths = vec![path(1, 0), path(2, 1)];
        let mut modes = vec![source(1, 0, 3840, 2160), source(2, 3840, 3840, 2160)];
        // Target mode index 9 is out of bounds: must refuse instead of letting Windows drop to 720p.
        assert!(plan_layout(&mut paths, &mut modes, 1, true).is_err());
        assert_eq!(source_rect(&paths[1], &modes), Some((3840, 0, 3840, 2160)));
    }

    #[test]
    fn displays_of_different_sizes_are_never_mirrored() {
        // As measured: an 800x600 display made Windows shrink the main one.
        let mut paths = vec![path(1, 0), path(2, 1)];
        let mut modes = vec![source(1, 0, 3840, 2160), source(2, 3840, 800, 600)];
        assert!(plan_layout(&mut paths, &mut modes, 1, true).is_err());
        assert_eq!(source_rect(&paths[1], &modes), Some((3840, 0, 800, 600)), "nothing was planned");
    }

    #[test]
    fn a_mirror_is_recognized_however_windows_reports_it() {
        let modes = vec![source(1, 0, 3840, 2160), source(2, 0, 3840, 2160), source(2, 3840, 3840, 2160)];
        assert!(same_picture(&path(1, 0), &path(2, 1), &modes), "two sources at one place");
        assert!(!same_picture(&path(1, 0), &path(2, 2), &modes));
        assert!(same_picture(&grouped(path(1, 0), 1), &grouped(path(2, HALF_INVALID), 1), &modes), "a group");
        assert!(!same_picture(&grouped(path(1, 0), 1), &grouped(path(2, 2), 0), &modes));
        // One source, which extending replaces with the display's own.
        let mut paths = vec![path(1, 0), path(2, 0)];
        paths[1].sourceInfo = paths[0].sourceInfo;
        let mut modes = vec![source(1, 0, 3840, 2160)];
        let main = (bytes(&paths[0]), bytes(&modes[0]));
        assert!(plan_layout(&mut paths, &mut modes, 1, false).unwrap());
        assert!(!same_picture(&paths[0], &paths[1], &modes));
        assert!(same_luid(paths[1].sourceInfo.adapterId, luid(2)));
        assert_eq!(source_rect(&paths[1], &modes), Some((3840, 0, 3840, 2160)));
        assert_eq!((bytes(&paths[0]), bytes(&modes[0])), main, "the main display's mode is not reused");
    }

    #[test]
    fn mirroring_needs_a_main_display() {
        let mut paths = [path(2, 0)];
        assert!(plan_layout(&mut paths, &mut vec![source(2, 0, 1920, 1080)], 0, true).is_err());
    }

    /// One source and one target mode for each display, as `query_plain`.
    fn plain(adapter: u32, target: u32, x: i32, width: u32, height: u32) -> (DISPLAYCONFIG_PATH_INFO, Vec<DISPLAYCONFIG_MODE_INFO>) {
        let mut p = path(adapter, 0);
        p.flags = DISPLAYCONFIG_PATH_ACTIVE;
        p.targetInfo.id = target;
        p.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
        p.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL { Numerator: 60_000, Denominator: 1001 };
        p.sourceInfo.Anonymous.modeInfoIdx = 1;
        p.targetInfo.Anonymous.modeInfoIdx = 0;
        let native = Native {
            source: 0, pixel_format: DISPLAYCONFIG_PIXELFORMAT_32BPP, technology: 5, rotation: 1, scaling: 1,
            refresh: (60_000, 1001), scan_line: 1, pixel_rate: 594_000_000, h_sync: (135_000, 1), v_sync: (60_000, 1001),
            active: (width, height), total: (width + 560, height + 90), standard: 0xff, signal_scan_line: 1,
        };
        (p, vec![native.target_mode(luid(adapter), target), source(adapter, x, width, height)])
    }

    #[test]
    fn replacing_primary_keeps_unrelated_secondary_displays() {
        let (mut p_main, m_main) = plain(1, 520, 0, 3840, 2160);
        let (mut p_sec, m_sec) = plain(3, 777, 3840, 1920, 1080);
        let (mut p_ours, m_ours) = plain(2, 256, 5760, 2560, 1440);
        p_main.targetInfo.Anonymous.modeInfoIdx = 0;
        p_main.sourceInfo.Anonymous.modeInfoIdx = 1;
        p_sec.targetInfo.Anonymous.modeInfoIdx = 2;
        p_sec.sourceInfo.Anonymous.modeInfoIdx = 3;
        p_ours.targetInfo.Anonymous.modeInfoIdx = 4;
        p_ours.sourceInfo.Anonymous.modeInfoIdx = 5;
        let modes: Vec<_> = m_main.into_iter().chain(m_sec).chain(m_ours).collect();
        let (paths, planned) = plan_replace_primary(&[p_main, p_sec, p_ours], &modes, 2, None).unwrap();
        assert_eq!(paths.len(), 2, "only original primary is turned off");
        assert_eq!(planned.len(), 4, "source and target mode for ours and secondary");
        assert_eq!(source_rect(&paths[0], &planned), Some((0, 0, 2560, 1440)), "ours is main");
        assert_eq!(source_rect(&paths[1], &planned), Some((3840, 0, 1920, 1080)), "secondary untouched");
        assert!(same_luid(paths[1].targetInfo.adapterId, luid(3)) && paths[1].targetInfo.id == 777);
    }

    #[test]
    fn replacing_by_identity_skips_the_displaced_primary_only() {
        let (main, m_main) = plain(1, 520, -2560, 2560, 1440);
        let (mut secondary, m_sec) = plain(3, 777, 3840, 1920, 1080);
        let (mut ours, m_ours) = plain(2, 256, 0, 3840, 2160);
        secondary.targetInfo.Anonymous.modeInfoIdx = 2;
        secondary.sourceInfo.Anonymous.modeInfoIdx = 3;
        ours.targetInfo.Anonymous.modeInfoIdx = 4;
        ours.sourceInfo.Anonymous.modeInfoIdx = 5;
        let modes: Vec<_> = m_main.into_iter().chain(m_sec).chain(m_ours).collect();
        let (paths, planned) = plan_replace_primary(&[main, secondary, ours], &modes, 2, Some(0)).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(source_rect(&paths[0], &planned), Some((0, 0, 3840, 2160)));
        assert_eq!(source_rect(&paths[1], &planned), Some((3840, 0, 1920, 1080)));
        assert_eq!(paths[1].targetInfo.id, 777);
    }

    #[test]
    fn replacing_passes_only_the_virtual_display_in_its_own_mode() {
        let (p, modes) = plain(2, 256, 3840, 2560, 1440);
        let (paths, planned) = plan_replace(&p, &modes).unwrap();
        assert_eq!((paths.len(), planned.len()), (1, 2), "displays that are not mentioned go off");
        assert_eq!(source_rect(&paths[0], &planned), Some((0, 0, 2560, 1440)), "the main display now");
        assert_eq!(bytes(&planned[target_mode_index(&paths[0])]), bytes(&modes[0]), "the signal is kept");
        assert!(plan_replace(&p, &modes[..1]).is_err(), "nothing is left for Windows to choose");
    }

    #[test]
    fn displays_come_back_exactly_also_after_a_restart_with_other_adapter_ids() {
        let (p, modes) = plain(1, 520, 0, 3840, 2160);
        let native = Native::of(&p, &modes).unwrap();
        let saved = SavedDisplay {
            output: Output {
                id: "DISPLAY1".into(), device_path: "PHL".into(), ours: false, x: 0, y: 0, width: 3840, height: 2160,
                refresh_millihz: 59_940, scale: 150, primary: true, cloned: false,
            },
            // As read back from the record on disk.
            native: serde_json::from_str(&serde_json::to_string(&native).unwrap()).unwrap(),
        };
        let target = |adapter, id, path: &str, ours| Target { adapter: luid(adapter), id, path: path.into(), ours };
        let displays = std::slice::from_ref(&saved);

        // The same session: byte for byte what Windows reported.
        let (paths, planned) = plan_restore(displays, &[target(1, 520, "PHL", false)], None).unwrap();
        assert_eq!(paths.len(), 1);
        let (s, t) = (source_mode_index(&paths[0]), target_mode_index(&paths[0]));
        assert_eq!((bytes(&planned[s]), bytes(&planned[t])), (bytes(&modes[1]), bytes(&modes[0])));
        assert_eq!(Native::of(&paths[0], &planned), Some(native));

        // After a restart the adapter has another LUID, and the monitor may be
        // on another target. DeskPane's display stays to the right.
        let now = [target(2, 256, "MTT", true), target(9, 521, "PHL", false)];
        let (paths, planned) = plan_restore(displays, &now, Some(plain(2, 256, 0, 2560, 1440))).unwrap();
        assert_eq!(paths.len(), 2);
        assert!(same_luid(paths[0].sourceInfo.adapterId, luid(9)) && paths[0].targetInfo.id == 521);
        assert_eq!(source_rect(&paths[0], &planned), Some((0, 0, 3840, 2160)));
        assert_eq!(source_rect(&paths[1], &planned), Some((3840, 0, 2560, 1440)));
        assert!(planned[target_mode_index(&paths[1])].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET);

        assert!(plan_restore(displays, &now[..1], None).is_err(), "not connected");
        // Two monitors that duplicated each other share their source again.
        let mut twin = saved.clone();
        twin.output.device_path = "TWIN".into();
        let both = [saved.clone(), twin];
        let now = [target(1, 520, "PHL", false), target(1, 521, "TWIN", false)];
        let (paths, planned) = plan_restore(&both, &now, None).unwrap();
        assert_eq!(planned.len(), 3);
        assert!(same_source(&paths[0], &paths[1]) && source_mode_index(&paths[0]) == source_mode_index(&paths[1]));
    }

    #[test]
    fn a_mirroring_display_leaves_without_touching_the_others() {
        let mut paths = vec![path(1, 0), grouped(path(2, 1), 1)];
        let main = bytes(&paths[0]);
        assert_eq!(plan_detach(&mut paths, &[false, true]), 1);
        assert_eq!(bytes(&paths[0]), main);
        assert_eq!(paths[1].flags & DISPLAYCONFIG_PATH_ACTIVE, 0);
        assert_eq!(clone_group(&paths[1]), None, "in no group");
        assert_eq!(unsafe { paths[1].targetInfo.Anonymous.modeInfoIdx }, DISPLAYCONFIG_PATH_MODE_IDX_INVALID);
        assert_eq!(plan_detach(&mut paths, &[false, false]), 0);
    }

    #[test]
    fn refresh_rates_keep_their_fraction() {
        assert_eq!(millihz(60, 1), 60_000);
        assert_eq!(millihz(60000, 1001), 59_940);
        assert_eq!(millihz(100, 1), 100_000);
        assert_eq!(millihz(1, 0), 0);
    }

    fn config_diffs(
        raw_paths: &[DISPLAYCONFIG_PATH_INFO],
        raw_modes: &[DISPLAYCONFIG_MODE_INFO],
        restored_paths: &[DISPLAYCONFIG_PATH_INFO],
        restored_modes: &[DISPLAYCONFIG_MODE_INFO],
    ) -> Vec<String> {
        let mut diffs = Vec::new();
        if raw_paths.len() != restored_paths.len() {
            diffs.push(format!("path count raw={} restored={}", raw_paths.len(), restored_paths.len()));
            return diffs;
        }
        for (i, (r, p)) in raw_paths.iter().zip(restored_paths.iter()).enumerate() {
            if r.flags != p.flags {
                diffs.push(format!("path[{i}].flags raw={:#x} restored={:#x}", r.flags, p.flags));
            }
            if !same_luid(r.sourceInfo.adapterId, p.sourceInfo.adapterId)
                || r.sourceInfo.id != p.sourceInfo.id
            {
                diffs.push(format!(
                    "path[{i}].source raw=id:{} restored=id:{}",
                    r.sourceInfo.id, p.sourceInfo.id
                ));
            }
            if !same_luid(r.targetInfo.adapterId, p.targetInfo.adapterId)
                || r.targetInfo.id != p.targetInfo.id
            {
                diffs.push(format!(
                    "path[{i}].target raw=id:{} restored=id:{}",
                    r.targetInfo.id, p.targetInfo.id
                ));
            }
            if r.targetInfo.outputTechnology != p.targetInfo.outputTechnology
                || r.targetInfo.rotation != p.targetInfo.rotation
                || r.targetInfo.scaling != p.targetInfo.scaling
                || r.targetInfo.scanLineOrdering != p.targetInfo.scanLineOrdering
                || r.targetInfo.refreshRate.Numerator != p.targetInfo.refreshRate.Numerator
                || r.targetInfo.refreshRate.Denominator != p.targetInfo.refreshRate.Denominator
            {
                diffs.push(format!(
                    "path[{i}].targetInfo mismatch tech={}/{} rot={}/{} scale={}/{} scan={}/{} hz={}:{}/{}:{}",
                    r.targetInfo.outputTechnology,
                    p.targetInfo.outputTechnology,
                    r.targetInfo.rotation,
                    p.targetInfo.rotation,
                    r.targetInfo.scaling,
                    p.targetInfo.scaling,
                    r.targetInfo.scanLineOrdering,
                    p.targetInfo.scanLineOrdering,
                    r.targetInfo.refreshRate.Numerator,
                    r.targetInfo.refreshRate.Denominator,
                    p.targetInfo.refreshRate.Numerator,
                    p.targetInfo.refreshRate.Denominator,
                ));
            }
            let r_src = raw_modes.get(source_mode_index(r));
            let p_src = restored_modes.get(source_mode_index(p));
            if r_src.map(bytes) != p_src.map(bytes) {
                diffs.push(format!("path[{i}].sourceMode bytes differ"));
            }
            let r_tgt = raw_modes.get(target_mode_index(r));
            let p_tgt = restored_modes.get(target_mode_index(p));
            if r_tgt.map(bytes) != p_tgt.map(bytes) {
                diffs.push(format!("path[{i}].targetMode bytes differ"));
            }
        }
        diffs
    }

    #[test]
    fn capture_from_uses_plain_source_geometry_consistently() {
        // Simulate a virtual-mode-aware Output whose geometry differs from query_plain().
        let (p, modes) = plain(1, 520, 0, 1920, 1080);
        let outputs = vec![Output {
            id: "DISPLAY1".into(),
            device_path: String::new(), // matched via helper below with direct monitor_path check
            ours: false,
            x: 100,
            y: 200,
            width: 3840,
            height: 2160,
            refresh_millihz: 59_940,
            scale: 150,
            primary: false,
            cloned: false,
        }];
        let mut plain_path = p;
        plain_path.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
        let path_key = monitor_path(&plain_path);
        let mut matched_outputs = outputs;
        matched_outputs[0].device_path = path_key.clone();
        // If there's no monitor path in the synthetic struct, verify direct Native + geometry consistency.
        let captured = capture_from(&matched_outputs, &[plain_path], &modes);
        if path_key.is_empty() {
            assert!(captured.is_empty(), "empty monitor device paths are never recorded");
        } else {
            assert_eq!(captured.len(), 1);
            assert_eq!(
                (captured[0].output.x, captured[0].output.y, captured[0].output.width, captured[0].output.height),
                (0, 0, 1920, 1080)
            );
            assert!(captured[0].output.primary);
        }
    }

    #[test]
    fn restore_plan_matches_plain_snapshot_fields_and_roundtrips() {
        let (p1, m1) = plain(1, 520, 0, 3840, 2160);
        let (mut p2, m2) = plain(1, 521, 3840, 2560, 1440);
        p2.sourceInfo.id = 1;
        p2.sourceInfo.Anonymous.modeInfoIdx = 3;
        p2.targetInfo.Anonymous.modeInfoIdx = 2;
        p2.targetInfo.scaling = DISPLAYCONFIG_SCALING_CENTERED;
        p2.targetInfo.rotation = DISPLAYCONFIG_ROTATION_ROTATE90;
        let mut m2 = m2;
        m2[1].id = 1;
        let raw_paths = vec![p1, p2];
        let raw_modes: Vec<_> = m1.into_iter().chain(m2).collect();
        let make_saved = |p: &DISPLAYCONFIG_PATH_INFO, path: &str, scale: u32| {
            let src = source_mode(p, &raw_modes).unwrap();
            let native = serde_json::to_value(Native::of(p, &raw_modes).unwrap()).unwrap();
            SavedDisplay {
                output: Output {
                    id: "DISPLAY1".into(),
                    device_path: path.into(),
                    ours: false,
                    x: src.position.x,
                    y: src.position.y,
                    width: src.width,
                    height: src.height,
                    refresh_millihz: 59_940,
                    scale,
                    primary: (src.position.x, src.position.y) == (0, 0),
                    cloned: false,
                },
                native,
            }
        };
        let displays = vec![
            make_saved(&raw_paths[0], "MON1", 150),
            make_saved(&raw_paths[1], "MON2", 100),
        ];
        let connected = vec![
            Target { adapter: luid(1), id: 520, path: "MON1".into(), ours: false },
            Target { adapter: luid(1), id: 521, path: "MON2".into(), ours: false },
        ];
        let (restored_paths, restored_modes) = plan_restore(&displays, &connected, None).unwrap();
        let diffs = config_diffs(&raw_paths, &raw_modes, &restored_paths, &restored_modes);
        assert!(diffs.is_empty(), "plan_restore diverged from plain snapshot: {diffs:?}");
    }

    /// Reads the current displays, records them and lets Windows validate the
    /// unmodified plain snapshot against the configuration `plan_restore`
    /// builds from it. Changes nothing.
    #[test]
    fn windows_accepts_the_recorded_displays() {
        let outputs = active_outputs(None).expect("QueryDisplayConfig");
        let (raw_paths, raw_modes) = query_plain().unwrap();
        let displays = capture_from(&outputs, &raw_paths, &raw_modes);
        if displays.is_empty() {
            return; // A session without a monitor, such as a service.
        }
        let connected = targets(None).unwrap();
        assert!(displays.iter().all(|d| connected.iter().any(|t| t.path == d.output.device_path)));
        let (mut restored_paths, mut restored_modes) = plan_restore(&displays, &connected, None).unwrap();
        let diffs = config_diffs(&raw_paths, &raw_modes, &restored_paths, &restored_modes);
        let mut raw_paths_v = raw_paths.clone();
        let mut raw_modes_v = raw_modes.clone();
        let raw_r = set_plain(&mut raw_paths_v, &mut raw_modes_v, SDC_VALIDATE);
        let restored_r = set_plain(&mut restored_paths, &mut restored_modes, SDC_VALIDATE);
        assert!(
            diffs.is_empty() || displays.len() != raw_paths.len(),
            "plan_restore diverged from raw query_plain (raw_r={raw_r}, restored_r={restored_r}): {diffs:?}"
        );
        if raw_r == ERROR_SUCCESS as i32 || raw_r == ERROR_ACCESS_DENIED as i32 {
            assert_eq!(
                restored_r, raw_r,
                "plan_restore validation ({restored_r}) disagreed with raw query_plain ({raw_r}); diffs={diffs:?}"
            );
        } else {
            // A virtual/non-interactive display driver rejected its own unmodified
            // query_plain() snapshot. Prove plan_restore matches it identically
            // and never turns a passing raw snapshot into a failure.
            assert_eq!(
                displays.len(),
                raw_paths.len(),
                "some active plain paths were omitted from capture (raw_r={raw_r}, restored_r={restored_r})"
            );
            assert!(diffs.is_empty(), "raw_r={raw_r} restored_r={restored_r} diffs={diffs:?}");
            assert_eq!(
                restored_r, raw_r,
                "plan_restore validation ({restored_r}) disagreed with unmodified snapshot ({raw_r})"
            );
        }
    }

    /// Reads the current layout. Changes nothing.
    #[test]
    fn reading_the_layout_is_read_only_and_finds_one_main_display() {
        let outputs = active_outputs(Some(r"ROOT\MTTVDD\9999")).expect("QueryDisplayConfig");
        if outputs.is_empty() {
            return; // A session without a display, such as a service.
        }
        assert!(outputs.iter().all(|o| !o.ours));
        assert_eq!(outputs.iter().filter(|o| o.primary).count(), 1, "{outputs:?}");
        for o in &outputs {
            assert!(o.id.starts_with("DISPLAY"), "{o:?}");
            assert!(o.scale >= 100, "{o:?}");
            assert!(!display_modes(&o.id).is_empty());
        }
    }
}
