//! Recommended video bitrate calculation shared by Host and client.
//!
//! Computes a starting/reference bitrate in decimal Mbps using DeskPane's own
//! continuous bits-per-pixel-per-frame (`bppf`) model anchored at 1080p60 HEVC
//! 8-bit 4:2:0 (`0.16 bppf`, roughly half of the `0.3–0.5 bpp` quality
//! saturation ceiling documented in `deskpane-media-win::encode::EncoderConfig`),
//! with continuous spatial and temporal efficiency exponents and codec/chroma
//! multipliers chosen for real-time low-latency hardware encoders.
//!
//! In automatic mode this value is only the opening target and user-adjustable
//! starting reference; congestion control remains free to adapt upward or
//! downward without a fixed ceiling.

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

/// Reference operating point: 1920x1080 @ 60 fps HEVC 8-bit 4:2:0.
const REF_PIXELS: f64 = 1920.0 * 1080.0;
const REF_FPS: f64 = 60.0;

/// Starting bits per pixel per frame at the 1080p60 HEVC 8-bit 4:2:0 anchor
/// (~19.9 Mbps). Chosen from DeskPane's hardware encoder quality curve
/// (`encode/mod.rs` documents 0.3–0.5 bpp saturation; ~0.16 bpp gives clean
/// low-latency motion without over-shooting mid-range links at startup).
const BASE_BPPF_1080P60: f64 = 0.16;

/// Continuous spatial scaling exponent (`pixels ^ 0.96`). Higher resolutions
/// compress slightly better per pixel because large features span more blocks,
/// giving ~0.151 bpp at 4K60 (~75 Mbps) and slightly higher bpp below 1080p.
const SPATIAL_EXPONENT: f64 = 0.96;

/// Continuous temporal scaling exponent (`fps ^ 0.60`). Captures inter-frame
/// redundancy across the full 1–480 fps range in a single smooth curve: lower
/// frame rates retain more bits per frame for larger motion deltas, while high
/// frame rates scale sub-linearly as consecutive frames become more similar.
const TEMPORAL_EXPONENT: f64 = 0.60;

/// Codec efficiency multipliers relative to hardware HEVC (`1.0`).
/// H.264 uses `1.35x` (aligned with `encode/mod.rs`, where H.264 requires
/// substantially more bits than HEVC for equal perceptual quality); AV1 uses
/// `0.85x` for real-time low-latency presets.
fn codec_factor(codec: VideoCodec) -> f64 {
    match codec {
        VideoCodec::Hevc => 1.00,
        VideoCodec::H264 => 1.35,
        VideoCodec::Av1 => 0.85,
    }
}

/// 10-bit pipelines improve internal transform precision on gradients and add
/// modest bitrate overhead (~5%) at matched perceptual quality.
fn bit_depth_factor(ten_bit: bool) -> f64 {
    if ten_bit {
        1.05
    } else {
        1.00
    }
}

/// Full-resolution chroma (`4:4:4`) multiplier kept at `1.40x` (<= 1.5x):
/// desktop/Office scenes combine sharp text edges with large flat regions, so
/// HEVC 4:4:4 needs noticeably more bits than 4:2:0 without doubling startup
/// bandwidth on typical links.
fn chroma_factor(chroma: VideoChroma) -> f64 {
    match chroma {
        VideoChroma::Yuv420 => 1.00,
        VideoChroma::Yuv444 => 1.40,
    }
}

/// Computes the recommended bitrate in decimal Mbps, clamped to the protocol
/// `VideoPolicy::MIN..=VideoPolicy::MAX` range.
pub fn recommended_bitrate_mbps(input: RecommendedBitrateInput) -> u16 {
    let pixels = f64::from(input.width.max(1)) * f64::from(input.height.max(1));
    let fps = f64::from(input.fps.clamp(1, 480));
    let ref_mbps = (REF_PIXELS * REF_FPS * BASE_BPPF_1080P60) / 1_000_000.0;
    let raw = ref_mbps
        * (pixels / REF_PIXELS).powf(SPATIAL_EXPONENT)
        * (fps / REF_FPS).powf(TEMPORAL_EXPONENT)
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
    fn continuous_bppf_model_produces_expected_starting_bitrates() {
        assert_eq!(recommended_bitrate_mbps(hevc(1280, 720, 60)), 9);
        assert_eq!(recommended_bitrate_mbps(hevc(1920, 1080, 30)), 13);
        assert_eq!(recommended_bitrate_mbps(hevc(1920, 1080, 60)), 20);
        assert_eq!(recommended_bitrate_mbps(hevc(1920, 1080, 120)), 30);
        assert_eq!(recommended_bitrate_mbps(hevc(2560, 1440, 60)), 35);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 60)), 75);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 75)), 86);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 90)), 96);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 120)), 114);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 144)), 127);
        assert_eq!(recommended_bitrate_mbps(hevc(3840, 2160, 240)), 173);
        assert_eq!(recommended_bitrate_bps(hevc(3840, 2160, 60)), 75_000_000);
    }

    #[test]
    fn codec_ten_bit_and_chroma_scale_predictably_within_bounds() {
        let base_4k60 = hevc(3840, 2160, 60);
        let h264 = recommended_bitrate_mbps(RecommendedBitrateInput {
            codec: VideoCodec::H264,
            ..base_4k60
        });
        let av1 = recommended_bitrate_mbps(RecommendedBitrateInput {
            codec: VideoCodec::Av1,
            ..base_4k60
        });
        let ten_bit = recommended_bitrate_mbps(RecommendedBitrateInput {
            ten_bit: true,
            ..base_4k60
        });
        let chroma_444 = recommended_bitrate_mbps(RecommendedBitrateInput {
            chroma: VideoChroma::Yuv444,
            ..base_4k60
        });
        assert_eq!(h264, 102);
        assert_eq!(av1, 64);
        assert_eq!(ten_bit, 79);
        assert_eq!(chroma_444, 105);
        // 4:4:4 startup multiplier stays <= 1.5x over 4:2:0.
        assert!(f64::from(chroma_444) <= f64::from(recommended_bitrate_mbps(base_4k60)) * 1.5);
        // Combined 1080p60 H.264 10-bit 4:4:4 (~39.5 Mbps -> 40 Mbps).
        assert_eq!(
            recommended_bitrate_mbps(RecommendedBitrateInput::new(
                1920,
                1080,
                60,
                VideoCodec::H264,
                true,
                VideoChroma::Yuv444,
            )),
            40
        );
    }

    #[test]
    fn intermediate_resolutions_and_boundaries_stay_valid_and_monotonic() {
        // Ultrawide 3440x1440 sits smoothly between 1440p and 4K.
        let r_1440p = recommended_bitrate_mbps(hevc(2560, 1440, 60));
        let r_uw = recommended_bitrate_mbps(hevc(3440, 1440, 60));
        let r_4k = recommended_bitrate_mbps(hevc(3840, 2160, 60));
        assert!(r_1440p < r_uw && r_uw < r_4k, "{r_1440p} < {r_uw} < {r_4k}");

        // Higher resolution uses slightly fewer bits per pixel (spatial economy).
        let bpp_1080 =
            f64::from(recommended_bitrate_bps(hevc(1920, 1080, 60))) / (1920.0 * 1080.0 * 60.0);
        let bpp_4k =
            f64::from(recommended_bitrate_bps(hevc(3840, 2160, 60))) / (3840.0 * 2160.0 * 60.0);
        assert!(
            bpp_4k < bpp_1080,
            "bpp_4k={bpp_4k} should be < bpp_1080={bpp_1080}"
        );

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
