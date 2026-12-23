//! The last picture of every Host, one small file each, in the profile of this
//! user. The time of the file is the time of the picture.

use image::{ImageFormat, ImageReader, RgbImage, codecs::jpeg::JpegEncoder};
use std::{
    fs,
    io::{self, Cursor, Write as _},
    path::PathBuf,
    time::SystemTime,
};

const MAX_BYTES: u64 = 2 << 20;

pub struct LastPictureStore {
    dir: PathBuf,
}

impl LastPictureStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Host IDs come from other computers. Never use one as a file name.
    fn path(&self, host_id: &str) -> PathBuf {
        let name = super::store::sha256_hex(host_id.as_bytes());
        self.dir.join(format!("{name}.jpg"))
    }

    pub fn save(&self, host_id: &str, picture: &RgbImage) -> io::Result<()> {
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 80)
            .encode_image(picture)
            .map_err(io::Error::other)?;
        self.save_jpeg(host_id, &bytes)
    }

    pub fn save_jpeg(&self, host_id: &str, bytes: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        // On Windows the user's local application data already grants access to
        // nobody but this user, the system and administrators.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        }
        // Created with mode 0600, and published only when complete.
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(bytes)?;
        file.persist(self.path(host_id)).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn load(&self, host_id: &str) -> Option<(RgbImage, SystemTime)> {
        let path = self.path(host_id);
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return None;
        }
        Some((decode(&fs::read(path).ok()?)?, meta.modified().ok()?))
    }

    pub fn remove(&self, host_id: &str) {
        remove(self.path(host_id));
    }

    /// Deletes every picture whose Host is not in `hosts`.
    pub fn retain<'a>(&self, hosts: impl Iterator<Item = &'a str>) {
        let keep: Vec<_> = hosts.map(|id| self.path(id)).collect();
        let files = fs::read_dir(&self.dir).into_iter().flatten().flatten();
        for path in files.map(|entry| entry.path()) {
            if !keep.contains(&path) {
                remove(path);
            }
        }
    }
}

pub fn decode(jpeg: &[u8]) -> Option<RgbImage> {
    let mut reader = ImageReader::with_format(Cursor::new(jpeg), ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    reader.limits(limits);
    Some(reader.decode().ok()?.into_rgb8())
}

fn remove(path: PathBuf) {
    if let Err(error) = fs::remove_file(&path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "could not delete a saved picture");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(shade: u8) -> RgbImage {
        RgbImage::from_pixel(960, 540, image::Rgb([shade; 3]))
    }

    #[test]
    fn one_private_picture_per_host_until_it_is_removed() {
        let profile = tempfile::tempdir().unwrap();
        let store = LastPictureStore::new(profile.path().join("previews"));
        assert!(store.load("a").is_none());
        store.save("a", &picture(10)).unwrap();
        store.save("../../b", &picture(200)).unwrap();
        store.save("a", &picture(90)).unwrap();
        let files = || fs::read_dir(&store.dir).unwrap().flatten().collect::<Vec<_>>();
        assert_eq!(files().len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&store.dir), 0o700);
            for file in files() {
                assert_eq!(mode(&file.path()), 0o600);
                assert!(file.metadata().unwrap().len() < 200_000);
            }
        }
        let (loaded, at) = store.load("a").unwrap();
        assert_eq!(loaded.dimensions(), (960, 540));
        assert!(loaded.get_pixel(5, 5).0[0].abs_diff(90) < 3);
        assert!(at.elapsed().unwrap().as_secs() < 60);

        store.remove("a");
        store.remove("a");
        assert!(store.load("a").is_none() && store.load("../../b").is_some());
        store.save("a", &picture(1)).unwrap();
        store.retain(["a"].into_iter());
        assert!(store.load("a").is_some() && store.load("../../b").is_none());
        store.retain(std::iter::empty());
        assert!(files().is_empty());
    }

    #[test]
    fn a_failed_replacement_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = LastPictureStore::new(dir.path().into());
        // No system replaces a directory with a file.
        let blocked = store.path("a");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("kept"), b"kept").unwrap();
        assert!(store.save("a", &picture(90)).is_err());
        assert_eq!(fs::read(blocked.join("kept")).unwrap(), b"kept");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_picture_in_use_stays_whole_and_is_replaced_later() {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let store = LastPictureStore::new(dir.path().into());
        let shade = || store.load("a").unwrap().0.get_pixel(5, 5).0[0];
        store.save("a", &picture(10)).unwrap();
        // Others may read it, but neither replace nor delete it.
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(store.path("a"))
            .unwrap();
        assert!(store.save("a", &picture(90)).is_err());
        assert!(shade().abs_diff(10) < 3);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(reader);
        store.save("a", &picture(90)).unwrap();
        assert!(shade().abs_diff(90) < 3);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn damaged_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let store = LastPictureStore::new(dir.path().into());
        for bytes in [vec![], b"not a picture".to_vec(), vec![0xff; MAX_BYTES as usize + 1]] {
            fs::write(store.path("a"), bytes).unwrap();
            assert!(store.load("a").is_none());
        }
    }
}
