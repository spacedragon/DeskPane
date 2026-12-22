//! Native AMD encoder. It drives the AMF runtime of the graphics driver
//! directly instead of through Media Foundation, which hides the controls that
//! low latency streaming needs.
//!
//! The parameters follow the choices that Sunshine makes for AMF, see
//! `docs/analysis/amf-encoder-backend.md`. Everything else is DeskPane's own
//! contract: the live bitrate, one confirmed long-term reference, and a
//! quantizer floor for the single picture that shows a new scene.

use std::time::{Duration, Instant};

use deskpane_protocol::VideoCodec;

use super::{EncodeError, EncoderConfig};
use crate::ColorMatrix;

#[cfg(windows)]
mod ffi;
#[cfg(windows)]
mod session;

#[cfg(windows)]
pub(super) use session::wanted_for;
#[cfg(windows)]
pub(super) use session::AmfEncoder;

const AMD_VENDOR_ID: u32 = 0x1002;

/// Set to `1` to encode through Media Foundation on AMD graphics, too.
const FORCE_MFT_ENV: &str = "DESKPANE_FORCE_MFT";

/// Quantizer floor of a picture that cannot be predicted. At 4K it bounds the
/// picture to about 0.3 MB, where rate control alone lets through 2 to 7 MB.
const LIMITED_QP: i64 = 40;

/// After a failure in a running session, stay on Media Foundation this long.
/// The pipeline rebuilds the encoder after every error and would otherwise
/// repeat the failure forever.
const RETRY_AFTER: Duration = Duration::from_secs(600);

#[derive(Debug, Default)]
struct Failure(Option<Instant>);

impl Failure {
    fn blocks(&self, now: Instant) -> bool {
        self.0.is_some_and(|at| now.saturating_duration_since(at) < RETRY_AFTER)
    }
}

/// Whether to try AMF for a graphics adapter at all.
fn wanted(vendor_id: u32, force_mft: Option<&str>, failure: &Failure, now: Instant) -> bool {
    let force_mft = force_mft.unwrap_or_default().trim().to_ascii_lowercase();
    let forced = matches!(force_mft.as_str(), "1" | "true" | "yes" | "on");
    vendor_id == AMD_VENDOR_ID && !forced && !failure.blocks(now)
}

/// Value of an AMF property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Value {
    Bool(bool),
    Int64(i64),
    Size(i32, i32),
    Rate(u32, u32),
}

type Property = (&'static str, Value);

/// Names that differ between the two AMF components.
#[derive(Debug)]
struct Names {
    component: &'static str,
    target: &'static str,
    peak: &'static str,
    vbv: &'static str,
    min_qp_key: &'static str,
    min_qp_delta: &'static str,
    picture_type: &'static str,
    headers: &'static [&'static str],
    parameter_sets: &'static str,
    /// The session is useless without these.
    required: &'static [&'static str],
}

const HEVC: Names = Names {
    component: "AMFVideoEncoderHW_HEVC",
    target: "HevcTargetBitrate",
    peak: "HevcPeakBitrate",
    vbv: "HevcVBVBufferSize",
    min_qp_key: "HevcMinQP_I",
    min_qp_delta: "HevcMinQP_P",
    picture_type: "HevcForcePictureType",
    headers: &["HevcInsertHeader"],
    parameter_sets: "HevcExtraData",
    required: &[
        "HevcUsage",
        "HevcFrameSize",
        "HevcFrameRate",
        "HevcRateControlMethod",
        "HevcTargetBitrate",
        "HevcPeakBitrate",
        "HevcVBVBufferSize",
    ],
};

const H264: Names = Names {
    component: "AMFVideoEncoderVCE_AVC",
    target: "TargetBitrate",
    peak: "PeakBitrate",
    vbv: "VBVBufferSize",
    // H.264 has one floor for all picture types.
    min_qp_key: "MinQP",
    min_qp_delta: "MinQP",
    picture_type: "ForcePictureType",
    headers: &["InsertSPS", "InsertPPS"],
    parameter_sets: "ExtraData",
    required: &[
        "Usage",
        "FrameSize",
        "FrameRate",
        "RateControlMethod",
        "TargetBitrate",
        "PeakBitrate",
        "VBVBufferSize",
    ],
};

