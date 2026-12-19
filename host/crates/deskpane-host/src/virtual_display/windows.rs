//! The virtual display on Windows. The adapter is the device recorded by the
//! installer in the protected state directory. Its display is found through
//! the adapter's device path, never through its `DISPLAYn` name.

use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::{null, null_mut};

use deskpane_protocol::DisplayMode;
use windows_sys::Win32::Devices::Display::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;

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

/// The active paths and their modes.
fn query_active() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), Failure> {
    unsafe {
        let mut paths = Vec::new();
        let mut modes = Vec::new();
        // The topology can change between the two calls.
        for _ in 0..3 {
            let (mut np, mut nm) = (0u32, 0u32);
            let r = GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm);
            if r != ERROR_SUCCESS {
                return Err(fail("GetDisplayConfigBufferSizes", r));
            }
            paths = vec![zeroed::<DISPLAYCONFIG_PATH_INFO>(); np as usize];
            modes = vec![zeroed::<DISPLAYCONFIG_MODE_INFO>(); nm as usize];
            let r = QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), null_mut());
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
pub fn detach(instance_id: &str) -> Result<usize, Failure> {
    let (mut paths, mut modes) = query_active()?;
    let mut detached = 0;
    for p in &mut paths {
        if adapter_path_matches(&adapter_path(p), instance_id) {
            p.flags &= !DISPLAYCONFIG_PATH_ACTIVE;
            p.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            p.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            detached += 1;
        }
    }
    if detached == 0 {
        return Ok(0);
    }
    let r = unsafe {
        SetDisplayConfig(
            paths.len() as u32,
            paths.as_mut_ptr(),
            modes.len() as u32,
            modes.as_mut_ptr(),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
        )
    };
    if r != ERROR_SUCCESS as i32 {
        return Err(fail("SetDisplayConfig", r as u32));
    }
    Ok(detached)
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

/// Every active path, with `ours` set for paths of `instance_id`.
pub fn active_outputs(instance_id: Option<&str>) -> Result<Vec<Output>, Failure> {
    let (paths, modes) = query_active()?;
    unsafe {
        let mut out = Vec::with_capacity(paths.len());
        for p in &paths {
            let mut source: DISPLAYCONFIG_SOURCE_DEVICE_NAME = zeroed();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source.header.adapterId = p.sourceInfo.adapterId;
            source.header.id = p.sourceInfo.id;
            DisplayConfigGetDeviceInfo(&mut source.header);
            let mut target: DISPLAYCONFIG_TARGET_DEVICE_NAME = zeroed();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target.header.adapterId = p.targetInfo.adapterId;
            target.header.id = p.targetInfo.id;
            DisplayConfigGetDeviceInfo(&mut target.header);

            let (mut x, mut y, mut w, mut h) = (0, 0, 0, 0);
            let si = p.sourceInfo.Anonymous.modeInfoIdx as usize;
            if si < modes.len() && modes[si].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                let m = modes[si].Anonymous.sourceMode;
                (x, y, w, h) = (m.position.x, m.position.y, m.width, m.height);
            }
            let mut refresh = millihz(p.targetInfo.refreshRate.Numerator, p.targetInfo.refreshRate.Denominator);
            let ti = p.targetInfo.Anonymous.modeInfoIdx as usize;
            if ti < modes.len() && modes[ti].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET {
                let v = modes[ti].Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq;
                refresh = millihz(v.Numerator, v.Denominator);
            }
            let shared = paths
                .iter()
                .filter(|q| {
                    q.sourceInfo.id == p.sourceInfo.id
                        && q.sourceInfo.adapterId.LowPart == p.sourceInfo.adapterId.LowPart
                        && q.sourceInfo.adapterId.HighPart == p.sourceInfo.adapterId.HighPart
                })
                .count();
            let gdi = from_wide(&source.viewGdiDeviceName);
            out.push(Output {
                id: gdi.trim_start_matches(r"\\.\").to_owned(),
                device_path: from_wide(&target.monitorDevicePath),
                ours: instance_id.is_some_and(|id| adapter_path_matches(&adapter_path(p), id)),
                x,
                y,
                width: w,
                height: h,
                refresh_millihz: refresh,
                // The main display is the one at the origin.
                primary: (x, y) == (0, 0),
                cloned: shared > 1,
            });
        }
        Ok(out)
    }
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

    fn add_mode(&mut self, mode: DisplayMode) -> Result<bool, Failure> {
        let mut owned = self.ownership()?;
        // Another program's configuration offers what it offers.
        if owned.shared {
            return Ok(false);
        }
        let Some(config) = owned.config.as_mut() else {
            return Ok(false);
        };
        let bytes = std::fs::read(&config.path).map_err(Failure::from)?;
        if display_driver::sha256_hex(&bytes) != config.sha256 {
            tracing::info!("the driver configuration was changed by someone else, leaving it alone");
            return Ok(false);
        }
        let text = String::from_utf8(bytes).map_err(|_| Failure::new(reason::FAILED, "configuration is not UTF-8"))?;
        let Some(updated) = display_driver::add_mode(&text, mode).map_err(|e| Failure::new(reason::FAILED, e.0))? else {
            return Ok(false);
        };
        let tmp = format!("{}.tmp", config.path);
        std::fs::write(&tmp, updated.as_bytes()).map_err(Failure::from)?;
        std::fs::rename(&tmp, &config.path).map_err(Failure::from)?;
        config.sha256 = display_driver::sha256_hex(updated.as_bytes());
        driver::save_ownership(&self.state, &owned).map_err(Failure::from)?;
        Ok(true)
    }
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
            assert!(!display_modes(&o.id).is_empty());
        }
    }
}
