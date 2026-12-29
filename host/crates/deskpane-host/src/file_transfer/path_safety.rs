//! Safe path resolution, symlink rejection, deterministic non-overwriting rename,
//! and directory traversal for bidirectional file transfers.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use deskpane_protocol::{
    validate_relative_transfer_path, FileEntryInfo, FileTransferManifestEntry,
};
use sha2::{Digest, Sha256};

/// Returns the default local directory used as the initial browsing/receive root.
pub fn default_transfer_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("DESKPANE_FILE_TRANSFER_DIR") {
        let p = PathBuf::from(custom);
        if p.is_dir() {
            return p;
        }
    }
    if let Some(home) = user_home_dir() {
        let dir = downloads_or(home);
        if dir.is_dir() {
            return dir;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// The Downloads folder of the user this thread acts for, or their home.
pub(super) fn downloads_or(home: PathBuf) -> PathBuf {
    own_downloads()
        .into_iter()
        .chain([home.join("Downloads")])
        .find(|dir| dir.is_dir() && check_path(dir).is_ok())
        .unwrap_or(home)
}

/// Where the system says this user's downloads are, and the usual place in
/// their home. Either can be a link that the user made to another drive.
#[cfg(windows)]
fn own_downloads() -> Vec<PathBuf> {
    use std::os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };
    use windows_sys::Win32::{
        Foundation::{GetLastError, ERROR_NO_TOKEN},
        Security::{TOKEN_IMPERSONATE, TOKEN_QUERY},
        System::{
            Com::CoTaskMemFree,
            Threading::{GetCurrentThread, OpenThreadToken},
        },
        UI::Shell::{FOLDERID_Downloads, FOLDERID_Profile, SHGetKnownFolderPath},
    };
    #[cfg(test)]
    if let Some(own) = tests::OWN.with_borrow(Clone::clone) {
        return own;
    }
    // The service acts for the signed-in user on this thread only. Never take
    // the folders of the service account for theirs.
    let mut token = std::ptr::null_mut();
    let access = TOKEN_QUERY | TOKEN_IMPERSONATE;
    let user = if unsafe { OpenThreadToken(GetCurrentThread(), access, 1, &mut token) } != 0 {
        Some(unsafe { OwnedHandle::from_raw_handle(token.cast()) })
    } else if unsafe { GetLastError() } == ERROR_NO_TOKEN {
        None
    } else {
        return Vec::new();
    };
    let folder = |id| unsafe {
        let user = user.as_ref().map_or(std::ptr::null_mut(), |user| user.as_raw_handle());
        let mut ptr = std::ptr::null_mut();
        let found = SHGetKnownFolderPath(id, 0, user.cast(), &mut ptr) >= 0;
        let dir = found.then(|| {
            let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
            PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(ptr, len)))
        });
        CoTaskMemFree(ptr.cast());
        dir
    };
    let usual = folder(&FOLDERID_Profile).map(|home| home.join("Downloads"));
    folder(&FOLDERID_Downloads).into_iter().chain(usual).collect()
}

#[cfg(not(windows))]
fn own_downloads() -> Vec<PathBuf> {
    #[cfg(test)]
    if let Some(own) = tests::OWN.with_borrow(Clone::clone) {
        return own;
    }
    user_home_dir().map(|home| home.join("Downloads")).into_iter().collect()
}

/// Whether `path` is `dir` or below it, by name only.
fn is_within(path: &Path, dir: &Path) -> bool {
    let mut path = path.components();
    dir.components().all(|part| {
        path.next().is_some_and(|other| {
            let (part, other) = (part.as_os_str(), other.as_os_str());
            part == other || cfg!(windows) && part.eq_ignore_ascii_case(other)
        })
    }) && !path.any(|part| part == Component::ParentDir)
}

pub fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

/// Junctions and other reparse points can redirect a Windows path too.
pub fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn check_path(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !path.is_absolute()
            || !matches!(path.components().next(),
            Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return Err("only local drive paths are allowed".into());
        }
    }
    for component in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        // macOS exposes its temporary directories through these system aliases.
        #[cfg(target_os = "macos")]
        if component == Path::new("/var") || component == Path::new("/tmp") {
            continue;
        }
        let meta = fs::symlink_metadata(component).map_err(|e| e.to_string())?;
        if is_link(&meta) {
            // The user decided where their own Downloads folder is. This is the
            // last link that can matter: all below it was checked already.
            if own_downloads()
                .iter()
                .any(|own| is_within(path, own) && is_within(own, component))
            {
                break;
            }
            return Err("symbolic links are not allowed in transfer paths".into());
        }
    }
    Ok(())
}

