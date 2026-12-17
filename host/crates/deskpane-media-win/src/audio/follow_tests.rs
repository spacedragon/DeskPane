//! All samples stay in memory. No render or capture device is opened.
use super::*;
use crate::audio::{
    AudioCaptureBackend, AudioCaptureConfig, AudioCaptureError, CapturedAudioChunk,
};
use mousiki::{Channels, Decoder};
use std::{cell::Cell, sync::atomic::AtomicUsize, time::Duration};

struct Fake {
    read: Box<dyn FnMut() -> Result<CapturedAudioChunk, AudioCaptureError> + Send>,
    changed: bool,
    live: Arc<AtomicBool>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

impl AudioCaptureBackend for Fake {
    fn device_name(&self) -> &str {
        "same friendly name"
    }
    fn sample_rate(&self) -> u32 {
        48_000
    }
    fn channels(&self) -> u8 {
        2
    }
    fn now_qpc_us(&self) -> u64 {
        0
    }
    fn format_changed(&self) -> Result<bool, AudioCaptureError> {
        Ok(self.changed)
    }
    fn capture_chunk(&mut self, _: u32) -> Result<Option<CapturedAudioChunk>, AudioCaptureError> {
        (self.read)().map(Some)
    }
}

fn synthetic(amplitude: f32, frames: usize) -> CapturedAudioChunk {
    CapturedAudioChunk {
        samples_interleaved: (0..frames)
            .flat_map(|i| {
                let wave = amplitude * (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin();
                [wave, wave]
            })
            .collect(),
        frame_count: frames,
        capture_ts_us: 110_000,
        is_silent: false,
    }
}

#[test]
fn user_default_wins_at_start_and_switches_while_old_device_is_valid() {
    let live = Arc::new(AtomicBool::new(false));
    let selection = Arc::new(AtomicUsize::new(0));
    let routes = ["PHL", "USB"];
    let mut opened = Vec::new();
    let mut starts = 0;
    let mut packets = Vec::new();
    follow_endpoint(
        &AudioCaptureConfig::default(),
        &AtomicBool::new(false),
        &mut || Some(Arc::from(routes[selection.load(Ordering::Acquire)])),
        |id| {
            // The simulated SYSTEM default "Steam" must never be consulted.
            assert!(routes.contains(&id));
            assert!(!live.swap(true, Ordering::AcqRel));
            opened.push(id.to_owned());
            assert!(opened.len() <= 2);
            let selection = selection.clone();
            let mut reads = 0;
            Ok(Fake {
                live: live.clone(),
                changed: false,
                read: Box::new(move || {
                    reads += 1;
                    match (selection.load(Ordering::Acquire), reads) {
                        (0, 1) => Ok(synthetic(0.25, 2400)),
                        (0, 2) => Ok(synthetic(0.25, 2520)), // leave half a packet pending
                        (0, 3) => {
                            selection.store(1, Ordering::Release);
                            Ok(synthetic(1.0, 480)) // stale read racing a switch
                        }
                        (1, 1) => Ok(synthetic(0.65, 4800)),
                        _ => panic!("missed device change"),
                    }
                }),
            })
        },
        &mut |event| {
            match event {
                AudioPipelineEvent::Started { .. } => starts += 1,
                AudioPipelineEvent::Frame(packet) => packets.push(packet),
                _ => panic!("unexpected stream termination"),
            }
            packets.len() < 40
        },
    )
    .unwrap();
    assert_eq!(opened, routes);
    assert_eq!(starts, 2);
    assert!(!live.load(Ordering::Acquire));
    let mut decoder = Decoder::new(48_000, Channels::Stereo).unwrap();
    assert_eq!(packets.len(), 40);
    for (segment, amp) in packets.chunks(20).zip([0.25, 0.65]) {
        let mut pcm = [0.0; 480];
        let mut peak = 0.0f32;
        for (i, packet) in segment.iter().enumerate() {
            assert!((packet.input_peak_linear - amp).abs() < 0.001);
            assert_eq!(
                decoder
                    .decode_float(&packet.payload, &mut pcm, false)
                    .unwrap(),
                240
            );
            if i >= 5 {
                peak = pcm.iter().map(|s| s.abs()).fold(peak, f32::max);
            }
        }
        assert!(
            (peak - amp).abs() < 0.12,
            "decoded peak {peak}, expected {amp}"
        );
        eprintln!("20 x 5 ms in-memory Opus packets, input {amp}, decoded peak {peak:.3}");
    }
    // Fresh encoder and no partial PCM carried across the switch.
    let mut reference = crate::OpusAudioEncoder::new(Default::default()).unwrap();
    let mut expected = vec![];
    reference
        .push_interleaved_pcm(
            &synthetic(0.65, 4800).samples_interleaved,
            110_000,
            &mut expected,
        )
        .unwrap();
    assert_eq!(packets[20].payload, expected[0].payload);
}

#[test]
fn missing_device_open_failure_invalidation_and_format_change_recover_in_place() {
    let live = Arc::new(AtomicBool::new(false));
    let mut attempts = 0;
    let mut starts = 0;
    let missing = Cell::new(true);
    follow_endpoint(
        &AudioCaptureConfig::default(),
        &AtomicBool::new(false),
        &mut || (!missing.replace(false)).then(|| Arc::from("one-id")),
        |_| {
            attempts += 1;
            if attempts == 1 {
                return Err(AudioCaptureError::DeviceNotFound("unplugged".into()));
            }
            assert!(!live.swap(true, Ordering::AcqRel));
            let n = attempts;
            assert!(n <= 4);
            Ok(Fake {
                live: live.clone(),
                changed: n == 3,
                read: Box::new(move || match n {
                    2 => Err(AudioCaptureError::DeviceInvalidated("unplugged".into())),
                    3 => {
                        std::thread::sleep(Duration::from_millis(1010));
                        Ok(synthetic(0.25, 120))
                    }
                    _ => Ok(synthetic(0.5, 240)),
                }),
            })
        },
        &mut |event| match event {
            AudioPipelineEvent::Started { .. } => {
                starts += 1;
                true
            }
            AudioPipelineEvent::Frame(packet) => {
                assert!(packet.input_peak_linear > 0.49);
                false
            }
            _ => panic!("transient endpoint loss stopped audio"),
        },
    )
    .unwrap();
    assert_eq!((attempts, starts), (4, 3));
}
