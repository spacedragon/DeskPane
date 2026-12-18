//! A single short-lived, local copy. Standby never opens a connection or
//! sends a stream request, and never borrows the live network surface.
#[cfg(target_os = "macos")]
use super::NativeBridge;
use super::{AppController, DisplayInfo, HostLink, PairedHostRecord, PixelBuffer};
use std::time::{Duration, SystemTime};

const LIFETIME: Duration = Duration::from_secs(60);

/// A session may return its last picture only to the window that opened it.
/// Losing focus clears the current picture, closing also revokes pending writes.
pub(super) struct PreviewSlot<W, T> {
    owner: Option<W>,
    image: Option<T>,
}

impl<W: Copy + Eq, T> PreviewSlot<W, T> {
    pub(super) fn new() -> Self {
        Self {
            owner: None,
            image: None,
        }
    }

    pub(super) fn begin(&mut self, window: Option<W>) {
        self.owner = window;
        self.image = None;
    }

    pub(super) fn finish(&mut self, window: Option<W>, live: &[W], image: Option<T>) {
        self.image = self
            .owner
            .take()
            .filter(|owner| Some(*owner) == window && live.contains(owner))
            .and(image);
    }
}

pub(super) struct StandbyPreview {
    host: String,
    display: String,
    created: SystemTime,
    image: PixelBuffer,
}

#[cfg(any(target_os = "macos", test))]
fn clean_return(reason: &str) -> bool {
    matches!(
        reason,
        "return_to_main" | "hud_exit_desktop" | "cmd_w_close" | "session_window_closed"
    )
}

fn fresh(created: SystemTime, now: SystemTime) -> bool {
    // Include time spent asleep. Discard on clock rollback too.
    now.duration_since(created).is_ok_and(|age| age < LIFETIME)
}

fn matches_selection(
    host: &str,
    display: &str,
    selected: &PairedHostRecord,
    displays: &[DisplayInfo],
) -> bool {
    // Match display_label_for's fallback if the saved output was unplugged.
    let target = displays
        .iter()
        .find(|d| Some(d.id.as_str()) == selected.selected_display_id.as_deref())
        .or_else(|| displays.first());
    host == selected.host_id && target.is_some_and(|d| d.id == display)
}

impl AppController {
    pub(in crate::ui) fn clear_preview(&mut self) {
        self.standby_preview.image = None;
    }

    pub(in crate::ui) fn release_main_window(&mut self, handle: gpui_kit::AnyWindowHandle) {
        if self.main_window == Some(handle) {
            self.main_window = None;
            self.standby_preview.begin(None);
        }
    }

    pub(super) fn expire_preview(&mut self) {
        if self
            .standby_preview
            .image
            .as_ref()
            .is_some_and(|p| !fresh(p.created, SystemTime::now()))
        {
            self.clear_preview();
        }
    }

    pub(in crate::ui) fn network_preview_available(&self) -> bool {
        !self.is_session_open()
            && self.selected_is_live()
            && self.is_network_video_armed_standby()
            && matches!(self.host_link(), HostLink::Disconnected)
            && self.last_error_for_selected_host().is_none()
            && self.selected_host().is_some_and(|host| {
                !self
                    .cached_displays_by_host
                    .get(&host.host_id)
                    .is_some_and(Vec::is_empty)
            })
    }

