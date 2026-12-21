//! Windows side of the display driver: finding the devices of the driver,
//! starting and stopping DeskPane's own adapter, the download, signature
//! checks and the elevated installation.

use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Devices::Properties::{DEVPKEY_Device_DriverInfPath, DEVPROPKEY, DEVPROPTYPE, DEVPROP_TYPE_STRING};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::Security::Cryptography::*;
use windows_sys::Win32::Security::WinTrust::*;
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Registry::*;

use super::install::{self, Binding, ConfigState, Device, Signer};
use super::{Ownership, Outcome, Release, CONFIG_FILE, CONFIG_REGISTRY_KEY, DEFAULT_CONFIG_DIR, FRIENDLY_NAME, OWNERSHIP_FILE, PINNED};
use crate::local::windows::{checked, root, wide, Descriptor};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn system32(program: &str) -> io::Result<PathBuf> {
    let windir = std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot is not set"))?;
    Ok(PathBuf::from(windir).join("System32").join(program))
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    OsString::from_wide(&buf[..n]).to_string_lossy().into_owned()
}

/// DeskPane's owner property on the device it created. Only an
/// administrator can set it, and Windows keeps it across driver updates,
/// unlike the friendly name.
const OWNER_KEY: DEVPROPKEY = DEVPROPKEY {
    fmtid: windows_sys::core::GUID::from_u128(0x6f1d3c2a_8b47_4e59_9a1c_3d5e7f9b2c41),
    pid: 2,
};

struct DevInfo(HDEVINFO);

impl DevInfo {
    fn all_display_devices() -> io::Result<Self> {
        // Not only present ones: a device left without its driver still
        // tells whether an instance ID is taken.
        let set = unsafe { SetupDiGetClassDevsW(&GUID_DEVCLASS_DISPLAY, null(), null_mut(), 0) };
        Self::new(set)
    }

    fn empty() -> io::Result<Self> {
        Self::new(unsafe { SetupDiCreateDeviceInfoList(&GUID_DEVCLASS_DISPLAY, null_mut()) })
    }

    fn new(set: HDEVINFO) -> io::Result<Self> {
        if set == INVALID_HANDLE_VALUE as HDEVINFO {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(set))
        }
    }

    fn open(&self, instance_id: &str) -> io::Result<SP_DEVINFO_DATA> {
        let mut data: SP_DEVINFO_DATA = unsafe { zeroed() };
        data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
        unsafe { checked(SetupDiOpenDeviceInfoW(self.0, wide(instance_id).as_ptr(), null_mut(), 0, &mut data))? };
        Ok(data)
    }

    fn property(&self, data: &SP_DEVINFO_DATA, property: u32) -> Option<Vec<u16>> {
        let mut buf = vec![0u16; 512];
        let mut needed = 0;
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                data,
                property,
                null_mut(),
                buf.as_mut_ptr().cast(),
                (buf.len() * 2) as u32,
                &mut needed,
            )
        };
        (ok != 0).then(|| {
            buf.truncate(needed as usize / 2);
            buf
        })
    }

    fn owner(&self, data: &SP_DEVINFO_DATA) -> Option<String> {
        self.string(data, &OWNER_KEY)
    }

    fn string(&self, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> Option<String> {
        let mut buf = vec![0u16; 512];
        let (mut kind, mut needed): (DEVPROPTYPE, u32) = (0, 0);
        let ok = unsafe {
            SetupDiGetDevicePropertyW(
                self.0,
                data,
                key,
                &mut kind,
                buf.as_mut_ptr().cast(),
                (buf.len() * 2) as u32,
                &mut needed,
                0,
            )
        };
        (ok != 0 && kind == DEVPROP_TYPE_STRING).then(|| from_wide(&buf)).filter(|t| !t.is_empty())
    }

    fn set_owner(&self, data: &SP_DEVINFO_DATA, token: &str) -> io::Result<()> {
        let value: Vec<u16> = token.encode_utf16().chain([0]).collect();
        unsafe {
            checked(SetupDiSetDevicePropertyW(
                self.0,
                data,
                &OWNER_KEY,
                DEVPROP_TYPE_STRING,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
                0,
            ))
        }
    }

    fn instance_id(&self, data: &SP_DEVINFO_DATA) -> io::Result<String> {
        let mut buf = [0u16; 512];
        unsafe {
            checked(SetupDiGetDeviceInstanceIdW(self.0, data, buf.as_mut_ptr(), buf.len() as u32, null_mut()))?;
        }
        Ok(from_wide(&buf))
    }
}

impl Drop for DevInfo {
    fn drop(&mut self) {
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn multi_sz(buf: &[u16]) -> Vec<String> {
    buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

/// Every display-class device with the hardware ID of the driver.
pub fn devices() -> io::Result<Vec<Device>> {
    let set = DevInfo::all_display_devices()?;
    let mut found = Vec::new();
    for index in 0.. {
        let mut data: SP_DEVINFO_DATA = unsafe { zeroed() };
        data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
        if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut data) } == 0 {
            break;
        }
        let ids = set.property(&data, SPDRP_HARDWAREID).map(|b| multi_sz(&b)).unwrap_or_default();
        if !ids.iter().any(|id| id.eq_ignore_ascii_case(PINNED.hardware_id)) {
            continue;
        }
        let (mut status, mut problem) = (0u32, 0u32);
        let cr = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, data.DevInst, 0) };
        found.push(Device {
            instance_id: set.instance_id(&data)?,
            present: cr == CR_SUCCESS,
            owner: set.owner(&data),
            problem: (cr == CR_SUCCESS && status & DN_HAS_PROBLEM != 0).then_some(problem),
        });
    }
    Ok(found)
}