fn names(codec: VideoCodec) -> Result<&'static Names, EncodeError> {
    match codec {
        VideoCodec::Hevc => Ok(&HEVC),
        VideoCodec::H264 => Ok(&H264),
        VideoCodec::Av1 => Err(EncodeError::UnsupportedCodec(codec)),
    }
}

/// `..._PICTURE_TYPE_IDR` of both components.
const PICTURE_TYPE_IDR: i64 = 2;

/// How long one `QueryOutput` call may wait inside the driver.
const QUERY_TIMEOUT_MS: i64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usage {
    UltraLowLatency = 1,
    LowLatency = 2,
}

/// Properties to set before and after `Init`. The usage comes first because it
/// resets all others to its own defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    before: Vec<Property>,
    after: Vec<Property>,
}

impl Plan {
    fn new(config: &EncoderConfig, usage: Usage) -> Result<Self, EncodeError> {
        match config.codec {
            VideoCodec::Hevc => Ok(Self::hevc(config, usage)),
            VideoCodec::H264 => Ok(Self::h264(config, usage)),
            VideoCodec::Av1 => Err(EncodeError::UnsupportedCodec(config.codec)),
        }
    }

    fn hevc(config: &EncoderConfig, usage: Usage) -> Self {
        use Value::{Bool, Int64, Rate, Size};
        let bitrate = Int64(config.bitrate_bps.into());
        let color = Color::new(config.color_matrix);
        let slots = i64::from(config.recovery);
        Self {
            before: vec![
                ("HevcUsage", Int64(usage as i64)),
                ("HevcFrameSize", Size(config.width as i32, config.height as i32)),
                ("HevcFrameRate", Rate(config.fps.max(1), 1)),
                ("HevcProfile", Int64(1)), // Main
                ("HevcTier", Int64(1)),    // High
                ("HevcProfileLevel", Int64(hevc_level(config))),
                ("HevcQualityPreset", Int64(5)), // Balanced
                ("LowLatencyInternal", Bool(true)),
                ("HevcRateControlMethod", Int64(1)), // Latency constrained VBR
                ("HevcRateControlPreAnalysisEnable", Bool(false)),
                ("HevcEnablePreAnalysis", Bool(false)),
                ("HevcEnableVBAQ", Bool(true)),
                ("HevcVBVBufferSize", Int64(config.single_frame_vbv_bits().into())),
                ("HevcTargetBitrate", bitrate),
                ("HevcPeakBitrate", bitrate),
                ("HevcEnforceHRD", Bool(true)),
                ("HevcFillerDataEnable", Bool(false)),
                ("HevcGOPSPerIDR", Int64(1)),
                ("HevcGOPSize", Int64(gop(config))),
                ("HevcSlicesPerFrame", Int64(1)),
                ("HevcHeaderInsertionMode", Int64(2)), // With every IDR
                ("HevcDeBlockingFilter", Bool(false)), // True disables the filter
                ("HevcColorBitDepth", Int64(8)),
                ("HevcInputFullRangeColor", Bool(true)),
                ("HevcNominalRange", Int64(1)), // Full
                ("HevcInColorProfile", Int64(color.profile)),
                ("HevcInColorPrimaries", Int64(color.primaries)),
                ("HevcInColorTransferChar", Int64(color.transfer)),
                ("HevcInMatrixCoeff", Int64(color.matrix)),
                ("HevcOutColorProfile", Int64(color.profile)),
                ("HevcOutColorPrimaries", Int64(color.primaries)),
                ("HevcOutColorTransferChar", Int64(color.transfer)),
                ("HevcOutMatrixCoeff", Int64(color.matrix)),
                // AMF excludes intra refresh with long-term references.
                ("HevcIntraRefreshCTBsNumberPerSlot", Int64(0)),
                ("HevcMaxOfLTRFrames", Int64(slots)),
                ("HevcLTRMode", Int64(0)), // Drop references that are not requested
                ("HevcMaxNumRefFrames", Int64(1 + slots)),
                ("HevcQueryTimeout", Int64(QUERY_TIMEOUT_MS)),
            ],
            after: vec![("HevcRateControlSkipFrameEnable", Bool(false))],
        }
    }

