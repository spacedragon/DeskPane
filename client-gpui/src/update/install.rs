//! Replaces the running installation with a downloaded package.
//!
//! The new version is unpacked and checked beside the old one, takes its place
//! in one step and is started. For remote updates the old executable remains
//! as a watchdog until the replacement Host can answer status requests.

pub mod watchdog;

use super::{Error, Release, archive};
use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// First argument of the new version, followed by the staging directory.
pub const UPDATED: &str = "--updated";
/// Windows only: the new program updates the installed service, then opens it.
#[cfg(windows)]
pub const UPDATE_SERVICE: &str = "--update-service";
const STAGING: &str = ".DeskPane-update-";
pub const READY: Duration = Duration::from_secs(45);

/// What an update replaces: the app bundle on macOS, the program elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    target: PathBuf,
    /// The program belongs to the Windows service and needs administrator
    /// approval, with the service's own update and rollback.
    service: bool,
}

/// A checked new version, ready to take the place of the old one.
pub struct Staged {
    installation: Installation,
    directory: tempfile::TempDir,
    /// The new app or program, inside `directory`.
    new: PathBuf,
}

pub enum Started {
    /// The new version runs. This one should quit.
    Replaced,
    /// The elevated update takes over once this program has quit.
    HandedOver,
}

impl Installation {
    pub fn current() -> Result<Self, Error> {
        // A package made from source has no release to continue from.
        if deskpane_host::released().is_none() {
            return Err(Error::NotInstalled);
        }
        Self::of(&std::env::current_exe()?)
    }

    fn of(program: &Path) -> Result<Self, Error> {
        if cfg!(target_os = "macos") {
            if program.iter().any(|part| part == "AppTranslocation") {
                return Err(Error::Translocated);
            }
            let app = program.ancestors().nth(3).filter(|app| {
                app.extension() == Some(OsStr::new("app"))
                    && program.starts_with(app.join("Contents/MacOS"))
            });
            return app
                .map(|app| Self { target: app.into(), service: false })
                .ok_or(Error::NotInstalled);
        }
        // Builds from source are called deskpane-gpui.
        if program.file_stem() != Some(OsStr::new("deskpane")) {
            return Err(Error::NotInstalled);
        }
        #[cfg(windows)]
        let service = deskpane_host::local::windows::installed().is_ok_and(|p| p == program);
        #[cfg(not(windows))]
        let service = false;
        Ok(Self { target: program.into(), service })
    }

    /// SYSTEM downloads and extracts only in the service's protected state.
    /// A foreground app launched from Program Files cannot elevate remotely.
    pub(super) fn remote_directory(&self) -> Result<tempfile::TempDir, Error> {
        #[cfg(windows)]
        {
            use deskpane_host::{local::windows, role::Role};
            let state = windows::root()?.join("state");
            let agent = Role::of_process() == Role::Agent;
            if agent != self.service || agent != windows::is_system()? {
                return Err(Error::ReadOnly(state));
            }
            if agent {
                return Ok(tempfile::tempdir_in(state)?);
            }
        }
        Ok(tempfile::tempdir()?)
    }