/// The published package the device runs on, with the publisher of its copy
/// in the driver store: the copy whose INF is identical to the published one.
pub fn bound_package(instance_id: &str) -> io::Result<Option<Binding>> {
    let set = DevInfo::empty()?;
    let data = set.open(instance_id)?;
    let Some(inf) = set.string(&data, &DEVPKEY_Device_DriverInfPath) else {
        return Ok(None);
    };
    let windir = PathBuf::from(std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot is not set"))?);
    let published = std::fs::read(windir.join("INF").join(&inf))?;
    let store = system32("DriverStore")?.join("FileRepository");
    let mut copies = Vec::new();
    for entry in std::fs::read_dir(store)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().to_ascii_lowercase().starts_with("mttvdd.inf_") {
            continue;
        }
        if std::fs::read(entry.path().join("mttvdd.inf")).is_ok_and(|b| b == published) {
            copies.push(entry.path());
        }
    }
    // Two identical INFs in the store would leave the bound copy ambiguous.
    let signer = match copies.as_slice() {
        [copy] => signer(&copy.join("mttvdd.cat")),
        [] => Err(Outcome::SignatureInvalid),
        _ => {
            tracing::warn!(%inf, "several driver store copies match the bound package");
            Err(Outcome::SignatureInvalid)
        }
    };
    Ok(Some(Binding { inf: inf.to_ascii_lowercase(), signer }))
}

/// Writes a new file completely or not at all: into a temporary file next to
/// it, synced, then renamed. A failed or interrupted write removes the
/// temporary file, so the driver never reads a partial configuration.
fn write_whole(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    write: impl FnOnce(&mut std::fs::File, &[u8]) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let path = dir.join(name);
    if path.exists() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let tmp = dir.join(format!("{name}.tmp"));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        write(&mut file, bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(path)
}

/// Starts or stops one device, by instance ID. Fails rather than reboots.
pub fn set_enabled(instance_id: &str, enabled: bool) -> io::Result<()> {
    let set = DevInfo::empty()?;
    let data = set.open(instance_id)?;
    let params = SP_PROPCHANGE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
            cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
            InstallFunction: DIF_PROPERTYCHANGE,
        },
        StateChange: if enabled { DICS_ENABLE } else { DICS_DISABLE },
        Scope: DICS_FLAG_GLOBAL,
        HwProfile: 0,
    };
    unsafe {
        checked(SetupDiSetClassInstallParamsW(
            set.0,
            &data,
            &params.ClassInstallHeader,
            size_of::<SP_PROPCHANGE_PARAMS>() as u32,
        ))?;
        checked(SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, &data))?;
    }
    // The installer flags can report a restart that is no longer needed.
    // The device node tells what actually happened.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (status, problem) = devnode_status(instance_id)?;
        let done = if enabled {
            status & DN_STARTED != 0 && status & DN_HAS_PROBLEM == 0
        } else {
            status & DN_HAS_PROBLEM != 0 && problem == install::PROBLEM_DISABLED && status & DN_NEED_RESTART == 0
        };
        if done {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "the adapter did not {} (status {status:#x}, problem {problem})",
                if enabled { "start" } else { "stop" }
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Status flags and problem code of one device node.
pub fn devnode_status(instance_id: &str) -> io::Result<(u32, u32)> {
    let mut node = 0;
    let id = wide(instance_id);
    let cr = unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) };
    if cr != CR_SUCCESS {
        return Err(io::Error::other(format!("device {instance_id} not found ({cr})")));
    }
    let (mut status, mut problem) = (0, 0);
    let cr = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) };
    if cr != CR_SUCCESS {
        return Err(io::Error::other(format!("cannot read the device state ({cr})")));
    }
    Ok((status, problem))
}

/// Sets DeskPane's owner property and friendly name on one device.
pub fn mark(instance_id: &str, token: &str) -> io::Result<()> {
    let set = DevInfo::empty()?;
    let mut data = set.open(instance_id)?;
    set.set_owner(&data, token)?;
    let name: Vec<u8> = FRIENDLY_NAME.encode_utf16().chain([0]).flat_map(|u| u.to_le_bytes()).collect();
    // Only for people looking at Device Manager. Windows may clear it again.
    unsafe {
        let _ = SetupDiSetDeviceRegistryPropertyW(set.0, &mut data, SPDRP_FRIENDLYNAME, name.as_ptr(), name.len() as u32);
    }
    Ok(())
}

