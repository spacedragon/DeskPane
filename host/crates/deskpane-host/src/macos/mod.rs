//! macOS desktop capture, encode, and input.
//!
//! ScreenCaptureKit and VideoToolbox stay behind the C functions in
//! `capture.m`. This module speaks the existing Host traits and does not
//! import `HostCapabilities`, so capability reports can call back in.

mod desktop;
mod ffi;
mod geometry;
mod keys;
mod media;
pub(crate) mod permissions;

pub(crate) use desktop::MacosDesktop;
pub(crate) use media::{audio_provider, video_provider};

use std::sync::Arc;

use crate::audio_stream::AudioStreamProvider;
use crate::desktop::DesktopBackend;
use crate::video_stream::VideoStreamProvider;

type SessionProviders = (
    Option<Arc<dyn VideoStreamProvider>>,
    Option<Arc<dyn AudioStreamProvider>>,
);

/// Keeps a provider that a test installed on a simulated desktop.
/// A real desktop keeps capture and audio only while its own grants allow them.
pub(crate) fn session_media(
    desktop: &dyn DesktopBackend,
    video: Option<Arc<dyn VideoStreamProvider>>,
    audio: Option<Arc<dyn AudioStreamProvider>>,
) -> SessionProviders {
    if desktop.simulated() {
        return (video, audio);
    }
    match desktop.macos_capability() {
        Some(found) => {
            let (picture, sound) = media::providers();
            let capture = found.capture && video.is_some();
            (
                capture.then_some(picture),
                (capture && found.audio && audio.is_some()).then_some(sound),
            )
        }
        None => (video, audio),
    }
}