    /// Removes what an earlier update left beside the installation, for example
    /// after a crash. A recent directory may belong to another process.
    pub fn sweep(&self) {
        let Some(entries) = self.target.parent().and_then(|dir| fs::read_dir(dir).ok()) else {
            return;
        };
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > Duration::from_secs(3600)));
            if old && entry.file_name().to_string_lossy().starts_with(STAGING) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    /// Whether macOS ties permissions to this exact build.
    pub fn loses_permissions(&self) -> bool {
        cfg!(target_os = "macos") && team(&self.target).is_none()
    }

    /// Unpacks and checks the package without touching the installation.
    /// `downloads` is writable even where the installation is not.
    pub fn stage(self, package: &Path, release: &Release, downloads: &Path) -> Result<Staged, Error> {
        let place = if self.service {
            downloads
        } else {
            self.target.parent().ok_or(Error::NotInstalled)?
        };
        // The same file system, so that the exchange is a rename. Created with
        // access for this user only.
        let directory = tempfile::Builder::new()
            .prefix(STAGING)
            .tempdir_in(place)
            .map_err(|error| match error.kind() {
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                    Error::ReadOnly(place.into())
                }
                _ => error.into(),
            })?;
        let root = if cfg!(target_os = "macos") {
            "DeskPane.app".to_owned()
        } else if cfg!(windows) {
            String::new()
        } else {
            release.package().ok_or(Error::NoPackage)?.replace(".tar.gz", "")
        };
        let unpacked = directory.path().join("new");
        fs::create_dir(&unpacked)?;
        let gzip = package.extension() == Some(OsStr::new("gz"));
        archive::unpack(&fs::read(package)?, gzip, &root, &unpacked)?;
        let new = unpacked.join(root);
        let new = if cfg!(target_os = "macos") {
            new
        } else {
            new.join(if cfg!(windows) { "deskpane.exe" } else { "deskpane" })
        };
        let wanted = release.version.to_string();
        if cfg!(target_os = "macos") {
            self.check_bundle(&new, &wanted)?;
        } else {
            check_program(&new, &wanted)?;
        }
        Ok(Staged { installation: self, directory, new })
    }

    /// The same app, the right version, an intact signature and, once releases
    /// are signed by a team, still the same team.
    fn check_bundle(&self, new: &Path, version: &str) -> Result<(), Error> {
        let wrong = |what: &str| Err(Error::Package(what.into()));
        let key = |app: &Path, key| plist(app, key).ok_or_else(|| Error::Package(format!("no {key}")));
        if key(new, "CFBundleIdentifier")? != key(&self.target, "CFBundleIdentifier")? {
            return wrong("another app");
        }
        if key(new, "CFBundleShortVersionString")? != version {
            return wrong("another version");
        }
        let program = key(new, "CFBundleExecutable")?;
        if program.contains('/') {
            return wrong("unexpected program");
        }
        let intact = quiet("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(new)
            .status()?;
        if !intact.success() {
            return wrong("damaged signature");
        }
        if let Some(current) = team(&self.target)
            && team(new).as_ref() != Some(&current)
        {
            return wrong("signed by someone else");
        }
        check_program(&new.join("Contents/MacOS").join(program), version)
    }
}

fn quiet(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command
}

fn plist(app: &Path, key: &str) -> Option<String> {
    let output = quiet("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(app.join("Contents/Info.plist"))
        .stdout(Stdio::piped())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The signing team, which an ad-hoc signature does not have.
fn team(app: &Path) -> Option<String> {
    let output = quiet("/usr/bin/codesign")
        .args(["-d", "--verbose=2"])
        .arg(app)
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stderr);
    let team = text.lines().find_map(|line| line.strip_prefix("TeamIdentifier="))?;
    (team != "not set").then(|| team.to_owned())
}

/// The program must run here and report the version of its release.
fn check_program(program: &Path, version: &str) -> Result<(), Error> {
    let start = Instant::now();
    let mut child = quiet(program).arg("--version").stdout(Stdio::piped()).spawn()?;
    // One short line never fills the pipe.
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Package("the program does not answer".into()));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut text = String::new();
    if let Some(mut out) = child.stdout.take() {
        use io::Read as _;
        let _ = out.read_to_string(&mut text);
    }
    if status.success() && reported(&text) == Some(version) {
        Ok(())
    } else {
        Err(Error::Package(format!("reports {:?}", text.trim())))
    }
}

/// `deskpane 1.2.3`, possibly with details of the build behind it.
fn reported(text: &str) -> Option<&str> {
    let mut words = text.split_whitespace();
    (words.next() == Some("deskpane")).then(|| words.next()).flatten()
}

/// Exchanges two paths of one file system, in one step where the system can.
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt as _};
        let [from, to] = [a, b].map(|p| CString::new(p.as_os_str().as_bytes()));
        let (from, to) = (from?, to?);
        // SAFETY: both are valid C strings for the duration of the call.
        #[cfg(target_os = "macos")]
        let result = unsafe {
            unsafe extern "C" {
                fn renamex_np(
                    from: *const std::ffi::c_char,
                    to: *const std::ffi::c_char,
                    flags: u32,
                ) -> i32;
            }
            const RENAME_SWAP: u32 = 2;
            renamex_np(from.as_ptr(), to.as_ptr(), RENAME_SWAP)
        };
        // SAFETY: as above.
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !matches!(error.kind(), io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput) {
            return Err(error);
        }
    }
    // Windows lets a running program be renamed, but not overwritten.
    let aside = b.with_extension("aside");
    fs::rename(a, &aside)?;
    if let Err(error) = fs::rename(b, a) {
        fs::rename(&aside, a)?;
        return Err(error);
    }
    fs::rename(&aside, b)
}

impl Staged {
    pub(super) fn install_remote(self, downloads: tempfile::TempDir) -> Result<Started, Error> {
        #[cfg(windows)]
        if self.installation.service {
            deskpane_host::winsvc::handoff_update(&self.new, || {
                drop(self.directory);
                drop(downloads);
            })?;
            return Ok(Started::HandedOver);
        }
        drop(downloads);
        let mut staged = self;
        let name = staged.installation.target.file_name().ok_or(Error::NotInstalled)?;
        let previous = staged.directory.path().join(name);
        fs::rename(&staged.new, &previous)?;
        staged.new = previous;
        let lease = watchdog::prepare(staged.directory.path())?;
        staged.replace(Some(lease))
    }