/// Marks the recorded device if an earlier version left it unmarked, and
/// records the token. Runs in the service, which owns the record.
pub fn repair_mark(state: &Path) -> io::Result<()> {
    let Some(mut owned) = load_ownership(state) else {
        return Ok(());
    };
    let all = devices()?;
    let Some(device) = install::find_ours(&all, Some(&owned)) else {
        return Ok(());
    };
    let Some(token) = migration_token(&owned, device) else {
        tracing::warn!(device = %device.instance_id, "the recorded adapter carries another owner mark; leaving it alone");
        return Ok(());
    };
    if device.owner.as_deref() != Some(token.as_str()) {
        tracing::info!(device = %device.instance_id, "marking DeskPane's display adapter");
        mark(&device.instance_id, &token)?;
    }
    if owned.token.as_deref() != Some(token.as_str()) || owned.instance_id != device.instance_id {
        owned.instance_id = device.instance_id.clone();
        owned.token = Some(token);
        save_ownership(state, &owned)?;
    }
    Ok(())
}

/// The token to mark the recorded device with: the record's, or a new one
/// for a record of the first version on an unmarked device. A mark the
/// record does not know is never replaced.
fn migration_token(owned: &Ownership, device: &Device) -> Option<String> {
    match (&owned.token, &device.owner) {
        (Some(t), Some(o)) if t == o => Some(t.clone()),
        (Some(_), Some(_)) => None,
        (Some(t), None) => Some(t.clone()),
        (None, Some(_)) => None,
        (None, None) => Some(uuid::Uuid::new_v4().to_string()),
    }
}

pub fn state_dir() -> io::Result<PathBuf> {
    Ok(root()?.join("state"))
}

pub fn load_ownership(state: &Path) -> Option<Ownership> {
    let bytes = std::fs::read(state.join(OWNERSHIP_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn save_ownership(state: &Path, ownership: &Ownership) -> io::Result<()> {
    let path = state.join(OWNERSHIP_FILE);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(ownership)?)?;
    std::fs::rename(tmp, path)
}

/// Registers a device and returns its instance ID. Once registered, the
/// device exists beyond this process, so it is removed again if its ID
/// cannot be read and the caller would never learn which device to clean up.
fn registered(
    register: impl FnOnce() -> io::Result<()>,
    instance_id: impl FnOnce() -> io::Result<String>,
    remove: impl FnOnce() -> io::Result<()>,
) -> io::Result<String> {
    register()?;
    instance_id().inspect_err(|_| {
        if let Err(e) = remove() {
            tracing::error!("cannot remove a device whose ID is unknown: {e}");
        }
    })
}

/// The verified signer of a file with an embedded or catalog signature of
/// its own, such as a `.cat` or a signed DLL. Never shows UI, never changes
/// trust and does not go online for revocation.
pub fn signer(path: &Path) -> Result<Signer, Outcome> {
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: null_mut(),
        pgKnownSubject: null_mut(),
    };
    let mut data: WINTRUST_DATA = unsafe { zeroed() };
    data.cbStruct = size_of::<WINTRUST_DATA>() as u32;
    data.dwUIChoice = 2; // WTD_UI_NONE
    data.fdwRevocationChecks = WTD_REVOKE_NONE;
    data.dwUnionChoice = WTD_CHOICE_FILE;
    data.Anonymous.pFile = &mut info;
    data.dwStateAction = WTD_STATEACTION_VERIFY;
    data.dwProvFlags = WTD_CACHE_ONLY_URL_RETRIEVAL;
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe { WinVerifyTrust(INVALID_HANDLE_VALUE as HWND, &mut action, (&mut data as *mut WINTRUST_DATA).cast()) };
    let result = (|| {
        if status != 0 {
            tracing::warn!(path = %path.display(), status = format!("{status:#x}"), "signature is not valid");
            return Err(Outcome::SignatureInvalid);
        }
        unsafe {
            let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
            let signer = if provider.is_null() { null_mut() } else { WTHelperGetProvSignerFromChain(provider, 0, 0, 0) };
            if signer.is_null() || (*signer).csCertChain == 0 || (*signer).pasCertChain.is_null() {
                return Err(Outcome::SignatureInvalid);
            }
            let cert = (*(*signer).pasCertChain).pCert;
            let mut hash = [0u8; 20];
            let mut len = hash.len() as u32;
            if CertGetCertificateContextProperty(cert, CERT_SHA1_HASH_PROP_ID, hash.as_mut_ptr().cast(), &mut len) == 0 {
                return Err(Outcome::SignatureInvalid);
            }
            let mut name = [0u16; 256];
            CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, null(), name.as_mut_ptr(), name.len() as u32);
            Ok(Signer {
                thumbprint: hash[..len as usize].iter().map(|b| format!("{b:02X}")).collect(),
                subject: from_wide(&name),
            })
        }
    })();
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe { WinVerifyTrust(INVALID_HANDLE_VALUE as HWND, &mut action, (&mut data as *mut WINTRUST_DATA).cast()) };
    result
}

