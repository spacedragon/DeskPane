use iroh::SecretKey;
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

/// Creates a directory for state that only its owner may read or change. The
/// umask of some systems would let the group write to it. An existing one stays
/// as it is.
pub fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Never replace a corrupt or unreadable key. Race concurrent creators with an
/// atomic no-clobber publish, then read the winner's key.
pub fn load_secret(path: &Path) -> io::Result<SecretKey> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    private_dir(parent)?;
    if !path.try_exists()? {
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let bytes = SecretKey::generate().to_bytes();
        #[cfg(windows)]
        let bytes = dpapi(&bytes, true)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        if let Err(e) = file.persist_noclobber(path) {
            if e.error.kind() != io::ErrorKind::AlreadyExists {
                return Err(e.error);
            }
        }
    }

    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() > 4096 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the device key must be owner-only (0600)",
            ));
        }
    }
    let bytes = fs::read(path)?;
    #[cfg(windows)]
    let bytes = dpapi(&bytes, false)?;
    let key = bytes
        .as_slice()
        .try_into()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(SecretKey::from_bytes(key))
}

#[cfg(windows)]
fn dpapi(bytes: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // SAFETY: input remains live through the call. DPAPI returns a LocalAlloc
    // buffer, copied and freed here. Use current-user scope, even for a service.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if out.pbData.is_null() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let result = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData.cast());
        Ok(result)
    }
}

#[test]
fn persistent_identity_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.key");
    let first = load_secret(&path).unwrap();
    assert_eq!(first.public(), load_secret(&path).unwrap().public());
    #[cfg(windows)]
    assert_ne!(fs::read(&path).unwrap(), first.to_bytes());
    fs::write(&path, b"broken").unwrap();
    assert!(load_secret(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"broken");
}