    /// Puts the new version in place and starts it. Blocks until it runs. On
    /// any error the old version is back where it was.
    pub fn install(self) -> Result<Started, Error> {
        #[cfg(windows)]
        if self.installation.service {
            quiet(&self.new).arg(UPDATE_SERVICE).spawn()?;
            // The new program cleans up, it still runs from there.
            let _ = self.directory.keep();
            return Ok(Started::HandedOver);
        }
        self.replace(None)
    }

    fn replace(self, lease: Option<fs::File>) -> Result<Started, Error> {
        let target = self.installation.target.clone();
        exchange(&target, &self.new).map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                Error::ReadOnly(target.clone())
            }
            _ => error.into(),
        })?;
        let result = if let Some(lease) = lease {
            watchdog::handoff(&self.new, self.directory.path(), lease)
        } else {
            start(&target, self.directory.path()).inspect_err(|_| stop(self.directory.path()))
        };
        if let Err(error) = result {
            tracing::warn!(%error, "the new version did not start");
            return match exchange(&target, &self.new) {
                Ok(()) => Err(Error::RolledBack),
                Err(error) => {
                    // Never delete the only working copy.
                    let kept = self.directory.keep();
                    Err(Error::Other(format!("{error}: {}", kept.display())))
                }
            };
        }
        // The new version removes the directory with the old one.
        let _ = self.directory.keep();
        Ok(Started::Replaced)
    }
}

