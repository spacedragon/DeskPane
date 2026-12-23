use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::ErrorCode;

/// Maximum raw file bytes carried per `FileTransferChunk` message.
/// 48 KiB raw encodes to 64 KiB base64, leaving ample headroom below `MAX_FRAME_BYTES` (128 KiB).
pub const FILE_TRANSFER_MAX_CHUNK_BYTES: usize = 48 * 1024;
/// Maximum number of manifest entries allowed in a single transfer session message.
pub const FILE_TRANSFER_MAX_ENTRIES: usize = 4096;
/// Maximum UTF-8 byte length of a wire path.
pub const FILE_TRANSFER_MAX_PATH_BYTES: usize = 4096;
/// Maximum items announced in a single `FileClipboardUpdate`.
pub const FILE_CLIPBOARD_MAX_ITEMS: usize = 256;
/// Default concurrency limit advertised in `FileTransferWelcome`.
pub const FILE_TRANSFER_MAX_CONCURRENT: u16 = 4;

pub fn encode_file_chunk_bytes(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn decode_file_chunk_bytes(encoded: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .map_err(|e| format!("invalid file chunk base64 data: {e}"))
}

pub fn validate_sha256_hex(hex: &str) -> Result<(), String> {
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("expected 64 lowercase hex characters for sha256".into());
    }
    Ok(())
}

