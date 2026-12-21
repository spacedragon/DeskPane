//! The virtual display driver that DeskPane can download and install on
//! request: VirtualDrivers/Virtual-Display-Driver, one pinned release.
//!
//! Nothing of the driver ships with DeskPane. Only after the local user asks
//! for it, the application downloads the pinned archive from the official
//! GitHub release, checks its SHA-256 digest, and an elevated helper checks
//! it again in a protected directory together with every file and the
//! Authenticode signer before Windows installs it with its usual prompts.
//! DeskPane never changes certificate trust or security policy. See
//! `docs/virtual-display.md`.

pub mod fetch;
pub mod install;
#[cfg(windows)]
pub mod windows;

use deskpane_protocol::DisplayMode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One approved release. Changing any value needs a new review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Release {
    pub tag: &'static str,
    /// `DriverVer` of the INF.
    pub driver_version: &'static str,
    pub url: &'static str,
    pub archive_name: &'static str,
    pub archive_size: u64,
    pub archive_sha256: &'static str,
    /// Every file of the archive, and nothing else.
    pub files: &'static [(&'static str, &'static str)],
    pub inf: &'static str,
    pub hardware_id: &'static str,
    /// SHA-1 thumbprint of the signing certificate of the CAT and DLL.
    pub signer_thumbprint: &'static str,
    pub signer_subject: &'static str,
}

/// VirtualDrivers 26.12.3 (driver 26.12.3.103), x64, published 2026-12-03.
/// The digest equals the one GitHub reports for the release asset and the
/// archive that was tested on 2026-12-18.
pub const PINNED: Release = Release {
    tag: "26.12.3",
    driver_version: "26.12.3.103",
    url: "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/26.12.3/VirtualDisplayDriver-x64.Driver.Only.zip",
    archive_name: "VirtualDisplayDriver-x64.Driver.Only.zip",
    archive_size: 189_381,
    archive_sha256: "9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066",
    files: &[
        ("MttVDD.cat", "ee3501e3120210e16cf198b57cac55b23f4ad41a58f597199d99c47d6a5f5ac8"),
        ("MttVDD.dll", "b0e39e6ea01171f1dca7b047d09100400f40883ce6a4fe1b37eb80ac095d7828"),
        ("MttVDD.inf", "2cb2bbf71a3174bc37e5e12be245eb8b767b6b3aac0ab2b36da55ccc61f943b9"),
        ("vdd_settings.xml", "f2d9d56cb62ab7f406b47b0c351aebe8b22486e7567953d591f69d439e03a535"),
    ],
    inf: "MttVDD.inf",
    hardware_id: r"Root\MttVDD",
    signer_thumbprint: "3CF8CF26D8BA266C3A483AB7D26D4A818E317D76",
    signer_subject: "SignPath Foundation",
};

/// The device description that marks the adapter DeskPane created.
pub const FRIENDLY_NAME: &str = "DeskPane Virtual Display";
/// The folder the driver reads unless `VDDPATH` points elsewhere.
pub const DEFAULT_CONFIG_DIR: &str = r"C:\VirtualDisplayDriver";
pub const CONFIG_FILE: &str = "vdd_settings.xml";
pub const CONFIG_REGISTRY_KEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";
/// In the protected state directory of the service.
pub const OWNERSHIP_FILE: &str = "display_driver.json";
const MANAGED_MARK: &str = "<!-- Managed by DeskPane. If you edit this file, DeskPane stops changing it. -->";

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Why an installation did not complete. The elevated helper exits with
/// `code()`, which the application turns back into a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    /// DeskPane's adapter was already there and usable.
    AlreadyInstalled,
    Cancelled,
    DownloadFailed,
    ChecksumMismatch,
    SignatureInvalid,
    /// Signed, but not by the approved publisher.
    UnexpectedPublisher,
    /// Another program set up the same driver.
    ForeignDriver,
    /// The service must be installed first.
    ServiceRequired,
    /// Windows refused the driver, also when the user declined its prompt.
    DriverRejected,
    DeviceFailed,
    RestartRequired,
    Failed,
    /// Another program's installation cannot be shared: another publisher,
    /// or set up for more than one display per adapter.
    Incompatible,
    /// Windows on ARM: the pinned driver is built for x64 only.
    UnsupportedArm64,
    /// Neither x64 nor ARM64.
    UnsupportedArchitecture,
    /// The processor architecture could not be read, so nothing is installed.
    ArchitectureUnknown,
}

