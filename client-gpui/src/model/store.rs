use deskpane_i18n as tr;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::model::state::{TransportKind, VideoSourcePreference};
use crate::sync::SyncModePolicy;

/// 100% schema-compatible with Swift `DeskPaneCore.PairedHostRecord` in `~/.deskpane/client_hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedHostRecord {
    pub host_id: String,
    pub host_name: String,
    /// Legacy host/IP or iroh:<EndpointTicket>. A ticket uses port 0 and pins
    /// the hex EndpointId in certFingerprint, preserving the Swift JSON schema.
    pub address: String,
    pub port: u16,
    pub cert_fingerprint: String,
    pub auth_token: String,
    #[serde(default)]
    pub clipboard_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_display_id: Option<String>,
}

impl PairedHostRecord {
    pub fn route_label(&self) -> String {
        if let Some(ticket) = self.address.strip_prefix(deskpane_iroh::PREFIX) {
            let short_id: String = self.cert_fingerprint.chars().take(12).collect();
            if let Ok(addr) = deskpane_iroh::parse_ticket(ticket) {
                let preferred_ip = addr
                    .ip_addrs()
                    .find(|sa| sa.is_ipv4() && !sa.ip().is_loopback())
                    .or_else(|| addr.ip_addrs().find(|sa| !sa.ip().is_loopback()))
                    .or_else(|| addr.ip_addrs().next());
                if let Some(sa) = preferred_ip {
                    return if short_id.is_empty() {
                        sa.ip().to_string()
                    } else {
                        format!("{} · {short_id}", sa.ip())
                    };
                }
                if addr.relay_urls().next().is_some() {
                    return if short_id.is_empty() {
                        tr::auto_relay().to_string()
                    } else {
                        tr::auto_relay_id(&short_id)
                    };
                }
            }
            return if short_id.is_empty() {
                tr::discovered_node().to_string()
            } else {
                tr::lan_node(&short_id)
            };
        }
        format!("{}:{}", self.address, self.port)
    }

    pub fn connection_path_label(&self) -> &'static str {
        if let Some(ticket) = self.address.strip_prefix(deskpane_iroh::PREFIX) {
            if let Ok(addr) = deskpane_iroh::parse_ticket(ticket) {
                // A saved relay is a fallback, not evidence that the current path uses it.
                if addr.relay_urls().next().is_some() {
                    return tr::auto_route();
                }
                if addr.ip_addrs().next().is_some() {
                    return tr::route_direct();
                }
            }
            return tr::route_direct();
        }
        TransportKind::infer_from_address(&self.address).label()
    }
}

/// 100% schema-compatible with Swift `DeskPaneCore.ClientStoreData` in `~/.deskpane/client_hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientStoreData {
    pub client_id: String,
    pub client_name: String,
    #[serde(default)]
    pub hosts: Vec<PairedHostRecord>,
}

impl Default for ClientStoreData {
    fn default() -> Self {
        Self {
            client_id: Uuid::new_v4().to_string().to_uppercase(),
            client_name: crate::platform::machine_name(),
            hosts: Vec::new(),
        }
    }
}

pub struct PairingStore {
    file_path: PathBuf,
    /// Devices whose clipboard was turned off while saving failed. The file
    /// still says on until some later save, so no reload may believe it.
    unsaved_off: Mutex<HashSet<String>>,
}

impl PairingStore {
    pub fn new(file_path: PathBuf) -> Self {
        Self { file_path, unsaved_off: Mutex::default() }
    }

