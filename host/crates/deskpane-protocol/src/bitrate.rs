//! Recommended video bitrate calculation shared by Host and client.
//!
//! Computes a starting/reference bitrate in decimal Mbps from stream resolution,
//! frame rate, codec, bit depth, and chroma subsampling. In automatic mode this
//! serves as the initial target and user-adjustable reference while congestion
//! control remains free to adapt upward or downward without a fixed cap.

use crate::messages::{VideoChroma, VideoCodec, VideoPolicy};

/// Stream parameters used to compute a recommended starting bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecommendedBitrateInput {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub ten_bit: bool,
    pub chroma: VideoChroma,
}

impl RecommendedBitrateInput {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        codec: VideoCodec,
        ten_bit: bool,
        chroma: VideoChroma,
    ) -> Self {
        Self {
            width,
            height,
            fps,
            codec,
            ten_bit,
            chroma,
        }
    }
}

/// Resolution anchors `(pixels, mbps_at_30fps_hevc_8bit_420)`.
const RESOLUTION_ANCHORS: [(f64, f64); 6] = [
    (640.0 * 360.0, 1.0),
    (854.0 * 480.0, 2.0),
    (1280.0 * 720.0, 5.0),
    (1920.0 * 1080.0, 10.0),
    (2560.0 * 1440.0, 20.0),
    (3840.0 * 2160.0, 40.0),
];

fn resolution_factor(width: u32, height: u32) -> f64 {
    let pixels = f64::from(width.max(1)) * f64::from(height.max(1));
    let (min_px, min_val) = RESOLUTION_ANCHORS[0];
    if pixels <= min_px {
        return min_val * (pixels / min_px);
    }
    for window in RESOLUTION_ANCHORS.windows(2) {
        let (p0, v0) = window[0];
        let (p1, v1) = window[1];
        if pixels <= p1 {
            let t = (pixels - p0) / (p1 - p0);
            return v0 + t * (v1 - v0);
        }
    }
    let (max_px, max_val) = RESOLUTION_ANCHORS[RESOLUTION_ANCHORS.len() - 1];
    max_val * (pixels / max_px)
}

/// Frame-rate multiplier relative to 30 fps.
///
/// Grows linearly up to 60 fps (`2.0x`), then sub-linearly with `sqrt(fps / 60)`
/// because inter-frame redundancy increases at high refresh rates.
fn fps_factor(fps: u32) -> f64 {
    let clamped = f64::from(fps.clamp(1, 480));
    if clamped <= 60.0 {
        clamped / 30.0
    } else {
        2.0 * (clamped / 60.0).sqrt()
    }
}

fn codec_factor(codec: VideoCodec) -> f64 {
    match codec {
        VideoCodec::Hevc => 1.0,
        VideoCodec::H264 => 1.25,
        VideoCodec::Av1 => 0.85,
    }
}

fn bit_depth_factor(ten_bit: bool) -> f64 {
    if ten_bit {
        1.10
    } else {
        1.0
    }
}

fn chroma_factor(chroma: VideoChroma) -> f64 {
    match chroma {
        VideoChroma::Yuv420 => 1.0,
        VideoChroma::Yuv444 => 2.0,
    }
}

/// Computes the recommended bitrate in decimal Mbps, clamped to the protocol
/// `VideoPolicy::MIN..=VideoPolicy::MAX` range.
pub fn recommended_bitrate_mbps(input: RecommendedBitrateInput) -> u16 {
    let raw = resolution_factor(input.width, input.height)
        * fps_factor(input.fps)
        * codec_factor(input.codec)
        * bit_depth_factor(input.ten_bit)
        * chroma_factor(input.chroma);
    raw.round()
        .clamp(f64::from(VideoPolicy::MIN), f64::from(VideoPolicy::MAX)) as u16
}