/// Downloads `url` over HTTPS to `dest`. `progress` receives the bytes so
/// far and the announced size, and cancels by returning false.
pub fn download(url: &str, dest: &Path, limit: u64, progress: &mut dyn FnMut(u64, Option<u64>) -> bool) -> io::Result<()> {
    let rest = url.strip_prefix("https://").ok_or_else(|| io::Error::other("only HTTPS downloads are allowed"))?;
    let (host, path) = rest.split_once('/').ok_or_else(|| io::Error::other("invalid URL"))?;
    let path = format!("/{path}");
    struct Internet(*mut core::ffi::c_void);
    impl Internet {
        fn new(h: *mut core::ffi::c_void) -> io::Result<Self> {
            if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(h)) }
        }
    }
    impl Drop for Internet {
        fn drop(&mut self) {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
    unsafe {
        let session = Internet::new(WinHttpOpen(
            wide("DeskPane").as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ))?;
        checked(WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 30_000))?;
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
        checked(WinHttpSetOption(session.0, WINHTTP_OPTION_REDIRECT_POLICY, (&policy as *const u32).cast(), 4))?;
        let connect = Internet::new(WinHttpConnect(session.0, wide(host).as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0))?;
        let request = Internet::new(WinHttpOpenRequest(
            connect.0,
            wide("GET").as_ptr(),
            wide(&path).as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        checked(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0))?;
        checked(WinHttpReceiveResponse(request.0, null_mut()))?;
        let number = |info: u32| -> Option<u32> {
            let mut value = 0u32;
            let mut len = 4u32;
            (WinHttpQueryHeaders(request.0, info | WINHTTP_QUERY_FLAG_NUMBER, null(), (&mut value as *mut u32).cast(), &mut len, null_mut()) != 0)
                .then_some(value)
        };
        let status = number(WINHTTP_QUERY_STATUS_CODE).unwrap_or(0);
        if status != 200 {
            return Err(io::Error::other(format!("the server answered {status}")));
        }
        let total = number(WINHTTP_QUERY_CONTENT_LENGTH).map(u64::from);
        if total.is_some_and(|t| t > limit) {
            return Err(io::Error::other("the download is larger than expected"));
        }
        let mut out = std::fs::File::create(dest)?;
        let mut received = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if !progress(received, total) {
                drop(out);
                let _ = std::fs::remove_file(dest);
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut read = 0u32;
            checked(WinHttpReadData(request.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read))?;
            if read == 0 {
                break;
            }
            received += u64::from(read);
            if received > limit {
                drop(out);
                let _ = std::fs::remove_file(dest);
                return Err(io::Error::other("the download is larger than expected"));
            }
            out.write_all(&buf[..read as usize])?;
        }
        out.sync_all()?;
        progress(received, total);
        Ok(())
    }
}

pub use super::{Detection, detection};

pub fn detect() -> io::Result<Detection> {
    devices().map(|d| detection(&d))
}

fn run_quiet(program: &Path, args: &[&std::ffi::OsStr]) -> io::Result<i32> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    tracing::info!(
        program = %program.display(),
        code = ?output.status.code(),
        "{}",
        String::from_utf8_lossy(&output.stdout).trim()
    );
    output.status.code().ok_or_else(|| io::Error::other("no exit code"))
}

/// The installation against this Windows. Runs elevated.
pub struct WindowsSystem {
    state: PathBuf,
    staging: PathBuf,
    release: Release,
}

impl WindowsSystem {
    pub fn new(release: Release) -> io::Result<Self> {
        let state = state_dir()?;
        let staging = state.join("display-driver").join(uuid::Uuid::new_v4().to_string());
        Ok(Self { state, staging, release })
    }

    fn staged_archive(&self) -> PathBuf {
        self.staging.join(self.release.archive_name)
    }

    fn files_dir(&self) -> PathBuf {
        self.staging.join("files")
    }
}

impl install::System for WindowsSystem {
    fn service_installed(&mut self) -> bool {
        crate::local::windows::service_running().is_ok_and(|s| s.is_some()) && self.state.is_dir()
    }

    fn stage_archive(&mut self, source: &Path) -> io::Result<Vec<u8>> {
        // Below `state`, which only SYSTEM and administrators can change, so
        // nothing can swap the files between the checks and their use.
        std::fs::create_dir_all(&self.staging)?;
        let mut bytes = Vec::new();
        std::fs::File::open(source)?.take(self.release.archive_size + 1).read_to_end(&mut bytes)?;
        std::fs::write(self.staged_archive(), &bytes)?;
        Ok(bytes)
    }

