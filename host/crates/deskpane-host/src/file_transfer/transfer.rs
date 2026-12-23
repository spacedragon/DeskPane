//! Streaming file transfer receiver & sender state machines with SHA-256 integrity
//! verification, `.part` checkpoint resume, and safe no-auto-overwrite conflict handling.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use deskpane_protocol::{
    decode_file_chunk_bytes, encode_file_chunk_bytes, ConflictDecision, ConflictPolicy,
    ConflictResolution, ErrorCode, FileTransferAck, FileTransferChunk, FileTransferEntryPlan,
    FileTransferManifestEntry, FILE_TRANSFER_MAX_CHUNK_BYTES,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::path_safety::{
    allocate_unique_sibling, canonical_existing_dir, ensure_safe_dir_entry,
    ensure_safe_parent_dirs, finalize_part_safely, part_file_paths, resolve_safe_destination,
};

// Check the exact wire representation, including paths escaped by JSON.
// Both directions use the same receiver for initial and updated plans.
fn check_plan_frame(id: &str, plans: &[FileTransferEntryPlan]) -> Result<(), (ErrorCode, String)> {
    use deskpane_protocol::{FileTransferAccept, MessageBody, WireMessage};
    let frame = WireMessage::v1(MessageBody::FileTransferAccept(FileTransferAccept {
        transfer_id: id.into(),
        accepted: true,
        resolved_entries: plans.to_vec(),
        error_code: None,
        error_message: None,
    }));
    deskpane_protocol::framing::encode_frame(&frame)
        .map(|_| ())
        .map_err(|e| (ErrorCode::PayloadTooLarge, format!("cannot send transfer plan: {e}")))
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_digest(hasher.finalize())
}

pub fn sha256_file_prefix(path: &Path, len: u64) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("cannot open '{}' for hashing: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut remaining = len;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let n = file
            .read(&mut buf[..to_read])
            .map_err(|e| format!("read error while hashing '{}': {e}", path.display()))?;
        if n == 0 {
            return Err("file shorter than requested prefix length".into());
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hex_digest(hasher.finalize()))
}