/// Canonicalizes an existing destination directory and verifies it is a real directory.
pub fn canonical_existing_dir(dir: &Path) -> Result<PathBuf, String> {
    check_path(dir)?;
    let meta = fs::metadata(dir)
        .map_err(|e| format!("destination directory unavailable '{}': {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "destination path is not a directory: '{}'",
            dir.display()
        ));
    }
    fs::canonicalize(dir)
        .map_err(|e| format!("cannot canonicalize destination '{}': {e}", dir.display()))
}

/// Resolves `relative_path` inside `dest_root` without following or allowing any symbolic links
/// in the relative portion, and verifies the resulting path stays strictly inside `dest_root`.
pub fn resolve_safe_destination(dest_root: &Path, relative_path: &str) -> Result<PathBuf, String> {
    validate_relative_transfer_path(relative_path)?;
    let canonical_root = canonical_existing_dir(dest_root)?;
    let mut cur = canonical_root.clone();
    let segments: Vec<&str> = relative_path.split('/').collect();
    for (idx, seg) in segments.iter().enumerate() {
        let next = cur.join(seg);
        if let Ok(meta) = fs::symlink_metadata(&next) {
            if is_link(&meta) {
                return Err(format!(
                    "refusing to traverse or write through symbolic link: '{}'",
                    next.display()
                ));
            }
            let is_last = idx + 1 == segments.len();
            if !is_last && !meta.is_dir() {
                return Err(format!(
                    "parent path component is not a directory: '{}'",
                    next.display()
                ));
            }
        }
        cur = next;
    }
    if !cur.starts_with(&canonical_root) || cur == canonical_root {
        return Err("resolved destination escapes root directory".into());
    }
    Ok(cur)
}

/// Ensures every intermediate directory for `relative_path` exists under `dest_root`
/// and rejects any symbolic link encountered along the way.
pub fn ensure_safe_parent_dirs(dest_root: &Path, relative_path: &str) -> Result<PathBuf, String> {
    let target = resolve_safe_destination(dest_root, relative_path)?;
    let canonical_root = canonical_existing_dir(dest_root)?;
    let segments: Vec<&str> = relative_path.split('/').collect();
    let mut cur = canonical_root;
    for seg in &segments[..segments.len().saturating_sub(1)] {
        cur = cur.join(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_link(&meta) {
                    return Err(format!(
                        "refusing to traverse symbolic link directory: '{}'",
                        cur.display()
                    ));
                }
                if !meta.is_dir() {
                    return Err(format!(
                        "parent component is not a directory: '{}'",
                        cur.display()
                    ));
                }
            }
            Err(_) => {
                fs::create_dir(&cur)
                    .map_err(|e| format!("failed to create directory '{}': {e}", cur.display()))?;
            }
        }
    }
    Ok(target)
}

/// Ensures a directory entry itself exists safely under `dest_root`.
pub fn ensure_safe_dir_entry(dest_root: &Path, relative_path: &str) -> Result<PathBuf, String> {
    let target = ensure_safe_parent_dirs(dest_root, relative_path)?;
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if is_link(&meta) {
                return Err(format!(
                    "refusing to use symbolic link as destination directory: '{}'",
                    target.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "destination directory conflicts with existing file: '{}'",
                    target.display()
                ));
            }
        }
        Err(_) => {
            fs::create_dir(&target)
                .map_err(|e| format!("failed to create directory '{}': {e}", target.display()))?;
        }
    }
    Ok(target)
}