    fn extract(&mut self) -> io::Result<Vec<(String, Vec<u8>)>> {
        let dir = self.files_dir();
        std::fs::create_dir(&dir)?;
        let code = run_quiet(
            &system32("tar.exe")?,
            &["-xf".as_ref(), self.staged_archive().as_os_str(), "-C".as_ref(), dir.as_os_str()],
        )?;
        if code != 0 {
            return Err(io::Error::other(format!("tar exited with {code}")));
        }
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                return Err(io::Error::other("the archive contains a folder"));
            }
            files.push((entry.file_name().to_string_lossy().into_owned(), std::fs::read(entry.path())?));
        }
        Ok(files)
    }

    fn signer(&mut self, file: &str) -> Result<Signer, Outcome> {
        signer(&self.files_dir().join(file))
    }

    fn devices(&mut self) -> io::Result<Vec<Device>> {
        devices()
    }

    fn ownership(&mut self) -> Option<Ownership> {
        load_ownership(&self.state)
    }

    fn published_package(&mut self) -> io::Result<Option<String>> {
        let inf_digest = self.release.files.iter().find(|(n, _)| *n == self.release.inf).map(|(_, d)| *d);
        let dir = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default()).join("INF");
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !(name.starts_with("oem") && name.ends_with(".inf")) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(entry.path()) {
                if Some(super::sha256_hex(&bytes).as_str()) == inf_digest {
                    return Ok(Some(name));
                }
            }
        }
        Ok(None)
    }

    fn add_package(&mut self) -> Result<(), Outcome> {
        let inf = self.files_dir().join(self.release.inf);
        // Windows asks the user to trust the publisher unless it already
        // does. The answer stays with Windows.
        match run_quiet(&system32("pnputil.exe").map_err(|_| Outcome::Failed)?, &["/add-driver".as_ref(), inf.as_os_str()]) {
            Ok(0) | Ok(3010) => Ok(()),
            Ok(code) => {
                tracing::warn!(code, "pnputil did not add the driver");
                Err(Outcome::DriverRejected)
            }
            Err(_) => Err(Outcome::Failed),
        }
    }

    fn delete_package(&mut self, published: &str) -> io::Result<()> {
        let code = run_quiet(&system32("pnputil.exe")?, &["/delete-driver".as_ref(), published.as_ref()])?;
        if code != 0 {
            return Err(io::Error::other(format!("pnputil exited with {code}")));
        }
        Ok(())
    }

    fn create_device(&mut self) -> Result<String, Outcome> {
        let set = DevInfo::empty().map_err(|_| Outcome::DeviceFailed)?;
        let mut data: SP_DEVINFO_DATA = unsafe { zeroed() };
        data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
        let set_property = |data: &mut SP_DEVINFO_DATA, property: u32, bytes: &[u8]| unsafe {
            checked(SetupDiSetDeviceRegistryPropertyW(set.0, data, property, bytes.as_ptr(), bytes.len() as u32))
        };
        let utf16 = |s: &str, extra_nul: bool| -> Vec<u8> {
            let mut units: Vec<u16> = s.encode_utf16().chain([0]).collect();
            if extra_nul {
                units.push(0);
            }
            units.iter().flat_map(|u| u.to_le_bytes()).collect()
        };
        let id = (|| -> io::Result<String> {
            unsafe {
                checked(SetupDiCreateDeviceInfoW(
                    set.0,
                    wide("MttVDD").as_ptr(),
                    &GUID_DEVCLASS_DISPLAY,
                    wide(FRIENDLY_NAME).as_ptr(),
                    null_mut(),
                    DICD_GENERATE_ID,
                    &mut data,
                ))?;
            }
            set_property(&mut data, SPDRP_HARDWAREID, &utf16(self.release.hardware_id, true))?;
            set_property(&mut data, SPDRP_FRIENDLYNAME, &utf16(FRIENDLY_NAME, false))?;
            // Created disabled: no display appears until a visitor asks.
            set_property(&mut data, SPDRP_CONFIGFLAGS, &CONFIGFLAG_DISABLED.to_le_bytes())?;
            let data = &data;
            registered(
                || unsafe { checked(SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set.0, data)) },
                || set.instance_id(data),
                || unsafe { checked(SetupDiCallClassInstaller(DIF_REMOVE, set.0, data)) },
            )
        })();
        match id {
            Ok(id) => Ok(id),
            Err(e) => {
                tracing::warn!("cannot create the device: {e}");
                Err(Outcome::DeviceFailed)
            }
        }
    }

    fn install_device(&mut self, instance_id: &str) -> Result<bool, Outcome> {
        let set = DevInfo::empty().map_err(|_| Outcome::DeviceFailed)?;
        let data = set.open(instance_id).map_err(|_| Outcome::DeviceFailed)?;
        let mut reboot = 0;
        if unsafe { DiInstallDevice(null_mut(), set.0, &data, null(), 0, &mut reboot) } == 0 {
            tracing::warn!("cannot install the driver on the device: {}", io::Error::last_os_error());
            return Err(Outcome::DriverRejected);
        }
        // Keep it stopped even if the installation started it. Its display
        // must leave the desktop first, or Windows refuses until a restart.
        if let Err(e) = crate::virtual_display::windows::stop_adapter(instance_id) {
            tracing::warn!("cannot keep the new adapter stopped: {}", e.detail);
            return Err(Outcome::DeviceFailed);
        }
        Ok(reboot != 0)
    }

    fn bound_package(&mut self, instance_id: &str) -> io::Result<Option<Binding>> {
        bound_package(instance_id)
    }

    fn remove_device(&mut self, instance_id: &str) -> io::Result<()> {
        let set = DevInfo::empty()?;
        let data = set.open(instance_id)?;
        unsafe { checked(SetupDiCallClassInstaller(DIF_REMOVE, set.0, &data)) }
    }

    fn config_state(&mut self) -> io::Result<ConfigState> {
        let mut key = null_mut();
        let redirected = unsafe {
            RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide(CONFIG_REGISTRY_KEY).as_ptr(), 0, KEY_READ, &mut key)
        };
        if redirected == ERROR_SUCCESS {
            unsafe { RegCloseKey(key) };
            return Ok(ConfigState::Present);
        }
        Ok(if Path::new(DEFAULT_CONFIG_DIR).exists() { ConfigState::Present } else { ConfigState::Absent })
    }

    fn write_config(&mut self, xml: &str) -> io::Result<String> {
        // The driver host runs as LOCAL SERVICE and only needs to read it.
        let acl = Descriptor::new("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)(A;OICI;GRGX;;;LS)")?;
        unsafe { checked(CreateDirectoryW(wide(DEFAULT_CONFIG_DIR).as_ptr(), &acl.attributes()))? };
        let dir = Path::new(DEFAULT_CONFIG_DIR);
        match write_whole(dir, CONFIG_FILE, xml.as_bytes(), |f, b| f.write_all(b)) {
            Ok(path) => Ok(path.to_string_lossy().into_owned()),
            Err(e) => {
                // The folder is new and DeskPane's: nothing of it stays.
                let _ = std::fs::remove_dir(dir);
                Err(e)
            }
        }
    }

    fn remove_config(&mut self, path: &str) -> io::Result<()> {
        std::fs::remove_file(path)?;
        std::fs::remove_dir(DEFAULT_CONFIG_DIR)
    }

    fn save_ownership(&mut self, ownership: &Ownership) -> io::Result<()> {
        save_ownership(&self.state, ownership)
    }

    fn mark(&mut self, instance_id: &str, token: &str) -> io::Result<()> {
        mark(instance_id, token)
    }

    fn clean_staging(&mut self) {
        let _ = std::fs::remove_dir_all(&self.staging);
        // The parent stays empty otherwise.
        let _ = self.staging.parent().map(std::fs::remove_dir);
    }

    fn stored_signers(&mut self) -> io::Result<Vec<Result<Signer, Outcome>>> {
        let store = system32("DriverStore")?.join("FileRepository");
        let mut signers = Vec::new();
        for entry in std::fs::read_dir(store)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with("mttvdd.inf_") {
                let catalog = entry.path().join("mttvdd.cat");
                tracing::info!(package = %name, "checking an installed copy of the driver");
                signers.push(if catalog.exists() { signer(&catalog) } else { Err(Outcome::SignatureInvalid) });
            }
        }
        Ok(signers)
    }

    fn configured_monitors(&mut self) -> io::Result<Option<u32>> {
        let dir = configured_dir().unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_DIR));
        let path = dir.join(CONFIG_FILE);
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path)?;
        super::monitor_count(&text).map_err(|e| io::Error::other(e.0))
    }
}