/// Computes the recommended bitrate in bits per second (decimal Mbps).
pub fn recommended_bitrate_bps(input: RecommendedBitrateInput) -> u32 {
    u32::from(recommended_bitrate_mbps(input)) * 1_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hevc(width: u32, height: u32, fps: u32) -> RecommendedBitrateInput {
        RecommendedBitrateInput::new(
            width,
            height,
            fps,
            VideoCodec::Hevc,
            false,
            VideoChroma::Yuv420,
        )
    }

    #[test]
    fn standard_profiles_match_expected_recommendations() {
        assert_eq!(recommended_bitrate_mbps(hevc(1280, 720, 60)), 10);
        assert_eq!(recommended_bitrate_mbps(hevc(1920, 1080, 60)), 20);
        assert_eq!(recommended_bitrate_mbps(hevc(2560, 1440, 60)), 40);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 60)), 80);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 75)), 89);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 90)), 98);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 120)), 113);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 144)), 124);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 240)), 160);
        assert_eq!(recommended_bitrate_bps(hevc(3840, 2160, 60)), 80_000_000);
    }

    #[test]
    fn codec_ten_bit_and_chroma_scale_predictably() {
        let base_4k60 = hevc(3840, 2160, 60);
        assert_eq!(
            recommended_bitrate_mbps(RecommendedBitrateInput {
                codec: VideoCodec::H264,
                ..base_4k60
            }),
            100
        );
        assert_eq!(
            recommended_bitrate_mbps(RecommendedBitrateInput {
                codec: VideoCodec::Av1,
                ..base_4k60
            }),
            68
        );
        assert_eq!(
            recommended_bitrate_mbps(RecommendedBitrateInput {
                ten_bit: true,
                ..base_4k60
            }),
            88
        );
        assert_eq!(
            recommended_bitrate_mbps(RecommendedBitrateInput {
                chroma: VideoChroma::Yuv444,
                ..base_4k60
            }),
            160
        );
        // Combined 1080p60 H.264 10-bit 4:4:4: 10 * 2 * 1.25 * 1.1 * 2 = 55 Mbps.
        assert_eq!(
            recommended_bitrate_mbps(RecommendedBitrateInput::new(
                1920,
                1080,
                60,
                VideoCodec::H264,
                true,
                VideoChroma::Yuv444,
            )),
            55
        );
    }

    #[test]
    fn intermediate_resolutions_and_boundaries_stay_valid_and_monotonic() {
        // Ultrawide 3440x1440 sits smoothly between 1440p and 4K.
        let r_1440p = recommended_bitrate_mbps(hevc(2560, 1440, 60));
        let r_uw = recommended_bitrate_mbps(hevc(3440, 1440, 60));
        let r_4k = recommended_bitrate_mbps(hevc(3840, 2160, 60));
        assert!(r_1440p < r_uw && r_uw < r_4k, "{r_1440p} < {r_uw} < {r_4k}");

        // Zero / tiny inputs clamp safely to VideoPolicy::MIN without panicking.
        assert_eq!(recommended_bitrate_mbps(hevc(0, 0, 0)), VideoPolicy::MIN);
        assert_eq!(
            recommended_bitrate_mbps(hevc(320, 180, 15)),
            VideoPolicy::MIN
        );
        assert_eq!(
            recommended_bitrate_mbps(hevc(1920, 1080, 1)),
            VideoPolicy::MIN
        );

        // Extreme inputs clamp safely to VideoPolicy::MAX without overflowing.
        assert_eq!(
            recommended_bitrate_mbps(RecommendedBitrateInput::new(
                7680,
                4320,
                10_000,
                VideoCodec::H264,
                true,
                VideoChroma::Yuv444,
            )),
            VideoPolicy::MAX
        );

        // Monotonic in FPS across common targets.
        let mut prev = 0;
        for fps in [15, 30, 45, 60, 75, 90, 120, 144, 165, 240, 360, 480] {
            let cur = recommended_bitrate_mbps(hevc(1920, 1080, fps));
            assert!(cur >= prev, "fps={fps} dropped {cur} < {prev}");
            prev = cur;
        }
    }
}
