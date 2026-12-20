//! Unpacks the release archives. Only plain files and directories below an
//! expected top directory are accepted, so nothing can land anywhere else.

use std::{
    collections::HashSet,
    fs,
    io::{self, Read as _, Write as _},
    path::{Component, Path, PathBuf},
};

/// Far above any real package, far below what could fill a disk by surprise.
const MAX_UNPACKED: u64 = 1 << 30;
const MAX_ENTRIES: usize = 10_000;

struct Entry<'a> {
    name: String,
    directory: bool,
    executable: bool,
    size: u64,
    data: &'a [u8],
    deflated: bool,
}

fn bad(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("archive: {what}"))
}

fn number<const N: usize>(bytes: &[u8], at: usize) -> io::Result<u64> {
    let part = bytes.get(at..at + N).ok_or_else(|| bad("truncated"))?;
    Ok(part.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b)))
}

/// Reads the central directory. Sizes there are final even for archives
/// written as a stream.
fn zip(bytes: &[u8]) -> io::Result<Vec<Entry<'_>>> {
    const END: &[u8] = b"PK\x05\x06";
    let from = bytes.len().saturating_sub(22 + 0xffff);
    let end = bytes[from..]
        .windows(4)
        .rposition(|w| w == END)
        .ok_or_else(|| bad("not a ZIP file"))?
        + from;
    let count = number::<2>(bytes, end + 10)? as usize;
    let mut at = number::<4>(bytes, end + 16)? as usize;
    if count > MAX_ENTRIES {
        return Err(bad("too many entries"));
    }
    if end + 22 > bytes.len() {
        return Err(bad("truncated"));
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if number::<4>(bytes, at)? != 0x0201_4b50 {
            return Err(bad("damaged directory"));
        }
        let flags = number::<2>(bytes, at + 8)?;
        let method = number::<2>(bytes, at + 10)?;
        let packed = number::<4>(bytes, at + 20)? as usize;
        let size = number::<4>(bytes, at + 24)?;
        let [name, extra, comment] = [28, 30, 32].map(|o| number::<2>(bytes, at + o));
        let (name, extra, comment) = (name? as usize, extra? as usize, comment? as usize);
        let made_by_unix = number::<2>(bytes, at + 4)? >> 8 == 3;
        let mode = if made_by_unix { number::<4>(bytes, at + 38)? >> 16 } else { 0 };
        let local = number::<4>(bytes, at + 42)? as usize;
        let raw = bytes.get(at + 46..at + 46 + name).ok_or_else(|| bad("truncated"))?;
        let name = std::str::from_utf8(raw).map_err(bad)?.to_owned();
        at += 46 + raw.len() + extra + comment;
        // Encryption, ZIP64 and links do not occur in our packages.
        let kind = mode & 0o170_000;
        if flags & 1 != 0
            || !matches!(method, 0 | 8)
            || packed == 0xffff_ffff
            || size == 0xffff_ffff
            || !matches!(kind, 0 | 0o040_000 | 0o100_000)
        {
            return Err(bad(format!("unsupported entry {name:?}")));
        }
        if number::<4>(bytes, local)? != 0x0403_4b50 {
            return Err(bad("damaged entry"));
        }
        let data = local
            + 30
            + number::<2>(bytes, local + 26)? as usize
            + number::<2>(bytes, local + 28)? as usize;
        entries.push(Entry {
            directory: name.ends_with('/') || kind == 0o040_000,
            executable: mode & 0o111 != 0,
            size,
            data: bytes.get(data..data + packed).ok_or_else(|| bad("truncated"))?,
            deflated: method == 8,
            name,
        });
    }
    Ok(entries)
}

