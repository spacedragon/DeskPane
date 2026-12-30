//! Only the Host may create a remote preview. Clear remote pixels belong exclusively
//! to the session window. VideoHealth is asynchronous and cannot prove that
//! the selected frame is safe, even when an older Host says "ordinary".
use super::{AppController, NETWORK_VIDEO_DEVICE_ID, PixelBuffer, VideoSourceRouter};

use deskpane_protocol::FrostedPreview;
use gpui_kit::{App, RenderImage};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Preview {
    shown: Option<(u64, Arc<RenderImage>)>,
    retired: Option<Arc<RenderImage>>,
    // A protected desktop invalidates the last authorized frame even when
    // the producer resumes with the same epoch.
    last_frame: Option<(u64, u32, u16)>,
    needs_fresh_frame: bool,
}

impl Preview {
    pub(super) fn clear(&mut self) {
        if let Some((_, image)) = self.shown.take() {
            self.retired = Some(image);
        }
    }

    pub(super) fn protect(&mut self) {
        self.needs_fresh_frame = true;
        self.clear();
    }

    pub(super) fn show(&mut self, field: FrostedPreview, session: u64, epoch: u32, seq: u16) {
        if let Some((old_session, old_epoch, old_seq)) = self.last_frame
            && session == old_session && epoch == old_epoch
        {
            // A static desktop can repeat a report. After protection it
            // must advance at least once, including across sequence wrap.
            let advance = seq.wrapping_sub(old_seq);
            if advance >= 0x8000 || (advance == 0 && self.needs_fresh_frame) {
                return;
            }
        }
        self.needs_fresh_frame = false;
        self.last_frame = Some((session, epoch, seq));
        self.shown = Some((session, crate::model::last_picture::render(&field)));
    }

    /// Returns whether an image was dropped. The device page must then be drawn
    /// again at once, for privacy and because it can no longer use the image.
    fn drop_retired(&mut self, cx: &mut App) -> bool {
        let Some(image) = self.retired.take() else {
            return false;
        };
        cx.drop_image(image, None);
        true
    }
}

impl AppController {
    pub(in crate::ui) fn keeps_last_picture(&self) -> bool {
        !self.prefs.skip_last_picture && !self.prefs_store.previews_blocked()
    }

    pub(in crate::ui) fn set_keeps_last_picture(&mut self, keep: bool) -> std::io::Result<()> {
        let read = self.prepare_preferences();
        if !keep {
            // Hide immediately even if the preference cannot be persisted.
            self.preview.clear();
            self.previews.restart(std::time::Instant::now());
            self.desktop_access.frosted_preview = false;
            self.prefs.skip_last_picture = true;
        }
        let result = read.and_then(|_| self.prefs_store
            .update(&mut self.prefs, |prefs| prefs.skip_last_picture = !keep));
        if keep {
            result?;
            self.prefs_store.clear_preview_marker()
        } else {
            if result.is_err() {
                self.prefs_store.defer_preview_opt_out();
            }
            result
        }
    }

    pub(super) fn preview_permitted(&self, session: u64) -> bool {
        self.keeps_last_picture()
            && self.desktop_access.available
            && self.desktop_access.frosted_preview
            && self.host_control_enabled
            && self.input_controller.video_signal_active
            && !self.input_controller.display_paused
            && self.is_session_open()
            && self.host_client.is_current_session(session)
            && self
                .session_host()
                .is_some_and(|host| {
                    self.is_host_connected_for(&host.host_id)
                        && self.legacy_preview(host)
                        && self.previews.session.as_ref().is_some_and(|s| s.same_pairing(&host.effective_pairing(&self.store_data.client_id)))
                })
            && self.network_video_active()
            && self.network_video_status_note.is_none()
            && self.stream.permits_preview()
    }

    #[must_use]
    pub(super) fn prune_preview(&mut self, cx: &mut App) -> bool {
        if self
            .preview
            .shown
            .as_ref()
            .is_some_and(|(session, _)| !self.preview_permitted(*session))
        {
            self.preview.clear();
        }
        self.preview.drop_retired(cx) | self.previews.drop_retired(cx)
    }

    pub(in crate::ui) fn remote_preview(&self) -> Option<Arc<RenderImage>> {
        let (session, image) = self.preview.shown.as_ref()?;
        (self.selected_is_live() && self.preview_permitted(*session)).then(|| image.clone())
    }

    pub(in crate::ui) fn release_main_window(&mut self, handle: gpui_kit::AnyWindowHandle) {
        if self.main_window == Some(handle) {
            self.main_window = None;
            // The dialog went with the window. As after "Cancel", a late answer
            // must not open a desktop while only the tray is left.
            self.leave_dialog();
        }
    }

    pub(in crate::ui) fn local_preview(&self) -> Option<PixelBuffer> {
        let frame = self.current_frame.as_ref()?;
        (self.selected_is_live() && local_source(&self.video_router, frame.sequence))
            .then(|| frame.pixel_buffer.clone())
    }
}

// Check both ends of the handoff. A decoder callback can outlive its route,
// and switching to network video can leave a local frame in the display slot.
fn local_source(router: &VideoSourceRouter, sequence: u64) -> bool {
    sequence >> 63 == 0
        && !router.network_video_active
        && router
            .active_video_device_id
            .as_deref()
            .is_some_and(|id| id != NETWORK_VIDEO_DEVICE_ID)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::state::VideoSourcePreference;

    #[test]
    fn a_withdrawn_preview_asks_for_one_immediate_draw() {
        let app = gpui_kit::TestAppContext::single();
        let mut preview = Preview::default();
        app.update(|cx| {
            preview.clear();
            assert!(!preview.drop_retired(cx));
            let image = RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1, 1))]);
            preview.shown = Some((1, Arc::new(image)));
            assert!(!preview.drop_retired(cx));
            preview.clear();
            assert!(preview.drop_retired(cx));
            assert!(!preview.drop_retired(cx));
        });
    }

    #[test]
    fn late_network_frames_never_become_local_previews() {
        let mut router = VideoSourceRouter::new(
            VideoSourcePreference::NetworkIroh,
            None,
            true,
            &[("card", true, false)],
        );
        let old = (1u64 << 63) | (9 << 16) | 10;
        let new = (1u64 << 63) | (10 << 16) | 1;
        for active in [false, true, false, true] {
            router.network_video_active = active;
            assert!(!local_source(&router, old));
            assert!(!local_source(&router, new));
            assert!(!local_source(&router, 10));
        }
        router.on_host_disconnected();
        router.select_local_device("card");
        assert!(!local_source(&router, old));
        assert!(!local_source(&router, new | (1 << 62)));
        assert!(local_source(&router, 11));
        router.active_video_device_id = None;
        assert!(!local_source(&router, 11));
    }
}
