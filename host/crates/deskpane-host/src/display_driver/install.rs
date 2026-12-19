//! The steps of an installation, in order, with rollback of whatever this
//! installation added. The elevated helper runs them against Windows, the
//! tests against a simulation.

use std::io;
use std::path::Path;

use super::{render_config, verify_archive, verify_files, OwnedConfig, Ownership, Outcome, Release};

/// Problem code of a device that was disabled on purpose.
pub const PROBLEM_DISABLED: u32 = 22;

/// A device with the hardware ID of the driver, present or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub instance_id: String,
    pub present: bool,
    /// DeskPane's owner property, set by the elevated installer only.
    /// Windows clears the friendly name when it installs the driver, so the
    /// name never identifies the device.
    pub owner: Option<String>,
    /// Windows problem code, `None` when it runs without one.
    pub problem: Option<u32>,
}

impl Device {
    pub fn usable(&self) -> bool {
        self.present && matches!(self.problem, None | Some(PROBLEM_DISABLED))
    }

    pub fn marked(&self) -> bool {
        self.owner.as_deref().is_some_and(|t| !t.is_empty())
    }
}

/// DeskPane's device: the recorded instance, carrying the recorded token if
/// the record has one. Only without any record, as after the service was
/// reinstalled, the one present device carrying DeskPane's owner property.
/// Conflicting evidence finds nothing: a record that matches no device never
/// falls back to another marked device, and several marked devices without
/// a record are ambiguous. Callers then leave every device alone.
pub fn find_ours<'a>(devices: &'a [Device], owned: Option<&Ownership>) -> Option<&'a Device> {
    match owned {
        Some(o) => devices.iter().find(|d| {
            d.present
                && d.instance_id.eq_ignore_ascii_case(&o.instance_id)
                && o.token.as_deref().is_none_or(|t| d.owner.as_deref() == Some(t))
        }),
        None => {
            let mut marked = devices.iter().filter(|d| d.present && d.marked());
            match (marked.next(), marked.next()) {
                (Some(d), None) => Some(d),
                _ => None,
            }
        }
    }
}

/// DeskPane's device as recorded, before it is started, stopped or
/// recovered: present under the recorded instance and carrying the recorded
/// token. Anything less fails closed, even a device DeskPane marked.
pub fn verified<'a>(devices: &'a [Device], owned: Option<&Ownership>) -> Result<&'a Device, &'static str> {
    let owned = owned.ok_or("no installation record")?;
    let token = owned.token.as_deref().ok_or("the installation record has no token")?;
    let device = devices
        .iter()
        .find(|d| d.instance_id.eq_ignore_ascii_case(&owned.instance_id))
        .filter(|d| d.present)
        .ok_or("the recorded adapter is gone")?;
    if device.owner.as_deref() != Some(token) {
        return Err("the recorded adapter no longer carries DeskPane's token");
    }
    Ok(device)
}

fn new_token() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signer {
    pub thumbprint: String,
    pub subject: String,
}

/// The driver package Windows actually bound to a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    /// The published name, such as `oem70.inf`.
    pub inf: String,
    /// The publisher of the package's catalog in the driver store.
    pub signer: Result<Signer, Outcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigState {
    /// No configuration and no redirection: DeskPane may create one.
    Absent,
    /// Another program configured the driver. It is reused as it is.
    Present,
}

/// Everything the installation does to the system.
pub trait System {
    fn service_installed(&mut self) -> bool;
    /// Copies the archive into a directory only administrators can change,
    /// and returns its content.
    fn stage_archive(&mut self, source: &Path) -> io::Result<Vec<u8>>;
    /// Extracts the staged archive there. Returns names and contents.
    fn extract(&mut self) -> io::Result<Vec<(String, Vec<u8>)>>;
    /// The verified Authenticode signer of an extracted file.
    fn signer(&mut self, file: &str) -> Result<Signer, Outcome>;
    fn devices(&mut self) -> io::Result<Vec<Device>>;
    fn ownership(&mut self) -> Option<Ownership>;
    /// The published name, such as `oem70.inf`, of the pinned package.
    fn published_package(&mut self) -> io::Result<Option<String>>;
    /// Adds the package to the driver store. Windows may ask the user.
    fn add_package(&mut self) -> Result<(), Outcome>;
    fn delete_package(&mut self, published: &str) -> io::Result<()>;
    /// A new, disabled device. `mark` identifies it afterwards.
    fn create_device(&mut self) -> Result<String, Outcome>;
    /// Installs the package on that one device. `Ok(true)` if Windows needs
    /// a restart.
    fn install_device(&mut self, instance_id: &str) -> Result<bool, Outcome>;
    /// The package the device runs on after `install_device`.
    fn bound_package(&mut self, instance_id: &str) -> io::Result<Option<Binding>>;
    fn remove_device(&mut self, instance_id: &str) -> io::Result<()>;
    fn config_state(&mut self) -> io::Result<ConfigState>;
    /// Creates the configuration folder with a protected ACL and writes the
    /// file. Returns its path.
    fn write_config(&mut self, xml: &str) -> io::Result<String>;
    fn remove_config(&mut self, path: &str) -> io::Result<()>;
    fn save_ownership(&mut self, ownership: &Ownership) -> io::Result<()>;
    /// Sets DeskPane's owner property and the friendly name of the device.
    fn mark(&mut self, instance_id: &str, token: &str) -> io::Result<()>;
    fn clean_staging(&mut self);
    /// The verified signer of every copy of the driver in the driver store,
    /// whoever added it. Empty when there is none.
    fn stored_signers(&mut self) -> io::Result<Vec<Result<Signer, Outcome>>>;
    /// Displays per adapter in the driver's current configuration, read
    /// without changing it. `None` without a configuration file, which
    /// means one display.
    fn configured_monitors(&mut self) -> io::Result<Option<u32>>;
}