    fn h264(config: &EncoderConfig, usage: Usage) -> Self {
        use Value::{Bool, Int64, Rate, Size};
        let bitrate = Int64(config.bitrate_bps.into());
        let color = Color::new(config.color_matrix);
        Self {
            before: vec![
                ("Usage", Int64(usage as i64)),
                ("FrameSize", Size(config.width as i32, config.height as i32)),
                ("FrameRate", Rate(config.fps.max(1), 1)),
                ("Profile", Int64(100)), // High
                ("ProfileLevel", Int64(h264_level(config))),
                ("QualityPreset", Int64(0)), // Balanced
                ("LowLatencyInternal", Bool(true)),
                ("RateControlMethod", Int64(3)), // Latency constrained VBR
                ("RateControlPreanalysisEnable", Int64(0)),
                ("EnablePreAnalysis", Bool(false)),
                ("EnableVBAQ", Bool(true)),
                ("VBVBufferSize", Int64(config.single_frame_vbv_bits().into())),
                ("TargetBitrate", bitrate),
                ("PeakBitrate", bitrate),
                ("MaxConsecutiveBPictures", Int64(0)),
                ("BPicturesPattern", Int64(0)),
                ("AdaptiveMiniGOP", Bool(false)),
                ("MaxOfLTRFrames", Int64(0)),
                ("MaxNumRefFrames", Int64(1)),
                ("ColorBitDepth", Int64(8)),
                ("InputFullRangeColor", Bool(true)),
                ("FullRangeColor", Bool(true)),
                ("InColorProfile", Int64(color.profile)),
                ("InColorPrimaries", Int64(color.primaries)),
                ("InColorTransferChar", Int64(color.transfer)),
                ("InMatrixCoeff", Int64(color.matrix)),
                ("OutColorProfile", Int64(color.profile)),
                ("OutColorPrimaries", Int64(color.primaries)),
                ("OutColorTransferChar", Int64(color.transfer)),
                ("OutMatrixCoeff", Int64(color.matrix)),
                ("QueryTimeout", Int64(QUERY_TIMEOUT_MS)),
            ],
            after: vec![
                ("EnforceHRD", Bool(true)),
                ("FillerDataEnable", Bool(false)),
                ("RateControlSkipFrameEnable", Bool(false)),
                ("IDRPeriod", Int64(gop(config))),
                ("IntraRefreshMBsNumberPerSlot", Int64(0)),
                ("DeBlockingFilter", Bool(true)),
                ("SlicesPerFrame", Int64(1)),
                ("CABACEnable", Int64(1)),
            ],
        }
    }
}

/// Same rule as `mft`: a client with recovery asks for keys, so spare it the
/// periodic ones.
fn gop(config: &EncoderConfig) -> i64 {
    let fps = config.delivered_fps;
    i64::from(if config.recovery {
        fps.saturating_mul(600).min(60_000)
    } else {
        fps.saturating_mul(10).max(300)
    })
}

/// Lowest level for the picture and frame rate, from the same table that
/// `EncoderConfig::max_bitrate_bps` takes the High tier ceiling from.
fn hevc_level(config: &EncoderConfig) -> i64 {
    let picture = u64::from(config.width) * u64::from(config.height);
    let rate = picture * u64::from(config.delivered_fps.max(config.fps));
    match (picture, rate) {
        (..=2_228_224, ..=66_846_720) => 120,
        (..=2_228_224, ..=133_693_440) => 123,
        (..=8_912_896, ..=267_386_880) => 150,
        (..=8_912_896, ..=534_773_760) => 153,
        _ => 156,
    }
}

fn h264_level(config: &EncoderConfig) -> i64 {
    let blocks = u64::from(config.width.div_ceil(16)) * u64::from(config.height.div_ceil(16));
    match (blocks, blocks * u64::from(config.delivered_fps.max(config.fps))) {
        (..=8_192, ..=245_760) => 40,
        (..=8_704, ..=522_240) => 42,
        (_, ..=983_040) => 51,
        _ => 52,
    }
}

/// The converter always produces full range 8 bit pictures. DeskPane has no
/// HDR path yet.
struct Color {
    profile: i64,
    primaries: i64,
    transfer: i64,
    matrix: i64,
}

