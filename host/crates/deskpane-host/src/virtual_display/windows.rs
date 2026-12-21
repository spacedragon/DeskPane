//! The virtual display on Windows. The adapter is the device recorded by the
//! installer in the protected state directory. Its display is found through
//! the adapter's device path, never through its `DISPLAYn` name.

use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::{null, null_mut};

use deskpane_protocol::{DisplayMode, VirtualDisplayLayout};
use windows_sys::Win32::Devices::Display::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::USER_DEFAULT_SCREEN_DPI;

use super::{reason, Adapter, Backend, Failure, Output};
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

/// Whether the way `plan_layout` mirrors is proven on real hardware to leave
/// the main display alone. Until then the display always extends the desktop.
const MIRROR_PROVEN: bool = false;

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

/// The active paths and their modes.
fn query_active() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), Failure> {
    const QUERY: u32 = QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE;
    unsafe {
        let mut paths = Vec::new();
        let mut modes = Vec::new();
        // The topology can change between the two calls.
        for _ in 0..3 {
            let (mut np, mut nm) = (0u32, 0u32);
            let r = GetDisplayConfigBufferSizes(QUERY, &mut np, &mut nm);
            if r != ERROR_SUCCESS {
                return Err(fail("GetDisplayConfigBufferSizes", r));
            }
            if np == 0 {
                // No display at all, as without a monitor. QueryDisplayConfig
                // would reject the empty buffers.
                return Ok((Vec::new(), Vec::new()));
            }
            paths = vec![zeroed::<DISPLAYCONFIG_PATH_INFO>(); np as usize];
            modes = vec![zeroed::<DISPLAYCONFIG_MODE_INFO>(); nm as usize];
            let r = QueryDisplayConfig(QUERY, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), null_mut());
            if r == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if r != ERROR_SUCCESS {
                return Err(fail("QueryDisplayConfig", r));
            }
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            break;
        }
        Ok((paths, modes))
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
            let mut target: DISPLAYCONFIG_TARGET_DEVICE_NAME = zeroed();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target.header.adapterId = p.targetInfo.adapterId;
            target.header.id = p.targetInfo.id;
            DisplayConfigGetDeviceInfo(&mut target.header);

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
                device_path: from_wide(&target.monitorDevicePath),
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

/// Changes path `ours` so that it shows `layout`. The other paths keep their
/// sources, targets and modes. Returns false if nothing needs to change.
///
/// Mirroring puts the source of DeskPane's display at the place of the main
/// display, the one at the origin, with the same size and format. It keeps
/// its own source: a source belongs to one adapter, so Windows refuses a path
/// from the GPU's source to DeskPane's target. Every mode is given, and the
/// display already has the size of the main display. Left a choice, Windows
/// picks a size that all displays of the picture share, and changes the main
/// display. In extend mode the source is to the right of all others.
fn plan_layout(
    paths: &mut [DISPLAYCONFIG_PATH_INFO],
    modes: &mut Vec<DISPLAYCONFIG_MODE_INFO>,
    ours: usize,
    layout: VirtualDisplayLayout,
) -> Result<bool, Failure> {
    let others = |i: &usize| *i != ours;
    let mirroring = (0..paths.len()).filter(others).any(|i| same_picture(&paths[i], &paths[ours], modes));
    if mirroring == (layout == VirtualDisplayLayout::Mirror) {
        return Ok(false);
    }
    let own = source_mode(&paths[ours], modes).map(|m| (m.width, m.height));
    let place = match layout {
        VirtualDisplayLayout::Mirror => {
            let main = (0..paths.len())
                .filter(others)
                .filter_map(|i| source_mode(&paths[i], modes))
                .find(|m| (m.position.x, m.position.y) == (0, 0))
                .ok_or_else(|| Failure::new(reason::FAILED, "no main display to mirror"))?;
            if own != Some((main.width, main.height)) {
                return Err(Failure::new(reason::FAILED, format!("{own:?} is not the size of the main display")));
            }
            main
        }
        VirtualDisplayLayout::Extend => {
            let (width, height) = own.unwrap_or((1920, 1080));
            let right = (0..paths.len())
                .filter(others)
                .filter_map(|i| source_rect(&paths[i], modes))
                .map(|(x, _, w, _)| x + w as i32)
                .max()
                .unwrap_or(0);
            DISPLAYCONFIG_SOURCE_MODE {
                width,
                height,
                pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                position: POINTL { x: right, y: 0 },
            }
        }
    };
    let adapter = paths[ours].targetInfo.adapterId;
    let mut mode: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
    mode.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
    mode.adapterId = adapter;
    // The driver offers one display, so its adapter has one source.
    mode.id = 0;
    mode.Anonymous.sourceMode = place;
    // Its previous mode, if any, belongs to the same source: a source has one.
    let index = match source_mode_index(&paths[ours]) {
        i if i < modes.len() && modes[i].id == mode.id && same_luid(modes[i].adapterId, adapter)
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
    p.sourceInfo.adapterId = adapter;
    p.sourceInfo.id = 0;
    p.sourceInfo.Anonymous.modeInfoIdx =
        if has_virtual_mode(p) { (index as u32) << 16 | HALF_INVALID } else { index as u32 };
    Ok(true)
}

/// Applies or validates `paths` and `modes`, as `query_active` returns them.
fn set_config(paths: &mut [DISPLAYCONFIG_PATH_INFO], modes: &mut [DISPLAYCONFIG_MODE_INFO], flags: u32) -> i32 {
    let flags = flags | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VIRTUAL_MODE_AWARE;
    unsafe { SetDisplayConfig(paths.len() as u32, paths.as_mut_ptr(), modes.len() as u32, modes.as_mut_ptr(), flags) }
}

/// Puts DeskPane's display in `layout`, see `Backend::set_layout`. If any
/// other display changed, the configuration read before is put back, and that
/// is checked too.
pub fn set_layout(instance_id: &str, layout: VirtualDisplayLayout) -> Result<(), Failure> {
    if layout == VirtualDisplayLayout::Mirror && !MIRROR_PROVEN {
        return Err(Failure::new(reason::FAILED, "mirroring is not proven on real hardware yet"));
    }
    let (original_paths, original_modes) = query_active()?;
    let ours = original_paths
        .iter()
        .position(|p| adapter_path_matches(&adapter_path(p), instance_id))
        .ok_or_else(|| Failure::new(reason::FAILED, "the display is not on the desktop"))?;
    let (mut paths, mut modes) = (original_paths.clone(), original_modes.clone());
    if !plan_layout(&mut paths, &mut modes, ours, layout)? {
        return Ok(());
    }
    let before = active_outputs(Some(instance_id))?;
    // Not saved to the display database, and without SDC_ALLOW_CHANGES:
    // Windows applies exactly this or refuses.
    let r = set_config(&mut paths, &mut modes, SDC_VALIDATE);
    if r != ERROR_SUCCESS as i32 {
        return Err(fail("SetDisplayConfig validation", r as u32));
    }
    let r = set_config(&mut paths, &mut modes, SDC_APPLY);
    if r != ERROR_SUCCESS as i32 {
        return Err(fail("SetDisplayConfig", r as u32));
    }
    // Success says nothing about the other displays: Windows has reported it
    // after shrinking the main display. Look at once, and again once late
    // changes such as the scale have arrived.
    let mut intact = true;
    for wait in [0, 700] {
        std::thread::sleep(std::time::Duration::from_millis(wait));
        intact = active_outputs(Some(instance_id)).is_ok_and(|now| super::placements(&now) == super::placements(&before));
        if !intact {
            break;
        }
    }
    if intact {
        return Ok(());
    }
    tracing::warn!("other displays changed, putting the previous configuration back");
    for _ in 0..2 {
        let r = set_config(&mut original_paths.clone(), &mut original_modes.clone(), SDC_APPLY);
        if r == ERROR_SUCCESS as i32 && settled(instance_id, &before) {
            return Err(Failure::new(reason::FAILED, "the layout would change other displays"));
        }
        tracing::error!("the previous display configuration is not back: {r}");
    }
    Err(Failure::new(reason::RESTORE_FAILED, "other displays changed and are not as before"))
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

    fn set_layout(&mut self, layout: VirtualDisplayLayout) -> Result<(), Failure> {
        let owned = self.ownership()?;
        set_layout(&owned.instance_id, layout)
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
    if let Err(f) = WindowsBackend::new(state.to_owned()).set_enabled(false) {
        tracing::warn!("cannot stop the virtual display: {}", f.detail);
        return;
    }
    if let Err(e) = super::Ledger::record(&mut ledger, false) {
        tracing::warn!("cannot record the stopped virtual display: {e}");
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

    #[test]
    fn mirroring_names_every_mode_and_leaves_the_other_displays_alone() {
        // Two displays on a GPU, the main one second, and DeskPane's adapter.
        let mut paths = vec![path(1, 0), path(1, 1), path(2, 2)];
        paths[1].sourceInfo.id = 1;
        let mut modes = vec![source(1, 3840, 1920, 1080), source(1, 0, 3840, 2160), source(2, 5760, 3840, 2160)];
        let fixed = |paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO]| {
            (paths[..2].iter().map(bytes).collect::<Vec<_>>(), modes[..2].iter().map(bytes).collect::<Vec<_>>())
        };
        let before = fixed(&paths, &modes);
        assert!(!plan_layout(&mut paths, &mut modes, 2, VirtualDisplayLayout::Extend).unwrap(), "extends already");

        assert!(plan_layout(&mut paths, &mut modes, 2, VirtualDisplayLayout::Mirror).unwrap());
        assert!(same_picture(&paths[1], &paths[2], &modes) && !same_picture(&paths[0], &paths[2], &modes));
        assert!(same_luid(paths[2].sourceInfo.adapterId, luid(2)), "the source stays on DeskPane's adapter");
        assert_eq!(source_rect(&paths[2], &modes), Some((0, 0, 3840, 2160)), "the size and place of the main display");
        // Windows shrank the main display when it could pick a mode.
        assert_eq!((source_mode_index(&paths[2]), target_mode_index(&paths[2])), (2, 9), "nothing left to pick");
        assert_eq!(modes.len(), 3, "one mode for each source");
        assert_eq!(fixed(&paths, &modes), before, "nothing of the other displays changes");
        assert!(!plan_layout(&mut paths, &mut modes, 2, VirtualDisplayLayout::Mirror).unwrap(), "mirrors already");

        assert!(plan_layout(&mut paths, &mut modes, 2, VirtualDisplayLayout::Extend).unwrap());
        assert!(paths[..2].iter().all(|p| !same_picture(p, &paths[2], &modes)));
        assert_eq!(source_rect(&paths[2], &modes), Some((5760, 0, 3840, 2160)), "right of all others");
        assert_eq!(modes.len(), 3);
        assert_eq!(fixed(&paths, &modes), before);
    }

    #[test]
    fn displays_of_different_sizes_are_never_mirrored() {
        // As measured: an 800x600 display made Windows shrink the main one.
        let mut paths = vec![path(1, 0), path(2, 1)];
        let mut modes = vec![source(1, 0, 3840, 2160), source(2, 3840, 800, 600)];
        assert!(plan_layout(&mut paths, &mut modes, 1, VirtualDisplayLayout::Mirror).is_err());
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
        assert!(plan_layout(&mut paths, &mut modes, 1, VirtualDisplayLayout::Extend).unwrap());
        assert!(!same_picture(&paths[0], &paths[1], &modes));
        assert!(same_luid(paths[1].sourceInfo.adapterId, luid(2)));
        assert_eq!(source_rect(&paths[1], &modes), Some((3840, 0, 3840, 2160)));
        assert_eq!((bytes(&paths[0]), bytes(&modes[0])), main, "the main display's mode is not reused");
    }

    #[test]
    fn mirroring_needs_a_main_display() {
        let mut paths = [path(2, 0)];
        assert!(plan_layout(&mut paths, &mut vec![source(2, 0, 1920, 1080)], 0, VirtualDisplayLayout::Mirror).is_err());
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