fn start(target: &Path, directory: &Path) -> io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        // Launch Services starts it as an app of its own. As a child it would
        // act under the permissions of this process.
        let mut open = quiet("/usr/bin/open");
        for (name, value) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("DESKPANE_") {
                let mut pair = name;
                pair.push("=");
                pair.push(value);
                open.arg("--env").arg(pair);
            }
        }
        open.args(["-n", "-a"]).arg(target).arg("--args");
        open
    } else {
        quiet(target)
    };
    let mut child = command.arg(UPDATED).arg(directory).spawn()?;
    let start = Instant::now();
    while !directory.join("ready").exists() {
        // `open` ends early on purpose, the program itself does not.
        if let Some(status) = child.try_wait()?
            && (!status.success() || !cfg!(target_os = "macos"))
        {
            return Err(io::Error::other(format!("ended with {status}")));
        }
        if start.elapsed() > READY {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Ends a new version that started, but never became ready.
fn stop(directory: &Path) {
    let Ok(pid) = fs::read_to_string(directory.join("started")) else {
        return;
    };
    let Ok(pid) = pid.trim().parse::<u32>() else {
        return;
    };
    let pid = pid.to_string();
    let _ = if cfg!(windows) {
        quiet("taskkill.exe").args(["/F", "/PID", &pid]).status()
    } else {
        quiet("/bin/kill").args(["-9", &pid]).status()
    };
    std::thread::sleep(Duration::from_millis(500));
}

/// The new version's side of an update.
pub struct Arrival {
    directory: PathBuf,
    host: Option<super::remote::Exclusive>,
}

impl Arrival {
    /// Set if an update started this process. Call early.
    pub fn of_process() -> Option<Self> {
        let mut args = std::env::args_os().skip(1);
        let arg = args.next()?;
        let host = if arg == watchdog::UPDATED_HOST {
            Some(super::remote::Exclusive::acquire()?)
        } else if arg == UPDATED {
            None
        } else {
            return None;
        };
        let directory = PathBuf::from(args.next()?);
        let ours = directory.file_name()?.to_string_lossy().starts_with(STAGING);
        if !ours || !directory.is_absolute() || !directory.is_dir() {
            return None;
        }
        let _ = fs::write(directory.join("started"), std::process::id().to_string());
        if host.is_some() {
            deskpane_host::update::installation().send_replace(false);
        }
        Some(Self { directory, host })
    }

    pub fn requires_host(&self) -> bool {
        self.host.is_some()
    }

    /// A local update releases the old instance. A remote update needs
    /// separate confirmation from the Host before removing the old image.
    pub fn ready(self) {
        if !self.requires_host() && let Err(error) = fs::write(self.directory.join("ready"), b"") {
            tracing::warn!(%error, "could not confirm the update");
        }
        std::thread::spawn(move || {
            if self.requires_host() {
                if !watchdog::confirm(&self.directory) {
                    return;
                }
                drop(self.host);
                deskpane_host::update::installation().send_replace(true);
            } else {
                let _ = fs::remove_dir_all(super::downloads());
            }
            for _ in 0..12 {
                std::thread::sleep(Duration::from_secs(5));
                if fs::remove_dir_all(&self.directory).is_ok() {
                    return;
                }
            }
        });
    }
}

/// Runs in the new program, outside the installation: updates the service with
/// the usual administrator prompt, keeps it stopped if it was, and opens the
/// installed application again, whichever version that now is.
#[cfg(windows)]
pub fn update_service() -> ! {
    use crate::platform::local_host::{LocalHostControl, ServiceTask};
    let result = LocalHostControl::default().service(ServiceTask::Upgrade);
    let opened = result.and_then(|()| {
        let staging = std::env::current_exe()?
            .ancestors()
            .nth(2)
            .map(Path::to_path_buf)
            .ok_or(io::ErrorKind::NotFound)?;
        let program = deskpane_host::local::windows::installed()?;
        Command::new(program).arg(UPDATED).arg(staging).spawn()
    });
    if opened.is_err()
        && let Ok(program) = deskpane_host::local::windows::installed()
    {
        // The prompt was declined. The old version is still there.
        let _ = Command::new(program).spawn();
    }
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_only_replaces_release_packages() {
        let of = |path: &str| Installation::of(Path::new(path));
        if cfg!(target_os = "macos") {
            let app = of("/Applications/DeskPane.app/Contents/MacOS/DeskPaneGPUI").unwrap();
            assert_eq!(app.target, Path::new("/Applications/DeskPane.app"));
            assert_eq!(
                of("/private/var/folders/x/T/AppTranslocation/1/d/DeskPane.app/Contents/MacOS/Run"),
                Err(Error::Translocated)
            );
            for path in ["/src/target/debug/deskpane-gpui", "/a/b.app/deskpane", "/deskpane"] {
                assert_eq!(of(path), Err(Error::NotInstalled));
            }
        } else {
            assert!(of("/opt/DeskPane/deskpane").is_ok());
            assert_eq!(of("/src/target/debug/deskpane-gpui"), Err(Error::NotInstalled));
        }
    }

    #[test]
    fn versions_are_read_with_and_without_build_details() {
        assert_eq!(reported("deskpane 1.2.3\r\n"), Some("1.2.3"));
        assert_eq!(reported("deskpane 1.2.3-beta.1 (7eef636)\n"), Some("1.2.3-beta.1"));
        assert_eq!(reported("deskpane-host 1.2.3"), None);
        assert_eq!(reported(""), None);
    }

    #[test]
    fn an_exchange_keeps_both_sides_and_fails_without_a_loss() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir(&a).unwrap();
        fs::write(a.join("old"), b"").unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(b.join("new"), b"").unwrap();
        exchange(&a, &b).unwrap();
        assert!(a.join("new").exists() && b.join("old").exists());
        exchange(&a, &b).unwrap();
        assert!(a.join("old").exists() && b.join("new").exists());
        assert!(exchange(&a, &dir.path().join("missing")).is_err());
        assert!(a.join("old").exists());
    }

    /// The whole path with a stand-in for the app, up to the signature.
    #[cfg(target_os = "macos")]
    mod bundle {
        use super::super::super::archive::tests::make_zip;
        use super::*;
        use std::os::unix::fs::PermissionsExt as _;

        fn plist(id: &str, version: &str) -> String {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>{id}</string>\
                 <key>CFBundleShortVersionString</key><string>{version}</string>\
                 <key>CFBundlePackageType</key><string>APPL</string>\
                 <key>CFBundleExecutable</key><string>Run</string></dict></plist>"
            )
        }

        fn make(dir: &Path, id: &str, version: &str, says: &str) -> PathBuf {
            let app = dir.join("DeskPane.app");
            fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            fs::write(app.join("Contents/Info.plist"), plist(id, version)).unwrap();
            let program = app.join("Contents/MacOS/Run");
            fs::write(&program, format!("#!/bin/sh\necho 'deskpane {says}'\n")).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            let signed = quiet("/usr/bin/codesign").args(["--force", "--sign", "-"]).arg(&app).status();
            assert!(signed.unwrap().success());
            app
        }

        fn pack(app: &Path, spoil: bool) -> Vec<u8> {
            let mut files = Vec::new();
            let seal = fs::read_dir(app.join("Contents/_CodeSignature")).unwrap().flatten();
            let seal = seal.map(|e| format!("Contents/_CodeSignature/{}", e.file_name().display()));
            for name in ["Contents/Info.plist".into(), "Contents/MacOS/Run".into()].into_iter().chain(seal) {
                let mut data = fs::read(app.join(&name)).unwrap();
                {
                    if spoil && name.ends_with("Run") {
                        data.extend(b"# changed\n");
                    }
                    files.push((format!("DeskPane.app/{name}"), data));
                }
            }
            let files: Vec<_> = files
                .iter()
                .map(|(name, data)| (name.as_str(), data.as_slice(), 0o100_755))
                .collect();
            make_zip(&files)
        }

        #[cfg(target_arch = "aarch64")]
        #[tokio::test]
        async fn remote_update_checks_and_stages_without_replacing_before_commit() {
            use crate::update::{remote, tests::server};
            use deskpane_host::update::Outcome;
            use deskpane_protocol::HostUpdate;
            use sha2::{Digest, Sha256};
            let dir = tempfile::tempdir().unwrap();
            let current = make(&dir.path().join("Applications"), "test.app", "1.0.0", "1.0.0");
            let installation = Installation { target: current.clone(), service: false };
            let body = pack(&make(&dir.path().join("Release"), "test.app", "999.0.0", "999.0.0"), false);
            let sums = format!("{:x}  DeskPane-v999.0.0-macos-arm64.zip\n", Sha256::digest(&body));
            let list = br#"[{"tag_name":"v999.0.0","draft":false}]"#.to_vec();
            let (source, seen) = server(vec![
                ("200 OK", list.clone(), None),
                ("200 OK", list, None),
                ("200 OK", sums.into_bytes(), None),
                ("200 OK", body, None),
            ]).await;
            let (progress, _) = tokio::sync::watch::channel(deskpane_protocol::HostUpdateStatus::Checking);
            let result = remote::prepare(source.clone(), installation.clone(), progress.clone(),
                HostUpdate::Check, remote::Exclusive::acquire().unwrap()).await.unwrap();
            assert!(matches!(result, Outcome::Available(v) if v == "999.0.0"));
            assert_eq!(seen.lock().unwrap().len(), 1);
            let prepared = remote::prepare(source, installation, progress, HostUpdate::Install,
                remote::Exclusive::acquire().unwrap()).await.unwrap();
            assert!(matches!(&prepared, Outcome::Ready(p) if p.version == "999.0.0"));
            assert!(remote::Exclusive::acquire().is_none());
            drop(prepared);
            assert!(remote::Exclusive::acquire().is_some());
            assert_eq!(super::super::plist(&current, "CFBundleShortVersionString").as_deref(), Some("1.0.0"));
            assert_eq!(seen.lock().unwrap().len(), 4);
        }

        #[test]
        fn only_the_same_intact_app_of_the_right_version_is_staged() {
            let dir = tempfile::tempdir().unwrap();
            let current = make(&dir.path().join("Applications"), "test.app", "1.0.0", "1.0.0");
            let installation = Installation { target: current.clone(), service: false };
            let release = Release { version: "2.0.0".parse().unwrap(), published: None, tag: "v2.0.0".into() };
            let package = dir.path().join("package.zip");
            let cases = [
                ("test.app", "2.0.0", "2.0.0 (abc1234)", false, None),
                ("other.app", "2.0.0", "2.0.0", false, Some("another app")),
                ("test.app", "1.5.0", "2.0.0", false, Some("another version")),
                ("test.app", "2.0.0", "1.5.0", false, Some("reports \"deskpane 1.5.0\"")),
                ("test.app", "2.0.0", "2.0.0", true, Some("damaged signature")),
            ];
            for (n, (id, version, says, spoil, error)) in cases.into_iter().enumerate() {
                let app = make(&dir.path().join(n.to_string()), id, version, says);
                fs::write(&package, pack(&app, spoil)).unwrap();
                let result = installation.clone().stage(&package, &release, dir.path());
                match error {
                    None => assert!(result.unwrap().new.join("Contents/MacOS/Run").exists()),
                    Some(text) => {
                        assert_eq!(result.err(), Some(Error::Package(text.into())));
                    }
                }
                // Nothing is left behind and nothing was replaced.
                assert_eq!(fs::read_dir(dir.path().join("Applications")).unwrap().count(), 1);
                assert_eq!(super::super::plist(&current, "CFBundleShortVersionString").unwrap(), "1.0.0");
            }
            assert!(installation.loses_permissions());

            let parent = dir.path().join("Applications");
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
            let result = installation.stage(&package, &release, dir.path());
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(result.err(), Some(Error::ReadOnly(parent)));
        }
    }
}