impl Color {
    fn new(matrix: ColorMatrix) -> Self {
        Self {
            profile: match matrix {
                ColorMatrix::Bt601FullRange => 3,
                ColorMatrix::Bt709FullRange => 7,
            },
            primaries: matrix.vui_colour_primaries().into(),
            transfer: matrix.vui_transfer_characteristics().into(),
            matrix: matrix.vui_matrix_coefficients().into(),
        }
    }
}

/// Access to the dynamic properties of a component.
trait Properties {
    fn get(&self, name: &str) -> Option<i64>;
    fn set(&self, name: &str, value: i64) -> Result<(), String>;

    fn set_verified(&self, name: &str, value: i64) -> Result<(), String> {
        self.set(name, value)?;
        match self.get(name) {
            Some(actual) if actual == value => Ok(()),
            actual => Err(format!("{name} is {actual:?} instead of {value}")),
        }
    }
}

/// Encodes one picture with a quantizer floor and restores the previous one.
/// `encode` learns whether the floor is in effect. A driver that does not
/// restore it fails the session: never keep streaming at reduced quality.
fn with_qp_floor<T>(
    properties: &impl Properties,
    name: &str,
    encode: impl FnOnce(bool) -> Result<T, EncodeError>,
) -> Result<T, EncodeError> {
    let Some(previous) = properties.get(name).filter(|qp| *qp < LIMITED_QP) else {
        return encode(false);
    };
    let limited = properties.set_verified(name, LIMITED_QP);
    if let Err(error) = &limited {
        tracing::debug!(%error, "no quantizer floor");
    }
    let result = encode(limited.is_ok());
    let restored = properties.set_verified(name, previous);
    let result = result?;
    restored.map_err(EncodeError::Backend)?;
    Ok(result)
}

