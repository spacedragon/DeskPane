//! The last picture of every Host, one small file each, in the profile of this
//! user. The time of the file is the time of the picture.

use image::{ImageFormat, ImageReader, RgbImage, codecs::jpeg::JpegEncoder};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Cursor, Write as _},
    path::PathBuf,
    time::SystemTime,
};

const MAX_BYTES: u64 = 2 << 20;

pub struct LastPictureStore {
    dir: PathBuf,
    /// Hosts whose picture must not be shown but could not be deleted yet.
    withdrawn: BTreeSet<String>,
}

impl LastPictureStore {
    /// `withdrawn` is what the store before a restart returned.
    pub fn new(dir: PathBuf, withdrawn: BTreeSet<String>) -> Self {
        Self { dir, withdrawn }
    }

    /// To be saved outside of the picture folder, which may be the problem.
    pub fn withdrawn(&self) -> &BTreeSet<String> {
        &self.withdrawn
    }

    /// Host IDs come from other computers. Never use one as a file name.
    fn path(&self, host_id: &str) -> PathBuf {
        let name = super::store::sha256_hex(host_id.as_bytes());
        self.dir.join(format!("{name}.jpg"))
    }

    pub fn save(&mut self, host_id: &str, picture: &RgbImage) -> io::Result<()> {
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 80)
            .encode_image(picture)
            .map_err(io::Error::other)?;
        self.save_jpeg(host_id, &bytes)
    }

    pub fn save_jpeg(&mut self, host_id: &str, bytes: &[u8]) -> io::Result<()> {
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
        // The old picture is gone.
        self.withdrawn.remove(host_id);
        Ok(())
    }

    pub fn load(&self, host_id: &str) -> Option<(RgbImage, SystemTime)> {
        if self.withdrawn.contains(host_id) {
            return None;
        }
        let path = self.path(host_id);
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return None;
        }
        Some((decode(&fs::read(path).ok()?)?, meta.modified().ok()?))
    }

    /// The picture is out of use from now on, even if its file stays.
    pub fn remove(&mut self, host_id: &str) {
        self.withdrawn.insert(host_id.to_owned());
        self.clean();
    }

    /// Tries again to delete what could not be deleted.
    pub fn clean(&mut self) {
        let mut withdrawn = std::mem::take(&mut self.withdrawn);
        withdrawn.retain(|id| !remove(self.path(id)));
        self.withdrawn = withdrawn;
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

/// Whether the file is gone.
fn remove(path: PathBuf) -> bool {
    match fs::remove_file(&path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            tracing::debug!(%error, "could not delete a saved picture");
            false
        }
        _ => true,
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
        let mut store = LastPictureStore::new(profile.path().join("previews"), BTreeSet::new());
        assert!(store.load("a").is_none());
        store.save("a", &picture(10)).unwrap();
        store.save("../../b", &picture(200)).unwrap();
        store.save("a", &picture(90)).unwrap();
        let folder = store.dir.clone();
        let files = || fs::read_dir(&folder).unwrap().flatten().collect::<Vec<_>>();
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
        let mut store = LastPictureStore::new(dir.path().into(), BTreeSet::new());
        // No system replaces a directory with a file.
        let blocked = store.path("a");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("kept"), b"kept").unwrap();
        assert!(store.save("a", &picture(90)).is_err());
        assert_eq!(fs::read(blocked.join("kept")).unwrap(), b"kept");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_withdrawn_picture_stays_hidden_across_restarts_until_it_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LastPictureStore::new(dir.path().into(), BTreeSet::new());
        store.save("a", &picture(10)).unwrap();
        // No system deletes a directory as a file.
        let (path, aside) = (store.path("a"), dir.path().join("aside"));
        fs::rename(&path, &aside).unwrap();
        fs::create_dir(&path).unwrap();
        store.remove("a");
        assert!(store.withdrawn().contains("a"));
        fs::remove_dir(&path).unwrap();
        fs::rename(&aside, &path).unwrap();
        assert!(store.load("a").is_none(), "the file is back but withdrawn");

        let mut store = LastPictureStore::new(dir.path().into(), store.withdrawn().clone());
        assert!(path.exists() && store.load("a").is_none(), "after a restart");
        store.clean();
        assert!(!path.exists() && store.withdrawn().is_empty());

        // A picture from a new pairing replaces a withdrawn one.
        store.withdrawn.insert("a".into());
        store.save("a", &picture(90)).unwrap();
        assert!(store.load("a").is_some() && store.withdrawn().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_picture_in_use_stays_whole_and_is_replaced_later() {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let mut store = LastPictureStore::new(dir.path().into(), BTreeSet::new());
        let shade = |store: &LastPictureStore| store.load("a").unwrap().0.get_pixel(5, 5).0[0];
        store.save("a", &picture(10)).unwrap();
        // Others may read it, but neither replace nor delete it.
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(store.path("a"))
            .unwrap();
        assert!(store.save("a", &picture(90)).is_err());
        assert!(shade(&store).abs_diff(10) < 3);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(reader);
        store.save("a", &picture(90)).unwrap();
        assert!(shade(&store).abs_diff(90) < 3);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn damaged_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let store = LastPictureStore::new(dir.path().into(), BTreeSet::new());
        for bytes in [vec![], b"not a picture".to_vec(), vec![0xff; MAX_BYTES as usize + 1]] {
            fs::write(store.path("a"), bytes).unwrap();
            assert!(store.load("a").is_none());
        }
    }
}
