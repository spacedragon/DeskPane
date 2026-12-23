//! Only a Host-filtered color field may reach the remote preview. There is
//! no disk reader or writer. Old profiles can contain clear JPEGs, including
//! temporary files left behind after an interrupted write.
use deskpane_protocol::FrostedPreview;
use gpui_kit::RenderImage;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) fn render(preview: &FrostedPreview) -> Arc<RenderImage> {
    let rgb = image::RgbImage::from_raw(
        FrostedPreview::WIDTH,
        FrostedPreview::HEIGHT,
        preview.rgb().collect(),
    )
    .expect("fixed-size RGB field");
    let mut pixels = image::DynamicImage::ImageRgb8(rgb)
        .resize_exact(320, 200, image::imageops::FilterType::Triangle)
        .into_rgba8();
    // GPUI expects BGRA.
    pixels.pixels_mut().for_each(|p| p.0.swap(0, 2));
    Arc::new(RenderImage::new([image::Frame::new(pixels)]))
}

pub(crate) struct Cleanup(Option<PathBuf>);

impl Cleanup {
    pub(crate) fn start(profile: PathBuf) -> Self {
        let mut cleanup = Self(Some(profile.join("last_pictures")));
        cleanup.retry();
        if cleanup.0.is_some() {
            tracing::warn!("could not delete all old previews; will retry");
        }
        cleanup
    }

    pub(crate) fn retry(&mut self) {
        if let Some(dir) = &self.0
            && purge(dir).is_ok()
        {
            self.0 = None;
        }
    }
}

fn purge(dir: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if !meta.is_dir() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Never enumerate a junction or other reparse point.
        if meta.file_attributes() & 0x400 != 0 {
            return Ok(());
        }
    }
    let mut result = Ok(());
    for entry in fs::read_dir(dir)? {
        // A locked JPEG must not prevent removal of its neighbors.
        if let Err(error) = entry.and_then(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".jpg") || name.starts_with(".tmp") {
                fs::remove_file(entry.path())?;
            }
            Ok(())
        }) {
            result = Err(error);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_retries_without_reading_or_recreating_pictures() {
        let profile = tempfile::tempdir().unwrap();
        let start = || Cleanup::start(profile.path().to_owned());
        let dir = profile.path().join("last_pictures");
        assert!(start().0.is_none());
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        let blocked = dir.join("blocked.jpg");
        fs::create_dir(&blocked).unwrap();
        fs::write(dir.join("old.jpg"), b"old").unwrap();
        fs::write(dir.join(".tmp123456"), b"partial").unwrap();
        let mut pending = start();
        assert!(pending.0.is_some());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir(&blocked).unwrap();
        fs::write(&blocked, b"old").unwrap();
        pending.retry();
        assert!(!blocked.exists());
        fs::write(&blocked, b"stale").unwrap();
        assert!(start().0.is_none());
        assert!(!blocked.exists());
    }

    #[cfg(unix)]
    #[test]
    fn never_follows_a_redirected_cache() {
        let profile = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("photo.jpg");
        fs::write(&file, b"keep").unwrap();
        std::os::unix::fs::symlink(outside.path(), profile.path().join("last_pictures")).unwrap();
        Cleanup::start(profile.path().to_owned());
        assert!(file.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn a_sharing_violation_cannot_restore_a_picture() {
        use std::os::windows::fs::OpenOptionsExt;
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path().join("last_pictures");
        fs::create_dir(&dir).unwrap();
        let file = dir.join("locked.jpg");
        fs::write(&file, b"old").unwrap();
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&file)
            .unwrap();
        let mut cleanup = Cleanup::start(profile.path().to_owned());
        assert!(cleanup.0.is_some());
        drop(reader);
        cleanup.retry();
        assert!(!file.exists());
    }
}