/// Changes the rate of a running session and returns the new buffer size. The
/// peak never drops below the target in between.
fn change_rate(
    properties: &impl Properties,
    names: &Names,
    old: &EncoderConfig,
    new: &EncoderConfig,
) -> Result<u32, String> {
    let order = if new.bitrate_bps >= old.bitrate_bps {
        [names.peak, names.target]
    } else {
        [names.target, names.peak]
    };
    for name in order {
        properties.set_verified(name, new.bitrate_bps.into())?;
    }
    let vbv = new.single_frame_vbv_bits();
    properties.set_verified(names.vbv, vbv.into())?;
    Ok(vbv)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;
    use Value::{Bool, Int64, Rate, Size};

    fn config(codec: VideoCodec, recovery: bool) -> EncoderConfig {
        let mut config =
            EncoderConfig::for_display(codec, 3840, 2160, 60, ColorMatrix::Bt601FullRange);
        config.bitrate_bps = 136_000_000;
        config.recovery = recovery;
        config
    }

    fn assert_planned(properties: &[Property], expected: &[Property]) {
        for expected in expected {
            let planned: Vec<_> = properties.iter().filter(|(n, _)| *n == expected.0).collect();
            assert_eq!(planned, [expected]);
        }
    }

    #[test]
    fn hevc_follows_the_low_latency_parameters() {
        let plan = Plan::new(&config(VideoCodec::Hevc, true), Usage::UltraLowLatency).unwrap();
        assert_eq!(plan.before[0], ("HevcUsage", Int64(1)), "the usage resets all others");
        assert_planned(
            &plan.before,
            &[
                ("HevcFrameSize", Size(3840, 2160)),
                ("HevcFrameRate", Rate(60, 1)),
                ("HevcQualityPreset", Int64(5)),
                ("LowLatencyInternal", Bool(true)),
                ("HevcRateControlMethod", Int64(1)),
                ("HevcRateControlPreAnalysisEnable", Bool(false)),
                ("HevcEnablePreAnalysis", Bool(false)),
                ("HevcEnableVBAQ", Bool(true)),
                ("HevcTargetBitrate", Int64(136_000_000)),
                ("HevcPeakBitrate", Int64(136_000_000)),
                ("HevcVBVBufferSize", Int64(136_000_000 / 60)),
                ("HevcFillerDataEnable", Bool(false)),
                ("HevcTier", Int64(1)),
                ("HevcProfileLevel", Int64(153)),
                ("HevcGOPSize", Int64(36_000)),
                ("HevcSlicesPerFrame", Int64(1)),
                ("HevcHeaderInsertionMode", Int64(2)),
                ("HevcMaxOfLTRFrames", Int64(1)),
                ("HevcMaxNumRefFrames", Int64(2)),
                ("HevcIntraRefreshCTBsNumberPerSlot", Int64(0)),
                ("HevcNominalRange", Int64(1)),
                ("HevcOutColorProfile", Int64(3)),
            ],
        );
        assert_planned(&plan.after, &[("HevcRateControlSkipFrameEnable", Bool(false))]);

        let plain = Plan::new(&config(VideoCodec::Hevc, false), Usage::UltraLowLatency).unwrap();
        assert_planned(
            &plain.before,
            &[
                ("HevcGOPSize", Int64(600)),
                ("HevcMaxOfLTRFrames", Int64(0)),
                ("HevcMaxNumRefFrames", Int64(1)),
            ],
        );
    }

    #[test]
    fn h264_uses_its_own_numbers_for_the_same_parameters() {
        let mut h264 = config(VideoCodec::H264, false);
        h264.color_matrix = ColorMatrix::Bt709FullRange;
        let plan = Plan::new(&h264, Usage::LowLatency).unwrap();
        assert_eq!(plan.before[0], ("Usage", Int64(2)));
        assert_planned(
            &plan.before,
            &[
                ("RateControlMethod", Int64(3)),
                ("QualityPreset", Int64(0)),
                ("ProfileLevel", Int64(52)),
                ("MaxConsecutiveBPictures", Int64(0)),
                ("BPicturesPattern", Int64(0)),
                ("RateControlPreanalysisEnable", Int64(0)),
                ("VBVBufferSize", Int64(136_000_000 / 60)),
                ("FullRangeColor", Bool(true)),
                ("OutColorProfile", Int64(7)),
            ],
        );
        assert_planned(
            &plan.after,
            &[
                ("FillerDataEnable", Bool(false)),
                ("IDRPeriod", Int64(600)),
                ("IntraRefreshMBsNumberPerSlot", Int64(0)),
                ("CABACEnable", Int64(1)),
            ],
        );
        assert!(Plan::new(&config(VideoCodec::Av1, false), Usage::UltraLowLatency).is_err());
        assert!(names(VideoCodec::Av1).is_err());
    }

    #[test]
    fn plans_set_each_property_once_and_all_required_ones() {
        for codec in [VideoCodec::Hevc, VideoCodec::H264] {
            let plan = Plan::new(&config(codec, true), Usage::UltraLowLatency).unwrap();
            for name in names(codec).unwrap().required {
                assert!(plan.before.iter().any(|(n, _)| n == name), "{name}");
            }
            let mut all: Vec<_> = plan.before.iter().chain(&plan.after).map(|(n, _)| *n).collect();
            let count = all.len();
            all.sort_unstable();
            all.dedup();
            assert_eq!(all.len(), count);
        }
    }

    #[test]
    fn levels_match_the_bitrate_ceiling() {
        for (w, h, fps, hevc, h264) in [
            (1920, 1080, 30, 120, 40),
            (1920, 1080, 60, 123, 42),
            (2560, 1440, 60, 150, 51),
            (3840, 2160, 30, 150, 51),
            (3840, 2160, 60, 153, 52),
            (3840, 2160, 120, 156, 52),
        ] {
            let config = |codec| {
                let matrix = ColorMatrix::Bt601FullRange;
                let mut config = EncoderConfig::for_display(codec, w, h, fps, matrix);
                // The encoder is opened at 60 fps even when more are delivered.
                config.fps = config.fps.min(60);
                config
            };
            assert_eq!(hevc_level(&config(VideoCodec::Hevc)), hevc, "{w}x{h}@{fps}");
            assert_eq!(h264_level(&config(VideoCodec::H264)), h264, "{w}x{h}@{fps}");
        }
    }

    #[test]
    fn media_foundation_stays_for_other_vendors_failures_and_the_override() {
        let start = Instant::now();
        let ok = Failure(None);
        assert!(wanted(AMD_VENDOR_ID, None, &ok, start));
        for unset in ["", "0", "false", "off"] {
            assert!(wanted(AMD_VENDOR_ID, Some(unset), &ok, start), "{unset:?}");
        }
        for set in ["1", "true", "YES", " on "] {
            assert!(!wanted(AMD_VENDOR_ID, Some(set), &ok, start), "{set:?}");
        }
        for vendor in [0, 0x10de, 0x8086] {
            assert!(!wanted(vendor, None, &ok, start));
        }
        // A failed session does not come back with the next rebuild.
        let failed = Failure(Some(start));
        assert!(!wanted(AMD_VENDOR_ID, None, &failed, start));
        assert!(!wanted(AMD_VENDOR_ID, None, &failed, start + RETRY_AFTER / 2));
        assert!(wanted(AMD_VENDOR_ID, None, &failed, start + RETRY_AFTER));
    }

    /// A component that records writes and accepts but ignores one value.
    #[derive(Default)]
    struct Fake {
        values: RefCell<HashMap<String, i64>>,
        writes: RefCell<Vec<(String, i64)>>,
        ignored: Option<i64>,
    }

    impl Fake {
        fn new(name: &str, value: i64) -> Self {
            let values = RefCell::new(HashMap::from([(name.to_string(), value)]));
            Self { values, ..Default::default() }
        }
    }

    impl Properties for Fake {
        fn get(&self, name: &str) -> Option<i64> {
            self.values.borrow().get(name).copied()
        }

        fn set(&self, name: &str, value: i64) -> Result<(), String> {
            self.writes.borrow_mut().push((name.into(), value));
            if self.ignored != Some(value) {
                self.values.borrow_mut().insert(name.into(), value);
            }
            Ok(())
        }
    }

    #[test]
    fn floor_covers_one_picture_and_restores_the_exact_value() {
        for name in [HEVC.min_qp_delta, HEVC.min_qp_key, H264.min_qp_delta] {
            let fake = Fake::new(name, 18);
            let seen = with_qp_floor(&fake, name, |limited| {
                assert!(limited);
                Ok(fake.get(name))
            });
            assert_eq!(seen.unwrap(), Some(LIMITED_QP));
            assert_eq!(fake.get(name), Some(18));
        }
    }

    #[test]
    fn floor_is_restored_after_an_encode_error() {
        let fake = Fake::new("MinQP", 0);
        let result = with_qp_floor(&fake, "MinQP", |_| {
            Err::<(), _>(EncodeError::Backend("lost".into()))
        });
        assert!(result.is_err());
        assert_eq!(fake.get("MinQP"), Some(0));
    }

    #[test]
    fn floor_that_stays_fails_the_session() {
        let fake = Fake { ignored: Some(18), ..Fake::new("MinQP", 18) };
        assert!(with_qp_floor(&fake, "MinQP", |_| Ok(())).is_err());
    }

    #[test]
    fn floor_that_is_ignored_or_unnecessary_is_not_claimed() {
        let unlimited = |fake: &Fake| {
            let limited = with_qp_floor(fake, "MinQP", Ok).unwrap();
            assert!(!limited);
        };
        unlimited(&Fake { ignored: Some(LIMITED_QP), ..Fake::new("MinQP", 18) });
        for fake in [Fake::default(), Fake::new("MinQP", 42)] {
            unlimited(&fake);
            assert!(fake.writes.borrow().is_empty());
        }
    }

    #[test]
    fn rate_changes_keep_the_peak_above_the_target() {
        let high = config(VideoCodec::Hevc, true);
        let low = EncoderConfig { bitrate_bps: 20_000_000, ..high.clone() };
        for (old, new, first) in [(&low, &high, HEVC.peak), (&high, &low, HEVC.target)] {
            let fake = Fake::default();
            let vbv = change_rate(&fake, &HEVC, old, new).unwrap();
            assert_eq!(vbv, new.bitrate_bps / 60);
            assert_eq!(fake.writes.borrow()[0].0, first);
            for name in [HEVC.target, HEVC.peak] {
                assert_eq!(fake.get(name), Some(new.bitrate_bps.into()));
            }
            assert_eq!(fake.get(HEVC.vbv), Some(vbv.into()));
        }
        let stuck = Fake { ignored: Some(136_000_000), ..Default::default() };
        assert!(change_rate(&stuck, &HEVC, &low, &high).is_err());
    }
}
