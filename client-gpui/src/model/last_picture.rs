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

// Decode the actual control message, not an image blurred by the UI.
// The optional output is a synthetic comparison for manual inspection.
#[test]
fn preview_wire_omits_text_icons_and_metadata_but_keeps_layout() {
    use deskpane_protocol::{MessageBody, VideoHealth, WireMessage, decode_frame, encode_frame};
    use image::{Rgb, RgbImage};
    let mut source = RgbImage::from_fn(800, 500, |x, y| {
        Rgb(match (x, y) {
            (_, 0..60) => [26, 39, 68],
            (0..=175, _) => [59, 82, 176],
            (176..490, _) => [237, 242, 248],
            (_, 60..300) => [232, 120, 70],
            _ => [18, 164, 129],
        })
    });
    let frost = |img: &RgbImage| {
        let mut bgra = image::DynamicImage::ImageRgb8(img.clone()).into_rgba8();
        bgra.pixels_mut().for_each(|p| p.0.swap(0, 2));
        deskpane_host::preview::frost_bgra(800, 500, 3200, &bgra).unwrap()
    };
    let plain = frost(&source);
    // Synthetic "1234" in 10x14 type and a 20px checkerboard icon.
    for (i, glyph) in [
        [4, 12, 4, 4, 4, 4, 14],
        [14, 17, 1, 2, 4, 8, 31],
        [30, 1, 1, 14, 1, 1, 30],
        [2, 6, 10, 18, 31, 2, 2],
    ]
    .iter()
    .enumerate()
    {
        for y in 0..14 {
            for x in 0..10 {
                if glyph[y / 2] & (16 >> (x / 2)) != 0 {
                    source.put_pixel(246 + i as u32 * 14 + x, 175 + y as u32, Rgb([0; 3]));
                }
            }
        }
    }
    for y in 0..20 {
        for x in 0..20 {
            source.put_pixel(
                210 + x,
                172 + y,
                Rgb(if (x / 5 + y / 5) % 2 == 0 {
                    [0; 3]
                } else {
                    [255; 3]
                }),
            );
        }
    }
    let h = VideoHealth {
        ordinary: None,
        preview: Some(frost(&source)),
        epoch: 1,
        input_epoch: Some(2),
        latest: Some(3),
        repair: false,
        window: None,
    };
    let wire = encode_frame(&WireMessage::v1(MessageBody::VideoHealth(Box::new(h)))).unwrap();
    assert!(wire.len() < 512);
    let MessageBody::VideoHealth(health) = decode_frame(&wire).unwrap().body else {
        panic!()
    };
    let preview = health.preview.unwrap();
    let differences = preview
        .rgb()
        .zip(plain.rgb())
        .map(|(a, b)| a.abs_diff(b))
        .collect::<Vec<_>>();
    assert!(differences.iter().all(|&delta| delta <= 17));
    assert!(differences.iter().filter(|&&delta| delta != 0).count() < 32);
    let image = render(&preview);
    let pixels = image.as_bytes(0).unwrap();
    let decoded = RgbImage::from_fn(320, 200, |x, y| {
        let i = ((320 * y + x) * 4) as usize;
        Rgb([pixels[i + 2], pixels[i + 1], pixels[i]])
    });
    assert!(decoded.get_pixel(25, 125)[2] > 140);
    assert!(decoded.get_pixel(265, 75)[0] > 200);
    assert!(decoded.get_pixel(265, 170)[1] > 130);
    if let Some(dir) = std::env::var_os("DESKPANE_PREVIEW_TEST_DIR") {
        let comparison = RgbImage::from_fn(1600, 500, |x, y| {
            if x < 800 {
                *source.get_pixel(x, y)
            } else {
                *decoded.get_pixel((x - 800) * 2 / 5, y * 2 / 5)
            }
        });
        comparison
            .save(std::path::Path::new(&dir).join("synthetic.jpg"))
            .unwrap();
    }
}