/// The folder `VDDPATH` points to, if another program set it.
fn configured_dir() -> Option<PathBuf> {
    let mut buffer = vec![0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(CONFIG_REGISTRY_KEY).as_ptr(),
            wide("VDDPATH").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(PathBuf::from(OsString::from_wide(&buffer[..len])))
}

/// The architecture of Windows itself. `IsWow64Process2` reports it also to
/// an x64 process that Windows on ARM runs emulated, unlike the process's own.
pub fn native_machine() -> Result<u16, String> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
    let (mut process, mut native) = (0u16, 0u16);
    // SAFETY: the current process pseudo handle and two valid out pointers.
    if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(native)
}

/// Whether this computer may get the driver, see `platform_support`.
pub fn platform() -> Result<(), Outcome> {
    super::platform_support(native_machine())
}

/// Runs the installation of the pinned release in the elevated helper.
pub fn run_install(archive: &Path) -> Outcome {
    if let Err(o) = platform() {
        return o;
    }
    match WindowsSystem::new(PINNED) {
        Ok(mut sys) => install::install(&mut sys, &PINNED, archive),
        Err(e) => {
            tracing::error!("cannot prepare the installation: {e}");
            Outcome::Failed
        }
    }
}

/// The network and UAC behind "Download and install".
pub struct WindowsFetcher;

impl super::fetch::Fetcher for WindowsFetcher {
    fn download(
        &mut self,
        url: &str,
        dest: &Path,
        limit: u64,
        progress: &mut dyn FnMut(u64, Option<u64>) -> bool,
    ) -> io::Result<()> {
        download(url, dest, limit, progress)
    }

    fn elevate(&mut self, archive: &Path) -> io::Result<u32> {
        let role = crate::role::Role::DisplayDriver(archive.to_string_lossy().into_owned()).argument();
        // The installed service program runs the helper, see `elevation`.
        let me = std::env::current_exe()?;
        crate::local::windows::elevate_status(std::ptr::null_mut(), &role, &me)
    }
}

/// Downloads the pinned release into a new folder of the user's temporary
/// directory and installs it through the elevated helper. Blocks.
pub fn download_and_install(step: &mut dyn FnMut(super::fetch::Step), cancel: &std::sync::atomic::AtomicBool) -> Outcome {
    // Refused before anything is downloaded or Windows asks for approval.
    if let Err(o) = platform() {
        return o;
    }
    let dir = std::env::temp_dir().join(format!("DeskPane-display-driver-{}", uuid::Uuid::new_v4()));
    super::fetch::fetch_and_install(&mut WindowsFetcher, &PINNED, &dir, step, cancel)
}

/// Adds DeskPane's adapter on a driver another program installed.
/// Runs in the elevated helper.
pub fn run_reuse() -> Outcome {
    if let Err(o) = platform() {
        return o;
    }
    match WindowsSystem::new(PINNED) {
        Ok(mut sys) => install::reuse(&mut sys, &PINNED),
        Err(e) => {
            tracing::error!("cannot prepare: {e}");
            Outcome::Failed
        }
    }
}

