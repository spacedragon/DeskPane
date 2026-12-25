//! What the bridge uses instead of devices in unit tests. A test that drives
//! the real controller constructs a real `NativeBridge`; with these it never
//! lists, opens or plays on an audio device and never probes the video
//! decoders of this computer. They only count, so a test can tell that its
//! path reached them.

use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    mpsc,
};

use deskpane_protocol::VideoCodec;

use super::AudioDeviceInfo;
use crate::bridge::playout::{Backend, Shared};

static DEVICE_LISTS: AtomicUsize = AtomicUsize::new(0);
static RENDERS: AtomicUsize = AtomicUsize::new(0);
static CODEC_PROBES: AtomicUsize = AtomicUsize::new(0);

/// Output with no devices at all.
pub struct NoAudioDevice;

impl Backend for NoAudioDevice {
    fn devices() -> Result<(Vec<AudioDeviceInfo>, Option<String>), String> {
        DEVICE_LISTS.fetch_add(1, SeqCst);
        Ok((Vec::new(), None))
    }

    /// Plays nothing until told to stop.
    fn render(_: &Shared, stopped: &mpsc::Receiver<()>) {
        RENDERS.fetch_add(1, SeqCst);
        let _ = stopped.recv();
    }
}

/// What a computer with both decoders would offer.
pub fn codecs() -> Vec<VideoCodec> {
    CODEC_PROBES.fetch_add(1, SeqCst);
    vec![VideoCodec::Hevc, VideoCodec::H264]
}

/// Audio device lists, playbacks and codec probes in this process.
pub fn counts() -> (usize, usize, usize) {
    (DEVICE_LISTS.load(SeqCst), RENDERS.load(SeqCst), CODEC_PROBES.load(SeqCst))
}