    pub fn default_path() -> PathBuf {
        crate::platform::profile_dir().join("client_hosts.json")
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_path())
    }

    pub fn path(&self) -> &Path {
        &self.file_path
    }

    pub fn load(&self) -> ClientStoreData {
        match fs::read_to_string(&self.file_path) {
            Ok(content) => match serde_json::from_str::<ClientStoreData>(&content) {
                Ok(mut parsed) => {
                    let unsaved_off = self.unsaved_off.lock();
                    for host in &mut parsed.hosts {
                        host.cert_fingerprint = normalize_fingerprint(&host.cert_fingerprint);
                        host.clipboard_enabled &= !unsaved_off.contains(&host.host_id);
                    }
                    parsed
                }
                Err(_) => ClientStoreData::default(),
            },
            Err(_) => {
                let fresh = ClientStoreData::default();
                let _ = self.save(&fresh);
                fresh
            }
        }
    }

    pub fn save(&self, data: &ClientStoreData) -> std::io::Result<()> {
        if let Some(parent) = self.file_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        use std::io::Write;
        let parent = self.file_path.parent().unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(json.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(&self.file_path).map_err(|e| e.error)?;
        // Only what this save wrote is settled.
        self.unsaved_off.lock().retain(|id| {
            !data.hosts.iter().any(|h| &h.host_id == id && !h.clipboard_enabled)
        });
        Ok(())
    }

    pub fn upsert_host(&self, mut record: PairedHostRecord) -> std::io::Result<ClientStoreData> {
        record.cert_fingerprint = normalize_fingerprint(&record.cert_fingerprint);
        let mut data = self.load();
        let (id, off) = (record.host_id.clone(), !record.clipboard_enabled);
        if let Some(existing) = data.hosts.iter_mut().find(|h| h.host_id == record.host_id) {
            *existing = record;
        } else {
            data.hosts.push(record);
        }
        let saved = self.save(&data);
        let mut unsaved_off = self.unsaved_off.lock();
        if saved.is_ok() {
            // Turned on by the user, which `save` cannot tell from an old copy.
            unsaved_off.remove(&id);
        } else if off {
            unsaved_off.insert(id);
        }
        saved.map(|()| data)
    }

    pub fn remove_host(&self, host_id: &str) -> std::io::Result<ClientStoreData> {
        let mut data = self.load();
        data.hosts.retain(|h| h.host_id != host_id);
        self.save(&data)?;
        self.unsaved_off.lock().remove(host_id);
        Ok(data)
    }

    pub fn rename_host(&self, host_id: &str, new_name: &str) -> std::io::Result<ClientStoreData> {
        let mut data = self.load();
        if let Some(host) = data.hosts.iter_mut().find(|h| h.host_id == host_id) {
            host.host_name = new_name.trim().to_string();
        }
        self.save(&data)?;
        Ok(data)
    }
}

/// Separate lightweight local history store (`~/.deskpane/client_sessions.json`) so we never
/// modify the Swift-compatible `client_hosts.json` schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHistoryEntry {
    pub host_id: String,
    pub host_name: String,
    pub started_at_unix: i64,
    pub duration_secs: u64,
    pub mode_label: String, // Stable mode ID. Older records contain the original label.
}

pub struct SessionHistoryStore {
    file_path: PathBuf,
}

impl SessionHistoryStore {
    pub fn new(file_path: PathBuf) -> Self {
        Self { file_path }
    }

    pub fn default_path() -> PathBuf {
        crate::platform::profile_dir().join("client_sessions.json")
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_path())
    }

    pub fn load(&self) -> Vec<SessionHistoryEntry> {
        fs::read_to_string(&self.file_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<SessionHistoryEntry>>(&s).ok())
            .unwrap_or_default()
    }

    pub fn record(&self, entry: SessionHistoryEntry) {
        let mut list = self.load();
        list.insert(0, entry);
        list.truncate(50);
        if let Some(parent) = self.file_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&list) {
            let _ = fs::write(&self.file_path, json);
        }
    }
}

/// Reads a value this version does not know, such as a choice added by a newer
/// one, as the default of that field instead of failing the whole file.
pub(super) fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// Only durable user choices belong here. Never restore a live connection,
/// permissions, or input ownership from the previous session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DevicePreferences {
    #[serde(deserialize_with = "or_default")]
    pub source: VideoSourcePreference,
    /// Keep the binding even if the user switches to network while unplugged.
    pub capture_id: Option<String>,
    pub capture_name: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub sync_mode: SyncModePolicy,
    pub audio: DeviceAudio,
    /// Only used for audio sent by this Host over the network.
    #[serde(deserialize_with = "or_default")]
    pub audio_quality: NetworkAudioQuality,
    pub hide_cursor: bool,
    pub forward_shortcuts: bool,
    pub relative_mouse: bool,
    pub auto_reconnect: bool,
    pub original_scale: bool,
    pub brightness_percent: u8,
    pub show_stats: bool,
    #[serde(deserialize_with = "or_default")]
    pub stats_overlay: crate::model::stats_overlay::StatsOverlayPreferences,
    /// Prefer HEVC 4:4:4 full-chroma streaming during Office scenes (default off).
    pub office_chroma_444: bool,
}