/// Asks UAC to run `run_reuse` through the installed service program.
pub fn reuse_installed() -> Outcome {
    helper(REUSE_ARGUMENT)
}

fn helper(argument: &str) -> Outcome {
    // Refused before Windows asks for approval.
    if let Err(o) = platform() {
        return o;
    }
    let role = crate::role::Role::DisplayDriver(argument.into()).argument();
    let me = match std::env::current_exe() {
        Ok(me) => me,
        Err(_) => return Outcome::Failed,
    };
    match crate::local::windows::elevate_status(std::ptr::null_mut(), &role, &me) {
        Ok(code) => Outcome::from_code(code),
        Err(e) if e.raw_os_error() == Some(super::fetch::UAC_CANCELLED) => Outcome::Cancelled,
        Err(e) => {
            tracing::warn!("the helper did not run: {e}");
            Outcome::Failed
        }
    }
}

/// The helper argument for `run_reuse` instead of an archive path.
pub const REUSE_ARGUMENT: &str = "reuse";

/// The helper argument for `run_repair`.
pub const REPAIR_ARGUMENT: &str = "repair";

/// Records DeskPane's marked adapter again. Runs in the elevated helper.
pub fn run_repair() -> Outcome {
    if let Err(o) = platform() {
        return o;
    }
    match WindowsSystem::new(PINNED) {
        Ok(mut sys) => install::repair(&mut sys, &PINNED),
        Err(e) => {
            tracing::error!("cannot prepare: {e}");
            Outcome::Failed
        }
    }
}

/// Asks UAC to run `run_repair` through the installed service program.
pub fn repair_installed() -> Outcome {
    helper(REPAIR_ARGUMENT)
}

/// The argument of the elevated helper names the downloaded archive. Only
/// an absolute local path to a file with the expected name is accepted.
pub fn valid_archive_argument(path: &str) -> bool {
    let p = Path::new(path);
    p.is_absolute()
        && !path.starts_with(r"\\")
        && !path.contains('"')
        && p.file_name().is_some_and(|n| n == PINNED.archive_name)
        && p.components().all(|c| !matches!(c, std::path::Component::ParentDir))
}

#[cfg(test)]
mod tests {
    use super::super::install::PROBLEM_DISABLED;
    use super::*;

    #[test]
    fn detection_follows_the_marked_device() {
        let ours = Device {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            present: true,
            owner: Some("t".into()),
            problem: Some(PROBLEM_DISABLED),
        };
        assert_eq!(detection(&[]), Detection::Missing);
        assert_eq!(detection(std::slice::from_ref(&ours)), Detection::Installed);
        assert_eq!(detection(&[Device { problem: None, ..ours.clone() }]), Detection::Installed);
        assert_eq!(detection(&[Device { problem: Some(10), ..ours.clone() }]), Detection::Broken);
        assert_eq!(detection(&[Device { present: false, ..ours.clone() }]), Detection::Missing);
        let theirs = Device { owner: None, ..ours.clone() };
        assert_eq!(detection(std::slice::from_ref(&theirs)), Detection::Foreign);
        // DeskPane's own adapter decides next to another program's.
        assert_eq!(detection(&[ours.clone(), theirs.clone()]), Detection::Installed);
        assert_eq!(detection(&[Device { problem: Some(10), ..ours }, theirs]), Detection::Broken);
    }

    #[test]
    fn only_a_local_archive_with_the_expected_name_reaches_the_helper() {
        let name = PINNED.archive_name;
        assert!(valid_archive_argument(&format!(r"C:\Users\A B\AppData\Local\Temp\DeskPane\{name}")));
        assert!(!valid_archive_argument(name));
        assert!(!valid_archive_argument(&format!(r"\\server\share\{name}")));
        assert!(!valid_archive_argument(&format!(r"C:\x\..\{name}")));
        assert!(!valid_archive_argument(r"C:\x\other.zip"));
        assert!(!valid_archive_argument(&format!("C:\\x\\\"{name}")));
    }

    /// Reads the devices of this computer. Changes nothing.
    #[test]
    fn enumerating_devices_is_read_only_and_works() {
        let found = devices().expect("SetupAPI enumeration");
        for d in &found {
            assert!(!d.instance_id.is_empty());
        }
        let _ = detection(&found);
    }

    #[test]
    fn the_startup_migration_never_replaces_an_unknown_mark() {
        let device = |owner: Option<&str>| Device {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            present: true,
            owner: owner.map(Into::into),
            problem: Some(install::PROBLEM_DISABLED),
        };
        let record = |token: Option<&str>| Ownership {
            instance_id: r"ROOT\MTTVDD\0000".into(),
            driver_version: String::new(),
            config: None,
            shared: false,
            token: token.map(Into::into),
        };
        assert_eq!(migration_token(&record(Some("a")), &device(Some("a"))).as_deref(), Some("a"));
        assert_eq!(migration_token(&record(Some("a")), &device(None)).as_deref(), Some("a"));
        assert!(migration_token(&record(None), &device(None)).is_some(), "a first-version record");
        assert_eq!(migration_token(&record(None), &device(Some("b"))), None);
        assert_eq!(migration_token(&record(Some("a")), &device(Some("b"))), None);
    }