struct Undo {
    package: Option<String>,
    device: Option<String>,
    config: Option<String>,
}

impl Undo {
    fn run(self, sys: &mut dyn System) {
        if let Some(path) = self.config {
            if let Err(e) = sys.remove_config(&path) {
                tracing::error!("cannot remove the configuration: {e}");
            }
        }
        if let Some(id) = self.device {
            if let Err(e) = sys.remove_device(&id) {
                tracing::error!("cannot remove the device {id}: {e}");
            }
        }
        if let Some(name) = self.package {
            if let Err(e) = sys.delete_package(&name) {
                tracing::error!("cannot remove the package {name}: {e}");
            }
        }
        sys.clean_staging();
    }
}

/// Windows picks the best-ranked package for a device, which may be another
/// copy of the driver than the one just verified. Success is only recorded
/// for the expected package, if one is expected, by the approved publisher.
fn check_binding(sys: &mut dyn System, instance_id: &str, release: &Release, expected: Option<&str>) -> Result<Binding, Outcome> {
    let binding = match sys.bound_package(instance_id) {
        Ok(Some(b)) => b,
        Ok(None) => {
            tracing::warn!(instance_id, "the device runs on no driver package");
            return Err(Outcome::DriverRejected);
        }
        Err(e) => {
            tracing::warn!(instance_id, "cannot read the driver package of the device: {e}");
            return Err(Outcome::DriverRejected);
        }
    };
    if let Some(expected) = expected {
        if !binding.inf.eq_ignore_ascii_case(expected) {
            tracing::warn!(bound = %binding.inf, expected, "the device runs on another copy of the driver");
            return Err(Outcome::DriverRejected);
        }
    }
    match &binding.signer {
        Ok(s) if s.thumbprint.eq_ignore_ascii_case(release.signer_thumbprint) && s.subject == release.signer_subject => {}
        Ok(s) => {
            tracing::warn!(bound = %binding.inf, ?s, "the bound package has another publisher");
            return Err(Outcome::UnexpectedPublisher);
        }
        Err(o) => {
            tracing::warn!(bound = %binding.inf, ?o, "the bound package has no valid signature");
            return Err(*o);
        }
    }
    Ok(binding)
}

pub fn install(sys: &mut dyn System, release: &Release, archive: &Path) -> Outcome {
    let outcome = run(sys, release, archive);
    tracing::info!(?outcome, "display driver installation finished");
    outcome
}

fn run(sys: &mut dyn System, release: &Release, archive: &Path) -> Outcome {
    if !sys.service_installed() {
        return Outcome::ServiceRequired;
    }
    let Ok(devices) = sys.devices() else {
        return Outcome::Failed;
    };
    let owned = sys.ownership();
    let ours = find_ours(&devices, owned.as_ref());
    if devices.iter().any(|d| d.present && Some(&d.instance_id) != ours.map(|o| &o.instance_id)) {
        return Outcome::ForeignDriver;
    }
    if let Some(device) = ours.filter(|d| d.usable()) {
        if owned.as_ref().is_some_and(|o| o.instance_id.eq_ignore_ascii_case(&device.instance_id)) {
            return Outcome::AlreadyInstalled;
        }
    }
    let repair = ours.map(|d| d.instance_id.clone());

    let bytes = match sys.stage_archive(archive) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("cannot stage the archive: {e}");
            sys.clean_staging();
            return Outcome::DownloadFailed;
        }
    };
    let mut undo = Undo { package: None, device: None, config: None };
    macro_rules! fail {
        ($outcome:expr) => {{
            undo.run(sys);
            return $outcome;
        }};
    }
    if let Err(o) = verify_archive(release, &bytes) {
        fail!(o);
    }
    let files = match sys.extract() {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("cannot extract the archive: {e}");
            fail!(Outcome::ChecksumMismatch);
        }
    };
    if let Err(o) = verify_files(release, &files) {
        fail!(o);
    }
    for file in ["MttVDD.cat", "MttVDD.dll"] {
        match sys.signer(file) {
            Ok(s) if s.thumbprint.eq_ignore_ascii_case(release.signer_thumbprint)
                && s.subject == release.signer_subject => {}
            Ok(s) => {
                tracing::warn!(file, ?s, "unexpected signer");
                fail!(Outcome::UnexpectedPublisher);
            }
            Err(o) => fail!(o),
        }
    }

    let before = match sys.published_package() {
        Ok(p) => p,
        Err(_) => fail!(Outcome::Failed),
    };
    if let Err(o) = sys.add_package() {
        fail!(o);
    }
    let published = match sys.published_package() {
        Ok(Some(name)) => {
            if before.is_none() {
                undo.package = Some(name.clone());
            }
            name
        }
        Ok(None) | Err(_) => fail!(Outcome::DriverRejected),
    };

    let instance = match repair {
        Some(id) => id,
        None => match sys.create_device() {
            Ok(id) => {
                undo.device = Some(id.clone());
                id
            }
            Err(o) => fail!(o),
        },
    };
    let restart = match sys.install_device(&instance) {
        Ok(r) => r,
        Err(o) => fail!(o),
    };
    if let Err(o) = check_binding(sys, &instance, release, Some(&published)) {
        fail!(o);
    }
    let token = owned.as_ref().and_then(|o| o.token.clone()).unwrap_or_else(new_token);
    if let Err(e) = sys.mark(&instance, &token) {
        tracing::error!("cannot mark the adapter: {e}");
        fail!(Outcome::DeviceFailed);
    }

    let config = match sys.config_state() {
        Ok(ConfigState::Absent) => {
            let template = files
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("vdd_settings.xml"))
                .and_then(|(_, b)| String::from_utf8(b.clone()).ok());
            match template.map(|t| render_config(&t)) {
                Some(Ok(xml)) => match sys.write_config(&xml) {
                    Ok(path) => {
                        undo.config = Some(path.clone());
                        Some(OwnedConfig { path, sha256: super::sha256_hex(xml.as_bytes()) })
                    }
                    Err(e) => {
                        // Never a success with a configuration in doubt.
                        tracing::error!("cannot write the configuration: {e}");
                        fail!(Outcome::Failed);
                    }
                },
                _ => None,
            }
        }
        Ok(ConfigState::Present) => None,
        Err(e) => {
            tracing::warn!("cannot inspect the driver configuration: {e}");
            None
        }
    };
    let ownership = Ownership {
        instance_id: instance,
        driver_version: release.driver_version.to_owned(),
        config,
        shared: false,
        token: Some(token),
    };
    if let Err(e) = sys.save_ownership(&ownership) {
        tracing::error!("cannot record the installation: {e}");
        fail!(Outcome::Failed);
    }
    sys.clean_staging();
    if restart {
        Outcome::RestartRequired
    } else {
        Outcome::Installed
    }
}