impl Default for DevicePreferences {
    fn default() -> Self {
        Self {
            source: VideoSourcePreference::Auto,
            capture_id: None,
            capture_name: None,
            sync_mode: SyncModePolicy::Auto,
            audio: DeviceAudio::default(),
            audio_quality: NetworkAudioQuality::Auto,
            hide_cursor: true,
            forward_shortcuts: true,
            relative_mouse: false,
            auto_reconnect: false,
            original_scale: false,
            brightness_percent: 100,
            show_stats: false,
            stats_overlay: Default::default(),
            office_chroma_444: false,
        }
    }
}

impl DevicePreferences {
    pub fn choose_source(&mut self, device: Option<(&str, &str, bool)>) {
        self.source = match device {
            Some((id, name, remember_input)) => {
                if remember_input {
                    self.capture_id = Some(id.into());
                    self.capture_name = Some(name.into());
                }
                VideoSourcePreference::LocalDevice {
                    device_id: id.into(),
                }
            }
            None => VideoSourcePreference::NetworkIroh,
        };
    }
}

/// Auto and PCM both fall back to Opus unless the two ends confirm a LAN path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkAudioQuality {
    #[default]
    Auto,
    Pcm,
    Opus,
    OpusHigh,
}

impl NetworkAudioQuality {
    pub fn format(self, local: bool, remote: bool) -> (deskpane_protocol::AudioCodec, u32) {
        use deskpane_protocol::{AudioCodec::Opus, StartAudioStream};
        match self {
            Self::Auto | Self::Pcm => StartAudioStream::auto_format(local, remote),
            Self::Opus => (Opus, 128_000),
            Self::OpusHigh => (Opus, 256_000),
        }
    }
}

#[test]
fn audio_requires_both_path_checks() {
    use NetworkAudioQuality::*;
    use deskpane_protocol::AudioCodec;
    for mode in [Auto, Pcm] {
        assert_eq!(mode.format(true, true), (AudioCodec::PcmS16le, 1_536_000));
        for (local, remote) in [(false, false), (false, true), (true, false)] {
            assert_eq!(mode.format(local, remote), (AudioCodec::Opus, 128_000));
        }
    }
    assert_eq!(Opus.format(true, true), (AudioCodec::Opus, 128_000));
    assert_eq!(OpusHigh.format(true, true), (AudioCodec::Opus, 256_000));
}

#[test]
fn failed_language_save_preserves_selection_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    let store = ClientPrefsStore::new(file.clone());
    let mut prefs = store.load();
    for (saved, requested) in [
        ("", "zh-Hans"),
        ("zh-Hans", "zh-Hant"),
        ("zh-Hant", "en"),
        ("en", ""),
    ] {
        store.save_language(&mut prefs, saved).unwrap();
        // A file cannot be a parent directory, even for a privileged test user.
        let blocked = ClientPrefsStore::new(file.join("blocked"));
        assert!(blocked.save_language(&mut prefs, requested).is_err());
        assert_eq!(prefs.language, saved);
        assert_eq!(store.load().language, saved);
        // A later, unrelated preferences write must not persist the rejected tag.
        store.save(&prefs).unwrap();
        prefs = ClientPrefsStore::new(file.clone()).load();
        assert_eq!(prefs.language, saved);
        store.save_language(&mut prefs, requested).unwrap();
        assert_eq!(store.load().language, requested);
    }
}

#[test]
fn audio_quality_is_per_host_and_old_files_still_load() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    std::fs::write(
        &file,
        r#"{"videoLimitsMbps":{"a":12},"hostProfiles":{"a":{"showStats":true},"b":{}}}"#,
    )
    .unwrap();
    let store = ClientPrefsStore::new(file);
    let mut prefs = store.load();
    assert!(prefs.language.is_empty());
    prefs.language = "zh-Hant".into();
    assert_eq!(prefs.profile(Some("a")).audio_quality, NetworkAudioQuality::Auto);
    prefs.profile_mut(Some("a")).audio_quality = NetworkAudioQuality::OpusHigh;
    store.save(&prefs).unwrap();
    let loaded = store.load();
    assert_eq!(loaded, prefs);
    assert_eq!(loaded.profile(Some("b")).audio_quality, NetworkAudioQuality::Auto);
    assert!(loaded.profile(Some("a")).show_stats);
    assert_eq!(loaded.video_limits_mbps["a"], 12);
    assert!(loaded.video_start_mbps.is_empty());
}

