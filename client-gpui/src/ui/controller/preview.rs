//! What the device page shows: the live picture of an open session, otherwise
//! the last picture of that Host's previous session. Showing it never opens a
//! connection or asks for a stream.
use super::{AppController, NativeBridge, PairedHostRecord, PixelBuffer};
use crate::model::last_picture::LastPictureStore;
use gpui_kit::{App, RenderImage};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) struct LastPictures {
    store: LastPictureStore,
    /// Only the selected Host's picture is in memory.
    shown: Option<(String, Arc<RenderImage>, SystemTime)>,
    /// Replaced pictures, still in the image atlas of each window.
    replaced: Vec<Arc<RenderImage>>,
}

impl LastPictures {
    pub(super) fn open(hosts: &[PairedHostRecord]) -> Self {
        let dir = crate::platform::profile_dir().join("last_pictures");
        let store = LastPictureStore::new(dir);
        store.retain(hosts.iter().map(|h| h.host_id.as_str()));
        Self {
            store,
            shown: None,
            replaced: Vec::new(),
        }
    }

    fn show(&mut self, host_id: Option<&str>) {
        self.replaced.extend(self.shown.take().map(|(_, image, _)| image));
        self.shown = host_id.and_then(|id| {
            let (picture, at) = self.store.load(id)?;
            let mut pixels = image::DynamicImage::ImageRgb8(picture).into_rgba8();
            // GPUI expects BGRA.
            pixels.pixels_mut().for_each(|p| p.0.swap(0, 2));
            Some((id.to_owned(), Arc::new(RenderImage::new([image::Frame::new(pixels)])), at))
        });
    }

    pub(super) fn release(&mut self, cx: &mut App) {
        for image in self.replaced.drain(..) {
            cx.drop_image(image, None);
        }
    }
}

pub(in crate::ui) enum HomePicture {
    Live(PixelBuffer),
    /// With the Unix time it was shown.
    Last(Arc<RenderImage>, i64),
}

impl AppController {
    pub(in crate::ui) fn keeps_last_picture(&self) -> bool {
        !self.prefs.skip_last_picture
    }

    pub(in crate::ui) fn set_keeps_last_picture(&mut self, keep: bool) -> std::io::Result<()> {
        self.prefs_store
            .update(&mut self.prefs, |prefs| prefs.skip_last_picture = !keep)?;
        if !keep {
            self.pictures.store.retain(std::iter::empty());
        }
        self.load_last_picture();
        Ok(())
    }

    pub(in crate::ui) fn release_main_window(&mut self, handle: gpui_kit::AnyWindowHandle) {
        if self.main_window == Some(handle) {
            self.main_window = None;
        }
    }

    pub(super) fn load_last_picture(&mut self) {
        let host = self.selected_host_id.as_deref();
        self.pictures.show(host.filter(|_| !self.prefs.skip_last_picture));
    }

    pub(super) fn forget_last_picture(&mut self, host_id: &str) {
        self.pictures.store.remove(host_id);
        self.load_last_picture();
    }

    /// Call while the session still runs. Anything the Host has not confirmed
    /// as its ordinary desktop, on screen here right now, is left out, and the
    /// picture kept before stays.
    pub(super) fn keep_last_picture(&mut self) {
        if self.prefs.skip_last_picture
            || !self.network_video_active()
            || !self.desktop_access.available
            || (self.desktop_access.input && (!self.host_control_enabled || self.input_controller.display_paused))
            || self.network_video_status_note.is_some()
        {
            return;
        }
        let Some(frame) = self.current_frame.as_ref() else {
            return;
        };
        if !self.stream.can_preview(frame.sequence) {
            return;
        }
        let Some(host_id) = self.session_host().map(|h| h.host_id.clone()) else {
            return;
        };
        if !self.is_host_connected_for(&host_id) {
            return;
        }
        let Some(picture) = NativeBridge::still(&frame.pixel_buffer) else {
            return;
        };
        match self.pictures.store.save(&host_id, &picture) {
            Ok(()) if self.selected_host_id.as_ref() == Some(&host_id) => self.load_last_picture(),
            Ok(()) => {}
            Err(error) => tracing::warn!(%error, "could not keep the last picture"),
        }
    }

    pub(in crate::ui) fn home_picture(&self) -> Option<HomePicture> {
        if self.selected_is_live()
            && let Some(frame) = &self.current_frame
        {
            return Some(HomePicture::Live(frame.pixel_buffer.clone()));
        }
        let (host, image, at) = self.pictures.shown.as_ref()?;
        if self.selected_host_id.as_ref() != Some(host) {
            return None;
        }
        let at = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        Some(HomePicture::Last(image.clone(), at))
    }

    /// Whether the desktop of the selected Host was ever entered from here.
    pub(in crate::ui) fn selected_was_opened(&self) -> bool {
        self.session_history
            .iter()
            .any(|entry| Some(&entry.host_id) == self.selected_host_id.as_ref())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use objc2_core_foundation::CFRetained;
    use objc2_core_video::*;
    use std::ptr::{self, NonNull};

    #[test]
    fn a_still_is_independent_of_the_decoder_surface() {
        let mut raw = ptr::null_mut();
        // Synthetic allocation only. No device, permissions or decoder required.
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                1920,
                1080,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                None,
                NonNull::from(&mut raw),
            )
        };
        assert_eq!(status, kCVReturnSuccess);
        let source = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };
        unsafe {
            CVPixelBufferLockBaseAddress(&source, CVPixelBufferLockFlags::empty());
            for (plane, value) in [(0, 235), (1, 128)] {
                CVPixelBufferGetBaseAddressOfPlane(&source, plane).cast::<u8>().write_bytes(
                    value,
                    CVPixelBufferGetBytesPerRowOfPlane(&source, plane)
                        * CVPixelBufferGetHeightOfPlane(&source, plane),
                );
            }
            CVPixelBufferUnlockBaseAddress(&source, CVPixelBufferLockFlags::empty());
        }
        let still = NativeBridge::still(&source).unwrap();
        drop(source);
        assert_eq!(still.dimensions(), (960, 540));
        assert!(still.pixels().all(|p| p.0 == [235; 3]));
    }
}