/// Picks a non-colliding sibling relative path (e.g. `report (1).pdf`)
/// so `ConflictPolicy::KeepBoth` never overwrites an existing file or symlink.
pub fn allocate_unique_sibling(dest_root: &Path, relative_path: &str) -> Result<String, String> {
    validate_relative_transfer_path(relative_path)?;
    let (parent_prefix, file_name) = match relative_path.rsplit_once('/') {
        Some((p, n)) => (Some(p), n),
        None => (None, relative_path),
    };
    let (stem, ext) = split_stem_ext(file_name);

    for index in 1..=9999u32 {
        let candidate_name = match ext {
            Some(ext) => format!("{stem} ({index}).{ext}"),
            None => format!("{stem} ({index})"),
        };
        let candidate_rel = match parent_prefix {
            Some(p) => format!("{p}/{candidate_name}"),
            None => candidate_name,
        };
        let full = resolve_safe_destination(dest_root, &candidate_rel)?;
        if fs::symlink_metadata(&full).is_err() {
            return Ok(candidate_rel);
        }
    }
    Err(format!(
        "could not allocate non-colliding name for '{relative_path}'"
    ))
}

fn split_stem_ext(file_name: &str) -> (&str, Option<&str>) {
    // Preserve hidden dotfiles like `.gitignore` without treating the leading dot as an extension.
    if let Some((stem, ext)) = file_name.rsplit_once('.') {
        if !stem.is_empty() && !ext.is_empty() {
            return (stem, Some(ext));
        }
    }
    (file_name, None)
}

/// Deterministic sidecar `.part` and `.meta` paths inside `dest_root` for resume checkpoints.
pub fn part_file_paths(
    dest_root: &Path,
    resume_token: &str,
    relative_path: &str,
) -> (PathBuf, PathBuf) {
    let mut hasher = Sha256::new();
    hasher.update(resume_token.as_bytes());
    hasher.update(b"\0");
    hasher.update(relative_path.as_bytes());
    let digest = hasher.finalize();
    let tag: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let part = dest_root.join(format!(".deskpane-part-{tag}.part"));
    let meta = dest_root.join(format!(".deskpane-part-{tag}.meta"));
    (part, meta)
}

/// Finalizes a verified `.part` file into `final_path`.
/// Never follows or overwrites symbolic links, and refuses to overwrite existing files
/// unless `allow_overwrite` is explicitly true.
pub fn finalize_part_safely(
    part_path: &Path,
    final_path: &Path,
    allow_overwrite: bool,
) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(final_path) {
        if is_link(&meta) {
            return Err(format!(
                "refusing to overwrite symbolic link: '{}'",
                final_path.display()
            ));
        }
        if meta.is_dir() {
            return Err(format!(
                "cannot replace directory with file: '{}'",
                final_path.display()
            ));
        }
        if !allow_overwrite {
            return Err(format!(
                "destination already exists: '{}'",
                final_path.display()
            ));
        }
    }

    if !allow_overwrite {
        // Prefer hard_link + remove_file so no-overwrite is atomic on POSIX and Windows NTFS.
        match fs::hard_link(part_path, final_path) {
            Ok(()) => {
                let _ = fs::remove_file(part_path);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(format!(
                    "destination already exists: '{}'",
                    final_path.display()
                ));
            }
            Err(e) => return Err(format!("cannot safely commit file without overwrite: {e}")),
        }
    }

    fs::rename(part_path, final_path).map_err(|e| {
        format!(
            "failed to finalize transfer '{}': {e}",
            final_path.display()
        )
    })
}

/// Walks a local source file or directory and builds a deterministic manifest.
/// Symlinks (including the top-level source or any child entry) are never followed.
pub fn collect_source_manifest(
    source: &Path,
    max_entries: usize,
) -> Result<Vec<(FileTransferManifestEntry, PathBuf)>, String> {
    check_path(source)?;
    let meta = fs::symlink_metadata(source)
        .map_err(|e| format!("cannot read source '{}': {e}", source.display()))?;
    if is_link(&meta) {
        return Err(format!(
            "refusing to transfer symbolic link '{}'",
            source.display()
        ));
    }
    let root_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("source path has invalid UTF-8 name: '{}'", source.display()))?;
    validate_relative_transfer_path(root_name)?;

    let mut out = Vec::new();
    let mut next_id: u32 = 1;
    if meta.is_file() {
        out.push((
            FileTransferManifestEntry {
                entry_id: next_id,
                relative_path: root_name.to_string(),
                is_dir: false,
                size_bytes: meta.len(),
                modified_unix_ms: modified_ms(&meta),
                sha256: None,
            },
            source.to_path_buf(),
        ));
        return Ok(out);
    }
    if !meta.is_dir() {
        return Err(format!(
            "unsupported source file type: '{}'",
            source.display()
        ));
    }

    walk_dir_recursive(source, root_name, max_entries, &mut next_id, &mut out)?;
    Ok(out)
}