    #[test]
    fn an_interrupted_configuration_write_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let err = write_whole(dir.path(), "vdd_settings.xml", b"<vdd_settings>", |f, b| {
            f.write_all(&b[..4])?;
            Err(io::Error::other("disk full"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "disk full");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "no partial file");
        let path = write_whole(dir.path(), "vdd_settings.xml", b"<vdd_settings>", |f, b| f.write_all(b)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"<vdd_settings>");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        // An existing file is never replaced.
        assert!(write_whole(dir.path(), "vdd_settings.xml", b"x", |f, b| f.write_all(b)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"<vdd_settings>");
    }

    /// A registered device whose ID cannot be read is removed again; one
    /// that never registered or whose ID is known is left to the caller.
    #[test]
    fn a_device_registered_without_a_readable_id_is_removed() {
        use std::cell::Cell;
        let removed = Cell::new(0);
        let remove = || {
            removed.set(removed.get() + 1);
            Ok(())
        };
        let fail = || Err::<String, _>(io::Error::other("no ID"));
        assert!(registered(|| Ok(()), fail, remove).is_err());
        assert_eq!(removed.get(), 1, "removed after the ID failed");

        assert!(registered(|| Err(io::Error::other("refused")), || Ok("x".into()), remove).is_err());
        assert_eq!(removed.get(), 1, "nothing was registered");

        assert_eq!(registered(|| Ok(()), || Ok(r"ROOT\MTTVDD\0001".into()), remove).unwrap(), r"ROOT\MTTVDD\0001");
        assert_eq!(removed.get(), 1, "the caller owns a device it knows");

        // A failed removal still reports the original failure.
        let err = registered(|| Ok(()), fail, || Err(io::Error::other("busy"))).unwrap_err();
        assert_eq!(err.to_string(), "no ID");
    }

    /// An unsigned file is refused, without UI or trust changes.
    ///
    /// WinVerifyTrust loads the crypto providers into the process, and a
    /// test thread that hangs while it exits holds the loader lock and stops
    /// the whole test harness, as seen on a CI runner. The check therefore
    /// runs in a child process with a time limit. Its verdict counts; a child
    /// that then fails to exit is ended.
    #[test]
    fn an_unsigned_file_has_no_valid_signature() {
        use std::io::BufRead as _;
        use std::time::{Duration, Instant};
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture", "--test-threads=1", "display_driver::windows::tests::unsigned_child"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                // The harness prints the test name on the same line.
                if let Some((_, verdict)) = line.split_once(UNSIGNED_VERDICT) {
                    let _ = tx.send(verdict.trim().to_owned());
                }
            }
        });
        let verdict = rx.recv_timeout(Duration::from_secs(60));
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if child.try_wait().unwrap().is_none() {
            eprintln!("the signature check process did not exit; ending it");
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(verdict.expect("WinVerifyTrust answered within 60 s"), format!("{:?}", Err::<Signer, _>(Outcome::SignatureInvalid)));
    }

    const UNSIGNED_VERDICT: &str = "unsigned verdict:";

    #[test]
    #[ignore = "child of an_unsigned_file_has_no_valid_signature"]
    fn unsigned_child() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MttVDD.dll");
        std::fs::write(&path, b"MZ not really").unwrap();
        println!("{UNSIGNED_VERDICT} {:?}", signer(&path));
    }

    /// Set `DESKPANE_VDD_FILES` to a folder with the extracted archive.
    #[test]
    #[ignore = "needs the extracted archive"]
    fn the_pinned_files_are_signed_by_the_approved_publisher() {
        let dir = PathBuf::from(std::env::var_os("DESKPANE_VDD_FILES").expect("DESKPANE_VDD_FILES"));
        for file in ["MttVDD.cat", "MttVDD.dll"] {
            let s = signer(&dir.join(file)).unwrap();
            assert_eq!(s.thumbprint, PINNED.signer_thumbprint, "{file}");
            assert_eq!(s.subject, PINNED.signer_subject, "{file}");
        }
        // A copy with one changed byte is no longer valid.
        let tmp = tempfile::tempdir().unwrap();
        let mut bytes = std::fs::read(dir.join("MttVDD.dll")).unwrap();
        let last = bytes.len() - 1;
        bytes[last / 2] ^= 0xff;
        std::fs::write(tmp.path().join("MttVDD.dll"), bytes).unwrap();
        assert_eq!(signer(&tmp.path().join("MttVDD.dll")), Err(Outcome::SignatureInvalid));
    }

    /// Set `DESKPANE_VDD_DOWNLOAD=1` to fetch the pinned archive.
    #[test]
    #[ignore = "downloads from GitHub"]
    fn the_official_download_matches_the_pin() {
        if std::env::var_os("DESKPANE_VDD_DOWNLOAD").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(PINNED.archive_name);
        let mut seen = 0;
        download(PINNED.url, &dest, PINNED.archive_size * 2, &mut |n, _| {
            seen = n;
            true
        })
        .unwrap();
        assert_eq!(seen, PINNED.archive_size);
        super::super::verify_archive(&PINNED, &std::fs::read(&dest).unwrap()).unwrap();
        // Cancelling leaves no partial file.
        let err = download(PINNED.url, &dest, PINNED.archive_size * 2, &mut |_, _| false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(!dest.exists());
    }
}