/// Adds DeskPane's own adapter on a driver another program installed,
/// as an alternative to `install`. Only the new adapter changes: no package
/// is added or removed, no configuration written, and the other program's
/// devices and displays stay as they are. The adapter offers only the modes
/// that program configured.
pub fn reuse(sys: &mut dyn System, release: &Release) -> Outcome {
    let outcome = run_reuse(sys, release);
    tracing::info!(?outcome, "reusing the installed display driver finished");
    outcome
}

fn run_reuse(sys: &mut dyn System, release: &Release) -> Outcome {
    if !sys.service_installed() {
        return Outcome::ServiceRequired;
    }
    let Ok(devices) = sys.devices() else {
        return Outcome::Failed;
    };
    let owned = sys.ownership();
    let ours = find_ours(&devices, owned.as_ref());
    if let Some(device) = ours.filter(|d| d.usable()) {
        if owned.as_ref().is_some_and(|o| o.instance_id.eq_ignore_ascii_case(&device.instance_id)) {
            return Outcome::AlreadyInstalled;
        }
    }
    // A marked device that is not clearly DeskPane's is conflicting
    // evidence: neither a new adapter nor a new record.
    if ours.is_none() && devices.iter().any(|d| d.present && d.marked()) {
        tracing::warn!("DeskPane's mark is on devices the record does not identify unambiguously");
        return Outcome::Failed;
    }
    let signers = match sys.stored_signers() {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("cannot inspect the driver store: {e}");
            return Outcome::Failed;
        }
    };
    if signers.is_empty() {
        tracing::warn!("no installed copy of the driver to reuse");
        return Outcome::Incompatible;
    }
    for signer in &signers {
        match signer {
            Ok(s) if s.thumbprint.eq_ignore_ascii_case(release.signer_thumbprint) && s.subject == release.signer_subject => {}
            other => {
                tracing::warn!(?other, "an installed copy of the driver has another publisher");
                return Outcome::Incompatible;
            }
        }
    }
    match sys.configured_monitors() {
        Ok(None | Some(1)) => {}
        Ok(Some(n)) => {
            tracing::warn!(n, "the other program configured several displays per adapter");
            return Outcome::Incompatible;
        }
        Err(e) => {
            tracing::warn!("cannot read the driver configuration: {e}");
            return Outcome::Incompatible;
        }
    }
    let mut undo = Undo { package: None, device: None, config: None };
    let instance = match ours {
        Some(d) => d.instance_id.clone(),
        None => match sys.create_device() {
            Ok(id) => {
                undo.device = Some(id.clone());
                id
            }
            Err(o) => {
                undo.run(sys);
                return o;
            }
        },
    };
    let restart = match sys.install_device(&instance) {
        Ok(r) => r,
        Err(o) => {
            undo.run(sys);
            return o;
        }
    };
    // Any installed copy will do, as long as its publisher is approved.
    if let Err(o) = check_binding(sys, &instance, release, None) {
        undo.run(sys);
        return o;
    }
    let token = owned.as_ref().and_then(|o| o.token.clone()).unwrap_or_else(new_token);
    if let Err(e) = sys.mark(&instance, &token) {
        tracing::error!("cannot mark the adapter: {e}");
        undo.run(sys);
        return Outcome::DeviceFailed;
    }
    let ownership = Ownership {
        instance_id: instance,
        driver_version: String::new(),
        config: None,
        shared: true,
        token: Some(token),
    };
    if let Err(e) = sys.save_ownership(&ownership) {
        tracing::error!("cannot record the adapter: {e}");
        undo.run(sys);
        return Outcome::Failed;
    }
    sys.clean_staging();
    if restart {
        Outcome::RestartRequired
    } else {
        Outcome::Installed
    }
}

/// Writes the record again for DeskPane's marked adapter after it was lost,
/// for example with the service's state folder. Changes no device, package
/// or configuration: the adapter must be the only one carrying DeskPane's
/// mark and run on a package by the approved publisher. The configuration is
/// no longer claimed, so it is never removed and only its modes are offered.
pub fn repair(sys: &mut dyn System, release: &Release) -> Outcome {
    let outcome = run_repair(sys, release);
    tracing::info!(?outcome, "repairing the display adapter record finished");
    outcome
}