#[test]
fn legacy_manual_video_limits_load_unchanged_alongside_auto_start_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    // Legacy prefs file saved before videoStartMbps existed.
    std::fs::write(&file, r#"{"videoLimitsMbps":{"manual-host":35}}"#).unwrap();
    let store = ClientPrefsStore::new(file);
    let mut prefs = store.load();
    assert_eq!(prefs.video_limits_mbps.get("manual-host"), Some(&35));
    assert!(prefs.video_start_mbps.is_empty());

    // Saving a custom Auto starting reference on another host never touches the legacy manual limit.
    prefs.video_start_mbps.insert("auto-host".into(), 95);
    store.save(&prefs).unwrap();
    let reloaded = store.load();
    assert_eq!(reloaded.video_limits_mbps.get("manual-host"), Some(&35));
    assert_eq!(reloaded.video_start_mbps.get("auto-host"), Some(&95));
    assert_eq!(reloaded.video_limits_mbps.get("auto-host"), None);
}

#[test]
fn office_chroma_444_is_per_device_defaults_off_and_loads_legacy_prefs() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    // Legacy prefs file without officeChroma444 field.
    std::fs::write(
        &file,
        r#"{"hostProfiles":{"host-a":{"showStats":true},"host-b":{}}}"#,
    )
    .unwrap();
    let store = ClientPrefsStore::new(file);
    let mut prefs = store.load();
    assert!(!prefs.profile(Some("host-a")).office_chroma_444);
    assert!(!prefs.profile(Some("host-b")).office_chroma_444);

    // Enable only on host-a; host-b remains default off across restart.
    prefs.profile_mut(Some("host-a")).office_chroma_444 = true;
    store.save(&prefs).unwrap();
    let reloaded = store.load();
    assert!(reloaded.profile(Some("host-a")).office_chroma_444);
    assert!(!reloaded.profile(Some("host-b")).office_chroma_444);
}

#[test]
fn virtual_display_prefs_migrate_legacy_layouts_without_overwriting_new_entries() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    std::fs::write(
        &file,
        r#"{
            "virtualDisplayLayouts": { "old": "extend", "both": "mirror" },
            "virtualDisplays": { "both": { "enabled": true, "mode": { "width": 2560, "height": 1440, "refresh_hz": 120 }, "layout": "replace_only" } }
        }"#,
    )
    .unwrap();
    let store = ClientPrefsStore::new(file);
    let prefs = store.load();
    assert_eq!(
        prefs.virtual_display_pref("old"),
        VirtualDisplayPreference {
            enabled: false,
            mode: deskpane_protocol::DisplayMode::new(1920, 1080, 60),
            layout: deskpane_protocol::VirtualDisplayLayout::Extend,
        }
    );
    assert_eq!(
        prefs.virtual_display_pref("both"),
        VirtualDisplayPreference {
            enabled: true,
            mode: deskpane_protocol::DisplayMode::new(2560, 1440, 120),
            layout: deskpane_protocol::VirtualDisplayLayout::ReplaceOnly,
        }
    );
    assert_eq!(prefs.virtual_display_pref("missing"), VirtualDisplayPreference::default());
}