pub fn sha256_file_full(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("cannot open '{}' for hashing: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read error while hashing '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_digest(hasher.finalize()))
}

fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResumeMetadata {
    resume_token: String,
    relative_path: String,
    expected_size: u64,
    written_bytes: u64,
}

#[derive(Debug)]
struct ActiveEntry {
    manifest: FileTransferManifestEntry,
    plan: FileTransferEntryPlan,
    allow_overwrite: bool,
    part_path: PathBuf,
    meta_path: PathBuf,
    written_bytes: u64,
    completed: bool,
    skipped: bool,
    pending_conflict: bool,
}

/// Manages receiving one multi-file/directory transfer into `dest_root`.
/// Shared by Host (for Uploads) and Client (for Downloads).
pub struct TransferReceiver {
    pub transfer_id: String,
    dest_root: PathBuf,
    resume_token: String,
    conflict_policy: ConflictPolicy,
    entries: HashMap<u32, ActiveEntry>,
    order: Vec<u32>,
    transferred_files: u32,
    skipped_files: u32,
    total_bytes_written: u64,
}

impl TransferReceiver {
    pub fn prepare(
        transfer_id: String,
        dest_dir: &Path,
        conflict_policy: ConflictPolicy,
        resume_token: Option<String>,
        manifest: Vec<FileTransferManifestEntry>,
    ) -> Result<(Self, Vec<FileTransferEntryPlan>), (ErrorCode, String)> {
        deskpane_protocol::file_transfer::validate_manifest_entries(&manifest)
            .map_err(|e| (ErrorCode::FileTransferPathDenied, e))?;
        let dest_root =
            canonical_existing_dir(dest_dir).map_err(|e| (ErrorCode::FileTransferPathDenied, e))?;
        let resume_token = resume_token.unwrap_or_else(|| transfer_id.clone());

        let mut entries = HashMap::new();
        let mut order = Vec::with_capacity(manifest.len());
        let mut plans = Vec::with_capacity(manifest.len());

        for item in manifest {
            // Validate every path upfront and refuse any symlink anywhere in the target path.
            let target = resolve_safe_destination(&dest_root, &item.relative_path)
                .map_err(|e| (ErrorCode::FileTransferPathDenied, e))?;

            if item.is_dir {
                ensure_safe_dir_entry(&dest_root, &item.relative_path)
                    .map_err(|e| (ErrorCode::FileTransferPathDenied, e))?;
                let plan = FileTransferEntryPlan {
                    entry_id: item.entry_id,
                    action: ConflictResolution::Write,
                    resolved_relative_path: item.relative_path.clone(),
                    resume_offset: 0,
                    resume_prefix_sha256: None,
                };
                plans.push(plan.clone());
                let (part_path, meta_path) =
                    part_file_paths(&dest_root, &resume_token, &item.relative_path);
                order.push(item.entry_id);
                entries.insert(
                    item.entry_id,
                    ActiveEntry {
                        manifest: item,
                        plan,
                        allow_overwrite: false,
                        part_path,
                        meta_path,
                        written_bytes: 0,
                        completed: true,
                        skipped: false,
                        pending_conflict: false,
                    },
                );
                continue;
            }

            let (part_path, meta_path) =
                part_file_paths(&dest_root, &resume_token, &item.relative_path);
            let existing_dest = fs::symlink_metadata(&target).ok();

            let (plan, allow_overwrite, written_bytes, skipped, pending_conflict) =
                if let Some(meta) = existing_dest {
                    if super::path_safety::is_link(&meta) || meta.is_dir() {
                        return Err((
                            ErrorCode::FileTransferPathDenied,
                            format!(
                                "destination '{}' is a symbolic link or directory",
                                item.relative_path
                            ),
                        ));
                    }
                    match conflict_policy {
                        ConflictPolicy::Ask => (
                            FileTransferEntryPlan {
                                entry_id: item.entry_id,
                                action: ConflictResolution::ConflictPending,
                                resolved_relative_path: item.relative_path.clone(),
                                resume_offset: 0,
                                resume_prefix_sha256: None,
                            },
                            false,
                            0,
                            false,
                            true,
                        ),
                        ConflictPolicy::KeepBoth => {
                            let renamed = allocate_unique_sibling(&dest_root, &item.relative_path)
                                .map_err(|e| (ErrorCode::FileTransferConflict, e))?;
                            (
                                FileTransferEntryPlan {
                                    entry_id: item.entry_id,
                                    action: ConflictResolution::Rename,
                                    resolved_relative_path: renamed,
                                    resume_offset: 0,
                                    resume_prefix_sha256: None,
                                },
                                false,
                                0,
                                false,
                                false,
                            )
                        }
                        ConflictPolicy::Skip => (
                            FileTransferEntryPlan {
                                entry_id: item.entry_id,
                                action: ConflictResolution::Skip,
                                resolved_relative_path: item.relative_path.clone(),
                                resume_offset: 0,
                                resume_prefix_sha256: None,
                            },
                            false,
                            0,
                            true,
                            false,
                        ),
                        ConflictPolicy::Overwrite => (
                            FileTransferEntryPlan {
                                entry_id: item.entry_id,
                                action: ConflictResolution::Write,
                                resolved_relative_path: item.relative_path.clone(),
                                resume_offset: 0,
                                resume_prefix_sha256: None,
                            },
                            true,
                            0,
                            false,
                            false,
                        ),
                    }
                } else if let Some((resume_offset, prefix_hash)) =
                    detect_resume_checkpoint(&part_path, &meta_path, &resume_token, &item)
                {
                    (
                        FileTransferEntryPlan {
                            entry_id: item.entry_id,
                            action: ConflictResolution::Resume,
                            resolved_relative_path: item.relative_path.clone(),
                            resume_offset,
                            resume_prefix_sha256: Some(prefix_hash),
                        },
                        false,
                        resume_offset,
                        false,
                        false,
                    )
                } else {
                    (
                        FileTransferEntryPlan {
                            entry_id: item.entry_id,
                            action: ConflictResolution::Write,
                            resolved_relative_path: item.relative_path.clone(),
                            resume_offset: 0,
                            resume_prefix_sha256: None,
                        },
                        false,
                        0,
                        false,
                        false,
                    )
                };

            plans.push(plan.clone());
            order.push(item.entry_id);
            let completed = skipped;
            entries.insert(
                item.entry_id,
                ActiveEntry {
                    manifest: item,
                    plan,
                    allow_overwrite,
                    part_path,
                    meta_path,
                    written_bytes,
                    completed,
                    skipped,
                    pending_conflict,
                },
            );
        }

        check_plan_frame(&transfer_id, &plans)?;
        let skipped_files = entries.values().filter(|e| e.skipped).count() as u32;
        Ok((
            Self {
                transfer_id,
                dest_root,
                resume_token,
                conflict_policy,
                entries,
                order,
                transferred_files: 0,
                skipped_files,
                total_bytes_written: 0,
            },
            plans,
        ))
    }

    /// Resolves a `ConflictPending` entry (or all pending entries when `apply_to_all` is true).
    pub fn resolve_conflict(
        &mut self,
        entry_id: u32,
        decision: ConflictDecision,
        apply_to_all: bool,
    ) -> Result<Vec<FileTransferEntryPlan>, (ErrorCode, String)> {
        if apply_to_all {
            self.conflict_policy = match decision {
                ConflictDecision::KeepBoth => ConflictPolicy::KeepBoth,
                ConflictDecision::Skip => ConflictPolicy::Skip,
                ConflictDecision::Overwrite => ConflictPolicy::Overwrite,
            };
        }

        let ids: Vec<u32> = if apply_to_all {
            self.order
                .iter()
                .copied()
                .filter(|id| self.entries.get(id).is_some_and(|e| e.pending_conflict))
                .collect()
        } else {
            vec![entry_id]
        };

        let mut updated = Vec::new();
        for id in ids {
            let entry = self.entries.get_mut(&id).ok_or_else(|| {
                (
                    ErrorCode::FileTransferNotFound,
                    format!("unknown entry_id {id}"),
                )
            })?;
            if !entry.pending_conflict {
                continue;
            }
            entry.pending_conflict = false;
            match decision {
                ConflictDecision::KeepBoth => {
                    let renamed =
                        allocate_unique_sibling(&self.dest_root, &entry.manifest.relative_path)
                            .map_err(|e| (ErrorCode::FileTransferConflict, e))?;
                    entry.plan.action = ConflictResolution::Rename;
                    entry.plan.resolved_relative_path = renamed;
                    entry.allow_overwrite = false;
                }
                ConflictDecision::Skip => {
                    entry.plan.action = ConflictResolution::Skip;
                    entry.skipped = true;
                    entry.completed = true;
                    self.skipped_files += 1;
                }
                ConflictDecision::Overwrite => {
                    entry.plan.action = ConflictResolution::Write;
                    entry.allow_overwrite = true;
                }
            }
            updated.push(entry.plan.clone());
        }
        check_plan_frame(&self.transfer_id, &updated)?;
        Ok(updated)
    }

    /// Writes one verified chunk and finalizes the file on `eof`.
    pub fn apply_chunk(&mut self, chunk: &FileTransferChunk) -> FileTransferAck {
        let make_err = |code: ErrorCode, msg: String| FileTransferAck {
            transfer_id: self.transfer_id.clone(),
            entry_id: chunk.entry_id,
            acked_offset: 0,
            completed: false,
            verified_sha256: None,
            error_code: Some(code),
            error_message: Some(msg),
        };

        let Some(entry) = self.entries.get_mut(&chunk.entry_id) else {
            return make_err(
                ErrorCode::FileTransferNotFound,
                format!("unknown entry_id {}", chunk.entry_id),
            );
        };
        if entry.pending_conflict {
            return make_err(
                ErrorCode::FileTransferConflict,
                "conflict must be resolved before writing chunks".into(),
            );
        }
        if entry.skipped || entry.manifest.is_dir {
            return FileTransferAck {
                transfer_id: self.transfer_id.clone(),
                entry_id: chunk.entry_id,
                acked_offset: entry.written_bytes,
                completed: true,
                verified_sha256: None,
                error_code: None,
                error_message: None,
            };
        }

        let raw = match decode_file_chunk_bytes(&chunk.data_b64) {
            Ok(b) if b.len() <= FILE_TRANSFER_MAX_CHUNK_BYTES => b,
            Ok(b) => {
                return make_err(
                    ErrorCode::PayloadTooLarge,
                    format!("chunk size {} exceeds limit", b.len()),
                );
            }
            Err(e) => return make_err(ErrorCode::InvalidMessage, e),
        };

        if (!chunk.eof && raw.is_empty())
            || entry.completed
            || chunk.offset.saturating_add(raw.len() as u64) > entry.manifest.size_bytes
        {
            return make_err(
                ErrorCode::InvalidMessage,
                "chunk outside declared file size".into(),
            );
        }
        if chunk.eof && chunk.file_sha256.is_none() {
            return make_err(
                ErrorCode::FileTransferIntegrityMismatch,
                "missing file SHA-256".into(),
            );
        }
        let actual_chunk_sha = sha256_bytes(&raw);
        if actual_chunk_sha != chunk.chunk_sha256 {
            return make_err(
                ErrorCode::FileTransferIntegrityMismatch,
                "chunk SHA-256 verification failed".into(),
            );
        }

        // Sender restarting at offset 0 (e.g. source file changed since checkpoint): reset cleanly.
        if chunk.offset == 0 && entry.written_bytes > 0 {
            let _ = fs::remove_file(&entry.part_path);
            let _ = fs::remove_file(&entry.meta_path);
            entry.written_bytes = 0;
        }
        if chunk.offset != entry.written_bytes {
            return make_err(
                ErrorCode::InvalidMessage,
                format!(
                    "out-of-order chunk offset {} (expected {})",
                    chunk.offset, entry.written_bytes
                ),
            );
        }

        // Reject symlinked `.part` files before opening.
        if let Ok(meta) = fs::symlink_metadata(&entry.part_path) {
            if super::path_safety::is_link(&meta) {
                return make_err(
                    ErrorCode::FileTransferPathDenied,
                    "refusing to write through symbolic link .part file".into(),
                );
            }
        }

        let mut opts = OpenOptions::new();
        opts.write(true);
        if chunk.offset == 0 {
            // Never truncate a pre-existing inode, which could be a hard link.
            let _ = fs::remove_file(&entry.part_path);
            opts.create_new(true);
        }
        let mut file = match opts.open(&entry.part_path) {
            Ok(f) => f,
            Err(e) => {
                return make_err(
                    ErrorCode::FileTransferUnavailable,
                    format!("failed to open staging file: {e}"),
                );
            }
        };
        if let Err(e) = file.seek(SeekFrom::Start(chunk.offset)) {
            return make_err(
                ErrorCode::FileTransferUnavailable,
                format!("failed to seek staging file: {e}"),
            );
        }
        if !raw.is_empty() {
            if let Err(e) = file.write_all(&raw) {
                return make_err(
                    ErrorCode::FileTransferUnavailable,
                    format!("failed to write chunk: {e}"),
                );
            }
        }
        if let Err(e) = file.flush() {
            return make_err(
                ErrorCode::FileTransferUnavailable,
                format!("failed to flush chunk: {e}"),
            );
        }
        drop(file);

        entry.written_bytes += raw.len() as u64;
        self.total_bytes_written += raw.len() as u64;
        let _ = write_resume_metadata(
            &entry.meta_path,
            &ResumeMetadata {
                resume_token: self.resume_token.clone(),
                relative_path: entry.manifest.relative_path.clone(),
                expected_size: entry.manifest.size_bytes,
                written_bytes: entry.written_bytes,
            },
        );

        if !chunk.eof {
            return FileTransferAck {
                transfer_id: self.transfer_id.clone(),
                entry_id: chunk.entry_id,
                acked_offset: entry.written_bytes,
                completed: false,
                verified_sha256: None,
                error_code: None,
                error_message: None,
            };
        }

        // EOF reached: verify exact byte length and full-file SHA-256 before finalizing!
        if entry.written_bytes != entry.manifest.size_bytes {
            let _ = fs::remove_file(&entry.part_path);
            let _ = fs::remove_file(&entry.meta_path);
            return make_err(
                ErrorCode::FileTransferIntegrityMismatch,
                format!(
                    "file size mismatch: got {} bytes, expected {}",
                    entry.written_bytes, entry.manifest.size_bytes
                ),
            );
        }
        let actual_file_sha = match sha256_file_full(&entry.part_path) {
            Ok(h) => h,
            Err(e) => {
                return make_err(ErrorCode::FileTransferUnavailable, e);
            }
        };
        if let Some(expected_sha) = chunk.file_sha256.as_deref() {
            if actual_file_sha != expected_sha {
                let _ = fs::remove_file(&entry.part_path);
                let _ = fs::remove_file(&entry.meta_path);
                return make_err(
                    ErrorCode::FileTransferIntegrityMismatch,
                    format!(
                        "file SHA-256 mismatch: expected {expected_sha}, computed {actual_file_sha}"
                    ),
                );
            }
        }

        let final_path =
            match ensure_safe_parent_dirs(&self.dest_root, &entry.plan.resolved_relative_path) {
                Ok(p) => p,
                Err(e) => return make_err(ErrorCode::FileTransferPathDenied, e),
            };
        if let Err(e) = finalize_part_safely(&entry.part_path, &final_path, entry.allow_overwrite) {
            let code = if e.contains("already exists") {
                ErrorCode::FileTransferConflict
            } else {
                ErrorCode::FileTransferPathDenied
            };
            return make_err(code, e);
        }
        let _ = fs::remove_file(&entry.meta_path);

        entry.completed = true;
        self.transferred_files += 1;

        FileTransferAck {
            transfer_id: self.transfer_id.clone(),
            entry_id: chunk.entry_id,
            acked_offset: entry.written_bytes,
            completed: true,
            verified_sha256: Some(actual_file_sha),
            error_code: None,
            error_message: None,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.entries.values().all(|e| e.completed)
    }

    pub fn summary(&self) -> (u32, u32, u64) {
        (
            self.transferred_files,
            self.skipped_files,
            self.total_bytes_written,
        )
    }

    /// Cleans up partial checkpoint files on explicit user cancellation.
    /// (Network drops intentionally skip calling this so interrupted transfers can resume!)
    pub fn cleanup_partials(&self) {
        for entry in self.entries.values() {
            if !entry.completed {
                let _ = fs::remove_file(&entry.part_path);
                let _ = fs::remove_file(&entry.meta_path);
            }
        }
    }
}

fn detect_resume_checkpoint(
    part_path: &Path,
    meta_path: &Path,
    resume_token: &str,
    entry: &FileTransferManifestEntry,
) -> Option<(u64, String)> {
    let metadata = fs::symlink_metadata(meta_path).ok()?;
    if !metadata.is_file() || super::path_safety::is_link(&metadata) || metadata.len() > 256 * 1024
    {
        return None;
    }
    let raw_meta = fs::read_to_string(meta_path).ok()?;
    let meta: ResumeMetadata = serde_json::from_str(&raw_meta).ok()?;
    if meta.resume_token != resume_token
        || meta.relative_path != entry.relative_path
        || meta.expected_size != entry.size_bytes
    {
        return None;
    }
    let part_meta = fs::symlink_metadata(part_path).ok()?;
    if super::path_safety::is_link(&part_meta) || !part_meta.is_file() {
        return None;
    }
    let len = part_meta.len();
    if len == 0 || len >= entry.size_bytes {
        return None;
    }
    let prefix_hash = sha256_file_prefix(part_path, len).ok()?;
    Some((len, prefix_hash))
}

fn write_resume_metadata(meta_path: &Path, meta: &ResumeMetadata) -> Result<(), String> {
    let bytes = serde_json::to_vec(meta).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(meta_path);
    File::create_new(meta_path)
        .and_then(|mut file| file.write_all(&bytes))
        .map_err(|e| e.to_string())
}

/// Streaming sender for one file entry that computes the full-file SHA-256 on the fly
/// (including any verified resumed prefix) in O(1) memory.
pub struct StreamingEntryReader {
    file: File,
    offset: u64,
    total_size: u64,
    hasher: Sha256,
    finished: bool,
}

impl StreamingEntryReader {
    /// Opens `path` and verifies optional resume checkpoint `(resume_offset, expected_prefix_sha256)`.
    /// If the checkpoint matches, seeks to `resume_offset` while seeding the streaming full-file
    /// hasher with the prefix bytes; otherwise restarts cleanly from offset 0.
    pub fn open(
        path: &Path,
        resume_offset: u64,
        expected_prefix_sha256: Option<&str>,
    ) -> Result<Self, String> {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("cannot stat '{}': {e}", path.display()))?;
        if super::path_safety::is_link(&meta) || !meta.is_file() {
            return Err(format!(
                "refusing to read non-regular file '{}'",
                path.display()
            ));
        }
        let total_size = meta.len();
        let mut file =
            File::open(path).map_err(|e| format!("cannot open '{}': {e}", path.display()))?;
        let mut hasher = Sha256::new();
        let mut offset = 0u64;

        if resume_offset > 0 && resume_offset < total_size {
            if let Some(expected) = expected_prefix_sha256 {
                let mut prefix_hasher = Sha256::new();
                let mut remaining = resume_offset;
                let mut buf = [0u8; 64 * 1024];
                let mut valid = true;
                while remaining > 0 {
                    let to_read = (remaining as usize).min(buf.len());
                    let n = file.read(&mut buf[..to_read]).map_err(|e| e.to_string())?;
                    if n == 0 {
                        valid = false;
                        break;
                    }
                    prefix_hasher.update(&buf[..n]);
                    hasher.update(&buf[..n]);
                    remaining -= n as u64;
                }
                if valid && hex_digest(prefix_hasher.finalize()) == expected {
                    offset = resume_offset;
                } else {
                    // Source file changed since partial checkpoint: restart cleanly from byte 0.
                    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
                    hasher = Sha256::new();
                    offset = 0;
                }
            }
        }

        Ok(Self {
            file,
            offset,
            total_size,
            hasher,
            finished: false,
        })
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn total_size(&self) -> u64 {
        self.total_size
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Reads the next bounded chunk (at most `max_chunk_bytes.min(FILE_TRANSFER_MAX_CHUNK_BYTES)`).
    /// Handles 0-byte empty files by emitting a single empty `eof: true` chunk.
    pub fn next_chunk(
        &mut self,
        transfer_id: &str,
        entry_id: u32,
        max_chunk_bytes: usize,
    ) -> Result<Option<(FileTransferChunk, usize)>, String> {
        if self.finished {
            return Ok(None);
        }
        let limit = max_chunk_bytes.clamp(1, FILE_TRANSFER_MAX_CHUNK_BYTES);
        let chunk_offset = self.offset;
        let remaining = self.total_size.saturating_sub(self.offset) as usize;
        let to_read = remaining.min(limit);
        let mut buf = vec![0u8; to_read];
        let mut filled = 0;
        while filled < to_read {
            let n = self
                .file
                .read(&mut buf[filled..])
                .map_err(|e| format!("read error: {e}"))?;
            if n == 0 {
                return Err("unexpected EOF: source file shortened during transfer".into());
            }
            filled += n;
        }
        buf.truncate(filled);
        self.offset += filled as u64;
        self.hasher.update(&buf);

        let eof = self.offset >= self.total_size;
        let file_sha256 = if eof {
            self.finished = true;
            Some(hex_digest(self.hasher.clone().finalize()))
        } else {
            None
        };
        let chunk_sha256 = sha256_bytes(&buf);
        let chunk = FileTransferChunk {
            transfer_id: transfer_id.to_string(),
            entry_id,
            offset: chunk_offset,
            data_b64: encode_file_chunk_bytes(&buf),
            chunk_sha256,
            eof,
            file_sha256,
        };
        Ok(Some((chunk, filled)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_acceptance_is_rejected_even_when_the_manifest_fits() {
        use deskpane_protocol::{FileTransferManifest, MessageBody, WireMessage};
        let entries = (0..1600).map(|entry_id| FileTransferManifestEntry {
            entry_id,
            relative_path: format!("item-{entry_id}"),
            is_dir: false,
            size_bytes: 0,
            modified_unix_ms: None,
            sha256: None,
        }).collect::<Vec<_>>();
        let frame = WireMessage::v1(MessageBody::FileTransferManifest(FileTransferManifest {
            transfer_id: "test".into(),
            entries: entries.clone(),
            total_bytes: 0,
        }));
        deskpane_protocol::framing::encode_frame(&frame).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let result = TransferReceiver::prepare(
            "test".into(), dir.path(), ConflictPolicy::Ask, None, entries,
        );
        assert!(matches!(result, Err((ErrorCode::PayloadTooLarge, _))));
    }

    #[test]
    fn resume_after_interruption_verifies_prefix_and_full_sha256() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("\u{5927}\u{6587}\u{4ef6}.bin");
        let data: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        fs::write(&src_file, &data).unwrap();

        let entry = FileTransferManifestEntry {
            entry_id: 1,
            relative_path: "\u{5927}\u{6587}\u{4ef6}.bin".into(),
            is_dir: false,
            size_bytes: data.len() as u64,
            modified_unix_ms: None,
            sha256: None,
        };

        // First attempt: send only 2 chunks (~64 KiB) then drop (simulating disconnect).
        let (mut rx1, plans1) = TransferReceiver::prepare(
            "t1".into(),
            dst_dir.path(),
            ConflictPolicy::Ask,
            Some("resume-key-1".into()),
            vec![entry.clone()],
        )
        .unwrap();
        assert_eq!(plans1[0].action, ConflictResolution::Write);
        let mut reader1 = StreamingEntryReader::open(&src_file, 0, None).unwrap();
        for _ in 0..2 {
            let (chunk, _) = reader1.next_chunk("t1", 1, 32 * 1024).unwrap().unwrap();
            let ack = rx1.apply_chunk(&chunk);
            assert!(ack.error_code.is_none());
            assert!(!ack.completed);
        }
        drop(rx1);

        // Second attempt with same resume token: detects checkpoint at 64 KiB and resumes!
        let (mut rx2, plans2) = TransferReceiver::prepare(
            "t2".into(),
            dst_dir.path(),
            ConflictPolicy::Ask,
            Some("resume-key-1".into()),
            vec![entry],
        )
        .unwrap();
        assert_eq!(plans2[0].action, ConflictResolution::Resume);
        assert_eq!(plans2[0].resume_offset, 64 * 1024);
        assert!(plans2[0].resume_prefix_sha256.is_some());

        let mut reader2 = StreamingEntryReader::open(
            &src_file,
            plans2[0].resume_offset,
            plans2[0].resume_prefix_sha256.as_deref(),
        )
        .unwrap();
        assert_eq!(reader2.offset(), 64 * 1024);
        while let Some((chunk, _)) = reader2.next_chunk("t2", 1, 32 * 1024).unwrap() {
            let ack = rx2.apply_chunk(&chunk);
            assert!(ack.error_code.is_none(), "{ack:?}");
            if chunk.eof {
                assert!(ack.completed);
                assert_eq!(ack.verified_sha256, Some(sha256_bytes(&data)));
            }
        }
        assert!(rx2.is_finished());
        assert_eq!(
            fs::read(dst_dir.path().join("\u{5927}\u{6587}\u{4ef6}.bin")).unwrap(),
            data
        );
    }

    #[test]
    fn tamper_rejection_and_no_auto_overwrite() {
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(dst_dir.path().join("existing.txt"), b"original").unwrap();

        let entry = FileTransferManifestEntry {
            entry_id: 1,
            relative_path: "existing.txt".into(),
            is_dir: false,
            size_bytes: 5,
            modified_unix_ms: None,
            sha256: None,
        };
        let (mut rx, plans) = TransferReceiver::prepare(
            "t-conflict".into(),
            dst_dir.path(),
            ConflictPolicy::Ask,
            None,
            vec![entry],
        )
        .unwrap();
        assert_eq!(plans[0].action, ConflictResolution::ConflictPending);

        // Sending chunk before resolving conflict is rejected and never overwrites!
        let bad = FileTransferChunk {
            transfer_id: "t-conflict".into(),
            entry_id: 1,
            offset: 0,
            data_b64: encode_file_chunk_bytes(b"hello"),
            chunk_sha256: sha256_bytes(b"hello"),
            eof: true,
            file_sha256: Some(sha256_bytes(b"hello")),
        };
        assert_eq!(
            rx.apply_chunk(&bad).error_code,
            Some(ErrorCode::FileTransferConflict)
        );
        assert_eq!(
            fs::read(dst_dir.path().join("existing.txt")).unwrap(),
            b"original"
        );

        // Resolve with KeepBoth -> writes `existing (1).txt` without touching `existing.txt`.
        let updated = rx
            .resolve_conflict(1, ConflictDecision::KeepBoth, false)
            .unwrap();
        assert_eq!(updated[0].resolved_relative_path, "existing (1).txt");

        // Tampered chunk SHA-256 is rejected.
        let mut tampered = bad.clone();
        tampered.chunk_sha256 = "0".repeat(64);
        assert_eq!(
            rx.apply_chunk(&tampered).error_code,
            Some(ErrorCode::FileTransferIntegrityMismatch)
        );

        let mut missing_hash = bad.clone();
        missing_hash.file_sha256 = None;
        assert_eq!(
            rx.apply_chunk(&missing_hash).error_code,
            Some(ErrorCode::FileTransferIntegrityMismatch)
        );

        #[cfg(unix)]
        {
            let meta = &rx.entries[&1].meta_path;
            std::os::unix::fs::symlink(dst_dir.path().join("existing.txt"), meta).unwrap();
        }
        // Valid chunk succeeds and keeps original intact.
        let ack = rx.apply_chunk(&bad);
        assert!(ack.completed && ack.error_code.is_none());
        assert_eq!(
            fs::read(dst_dir.path().join("existing.txt")).unwrap(),
            b"original"
        );
        assert_eq!(
            fs::read(dst_dir.path().join("existing (1).txt")).unwrap(),
            b"hello"
        );
    }
}
