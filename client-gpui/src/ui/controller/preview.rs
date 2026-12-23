//! What the device page shows: one still picture per Host, also while its
//! desktop is open. It is taken when the Host comes online and when a session
//! ends, and shown only while the Host confirms that this device is paired.
//! Showing it never opens a connection or asks for a stream.
use super::{AppController, NativeBridge, PairedHostRecord, PixelBuffer};
use crate::model::{
    last_picture::LastPictureStore,
    online_snapshot::{OnlineSnapshots, Outcome},
};
use crate::transport::{
    client::shared_runtime,
    snapshot::{self, SnapshotError},
};
use gpui_kit::{App, Context, RenderImage};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub(super) struct LastPictures {
    store: LastPictureStore,
    /// Only the selected Host's picture is in memory.
    shown: Option<(String, Arc<RenderImage>, SystemTime)>,
    /// Replaced pictures, still in the image atlas of each window.
    replaced: Vec<Arc<RenderImage>>,
    online: OnlineSnapshots,
    /// Where the last check found each Host, if it speaks QUIC.
    routes: HashMap<String, String>,
}

impl LastPictures {
    pub(super) fn open(hosts: &[PairedHostRecord], withdrawn: BTreeSet<String>) -> Self {
        let dir = crate::platform::profile_dir().join("last_pictures");
        let mut store = LastPictureStore::new(dir, withdrawn);
        store.clean();
        store.retain(hosts.iter().map(|h| h.host_id.as_str()));
        Self {
            store,
            shown: None,
            replaced: Vec::new(),
            online: OnlineSnapshots::default(),
            routes: HashMap::new(),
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
    /// A capture card or camera of this computer, never a Host's stream.
    Local(PixelBuffer),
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
            self.pictures.online.restart(Instant::now());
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
        self.save_withdrawn_pictures();
        self.load_last_picture();
    }

    /// So that a picture that could not be deleted stays hidden next time.
    pub(super) fn save_withdrawn_pictures(&mut self) {
        let withdrawn = self.pictures.store.withdrawn();
        if self.prefs.withdrawn_pictures == *withdrawn {
            return;
        }
        let saved = self
            .prefs_store
            .update(&mut self.prefs, |prefs| prefs.withdrawn_pictures = withdrawn.clone());
        if let Err(error) = saved {
            tracing::warn!(%error, "could not save which pictures are withdrawn");
        }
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
            Ok(()) => {
                self.pictures.online.satisfied(&host_id, Instant::now());
                if self.selected_host_id.as_ref() == Some(&host_id) {
                    self.load_last_picture();
                }
            }
            // The text of the error may name a folder of this user.
            Err(error) => tracing::warn!(kind = ?error.kind(), "could not keep the last picture"),
        }
    }

    /// May be repeated: only the first time after `host_offline` counts.
    pub(in crate::ui) fn host_online(&mut self, host_id: &str, route: Option<String>) {
        if let Some(route) = route {
            self.pictures.routes.insert(host_id.to_owned(), route);
        }
        self.pictures.online.online(host_id, Instant::now());
    }

    pub(in crate::ui) fn host_offline(&mut self, host_id: &str) {
        self.pictures.online.offline(host_id);
        self.pictures.routes.remove(host_id);
    }

    pub(in crate::ui) fn host_uncertain(&mut self, host_id: &str) {
        self.pictures.online.uncertain(host_id);
    }

    /// It has just answered, so it is online.
    pub(super) fn host_paired(&mut self, host_id: &str, cx: &mut Context<Self>) {
        self.pictures.online.renew(host_id, Instant::now());
        self.pictures.online.confirm(host_id, SystemTime::now());
        // Pairing has just used the saved address.
        self.pictures.routes.remove(host_id);
        self.take_snapshots(cx);
    }

    /// A device that lost its access keeps no picture of the desktop.
    pub(super) fn pairing_revoked(&mut self, host_id: &str) {
        self.pictures.online.revoke(host_id);
        self.forget_last_picture(host_id);
    }