fn run_repair(sys: &mut dyn System, release: &Release) -> Outcome {
    if !sys.service_installed() {
        return Outcome::ServiceRequired;
    }
    let Ok(devices) = sys.devices() else {
        return Outcome::Failed;
    };
    let owned = sys.ownership();
    if verified(&devices, owned.as_ref()).is_ok() {
        return Outcome::AlreadyInstalled;
    }
    // A record that names another device is conflicting evidence, not a
    // lost record: nothing is changed.
    if owned.is_some() {
        tracing::warn!("the record names a device that no longer matches");
        return Outcome::Failed;
    }
    let marked: Vec<_> = devices.iter().filter(|d| d.present && d.marked()).collect();
    let device = match marked.as_slice() {
        [d] if d.usable() => *d,
        [_] => return Outcome::DeviceFailed,
        [] => {
            tracing::warn!("no adapter carries DeskPane's mark");
            return Outcome::DeviceFailed;
        }
        _ => {
            tracing::warn!(n = marked.len(), "several adapters carry DeskPane's mark");
            return Outcome::Failed;
        }
    };
    let binding = match check_binding(sys, &device.instance_id, release, None) {
        Ok(b) => b,
        Err(o) => return o,
    };
    // On the pinned package DeskPane installed; otherwise on another
    // program's copy, as `reuse` would have set it up.
    let pinned = sys.published_package().ok().flatten();
    let shared = !pinned.is_some_and(|p| p.eq_ignore_ascii_case(&binding.inf));
    let ownership = Ownership {
        instance_id: device.instance_id.clone(),
        driver_version: if shared { String::new() } else { release.driver_version.to_owned() },
        config: None,
        shared,
        token: device.owner.clone(),
    };
    if let Err(e) = sys.save_ownership(&ownership) {
        tracing::error!("cannot record the adapter: {e}");
        return Outcome::Failed;
    }
    Outcome::Installed
}

#[cfg(test)]
pub(crate) mod sim {
    use super::*;
    use crate::display_driver::{sha256_hex, PINNED};

    /// A Windows that records every change.
    pub struct Sim {
        pub service: bool,
        pub archive: Vec<u8>,
        pub files: Vec<(String, Vec<u8>)>,
        pub signer: Result<Signer, Outcome>,
        pub devices: Vec<Device>,
        pub ownership: Option<Ownership>,
        pub published: Option<String>,
        pub add_package: Result<(), Outcome>,
        pub create: Result<String, Outcome>,
        pub install: Result<bool, Outcome>,
        pub config: ConfigState,
        pub config_written: Option<String>,
        pub save: bool,
        pub log: Vec<String>,
        pub stored: Vec<Result<Signer, Outcome>>,
        pub monitors: Option<u32>,
        /// What the device runs on; by default the published package.
        pub bound: Option<Binding>,
        pub write_fails: bool,
    }

    pub const TEMPLATE: &str = "<?xml version='1.0'?>\n<vdd_settings>\n<monitors><count>1</count></monitors>\n<global><g_refresh_rate>60</g_refresh_rate></global>\n<resolutions></resolutions>\n</vdd_settings>\n";

    impl Sim {
        /// Release digests that match the synthetic files.
        pub fn release(&self) -> Release {
            let files: Vec<(&'static str, &'static str)> = self
                .files
                .iter()
                .map(|(n, b)| (&*n.clone().leak(), &*sha256_hex(b).leak()))
                .collect();
            Release {
                files: files.leak(),
                archive_size: self.archive.len() as u64,
                archive_sha256: sha256_hex(&self.archive).leak(),
                ..PINNED
            }
        }
    }

    impl Default for Sim {
        fn default() -> Self {
            Self {
                service: true,
                archive: b"archive".to_vec(),
                files: vec![
                    ("MttVDD.cat".into(), b"cat".to_vec()),
                    ("MttVDD.dll".into(), b"dll".to_vec()),
                    ("MttVDD.inf".into(), b"inf".to_vec()),
                    ("vdd_settings.xml".into(), TEMPLATE.as_bytes().to_vec()),
                ],
                signer: Ok(Signer {
                    thumbprint: PINNED.signer_thumbprint.to_ascii_lowercase(),
                    subject: PINNED.signer_subject.into(),
                }),
                devices: Vec::new(),
                ownership: None,
                published: None,
                add_package: Ok(()),
                create: Ok(r"ROOT\MTTVDD\0000".into()),
                install: Ok(false),
                config: ConfigState::Absent,
                config_written: None,
                save: true,
                log: Vec::new(),
                stored: Vec::new(),
                monitors: None,
                bound: None,
                write_fails: false,
            }
        }
    }