/// Plain USTAR as GNU tar writes it for short names. Symbolic links are left
/// out: the package has one, for the name of an old command.
fn tar(bytes: &[u8]) -> io::Result<Vec<Entry<'_>>> {
    let mut entries = Vec::new();
    let mut at = 0;
    while let Some(header) = bytes.get(at..at + 512) {
        if header.iter().all(|b| *b == 0) {
            break;
        }
        let text = |range: std::ops::Range<usize>| {
            let field = &header[range];
            let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
            std::str::from_utf8(&field[..end]).map(str::trim).map_err(bad)
        };
        let octal = |range| u64::from_str_radix(text(range)?, 8).map_err(bad);
        let size = octal(124..136)?;
        let data = at + 512;
        let name = match (&header[257..262] == b"ustar", text(345..500)?) {
            (true, prefix) if !prefix.is_empty() && header[263] == b'0' => {
                format!("{prefix}/{}", text(0..100)?)
            }
            _ => text(0..100)?.to_owned(),
        };
        let content = bytes
            .get(data..data + usize::try_from(size).map_err(bad)?)
            .ok_or_else(|| bad("truncated"))?;
        match header[156] {
            kind @ (b'0' | 0 | b'5') => entries.push(Entry {
                directory: kind == b'5',
                executable: octal(100..108)? & 0o111 != 0,
                size,
                data: content,
                deflated: false,
                name,
            }),
            b'2' => {}
            _ => return Err(bad(format!("unsupported entry {name:?}"))),
        }
        if entries.len() > MAX_ENTRIES {
            return Err(bad("too many entries"));
        }
        at = data + content.len().next_multiple_of(512);
    }
    Ok(entries)
}

/// The relative path of an entry. Anything that could leave the target, or
/// that another system would read differently, is refused.
fn checked(name: &str) -> io::Result<PathBuf> {
    let path = Path::new(name);
    let plain = !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && path.components().all(|c| matches!(c, Component::Normal(_)))
        && !name.split('/').any(|part| part == "." || part == "..");
    plain
        .then(|| path.to_path_buf())
        .ok_or_else(|| bad(format!("unsafe path {name:?}")))
}