#[test]
fn retired_auto_replace_never_disables_a_monitor_by_default() {
    use deskpane_protocol::VirtualDisplayLayout::{Mirror, ReplaceOnly};
    let mut prefs: ClientPrefsData = serde_json::from_str(r#"{
        "virtualDisplayLayouts": {"old":"replace", "off":"replace_only"},
        "virtualDisplays": {"saved":{"layout":"replace","enabled":true}}
    }"#).unwrap();
    assert!(prefs.migrate_virtual_displays());
    assert!(!prefs.migrate_virtual_displays());
    for id in ["old", "saved", "new"] {
        assert_eq!(prefs.virtual_display_pref(id).layout, Mirror);
    }
    assert!(prefs.virtual_display_pref("saved").enabled);
    assert_eq!(prefs.virtual_display_pref("off").layout, ReplaceOnly);
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureInput {
    #[default]
    Auto,
    Off,
    Device(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DeviceAudio {
    pub muted: bool,
    pub volume_percent: u8,
    pub mute_inactive: bool,
    #[serde(deserialize_with = "or_default")]
    pub input: CaptureInput,
    pub output_uid: Option<String>,
}

impl Default for DeviceAudio {
    fn default() -> Self {
        Self {
            muted: false,
            volume_percent: 100,
            mute_inactive: false,
            input: CaptureInput::Auto,
            output_uid: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VirtualDisplayPreference {
    pub enabled: bool,
    pub mode: deskpane_protocol::DisplayMode,
    pub layout: deskpane_protocol::VirtualDisplayLayout,
}

impl Default for VirtualDisplayPreference {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: deskpane_protocol::DisplayMode::new(1920, 1080, 60),
            layout: deskpane_protocol::VirtualDisplayLayout::Mirror,
        }
    }
}

/// Separate lightweight local client preferences (`~/.deskpane/client_prefs.json`) so we never
/// modify the Swift-compatible `client_hosts.json` schema.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientPrefsData {
    /// Empty follows the system. Other values are BCP 47 tags.
    #[serde(default)]
    pub language: String,
    /// Also honor the previous opt-out for in-memory frosted previews.
    #[serde(default)]
    pub skip_last_picture: bool,
    /// Only look for new releases when asked.
    #[serde(default)]
    pub skip_update_check: bool,
    #[serde(default, deserialize_with = "or_default")]
    pub video_source_preference: VideoSourcePreference,
    #[serde(default, deserialize_with = "or_default")]
    pub sync_mode_policy: SyncModePolicy,
    #[serde(default)]
    pub video_limits_mbps: std::collections::HashMap<String, u16>,
    #[serde(default)]
    pub video_start_mbps: std::collections::HashMap<String, u16>,
    #[serde(default)]
    pub frame_rates: std::collections::HashMap<String, super::frame_rate::FrameRate>,
    /// Legacy per-host layout map retained for backward-compatible migration.
    #[serde(default)]
    pub virtual_display_layouts: std::collections::HashMap<String, deskpane_protocol::VirtualDisplayLayout>,
    /// Per-host virtual display intent shared between Settings and Control Center.
    #[serde(default)]
    pub virtual_displays: std::collections::HashMap<String, VirtualDisplayPreference>,
    #[serde(default)]
    pub host_profiles: std::collections::HashMap<String, DevicePreferences>,
    #[serde(default)]
    pub local_preview: Option<DevicePreferences>,
}

impl ClientPrefsData {
    /// Import an old global card binding once, for the old startup target only.
    /// Never copy it onto every machine or let reordering the list reassign it.
    pub fn initialize_profiles(
        &mut self,
        hosts: &[PairedHostRecord],
        legacy_audio: DeviceAudio,
    ) -> bool {
        let first_import = self.local_preview.is_none() && self.host_profiles.is_empty();
        let mut changed = self.local_preview.is_none();
        let defaults = DevicePreferences {
            audio: legacy_audio,
            sync_mode: self.sync_mode_policy,
            ..Default::default()
        };
        self.local_preview.get_or_insert_with(|| DevicePreferences {
            source: if let VideoSourcePreference::LocalDevice { .. } = self.video_source_preference
            {
                self.video_source_preference.clone()
            } else {
                VideoSourcePreference::Auto
            },
            ..defaults.clone()
        });
        for (i, host) in hosts.iter().enumerate() {
            self.host_profiles
                .entry(host.host_id.clone())
                .or_insert_with(|| {
                    changed = true;
                    let source = match &self.video_source_preference {
                        old @ VideoSourcePreference::LocalDevice { .. }
                            if first_import && i == 0 =>
                        {
                            old.clone()
                        }
                        _ if TransportKind::infer_from_address(&host.address)
                            == TransportKind::Iroh =>
                        {
                            VideoSourcePreference::NetworkIroh
                        }
                        _ => VideoSourcePreference::Auto,
                    };
                    let mut prefs = defaults.clone();
                    if let VideoSourcePreference::LocalDevice { device_id } = &source {
                        prefs.capture_id = Some(device_id.clone());
                    }
                    prefs.source = source;
                    prefs
                });
        }
        changed
    }

    pub fn profile(&self, host_id: Option<&str>) -> &DevicePreferences {
        match host_id {
            Some(id) => &self.host_profiles[id],
            None => self
                .local_preview
                .as_ref()
                .expect("initialized local preview"),
        }
    }

    pub fn virtual_display_pref(&self, host_id: &str) -> VirtualDisplayPreference {
        if let Some(pref) = self.virtual_displays.get(host_id) {
            return *pref;
        }
        let mut pref = VirtualDisplayPreference::default();
        if let Some(layout) = self.virtual_display_layouts.get(host_id) {
            pref.layout = *layout;
        }
        pref
    }

    /// Migrates legacy `virtualDisplayLayouts` entries into `virtualDisplays`
    /// without overwriting newer explicit preferences.
    pub fn migrate_virtual_displays(&mut self) -> bool {
        let mut changed = false;
        use deskpane_protocol::VirtualDisplayLayout::{Mirror, Replace};
        // Do not turn off a physical display without an explicit choice.
        for layout in self.virtual_display_layouts.values_mut()
            .chain(self.virtual_displays.values_mut().map(|pref| &mut pref.layout))
        {
            if *layout == Replace {
                *layout = Mirror;
                changed = true;
            }
        }
        for (host_id, &layout) in &self.virtual_display_layouts {
            if !self.virtual_displays.contains_key(host_id) {
                self.virtual_displays.insert(
                    host_id.clone(),
                    VirtualDisplayPreference {
                        layout,
                        ..VirtualDisplayPreference::default()
                    },
                );
                changed = true;
            }
        }
        changed
    }

    pub fn profile_mut(&mut self, host_id: Option<&str>) -> &mut DevicePreferences {
        match host_id {
            Some(id) => self
                .host_profiles
                .get_mut(id)
                .expect("initialized paired device"),
            None => self
                .local_preview
                .as_mut()
                .expect("initialized local preview"),
        }
    }
}

pub struct ClientPrefsStore {
    file_path: PathBuf,
}

impl ClientPrefsStore {
    pub fn new(file_path: PathBuf) -> Self {
        Self { file_path }
    }

    pub fn default_path() -> PathBuf {
        crate::platform::profile_dir().join("client_prefs.json")
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_path())
    }

    pub fn load(&self) -> ClientPrefsData {
        let mut data = fs::read_to_string(&self.file_path)
            .ok()
            .and_then(|s| serde_json::from_str::<ClientPrefsData>(&s).ok())
            .unwrap_or_default();
        data.migrate_virtual_displays();
        data
    }

    pub fn save_language(&self, prefs: &mut ClientPrefsData, tag: &str) -> std::io::Result<()> {
        self.update(prefs, |next| next.language = tag.to_owned())
    }

    /// Publishes a change only after the atomic replacement succeeds.
    pub fn update(
        &self,
        prefs: &mut ClientPrefsData,
        change: impl FnOnce(&mut ClientPrefsData),
    ) -> std::io::Result<()> {
        let mut next = prefs.clone();
        change(&mut next);
        self.save(&next)?;
        *prefs = next;
        Ok(())
    }

    pub fn save(&self, data: &ClientPrefsData) -> std::io::Result<()> {
        if let Some(parent) = self.file_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        use std::io::Write;
        let parent = self.file_path.parent().unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(json.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(&self.file_path).map_err(|e| e.error)?;
        Ok(())
    }
}

// MARK: - TLS Certificate SHA-256 Fingerprint Utilities

pub fn normalize_fingerprint(input: &str) -> String {
    let mut s = input.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("sha256:") {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix("sha256 ") {
        s = rest.to_string();
    }
    s.chars().filter(|c| c.is_ascii_hexdigit()).collect()
}

pub fn sha256_hex(der_bytes: &[u8]) -> String {
    let digest = Sha256::digest(der_bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn format_fingerprint_full(raw_hex: &str) -> String {
    let clean = normalize_fingerprint(raw_hex).to_ascii_uppercase();
    clean
        .as_bytes()
        .chunks(2)
        .filter_map(|chunk| std::str::from_utf8(chunk).ok())
        .collect::<Vec<_>>()
        .join(":")
}

/// Formats fingerprint as `SHA256 01:23:45:…:CD:EF` per UI design spec §6.
pub fn format_fingerprint_short(raw_hex: &str) -> String {
    let full = format_fingerprint_full(raw_hex);
    let pairs: Vec<&str> = full.split(':').collect();
    if pairs.len() <= 6 {
        return format!("SHA256 {full}");
    }
    format!(
        "SHA256 {}:{}:{}:\u{2026}:{}:{}",
        pairs[0],
        pairs[1],
        pairs[2],
        pairs[pairs.len() - 2],
        pairs[pairs.len() - 1]
    )
}

pub fn constant_time_fingerprint_eq(a: &str, b: &str) -> bool {
    let lhs = normalize_fingerprint(a);
    let rhs = normalize_fingerprint(b);
    if lhs.is_empty() || lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in lhs.bytes().zip(rhs.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}