    impl System for Sim {
        fn service_installed(&mut self) -> bool {
            self.service
        }
        fn stage_archive(&mut self, _: &Path) -> io::Result<Vec<u8>> {
            self.log.push("stage".into());
            Ok(self.archive.clone())
        }
        fn extract(&mut self) -> io::Result<Vec<(String, Vec<u8>)>> {
            Ok(self.files.clone())
        }
        fn signer(&mut self, _: &str) -> Result<Signer, Outcome> {
            self.signer.clone()
        }
        fn devices(&mut self) -> io::Result<Vec<Device>> {
            Ok(self.devices.clone())
        }
        fn ownership(&mut self) -> Option<Ownership> {
            self.ownership.clone()
        }
        fn published_package(&mut self) -> io::Result<Option<String>> {
            Ok(self.published.clone())
        }
        fn add_package(&mut self) -> Result<(), Outcome> {
            self.log.push("add package".into());
            self.add_package?;
            self.published.get_or_insert_with(|| "oem70.inf".into());
            Ok(())
        }
        fn delete_package(&mut self, name: &str) -> io::Result<()> {
            self.log.push(format!("delete package {name}"));
            self.published = None;
            Ok(())
        }
        fn create_device(&mut self) -> Result<String, Outcome> {
            self.log.push("create device".into());
            let id = self.create.clone()?;
            // Windows drops the friendly name during installation; only
            // `mark` identifies the device.
            self.devices.push(Device {
                instance_id: id.clone(),
                present: true,
                owner: None,
                problem: Some(PROBLEM_DISABLED),
            });
            Ok(id)
        }
        fn install_device(&mut self, id: &str) -> Result<bool, Outcome> {
            self.log.push(format!("install {id}"));
            self.install
        }
        fn bound_package(&mut self, _: &str) -> io::Result<Option<Binding>> {
            Ok(Some(self.bound.clone().unwrap_or_else(|| Binding {
                inf: self.published.clone().unwrap_or_else(|| "oem42.inf".into()),
                signer: self.signer.clone(),
            })))
        }
        fn remove_device(&mut self, id: &str) -> io::Result<()> {
            self.log.push(format!("remove device {id}"));
            self.devices.retain(|d| d.instance_id != id);
            Ok(())
        }
        fn config_state(&mut self) -> io::Result<ConfigState> {
            Ok(self.config)
        }
        fn write_config(&mut self, xml: &str) -> io::Result<String> {
            self.log.push("write config".into());
            if self.write_fails {
                // Like Windows: the partial file is removed before the error.
                return Err(io::Error::other("disk full"));
            }
            self.config_written = Some(xml.into());
            Ok(r"C:\VirtualDisplayDriver\vdd_settings.xml".into())
        }
        fn remove_config(&mut self, _: &str) -> io::Result<()> {
            self.log.push("remove config".into());
            self.config_written = None;
            Ok(())
        }
        fn save_ownership(&mut self, o: &Ownership) -> io::Result<()> {
            if !self.save {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.log.push("save ownership".into());
            self.ownership = Some(o.clone());
            Ok(())
        }
        fn clean_staging(&mut self) {
            self.log.push("clean".into());
        }
        fn mark(&mut self, id: &str, token: &str) -> io::Result<()> {
            self.log.push(format!("mark {id}"));
            let device = self.devices.iter_mut().find(|d| d.instance_id == id).ok_or(io::ErrorKind::NotFound)?;
            device.owner = Some(token.to_owned());
            Ok(())
        }
        fn stored_signers(&mut self) -> io::Result<Vec<Result<Signer, Outcome>>> {
            Ok(self.stored.clone())
        }
        fn configured_monitors(&mut self) -> io::Result<Option<u32>> {
            Ok(self.monitors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sim::Sim;
    use super::*;

    fn go(sim: &mut Sim) -> Outcome {
        let release = sim.release();
        install(sim, &release, Path::new(r"C:\Users\me\Downloads\x.zip"))
    }

    #[test]
    fn a_clean_installation_creates_a_disabled_marked_device_and_owns_its_configuration() {
        let mut sim = Sim::default();
        assert_eq!(go(&mut sim), Outcome::Installed);
        let own = sim.ownership.clone().unwrap();
        assert_eq!(own.instance_id, r"ROOT\MTTVDD\0000");
        let config = own.config.unwrap();
        let written = sim.config_written.clone().unwrap();
        assert_eq!(config.sha256, crate::display_driver::sha256_hex(written.as_bytes()));
        assert!(written.contains("<width>3440</width>"));
        assert_eq!(
            sim.log,
            ["stage", "add package", "create device", r"install ROOT\MTTVDD\0000", r"mark ROOT\MTTVDD\0000", "write config", "save ownership", "clean"]
        );
        let device = &sim.devices[0];
        assert!(device.marked() && device.problem == Some(PROBLEM_DISABLED));
    }

    #[test]
    fn an_existing_configuration_of_another_program_is_left_alone() {
        let mut sim = Sim { config: ConfigState::Present, ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::Installed);
        assert!(sim.ownership.unwrap().config.is_none());
        assert!(sim.config_written.is_none());
    }

    #[test]
    fn a_damaged_archive_changes_nothing() {
        let mut sim = Sim::default();
        let release = sim.release();
        sim.archive.push(0);
        assert_eq!(install(&mut sim, &release, Path::new("x.zip")), Outcome::ChecksumMismatch);
        assert_eq!(sim.log, ["stage", "clean"]);
        assert!(sim.ownership.is_none() && sim.devices.is_empty());
    }

    #[test]
    fn a_damaged_file_inside_a_good_archive_changes_nothing() {
        let mut sim = Sim::default();
        let release = sim.release();
        sim.files[1].1 = b"patched".to_vec();
        assert_eq!(install(&mut sim, &release, Path::new("x.zip")), Outcome::ChecksumMismatch);
        assert_eq!(sim.log, ["stage", "clean"]);
    }

    #[test]
    fn invalid_signatures_and_other_publishers_are_refused() {
        let mut sim = Sim { signer: Err(Outcome::SignatureInvalid), ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::SignatureInvalid);
        assert_eq!(sim.log, ["stage", "clean"]);
        let mut sim = Sim {
            signer: Ok(Signer { thumbprint: "00".repeat(20), subject: "SignPath Foundation".into() }),
            ..Sim::default()
        };
        assert_eq!(go(&mut sim), Outcome::UnexpectedPublisher);
        let mut sim = Sim {
            signer: Ok(Signer {
                thumbprint: crate::display_driver::PINNED.signer_thumbprint.into(),
                subject: "Someone Else".into(),
            }),
            ..Sim::default()
        };
        assert_eq!(go(&mut sim), Outcome::UnexpectedPublisher);
        assert!(sim.ownership.is_none());
    }

    #[test]
    fn declining_the_windows_prompt_leaves_nothing_behind() {
        let mut sim = Sim { add_package: Err(Outcome::DriverRejected), ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::DriverRejected);
        assert_eq!(sim.log, ["stage", "add package", "clean"]);
        assert!(sim.devices.is_empty() && sim.published.is_none());
    }

    #[test]
    fn a_failed_device_rolls_back_the_new_package_but_keeps_an_existing_one() {
        let mut sim = Sim { install: Err(Outcome::DeviceFailed), ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::DeviceFailed);
        assert_eq!(
            sim.log,
            ["stage", "add package", "create device", r"install ROOT\MTTVDD\0000", r"remove device ROOT\MTTVDD\0000", "delete package oem70.inf", "clean"]
        );
        // The package was in the store before: it is reused and kept.
        let mut sim = Sim {
            install: Err(Outcome::DeviceFailed),
            published: Some("oem12.inf".into()),
            ..Sim::default()
        };
        assert_eq!(go(&mut sim), Outcome::DeviceFailed);
        assert!(!sim.log.iter().any(|l| l.starts_with("delete package")));
        assert_eq!(sim.published.as_deref(), Some("oem12.inf"));
    }

    #[test]
    fn an_unrecorded_installation_is_fully_undone() {
        let mut sim = Sim { save: false, ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::Failed);
        assert!(sim.log.ends_with(&[
            "remove config".to_string(),
            r"remove device ROOT\MTTVDD\0000".to_string(),
            "delete package oem70.inf".to_string(),
            "clean".to_string(),
        ]));
    }

    #[test]
    fn another_programs_driver_is_reused_by_nobody_and_never_changed() {
        let mut sim = Sim {
            devices: vec![Device {
                instance_id: r"ROOT\MTTVDD\0000".into(),
                present: true,
                owner: None,
                problem: None,
            }],
            ..Sim::default()
        };
        assert_eq!(go(&mut sim), Outcome::ForeignDriver);
        assert!(sim.log.is_empty());
        // A device left without its driver by an uninstalled program does not count.
        sim.devices[0].present = false;
        assert_eq!(go(&mut sim), Outcome::Installed);
    }

    #[test]
    fn an_installed_adapter_is_reused_and_a_broken_or_orphaned_one_repaired() {
        let device = Device {
            instance_id: r"ROOT\MTTVDD\0003".into(),
            present: true,
            owner: Some("token-3".into()),
            problem: Some(PROBLEM_DISABLED),
        };
        let owned = Ownership {
            instance_id: device.instance_id.clone(),
            driver_version: "26.12.3.103".into(),
            config: None,
            shared: false,
            token: Some("token-3".into()),
        };
        let mut sim = Sim { devices: vec![device.clone()], ownership: Some(owned.clone()), ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::AlreadyInstalled);
        assert!(sim.log.is_empty());

        let broken = Device { problem: Some(28), ..device.clone() };
        let mut sim = Sim { devices: vec![broken], ownership: Some(owned), ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::Installed);
        assert!(!sim.log.iter().any(|l| l == "create device"));
        assert!(sim.log.contains(&r"install ROOT\MTTVDD\0003".to_string()));

        // The record went away with the service, the marked device stayed.
        let mut sim = Sim { devices: vec![device], ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::Installed);
        assert_eq!(sim.ownership.unwrap().instance_id, r"ROOT\MTTVDD\0003");
        assert!(!sim.log.iter().any(|l| l == "create device"));
    }

    #[test]
    fn the_service_is_required_first() {
        let mut sim = Sim { service: false, ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::ServiceRequired);
        assert!(sim.log.is_empty());
    }

    #[test]
    fn a_restart_request_is_reported_and_the_installation_kept() {
        let mut sim = Sim { install: Ok(true), ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::RestartRequired);
        assert!(sim.ownership.is_some());
    }

    fn theirs() -> Device {
        Device {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            present: true,
            owner: None,
            problem: None,
        }
    }

    fn sharing() -> Sim {
        let approved = Sim::default().signer.clone();
        Sim {
            devices: vec![theirs()],
            stored: vec![approved],
            config: ConfigState::Present,
            create: Ok(r"ROOT\MTTVDD\0001".into()),
            ..Sim::default()
        }
    }

    fn changes_to_theirs(sim: &Sim) -> Vec<&String> {
        sim.log
            .iter()
            .filter(|l| {
                l.contains("0000") || l.contains("package") || l.contains("config") || l.as_str() == "stage"
            })
            .collect()
    }

    #[test]
    fn another_programs_driver_is_reused_with_a_separate_adapter_only() {
        let mut sim = sharing();
        let release = sim.release();
        assert_eq!(reuse(&mut sim, &release), Outcome::Installed);
        let own = sim.ownership.clone().unwrap();
        assert_eq!(own.instance_id, r"ROOT\MTTVDD\0001");
        assert!(own.shared && own.config.is_none());
        assert!(changes_to_theirs(&sim).is_empty(), "{:?}", sim.log);
        assert_eq!(sim.devices[0], theirs());
        assert!(sim.log.contains(&r"install ROOT\MTTVDD\0001".to_string()));
        // Asking again changes nothing.
        sim.log.clear();
        assert_eq!(reuse(&mut sim, &release), Outcome::AlreadyInstalled);
        assert!(sim.log.is_empty());
        // The archive installation still never runs over the other program's driver.
        assert_eq!(go(&mut sim), Outcome::ForeignDriver);
    }

    #[test]
    fn an_incompatible_installation_is_left_alone() {
        let other = Ok(Signer { thumbprint: "00".repeat(20), subject: "Someone".into() });
        for sim in [
            Sim { stored: vec![], ..sharing() },
            Sim { stored: vec![other.clone()], ..sharing() },
            Sim { stored: vec![sharing().stored[0].clone(), other], ..sharing() },
            Sim { stored: vec![Err(Outcome::SignatureInvalid)], ..sharing() },
            Sim { monitors: Some(3), ..sharing() },
        ] {
            let mut sim = sim;
            let release = sim.release();
            assert_eq!(reuse(&mut sim, &release), Outcome::Incompatible);
            assert!(sim.log.is_empty(), "{:?}", sim.log);
            assert!(sim.ownership.is_none());
        }
        let mut one = Sim { monitors: Some(1), ..sharing() };
        let release = one.release();
        assert_eq!(reuse(&mut one, &release), Outcome::Installed);
    }

    #[test]
    fn a_failed_reuse_removes_only_the_new_adapter() {
        let mut sim = Sim { install: Err(Outcome::DriverRejected), ..sharing() };
        let release = sim.release();
        assert_eq!(reuse(&mut sim, &release), Outcome::DriverRejected);
        assert!(sim.log.contains(&r"remove device ROOT\MTTVDD\0001".to_string()));
        assert_eq!(sim.devices, vec![theirs()]);
        assert!(changes_to_theirs(&sim).is_empty(), "{:?}", sim.log);
        let mut sim = Sim { service: false, ..sharing() };
        let release = sim.release();
        assert_eq!(reuse(&mut sim, &release), Outcome::ServiceRequired);
    }

    #[test]
    fn a_failed_configuration_write_is_no_success() {
        let mut sim = Sim { write_fails: true, ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::Failed);
        assert!(sim.ownership.is_none());
        assert!(sim.config_written.is_none());
        assert!(sim.devices.is_empty(), "{:?}", sim.log);
        assert!(sim.log.contains(&"delete package oem70.inf".to_string()), "{:?}", sim.log);
    }

    #[test]
    fn success_is_recorded_only_for_the_verified_package_by_the_approved_publisher() {
        let other = Ok(Signer { thumbprint: "00".repeat(20), subject: "Someone".into() });
        // Windows chose another installed copy, one by another publisher,
        // an unsigned one, or none at all.
        for (bound, expected) in [
            (Some(Binding { inf: "oem12.inf".into(), signer: Sim::default().signer }), Outcome::DriverRejected),
            (Some(Binding { inf: "oem70.inf".into(), signer: other.clone() }), Outcome::UnexpectedPublisher),
            (Some(Binding { inf: "oem70.inf".into(), signer: Err(Outcome::SignatureInvalid) }), Outcome::SignatureInvalid),
        ] {
            let mut sim = Sim { bound: bound.clone(), ..Sim::default() };
            assert_eq!(go(&mut sim), expected, "{bound:?}");
            assert!(sim.ownership.is_none(), "{bound:?}");
            assert!(sim.devices.is_empty(), "the new device is removed: {:?}", sim.log);
            assert!(sim.log.contains(&"delete package oem70.inf".to_string()), "{:?}", sim.log);
            assert!(!sim.log.iter().any(|l| l.starts_with("mark")), "{:?}", sim.log);
        }
        // Reusing another program's driver accepts any of its copies, but
        // only by the approved publisher, and removes only the new adapter.
        let mut sim = Sim { bound: Some(Binding { inf: "oem9.inf".into(), signer: other }), ..sharing() };
        let release = sim.release();
        assert_eq!(reuse(&mut sim, &release), Outcome::UnexpectedPublisher);
        assert!(sim.ownership.is_none());
        assert_eq!(sim.devices, vec![theirs()]);
        assert!(changes_to_theirs(&sim).is_empty(), "{:?}", sim.log);
        let mut sim = Sim { bound: Some(Binding { inf: "oem9.inf".into(), signer: Sim::default().signer }), ..sharing() };
        let release = sim.release();
        assert_eq!(reuse(&mut sim, &release), Outcome::Installed);
    }

    #[test]
    fn a_lost_record_is_written_again_for_the_one_marked_adapter_only() {
        let mut sim = Sim::default();
        assert_eq!(go(&mut sim), Outcome::Installed);
        let before = sim.ownership.take().unwrap();
        sim.log.clear();
        let release = sim.release();
        assert_eq!(repair(&mut sim, &release), Outcome::Installed);
        let own = sim.ownership.clone().unwrap();
        assert_eq!((own.instance_id.as_str(), own.token.as_deref()), (before.instance_id.as_str(), before.token.as_deref()));
        assert!(!own.shared && own.config.is_none(), "the configuration is no longer claimed");
        assert_eq!(sim.log, ["save ownership"], "nothing else changes");
        assert!(verified(&sim.devices, Some(&own)).is_ok());
        // Repairing an intact record changes nothing.
        sim.log.clear();
        assert_eq!(repair(&mut sim, &release), Outcome::AlreadyInstalled);
        assert!(sim.log.is_empty());

        // On another program's copy the adapter is recorded as shared.
        let mut sim = sharing();
        let release = sim.release();
        assert_eq!(reuse(&mut sim, &release), Outcome::Installed);
        sim.ownership = None;
        assert_eq!(repair(&mut sim, &release), Outcome::Installed);
        assert!(sim.ownership.clone().unwrap().shared);
        assert!(changes_to_theirs(&sim).is_empty(), "{:?}", sim.log);
    }

    #[test]
    fn a_repair_fails_closed() {
        let marked = |id: &str, token: &str| Device {
            instance_id: id.into(),
            present: true,
            owner: Some(token.into()),
            problem: Some(PROBLEM_DISABLED),
        };
        let other = Ok(Signer { thumbprint: "00".repeat(20), subject: "Someone".into() });
        for (sim, expected) in [
            // Nothing marked, two marked, or a broken one.
            (Sim { devices: vec![theirs()], ..sharing() }, Outcome::DeviceFailed),
            (Sim { devices: vec![marked(r"ROOT\MTTVDD\0000", "a"), marked(r"ROOT\MTTVDD\0001", "b")], ..Sim::default() }, Outcome::Failed),
            (Sim { devices: vec![Device { problem: Some(10), ..marked(r"ROOT\MTTVDD\0000", "a") }], ..Sim::default() }, Outcome::DeviceFailed),
            // A package by another publisher.
            (
                Sim {
                    devices: vec![marked(r"ROOT\MTTVDD\0000", "a")],
                    bound: Some(Binding { inf: "oem9.inf".into(), signer: other }),
                    ..Sim::default()
                },
                Outcome::UnexpectedPublisher,
            ),
            (Sim { service: false, ..Sim::default() }, Outcome::ServiceRequired),
        ] {
            let mut sim = sim;
            let release = sim.release();
            assert_eq!(repair(&mut sim, &release), expected);
            assert!(sim.ownership.is_none());
            assert!(sim.log.is_empty(), "{:?}", sim.log);
        }
    }

    #[test]
    fn only_the_recorded_device_with_its_token_may_be_switched() {
        let device = |id: &str, owner: Option<&str>| Device {
            instance_id: id.into(),
            present: true,
            owner: owner.map(str::to_owned),
            problem: Some(PROBLEM_DISABLED),
        };
        let record = |token: Option<&str>| Ownership {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            driver_version: String::new(),
            config: None,
            shared: false,
            token: token.map(str::to_owned),
        };
        let ours = device(r"ROOT\MTTVDD\0000", Some("t1"));
        assert_eq!(verified(std::slice::from_ref(&ours), Some(&record(Some("t1")))).map(|d| d.instance_id.clone()), Ok(ours.instance_id.clone()));
        // Replaced by another device under the same instance ID.
        assert!(verified(&[device(r"ROOT\MTTVDD\0000", Some("t2"))], Some(&record(Some("t1")))).is_err());
        assert!(verified(&[device(r"ROOT\MTTVDD\0000", None)], Some(&record(Some("t1")))).is_err());
        // Only a marked device elsewhere, no record, a record without token,
        // or the device is gone.
        assert!(verified(&[device(r"ROOT\MTTVDD\0001", Some("t1"))], Some(&record(Some("t1")))).is_err());
        assert!(verified(std::slice::from_ref(&ours), None).is_err());
        assert!(verified(std::slice::from_ref(&ours), Some(&record(None))).is_err());
        assert!(verified(&[Device { present: false, ..ours }], Some(&record(Some("t1")))).is_err());
    }

    #[test]
    fn the_installed_device_is_found_by_its_owner_property_not_its_name() {
        // Windows clears the friendly name during installation, as on the
        // test computer. DeskPane's own property and record still match.
        let mut sim = Sim::default();
        assert_eq!(go(&mut sim), Outcome::Installed);
        let own = sim.ownership.clone().unwrap();
        let token = own.token.clone().unwrap();
        assert_eq!(sim.devices[0].owner.as_deref(), Some(token.as_str()));
        assert_eq!(crate::display_driver::detection(&sim.devices), crate::display_driver::Detection::Installed);
        assert_eq!(find_ours(&sim.devices, Some(&own)).map(|d| d.instance_id.as_str()), Some(r"ROOT\MTTVDD\0000"));
        // Installing again is a no-op.
        sim.log.clear();
        assert_eq!(go(&mut sim), Outcome::AlreadyInstalled);
        assert!(sim.log.is_empty());
    }

    #[test]
    fn devices_are_claimed_by_record_and_token_never_by_name() {
        let device = |owner: Option<&str>| Device {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            present: true,
            owner: owner.map(Into::into),
            problem: Some(PROBLEM_DISABLED),
        };
        let record = |token: Option<&str>| Ownership {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            driver_version: String::new(),
            config: None,
            shared: false,
            token: token.map(Into::into),
        };
        // Same instance without DeskPane's property: someone else's device.
        assert!(find_ours(&[device(None)], Some(&record(Some("a")))).is_none());
        // Another token than the record's is conflicting evidence.
        assert!(find_ours(&[device(Some("b"))], Some(&record(Some("a")))).is_none());
        // A record of the first version identifies the instance alone.
        assert!(find_ours(&[device(None)], Some(&record(None))).is_some());
        // Without a record, only DeskPane's property counts.
        assert!(find_ours(&[device(None)], None).is_none());
        assert!(find_ours(&[device(Some("a"))], None).is_some());
        let mut sim = Sim { devices: vec![device(None)], ownership: Some(record(Some("a"))), ..Sim::default() };
        assert_eq!(go(&mut sim), Outcome::ForeignDriver);
        assert!(sim.log.is_empty());
    }

    #[test]
    fn ambiguous_or_replaced_devices_are_left_untouched() {
        let marked = |id: &str, token: &str| Device {
            instance_id: id.into(),
            present: true,
            owner: Some(token.into()),
            problem: Some(PROBLEM_DISABLED),
        };
        let record = Ownership {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            driver_version: String::new(),
            config: None,
            shared: false,
            token: Some("a".into()),
        };
        let two = vec![marked(r"ROOT\MTTVDD\0000", "x"), marked(r"ROOT\MTTVDD\0001", "y")];
        assert!(find_ours(&two, None).is_none(), "two marked devices without a record");
        // The record's device was replaced, and another marked one exists.
        let replaced = vec![marked(r"ROOT\MTTVDD\0000", "b"), marked(r"ROOT\MTTVDD\0001", "a")];
        assert!(find_ours(&replaced, Some(&record)).is_none(), "no fallback past the record");
        for (devices, ownership) in [(two, None), (replaced, Some(record))] {
            for run in [go as fn(&mut Sim) -> Outcome, |s: &mut Sim| { let r = s.release(); reuse(s, &r) }, |s: &mut Sim| { let r = s.release(); repair(s, &r) }] {
                let mut sim = Sim { devices: devices.clone(), ownership: ownership.clone(), stored: vec![Sim::default().signer], ..Sim::default() };
                assert_ne!(run(&mut sim), Outcome::Installed);
                assert_eq!(sim.devices, devices, "no device changed");
                assert_eq!(sim.ownership, ownership, "the record is unchanged");
                assert!(!sim.log.iter().any(|l| l.starts_with("mark") || l.starts_with("install") || l.starts_with("remove")), "{:?}", sim.log);
            }
        }
    }
}