/// Unpacks every file below `root` into `target`, which must exist and be
/// empty. An empty `root` means the top level. Entries elsewhere are an error.
pub fn unpack(bytes: &[u8], gzip: bool, root: &str, target: &Path) -> io::Result<()> {
    let mut plain = Vec::new();
    let entries = if gzip {
        flate2::read::GzDecoder::new(bytes)
            .take(MAX_UNPACKED + 1)
            .read_to_end(&mut plain)?;
        if plain.len() as u64 > MAX_UNPACKED {
            return Err(bad("too large"));
        }
        tar(&plain)?
    } else {
        zip(bytes)?
    };
    // Check everything before the first byte is written.
    let mut total = 0u64;
    let mut names = HashSet::new();
    let mut files = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = checked(&entry.name)?;
        if !root.is_empty() && !path.starts_with(root) {
            return Err(bad(format!("unexpected entry {:?}", entry.name)));
        }
        // File systems of macOS and Windows ignore case.
        if !names.insert(entry.name.trim_end_matches('/').to_lowercase()) {
            return Err(bad(format!("duplicate entry {:?}", entry.name)));
        }
        total = total.saturating_add(entry.size);
        if total > MAX_UNPACKED {
            return Err(bad("too large"));
        }
        files.push((path, entry));
    }
    for (path, entry) in files {
        let path = target.join(path);
        if entry.directory {
            fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create_new(&path)?;
        let written = if entry.deflated {
            let mut data = flate2::read::DeflateDecoder::new(entry.data).take(entry.size + 1);
            io::copy(&mut data, &mut file)?
        } else {
            file.write_all(entry.data)?;
            entry.data.len() as u64
        };
        if written != entry.size {
            return Err(bad(format!("wrong size of {:?}", entry.name)));
        }
        #[cfg(unix)]
        if entry.executable {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        #[cfg(not(unix))]
        let _ = entry.executable;
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Enough of the format to build good and hostile archives.
    pub fn make_zip(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let (mut out, mut directory) = (Vec::new(), Vec::new());
        for (name, data, mode) in files {
            let mut packed = Vec::new();
            flate2::read::DeflateEncoder::new(*data, flate2::Compression::fast())
                .read_to_end(&mut packed)
                .unwrap();
            let local = out.len() as u32;
            let sizes = [0u32, packed.len() as u32, data.len() as u32];
            let sizes: Vec<u8> = sizes.iter().flat_map(|n| n.to_le_bytes()).collect();
            let name_len = (name.len() as u16).to_le_bytes();
            out.extend(b"PK\x03\x04\x14\0\0\0\x08\0\0\0\0\0");
            out.extend(&sizes);
            out.extend(name_len);
            out.extend([0, 0]);
            out.extend(name.as_bytes());
            out.extend(packed);
            directory.extend(b"PK\x01\x02\x14\x03\x14\0\0\0\x08\0\0\0\0\0");
            directory.extend(&sizes);
            directory.extend(name_len);
            directory.extend([0; 8]);
            directory.extend((mode << 16).to_le_bytes());
            directory.extend(local.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let start = out.len() as u32;
        let count = (files.len() as u16).to_le_bytes();
        let size = (directory.len() as u32).to_le_bytes();
        out.extend(directory);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend(count);
        out.extend(count);
        out.extend(size);
        out.extend(start.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    fn make_tar(files: &[(&str, &[u8], u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data, kind) in files {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..107].copy_from_slice(b"0000755");
            header[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
            header[156] = *kind;
            header[257..265].copy_from_slice(b"ustar  \0");
            out.extend(header);
            out.extend(*data);
            out.resize(out.len().next_multiple_of(512), 0);
        }
        out.extend([0; 1024]);
        let mut gz = Vec::new();
        flate2::read::GzEncoder::new(&out[..], flate2::Compression::fast())
            .read_to_end(&mut gz)
            .unwrap();
        gz
    }

    #[test]
    fn packages_unpack_with_their_executables() {
        let dir = tempfile::tempdir().unwrap();
        let body = b"program".repeat(5000);
        let files: &[(&str, &[u8], u32)] = &[
            ("DeskPane.app/", b"", 0o040_755),
            ("DeskPane.app/Contents/MacOS/Run", &body, 0o100_755),
            ("DeskPane.app/Contents/Info.plist", b"plist", 0o100_644),
        ];
        unpack(&make_zip(files), false, "DeskPane.app", dir.path()).unwrap();
        let program = dir.path().join("DeskPane.app/Contents/MacOS/Run");
        assert_eq!(fs::read(&program).unwrap(), body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o111;
            assert_ne!(mode(&program), 0);
            assert_eq!(mode(&dir.path().join("DeskPane.app/Contents/Info.plist")), 0);
        }
        let dir = tempfile::tempdir().unwrap();
        let files: &[(&str, &[u8], u8)] = &[
            ("DeskPane-v1/", b"", b'5'),
            ("DeskPane-v1/deskpane", &body, b'0'),
            ("DeskPane-v1/deskpane-host", b"", b'2'),
        ];
        unpack(&make_tar(files), true, "DeskPane-v1", dir.path()).unwrap();
        assert_eq!(fs::read(dir.path().join("DeskPane-v1/deskpane")).unwrap(), body);
        assert!(!dir.path().join("DeskPane-v1/deskpane-host").exists());
    }

    #[test]
    fn hostile_and_damaged_archives_write_nothing() {
        let outer = tempfile::tempdir().unwrap();
        let target = outer.path().join("target");
        fs::create_dir(&target).unwrap();
        let refused = |bytes: &[u8], gzip| {
            assert!(unpack(bytes, gzip, "App", &target).is_err());
            assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
            assert_eq!(fs::read_dir(outer.path()).unwrap().count(), 1);
        };
        for name in [
            "../evil", "App/../../evil", "/tmp/evil", "App\\..\\..\\evil", "C:evil", "App/./x",
            "Other/x", "Application/x", "",
        ] {
            refused(&make_zip(&[("App/ok", b"ok", 0o100_644), (name, b"x", 0o100_644)]), false);
            if !name.is_empty() {
                refused(&make_tar(&[("App/ok", b"ok", b'0'), (name, b"x", b'0')]), true);
            }
        }
        // A link, two names for one file, and a hard link.
        refused(&make_zip(&[("App/link", b"/etc", 0o120_777)]), false);
        refused(&make_zip(&[("App/a", b"1", 0o100_644), ("App/A", b"2", 0o100_644)]), false);
        refused(&make_tar(&[("App/hard", b"", b'1')]), true);
        let good = make_zip(&[("App/ok", b"ok", 0o100_644)]);
        for cut in [0, 10, good.len() / 2, good.len() - 1] {
            refused(&good[..cut], false);
        }
        refused(b"not an archive", true);
    }
}