impl Outcome {
    pub fn code(self) -> u32 {
        match self {
            Self::Installed => 0,
            Self::AlreadyInstalled => 40,
            Self::Cancelled => 41,
            Self::DownloadFailed => 42,
            Self::ChecksumMismatch => 43,
            Self::SignatureInvalid => 44,
            Self::UnexpectedPublisher => 45,
            Self::ForeignDriver => 46,
            Self::ServiceRequired => 47,
            Self::DriverRejected => 48,
            Self::DeviceFailed => 49,
            Self::RestartRequired => 50,
            Self::Failed => 51,
            Self::Incompatible => 52,
            Self::UnsupportedArm64 => 53,
            Self::UnsupportedArchitecture => 54,
            Self::ArchitectureUnknown => 55,
        }
    }

    pub fn from_code(code: u32) -> Self {
        [
            Self::Installed,
            Self::AlreadyInstalled,
            Self::Cancelled,
            Self::DownloadFailed,
            Self::ChecksumMismatch,
            Self::SignatureInvalid,
            Self::UnexpectedPublisher,
            Self::ForeignDriver,
            Self::ServiceRequired,
            Self::DriverRejected,
            Self::DeviceFailed,
            Self::RestartRequired,
            Self::Incompatible,
            Self::UnsupportedArm64,
            Self::UnsupportedArchitecture,
            Self::ArchitectureUnknown,
        ]
        .into_iter()
        .find(|o| o.code() == code)
        .unwrap_or(Self::Failed)
    }

    pub fn succeeded(self) -> bool {
        matches!(self, Self::Installed | Self::AlreadyInstalled)
    }

    /// Whether trying again can help without changing anything else.
    pub fn retryable(self) -> bool {
        !matches!(
            self,
            Self::Installed
                | Self::AlreadyInstalled
                | Self::ForeignDriver
                | Self::ServiceRequired
                | Self::Incompatible
                | Self::UnsupportedArm64
                | Self::UnsupportedArchitecture
                | Self::ArchitectureUnknown
        )
    }
}

/// `IMAGE_FILE_MACHINE_AMD64`.
pub const MACHINE_X64: u16 = 0x8664;
/// `IMAGE_FILE_MACHINE_ARM64`.
pub const MACHINE_ARM64: u16 = 0xAA64;

/// Whether the pinned driver fits this computer, from the architecture of
/// the system itself, never of this process: on Windows on ARM an x64 build
/// of DeskPane runs emulated and would see x64. `Err` says why not. A machine
/// that could not be read is refused too, so nothing is installed by mistake.
pub fn platform_support(native_machine: Result<u16, String>) -> Result<(), Outcome> {
    match native_machine {
        Ok(MACHINE_X64) => Ok(()),
        Ok(MACHINE_ARM64) => Err(Outcome::UnsupportedArm64),
        Ok(_) => Err(Outcome::UnsupportedArchitecture),
        Err(e) => {
            tracing::warn!("cannot read the processor architecture: {e}");
            Err(Outcome::ArchitectureUnknown)
        }
    }
}

/// What the local panel shows, without administrator rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detection {
    Missing,
    /// DeskPane's adapter is installed and works.
    Installed,
    /// DeskPane's adapter reports a problem. Installing again repairs it.
    Broken,
    /// Only another program set up the driver. DeskPane never changes
    /// that program's device, displays or configuration, but can add its
    /// own adapter on the installed driver, see `install::reuse`.
    Foreign,
}

/// DeskPane's own adapter decides, even next to another program's.
pub fn detection(devices: &[install::Device]) -> Detection {
    let present: Vec<_> = devices.iter().filter(|d| d.present).collect();
    match present.iter().find(|d| d.marked()) {
        Some(d) if d.usable() => Detection::Installed,
        Some(_) => Detection::Broken,
        None if present.is_empty() => Detection::Missing,
        None => Detection::Foreign,
    }
}

/// Checks the downloaded archive before anything else reads it.
pub fn verify_archive(release: &Release, bytes: &[u8]) -> Result<(), Outcome> {
    if bytes.len() as u64 != release.archive_size || sha256_hex(bytes) != release.archive_sha256 {
        return Err(Outcome::ChecksumMismatch);
    }
    Ok(())
}

/// Checks the extracted files: exactly the expected names with the expected
/// digests. `files` holds names and contents.
pub fn verify_files(release: &Release, files: &[(String, Vec<u8>)]) -> Result<(), Outcome> {
    if files.len() != release.files.len() {
        return Err(Outcome::ChecksumMismatch);
    }
    for (name, digest) in release.files {
        let found: Vec<_> = files.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).collect();
        match found.as_slice() {
            [(_, bytes)] if sha256_hex(bytes) == *digest => {}
            _ => return Err(Outcome::ChecksumMismatch),
        }
    }
    Ok(())
}