    /// Asks every Host that is due. A session keeps its own picture at its end.
    pub(in crate::ui) fn take_snapshots(&mut self, cx: &mut Context<Self>) {
        self.pictures.store.clean();
        self.save_withdrawn_pictures();
        if let Some(host_id) = self.session_host().map(|h| h.host_id.clone())
            && self.is_host_connected_for(&host_id)
        {
            self.pictures.online.confirm(&host_id, SystemTime::now());
        }
        if self.prefs.skip_last_picture {
            return;
        }
        for host_id in self.pictures.online.due(Instant::now()) {
            if self.is_host_connected_for(&host_id) || self.is_host_connecting_for(&host_id) {
                continue;
            }
            let Some(record) = self.store_data.hosts.iter().find(|h| h.host_id == host_id) else {
                self.host_offline(&host_id);
                continue;
            };
            let mut record = record.clone();
            if let Some(route) = self.pictures.routes.get(&host_id) {
                // The key stays pinned, whatever was announced.
                record.address.clone_from(route);
            }
            let Some(request) = self.pictures.online.ask(&host_id) else {
                continue;
            };
            let answer = shared_runtime().spawn(snapshot::fetch(
                self.host_client.transport(),
                record,
                self.store_data.client_id.clone(),
                self.store_data.client_name.clone(),
            ));
            cx.spawn(async move |this, cx| {
                let answer = answer.await.unwrap_or(Err(SnapshotError::Unreachable));
                let _ = this.update(cx, |ctrl, cx| {
                    ctrl.snapshot_arrived(&host_id, request, answer);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn snapshot_arrived(&mut self, host_id: &str, request: u64, answer: Result<Vec<u8>, SnapshotError>) {
        let outcome = match &answer {
            Ok(_) => Outcome::Taken,
            Err(SnapshotError::Unsupported | SnapshotError::Revoked) => Outcome::Unsupported,
            Err(_) => Outcome::Failed,
        };
        if !self.pictures.online.answered(host_id, request, outcome, Instant::now()) {
            return;
        }
        match answer {
            Ok(_) | Err(SnapshotError::Unavailable) => {
                self.pictures.online.confirm(host_id, SystemTime::now());
            }
            Err(SnapshotError::Denied) => self.pictures.online.deny(host_id),
            // An earlier confirmation runs out by itself.
            Err(_) => {}
        }
        match answer {
            Ok(jpeg) => match self.pictures.store.save_jpeg(host_id, &jpeg) {
                Ok(()) if self.selected_host_id.as_deref() == Some(host_id) => self.load_last_picture(),
                Ok(()) => {}
                Err(error) => tracing::warn!(kind = ?error.kind(), "could not keep a desktop snapshot"),
            },
            Err(SnapshotError::Revoked) => self.pairing_revoked(host_id),
            // The file from before stays, with its own time.
            Err(reason) => tracing::debug!(?reason, "no desktop snapshot"),
        }
    }

    pub(in crate::ui) fn home_picture(&self) -> Option<HomePicture> {
        if self.selected_is_live()
            && !self.is_session_open()
            && !self.network_video_active()
            && let Some(frame) = &self.current_frame
        {
            return Some(HomePicture::Local(frame.pixel_buffer.clone()));
        }
        let (host, image, at) = self.pictures.shown.as_ref()?;
        if self.selected_host_id.as_ref() != Some(host) || !self.may_show_picture() {
            return None;
        }
        let at = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        Some(HomePicture::Last(image.clone(), at))
    }

    /// Whether the selected Host confirms that this device is paired, in a
    /// session or just now without one. Changes with time.
    pub(in crate::ui) fn may_show_picture(&self) -> bool {
        self.selected_host_id.as_ref().is_some_and(|id| {
            self.is_host_connected_for(id) || self.pictures.online.permitted(id, SystemTime::now())
        })
    }

    /// There is a picture, but it may not be shown now.
    pub(in crate::ui) fn withholds_picture(&self) -> bool {
        self.pictures.shown.is_some() && !self.may_show_picture()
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