    pub(in crate::ui) fn standby_image(&self) -> Option<PixelBuffer> {
        let preview = self.standby_preview.image.as_ref()?;
        if !self.network_preview_available() || !fresh(preview.created, SystemTime::now()) {
            return None;
        }
        let host = self.selected_host()?;
        matches_selection(
            &preview.host,
            &preview.display,
            host,
            self.displays_for(host),
        )
        .then(|| preview.image.clone())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn returning_preview(&mut self, reason: &str) -> Option<StandbyPreview> {
        if !clean_return(reason)
            || !self.selected_is_live()
            || !self.network_video_active()
            || !self.desktop_access.available
            || (self.desktop_access.input && !self.host_control_enabled)
            || self.network_video_status_note.is_some()
        {
            return None;
        }
        let frame = self.current_frame.as_ref()?;
        if !self.stream.can_preview(frame.sequence) {
            return None;
        }
        let host = self.session_host()?;
        let display = self.preview_display.as_ref()?;
        if !self.is_host_connected_for(&host.host_id)
            || self.selected_display_id.as_ref() != Some(display)
            || !matches_selection(&host.host_id, display, host, &self.remote_displays)
        {
            return None;
        }
        Some(StandbyPreview {
            host: host.host_id.clone(),
            display: display.clone(),
            image: NativeBridge::standby_thumbnail(&frame.pixel_buffer)?,
            created: SystemTime::now(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn returning_preview(&mut self, _reason: &str) -> Option<StandbyPreview> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn closing_the_main_window_revokes_pending_and_cached_pictures() {
        let mut slot = PreviewSlot::new();
        slot.begin(Some(1));
        slot.finish(Some(1), &[1], Some("first"));
        assert_eq!(slot.image, Some("first"));
        slot.begin(None);
        assert!(slot.image.is_none());

        slot.begin(Some(1));
        slot.begin(None); // Released while the session is still closing.
        slot.finish(Some(2), &[2], Some("late"));
        assert!(slot.image.is_none());

        for (current, live) in [(Some(2), vec![1, 2]), (Some(1), vec![]), (None, vec![])] {
            slot.begin(Some(1));
            slot.finish(current, &live, Some("stale"));
            assert!(slot.image.is_none());
        }
        slot.begin(Some(2));
        slot.finish(Some(2), &[2], Some("new"));
        assert_eq!(slot.image, Some("new"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn thumbnail_survives_release_of_the_original_surface() {
        use objc2_core_foundation::CFRetained;
        use objc2_core_video::{
            CVPixelBufferCreate, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVReturnSuccess,
        };
        use std::ptr::{self, NonNull};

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
        let thumb = NativeBridge::standby_thumbnail(&source).unwrap();
        drop(source);
        assert_eq!(CVPixelBufferGetWidth(&thumb), 480);
        assert_eq!(CVPixelBufferGetHeight(&thumb), 270);
    }

    #[test]
    fn only_an_explicit_return_can_leave_a_preview() {
        for reason in [
            "session_window_closed",
            "return_to_main",
            "cmd_w_close",
            "hud_exit_desktop",
        ] {
            assert!(clean_return(reason));
        }
        for reason in [
            "session_window_released",
            "unpair",
            "app_quit",
            "cancel_desktop",
            "desktop_connect_failed",
            "no_shared_display",
            "unexpected",
        ] {
            assert!(!clean_return(reason));
        }
    }

    #[test]
    fn sleep_timeout_and_clock_rollback_hide_the_preview() {
        let created = UNIX_EPOCH + LIFETIME;
        assert!(fresh(created, created));
        assert!(!fresh(created, created + LIFETIME));
        assert!(!fresh(created, UNIX_EPOCH));
    }

    #[test]
    fn a_preview_cannot_cross_hosts_or_displays() {
        let mut host = PairedHostRecord {
            host_id: "a".into(),
            host_name: "Test".into(),
            address: String::new(),
            port: 0,
            cert_fingerprint: String::new(),
            auth_token: String::new(),
            clipboard_enabled: false,
            selected_display_id: None,
        };
        let displays = ["one", "two"].map(|id| DisplayInfo {
            id: id.into(),
            name: id.into(),
            width: 800,
            height: 600,
            x: 0,
            y: 0,
            is_primary: id == "one",
            dpi_scale: 1.0,
        });
        assert!(matches_selection("a", "one", &host, &displays));
        assert!(!matches_selection("a", "two", &host, &displays));
        assert!(!matches_selection("b", "one", &host, &displays));
        host.selected_display_id = Some("two".into());
        assert!(matches_selection("a", "two", &host, &displays));
        assert!(!matches_selection("a", "one", &host, &displays));
        assert!(!matches_selection("a", "two", &host, &[]));
    }
}