/// Validates a normalized relative path inside a file transfer manifest.
///
/// Enforces forward-slash separators, rejects path traversal (`..`, `.`), absolute paths,
/// Windows drive prefixes, control characters, and Windows reserved device names while
/// preserving full UTF-8 (including CJK/Chinese paths).
pub fn validate_relative_transfer_path(path: &str) -> Result<(), String> {
    if path.is_empty() || path.len() > FILE_TRANSFER_MAX_PATH_BYTES {
        return Err(format!(
            "relative transfer path must be 1..={FILE_TRANSFER_MAX_PATH_BYTES} UTF-8 bytes"
        ));
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains('\\') {
        return Err("relative transfer path must use normalized '/' separators without leading or trailing slash".into());
    }
    if path.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("relative transfer path contains control characters".into());
    }
    for segment in path.split('/') {
        if segment.to_ascii_lowercase().starts_with(".deskpane-part-")
            || segment.is_empty()
            || segment == "."
            || segment == ".."
        {
            return Err(format!("invalid path segment '{segment}'"));
        }
        if segment.contains(':')
            || segment.contains('*')
            || segment.contains('?')
            || segment.contains('"')
            || segment.contains('<')
            || segment.contains('>')
            || segment.contains('|')
        {
            return Err(format!(
                "path segment contains forbidden character: '{segment}'"
            ));
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(format!(
                "path segment must not end with dot or space: '{segment}'"
            ));
        }
        let stem = segment.split('.').next().unwrap_or(segment);
        if is_windows_reserved_name(stem) {
            return Err(format!(
                "path segment uses reserved Windows name: '{segment}'"
            ));
        }
    }
    Ok(())
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferWelcome {
    pub session_id: String,
    pub default_dir: String,
    pub max_chunk_bytes: u32,
    pub max_concurrent_transfers: u16,
    pub supports_resume: bool,
    pub platform_separator: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntryInfo {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    #[serde(default)]
    pub is_symlink: bool,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferListDirRequest {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferDirListing {
    pub request_id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_path: Option<String>,
    pub entries: Vec<FileEntryInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferMkdirRequest {
    pub request_id: String,
    pub parent_dir: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferMkdirResult {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileTransferDirection {
    /// Client -> Host
    Upload,
    /// Host -> Client
    Download,
}

/// Default policy is always `Ask`: DeskPane never overwrites existing destination files automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Ask,
    KeepBoth,
    Skip,
    Overwrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictDecision {
    KeepBoth,
    Skip,
    Overwrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    Write,
    Resume,
    Rename,
    Skip,
    ConflictPending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferManifestEntry {
    pub entry_id: u32,
    /// Forward-slash normalized relative path within the destination directory.
    pub relative_path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferStart {
    pub transfer_id: String,
    pub direction: FileTransferDirection,
    /// Source path on Host for `Download`, or informational source label for `Upload`.
    #[serde(default)]
    pub source_path: String,
    /// Target directory on Host for `Upload`, or informational destination label for `Download`.
    #[serde(default)]
    pub dest_dir: String,
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_token: Option<String>,
    /// Populated by Client for `Upload`; empty for `Download` (Host replies with `FileTransferManifest`).
    #[serde(default)]
    pub entries: Vec<FileTransferManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferManifest {
    pub transfer_id: String,
    pub entries: Vec<FileTransferManifestEntry>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferEntryPlan {
    pub entry_id: u32,
    pub action: ConflictResolution,
    pub resolved_relative_path: String,
    #[serde(default)]
    pub resume_offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_prefix_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferAccept {
    pub transfer_id: String,
    pub accepted: bool,
    #[serde(default)]
    pub resolved_entries: Vec<FileTransferEntryPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferConflictResolve {
    pub transfer_id: String,
    pub entry_id: u32,
    pub decision: ConflictDecision,
    #[serde(default)]
    pub apply_to_all: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferChunk {
    pub transfer_id: String,
    pub entry_id: u32,
    pub offset: u64,
    /// Base64-encoded raw chunk bytes (at most `FILE_TRANSFER_MAX_CHUNK_BYTES`).
    pub data_b64: String,
    /// Lowercase hex SHA-256 of the decoded chunk bytes.
    pub chunk_sha256: String,
    pub eof: bool,
    /// Present when `eof` is true: lowercase hex SHA-256 of the complete file `[0..len)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferAck {
    pub transfer_id: String,
    pub entry_id: u32,
    pub acked_offset: u64,
    pub completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferCancel {
    pub transfer_id: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferComplete {
    pub transfer_id: String,
    pub success: bool,
    pub transferred_files: u32,
    pub skipped_files: u32,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileClipboardItem {
    pub item_id: u32,
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileClipboardUpdate {
    pub update_id: String,
    pub source_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_seq: Option<u64>,
    pub items: Vec<FileClipboardItem>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileClipboardAck {
    pub update_id: String,
    pub host_seq: u64,
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileClipboardFetch {
    pub update_id: String,
    pub transfer_id: String,
    #[serde(default)]
    pub dest_dir: String,
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
}

pub fn validate_manifest_entries(entries: &[FileTransferManifestEntry]) -> Result<(), String> {
    if entries.len() > FILE_TRANSFER_MAX_ENTRIES {
        return Err(format!(
            "manifest exceeds maximum of {FILE_TRANSFER_MAX_ENTRIES} entries"
        ));
    }
    let mut ids = std::collections::HashSet::new();
    let mut paths = std::collections::HashSet::new();
    for entry in entries {
        if !ids.insert(entry.entry_id) || !paths.insert(&entry.relative_path) {
            return Err("duplicate manifest entry".into());
        }
        validate_relative_transfer_path(&entry.relative_path)?;
        if let Some(hash) = &entry.sha256 {
            validate_sha256_hex(hash)?;
        }
    }
    Ok(())
}

pub fn validate_chunk(chunk: &FileTransferChunk) -> Result<(), String> {
    let raw = decode_file_chunk_bytes(&chunk.data_b64)?;
    if raw.len() > FILE_TRANSFER_MAX_CHUNK_BYTES {
        return Err(format!(
            "file transfer chunk exceeds {FILE_TRANSFER_MAX_CHUNK_BYTES} bytes (got {})",
            raw.len()
        ));
    }
    validate_sha256_hex(&chunk.chunk_sha256)?;
    if let Some(file_hash) = &chunk.file_sha256 {
        validate_sha256_hex(file_hash)?;
    }
    Ok(())
}

pub fn validate_file_clipboard_update(update: &FileClipboardUpdate) -> Result<(), String> {
    if update.items.len() > FILE_CLIPBOARD_MAX_ITEMS {
        return Err(format!(
            "file clipboard update exceeds {FILE_CLIPBOARD_MAX_ITEMS} items"
        ));
    }
    for item in &update.items {
        validate_relative_transfer_path(&item.name)?;
    }
    Ok(())
}