/// Collects multiple local source paths into one combined manifest (used by file clipboard
/// and multi-file picker uploads).
pub fn collect_multiple_sources_manifest(
    sources: &[PathBuf],
    max_entries: usize,
) -> Result<Vec<(FileTransferManifestEntry, PathBuf)>, String> {
    let mut combined = Vec::new();
    let mut next_id: u32 = 1;
    for source in sources {
        let items = collect_source_manifest(source, max_entries.saturating_sub(combined.len()))?;
        for (mut entry, path) in items {
            if combined.len() >= max_entries {
                return Err(format!(
                    "selection exceeds maximum of {max_entries} entries"
                ));
            }
            entry.entry_id = next_id;
            next_id = next_id.saturating_add(1);
            combined.push((entry, path));
        }
    }
    Ok(combined)
}

fn walk_dir_recursive(
    dir: &Path,
    rel_prefix: &str,
    max_entries: usize,
    next_id: &mut u32,
    out: &mut Vec<(FileTransferManifestEntry, PathBuf)>,
) -> Result<(), String> {
    if out.len() >= max_entries {
        return Err(format!(
            "directory exceeds maximum of {max_entries} entries"
        ));
    }
    let dir_meta =
        fs::symlink_metadata(dir).map_err(|e| format!("cannot stat '{}': {e}", dir.display()))?;
    if dir_meta.file_type().is_symlink() {
        return Ok(());
    }
    out.push((
        FileTransferManifestEntry {
            entry_id: *next_id,
            relative_path: rel_prefix.to_string(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_ms: modified_ms(&dir_meta),
            sha256: None,
        },
        dir.to_path_buf(),
    ));
    *next_id = next_id.saturating_add(1);

    let mut children: Vec<(String, PathBuf)> = Vec::new();
    let read_dir =
        fs::read_dir(dir).map_err(|e| format!("cannot read directory '{}': {e}", dir.display()))?;
    for item in read_dir {
        let item = item.map_err(|e| format!("directory iteration error: {e}"))?;
        let name = match item.file_name().into_string() {
            Ok(s) => s,
            Err(_) => continue,
        };
        // Skip internal DeskPane partial checkpoint files.
        if name.starts_with(".deskpane-part-") {
            continue;
        }
        children.push((name, item.path()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, child_path) in children {
        let meta = match fs::symlink_metadata(&child_path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        // Never traverse or transmit symbolic links.
        if is_link(&meta) {
            continue;
        }
        let child_rel = format!("{rel_prefix}/{name}");
        if validate_relative_transfer_path(&child_rel).is_err() {
            continue;
        }
        if meta.is_dir() {
            walk_dir_recursive(&child_path, &child_rel, max_entries, next_id, out)?;
        } else if meta.is_file() {
            if out.len() >= max_entries {
                return Err(format!(
                    "directory exceeds maximum of {max_entries} entries"
                ));
            }
            out.push((
                FileTransferManifestEntry {
                    entry_id: *next_id,
                    relative_path: child_rel,
                    is_dir: false,
                    size_bytes: meta.len(),
                    modified_unix_ms: modified_ms(&meta),
                    sha256: None,
                },
                child_path,
            ));
            *next_id = next_id.saturating_add(1);
        }
    }
    Ok(())
}

/// Validates that a requested Host path is inside `sandbox_root` when a sandbox root is configured.
pub fn resolve_host_browse_path(
    requested: Option<&str>,
    sandbox_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let base = match requested {
        Some(raw) if !raw.trim().is_empty() => PathBuf::from(raw.trim()),
        _ => sandbox_root
            .map(Path::to_path_buf)
            .unwrap_or_else(default_transfer_dir),
    };
    if base.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("path must not contain '..' traversal segments".into());
    }
    check_path(&base)?;
    let canonical = fs::canonicalize(&base)
        .map_err(|e| format!("path unavailable '{}': {e}", base.display()))?;
    if let Some(root) = sandbox_root {
        let canonical_root = canonical_existing_dir(root)?;
        if !canonical.starts_with(&canonical_root) {
            return Err("requested path is outside the permitted file transfer root".into());
        }
    }
    Ok(canonical)
}

/// Lists entries of a directory for remote browsing.
pub fn list_directory_safe(
    dir: &Path,
    sandbox_root: Option<&Path>,
) -> Result<(PathBuf, Option<PathBuf>, Vec<FileEntryInfo>), String> {
    let canonical = resolve_host_browse_path(Some(&dir.to_string_lossy()), sandbox_root)?;
    let meta = fs::metadata(&canonical)
        .map_err(|e| format!("cannot read directory '{}': {e}", canonical.display()))?;
    if !meta.is_dir() {
        return Err(format!("not a directory: '{}'", canonical.display()));
    }

    let mut entries = Vec::new();
    let rd = fs::read_dir(&canonical)
        .map_err(|e| format!("cannot list directory '{}': {e}", canonical.display()))?;
    for item in rd {
        let Ok(item) = item else { continue };
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if name.starts_with(".deskpane-part-") {
            continue;
        }
        let path = item.path();
        let Ok(smeta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_symlink = is_link(&smeta);
        let is_dir = !is_symlink && smeta.is_dir();
        let size_bytes = if is_dir || is_symlink { 0 } else { smeta.len() };
        entries.push(FileEntryInfo {
            name,
            path: path.to_string_lossy().into_owned(),
            is_dir,
            is_symlink,
            size_bytes,
            modified_unix_ms: modified_ms(&smeta),
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let parent = canonical.parent().map(Path::to_path_buf).filter(|p| {
        if let Some(root) = sandbox_root {
            canonical_existing_dir(root)
                .map(|cr| p.starts_with(&cr))
                .unwrap_or(false)
        } else {
            true
        }
    });

    Ok((canonical, parent, entries))
}

pub fn modified_ms(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Stands in for the Downloads folder of the user.
        pub(super) static OWN: std::cell::RefCell<Option<Vec<PathBuf>>> = const { std::cell::RefCell::new(None) };
    }

    /// A link to a folder, made the way a user without special rights can.
    fn link(to: &Path, at: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, at).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([at, to])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success());
        assert!(is_link(&fs::symlink_metadata(at).unwrap()));
    }

    #[test]
    fn a_moved_downloads_folder_is_used_but_no_link_inside_it() {
        // home is reached through a link as well, as on some systems.
        let dir = tempfile::tempdir().unwrap();
        let place = |name: &str| {
            let place = dir.path().join(name);
            fs::create_dir(&place).unwrap();
            place
        };
        let (homes, moved, outside) = (place("homes"), place("moved"), place("outside"));
        link(&homes, &dir.path().join("Users"));
        let home = dir.path().join("Users");
        let own = home.join("Downloads");
        link(&moved, &own);
        link(&outside, &moved.join("linked"));
        fs::write(moved.join("ours.txt"), "ours").unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();

        // Nobody said that this is the Downloads folder.
        OWN.set(Some(Vec::new()));
        assert!(canonical_existing_dir(&own).is_err());
        assert!(collect_source_manifest(&own.join("ours.txt"), 9).is_err());

        OWN.set(Some(vec![own.clone()]));
        assert_eq!(downloads_or(home.clone()), own);
        let moved = fs::canonicalize(&moved).unwrap();
        assert_eq!(canonical_existing_dir(&own).unwrap(), moved);
        assert_eq!(resolve_host_browse_path(own.to_str(), None).unwrap(), moved);
        assert_eq!(list_directory_safe(&own, None).unwrap().0, moved);
        assert_eq!(resolve_safe_destination(&own, "a/b.txt").unwrap(), moved.join("a").join("b.txt"));
        assert_eq!(ensure_safe_dir_entry(&own, "DeskPane Clipboard").unwrap(), moved.join("DeskPane Clipboard"));
        assert_eq!(collect_source_manifest(&own.join("ours.txt"), 9).unwrap().len(), 1);
        #[cfg(windows)]
        assert!(canonical_existing_dir(&home.join("DOWNLOADS")).is_ok());

        // No name and no link below it leads out of it.
        for name in ["../x", "linked/x", "linked", "a/../../x"] {
            assert!(ensure_safe_parent_dirs(&own, name).is_err(), "{name}");
            assert!(ensure_safe_dir_entry(&own, name).is_err(), "{name}");
        }
        for path in [own.join("linked"), own.join("linked").join("secret.txt")] {
            assert!(canonical_existing_dir(&path).is_err());
            assert!(resolve_host_browse_path(path.to_str(), None).is_err());
            assert!(collect_source_manifest(&path, 9).is_err());
        }
        // Nor does it open the way to anything else behind a link.
        for path in [home.clone(), own.join("..").join("Downloads"), home.join("Downloads2")] {
            assert!(canonical_existing_dir(&path).is_err(), "{path:?}");
        }
        assert!(resolve_host_browse_path(own.to_str(), Some(&outside)).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);

        // A place that transfers cannot use, or that is gone, is passed over.
        #[cfg(windows)]
        OWN.set(Some(vec![r"\\server\Downloads".into(), dir.path().join("gone")]));
        #[cfg(not(windows))]
        OWN.set(Some(vec![dir.path().join("gone")]));
        assert_eq!(downloads_or(outside.clone()), outside);
        OWN.set(None);
    }

    #[cfg(windows)]
    #[test]
    fn the_downloads_folder_is_that_of_the_user_the_thread_acts_for() {
        use windows_sys::Win32::Security::{ImpersonateSelf, RevertToSelf, SecurityImpersonation};
        let own = own_downloads();
        assert!(own.last().unwrap().ends_with("Downloads"));
        assert_ne!(unsafe { ImpersonateSelf(SecurityImpersonation) }, 0);
        let acting = own_downloads();
        assert_ne!(unsafe { RevertToSelf() }, 0);
        assert_eq!(acting, own);
    }

    #[test]
    fn rejects_traversal_and_reserved_names_while_allowing_utf8() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve_safe_destination(dir.path(), "../escape.txt").is_err());
        assert!(resolve_safe_destination(dir.path(), "a/../../b.txt").is_err());
        assert!(resolve_safe_destination(dir.path(), "/etc/passwd").is_err());
        assert!(resolve_safe_destination(dir.path(), "C:/Windows/win.ini").is_err());
        assert!(resolve_safe_destination(dir.path(), "sub/CON.txt").is_err());
        assert!(resolve_safe_destination(dir.path(), "sub/trailing.").is_err());

        // Chinese UTF-8 relative path is accepted cleanly.
        let utf8 = "\u{6d4b}\u{8bd5}\u{76ee}\u{5f55}/\u{62a5}\u{544a} (2026).pdf";
        let resolved = resolve_safe_destination(dir.path(), utf8).unwrap();
        assert!(resolved.ends_with("\u{62a5}\u{544a} (2026).pdf"));
    }

    #[test]
    fn unique_sibling_never_collides() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.txt"), b"v1").unwrap();
        fs::write(dir.path().join("doc (1).txt"), b"v2").unwrap();
        let next = allocate_unique_sibling(dir.path(), "doc.txt").unwrap();
        assert_eq!(next, "doc (2).txt");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_in_destination_and_skips_in_source() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("secret.txt");
        fs::write(&outside_file, b"secret").unwrap();

        let dest = tempfile::tempdir().unwrap();
        let link_dir = dest.path().join("linked");
        symlink(outside.path(), &link_dir).unwrap();
        assert!(resolve_host_browse_path(link_dir.to_str(), None).is_err());
        assert!(resolve_host_browse_path(link_dir.join("secret.txt").to_str(), None).is_err());
        assert!(canonical_existing_dir(&link_dir).is_err());
        assert!(resolve_safe_destination(dest.path(), "linked/pwn.txt").is_err());

        let src = tempfile::tempdir().unwrap();
        let bundle = src.path().join("bundle");
        fs::create_dir(&bundle).unwrap();
        fs::write(bundle.join("normal.txt"), b"ok").unwrap();
        symlink(&outside_file, bundle.join("escape_link.txt")).unwrap();
        let entries = collect_source_manifest(&bundle, 100).unwrap();
        assert_eq!(entries.len(), 2); // bundle dir + normal.txt; symlink skipped!
        assert!(entries
            .iter()
            .all(|(e, _)| !e.relative_path.contains("escape_link")));
        // Direct symlink source is refused outright.
        assert!(collect_source_manifest(&bundle.join("escape_link.txt"), 100).is_err());
    }
}