/// What the installer created, so that the agent only ever touches that.
/// Readable only by SYSTEM and administrators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ownership {
    /// The device instance DeskPane created, such as `ROOT\MTTVDD\0000`.
    pub instance_id: String,
    pub driver_version: String,
    /// The configuration DeskPane wrote, if the driver had none before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<OwnedConfig>,
    /// The adapter runs on a driver another program installed. DeskPane
    /// then never adds modes, restarts that driver or removes its package.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// The value of DeskPane's owner property on the device, see
    /// `install::find_ours`. Records of the first version have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnedConfig {
    pub path: String,
    /// Digest of the content DeskPane last wrote. Any other content means
    /// someone changed the file, and DeskPane leaves it alone from then on.
    pub sha256: String,
}

/// Resolutions written into a new configuration, each also at every rate of
/// `DEFAULT_RATES`.
pub const DEFAULT_SIZES: &[(u32, u32)] = &[
    (1280, 720),
    (1920, 1080),
    (2560, 1080),
    (2560, 1440),
    (2880, 1800),
    (3440, 1440),
    (3840, 1600),
    (3840, 2160),
    (5120, 1440),
];
pub const DEFAULT_RATES: &[u32] = &[60, 75, 90, 100, 120, 144, 165];

#[derive(Debug, PartialEq, Eq)]
pub struct ConfigError(pub &'static str);

fn replace_section(xml: &str, tag: &str, body: &str) -> Result<String, ConfigError> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open).ok_or(ConfigError("section missing"))?;
    let end = xml[start..].find(&close).ok_or(ConfigError("section not closed"))? + start;
    if xml[end + close.len()..].contains(&open) {
        return Err(ConfigError("section repeated"));
    }
    Ok(format!("{}{open}{body}{}", &xml[..start], &xml[end..]))
}

fn resolution(mode: DisplayMode) -> String {
    format!(
        "\n        <resolution>\n            <width>{}</width>\n            <height>{}</height>\n            <refresh_rate>{}</refresh_rate>\n        </resolution>",
        mode.width, mode.height, mode.refresh_hz
    )
}

/// A configuration for one display, based on the template of the release.
pub fn render_config(template: &str) -> Result<String, ConfigError> {
    let mut xml = replace_section(template, "monitors", "\n        <count>1</count>\n    ")?;
    let rates: String = DEFAULT_RATES
        .iter()
        .map(|r| format!("\n        <g_refresh_rate>{r}</g_refresh_rate>"))
        .collect();
    xml = replace_section(&xml, "global", &format!("{rates}\n    "))?;
    let sizes: String = DEFAULT_SIZES
        .iter()
        .map(|&(w, h)| resolution(DisplayMode::new(w, h, 60)))
        .collect();
    xml = replace_section(&xml, "resolutions", &format!("{sizes}\n    "))?;
    let marked = match xml.find("?>") {
        Some(end) if xml.starts_with("<?xml") => format!("{}\n{MANAGED_MARK}{}", &xml[..end + 2], &xml[end + 2..]),
        _ => format!("{MANAGED_MARK}\n{xml}"),
    };
    Ok(marked)
}

/// Adds one mode to a configuration DeskPane wrote. `None` if it is there.
pub fn add_mode(xml: &str, mode: DisplayMode) -> Result<Option<String>, ConfigError> {
    if !xml.contains(MANAGED_MARK) {
        return Err(ConfigError("not managed by DeskPane"));
    }
    mode.validate().map_err(|_| ConfigError("invalid mode"))?;
    let entry = resolution(mode);
    if xml.contains(&entry) {
        return Ok(None);
    }
    let close = "</resolutions>";
    let at = xml.find(close).ok_or(ConfigError("section missing"))?;
    Ok(Some(format!("{}{entry}\n    {}", xml[..at].trim_end(), &xml[at..])))
}

/// Displays per adapter in a driver configuration: `<monitors><count>`.
/// `None` if the file does not say, which the driver reads as one.
pub fn monitor_count(xml: &str) -> Result<Option<u32>, ConfigError> {
    let Some(start) = xml.find("<monitors>") else {
        return Ok(None);
    };
    let section = &xml[start..];
    let section = &section[..section.find("</monitors>").ok_or(ConfigError("monitors section not closed"))?];
    let Some(at) = section.find("<count>") else {
        return Ok(None);
    };
    let rest = &section[at + "<count>".len()..];
    let end = rest.find("</count>").ok_or(ConfigError("count not closed"))?;
    rest[..end].trim().parse().map(Some).map_err(|_| ConfigError("count is not a number"))
}

#[cfg(test)]
mod tests;
