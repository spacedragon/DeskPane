//! One running AMF encoder on a D3D11 device.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use deskpane_protocol::VideoCodec;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

use super::ffi::{check, Component, Context, Data, Runtime, AMF_INPUT_FULL, AMF_OK};
use super::{
    names, wanted, with_qp_floor, Failure, LiveRate, Names, Plan, Properties, Property, RateState,
    Usage, Value, PICTURE_TYPE_IDR,
};
use crate::encode::scene_cut::{Detector, LumaGrid, Reference};
use crate::encode::{
    annex_b_contains_idr, hevc_ltr, CachedParameterSets, EncodeError, EncodedVideoFrame,
    EncoderConfig, EncoderTier, HardwareVideoEncoder, Recovery,
};

static FAILURE: Mutex<Failure> = Mutex::new(Failure(None));

/// Travels with the input surface to its output.
const TIMESTAMP: &str = "DeskPaneTimestamp";

/// Longest wait for one picture, the same as for Media Foundation.
const STALLED: Duration = Duration::from_millis(350);
const POLL: Duration = Duration::from_micros(250);

pub(in crate::encode) fn wanted_for(vendor: u32) -> bool {
    // The candidate policy already resolved the environment overrides.
    let failure = FAILURE.lock().unwrap_or_else(|e| e.into_inner());
    wanted(vendor, &failure, Instant::now())
}

impl Properties for Component {
    fn get(&self, name: &str) -> Option<i64> {
        unsafe { Component::get(self, name) }
    }

    fn set(&self, name: &str, value: i64) -> Result<(), String> {
        unsafe { Component::set(self, name, Value::Int64(value)) }
    }
}

/// HEVC and H.264 encoder on AMD graphics. Every call to `encode_nv12` returns
/// its own picture, so nothing is ever queued.
pub struct AmfEncoder {
    // Dropped in this order: AMF wants the component gone before the context.
    component: Component,
    context: Context,
    _device: ID3D11Device,

    names: &'static Names,
    config: EncoderConfig,
    parameter_sets: CachedParameterSets,
    rate_control: Option<u32>,
    rate: LiveRate,

    grid: Option<LumaGrid>,
    detector: Detector,

    // The one-slot long-term reference contract of `mft`.
    ltr: bool,
    plan: Recovery,
    /// Timestamp and POC bits of the confirmed reference.
    slot: Option<(u64, u32)>,
    since_mark: u32,
}

// The raw AMF objects have no thread affinity and stay behind `&mut self`.
unsafe impl Send for AmfEncoder {}

impl AmfEncoder {
    pub fn new(device: &ID3D11Device, config: EncoderConfig) -> Result<Self, EncodeError> {
        Self::new_with_diagnostics(device, config)
            .map(|(encoder, _)| encoder)
            .map_err(|err| err.error)
    }

    pub(in crate::encode) fn new_with_diagnostics(
        device: &ID3D11Device,
        config: EncoderConfig,
    ) -> Result<(Self, bool), crate::encode::policy::EncoderAttemptError> {
        use crate::encode::policy::{
            classify_init_error, EncoderAttemptError, FailureReason, FailureStage,
        };

        let codec = config.codec;
        let classify = |error| classify_init_error(EncoderTier::Amf, codec, error);
        let session_error = |stage, message: String| {
            EncoderAttemptError::new(
                EncodeError::Unavailable(message.clone()),
                stage,
                FailureReason::BackendError,
                None,
                message,
            )
        };
        let names = names(codec).map_err(classify)?;
        let runtime = Runtime::get().map_err(|error| {
            let mut attempt = classify(error);
            attempt.stage = FailureStage::RuntimeLoad;
            if attempt
                .detail
                .as_deref()
                .is_some_and(|s| s.contains("amfrt64.dll"))
            {
                attempt.reason = FailureReason::RuntimeMissing;
            }
            attempt
        })?;
        let context = unsafe { runtime.context(device.as_raw()) }
            .map_err(|msg| session_error(FailureStage::SessionOpen, msg))?;
        // Some drivers reject ultra low latency for H.264.
        let usages: &[Usage] = match config.codec {
            VideoCodec::H264 => &[Usage::UltraLowLatency, Usage::LowLatency],
            _ => &[Usage::UltraLowLatency],
        };
        let mut opened = Err(String::new());
        let mut retry_used = false;
        for (index, &usage) in usages.iter().enumerate() {
            let plan = Plan::new(&config, usage).map_err(classify)?;
            retry_used = index > 0;
            opened = unsafe { runtime.component(&context, names.component) }
                .and_then(|component| open(component, &config, names, &plan));
            match &opened {
                Ok(_) => break,
                Err(error) => tracing::debug!(?usage, %error, "AMF session rejected"),
            }
        }
        let component = opened.map_err(|msg| session_error(FailureStage::Initialize, msg))?;

        let get = |name| unsafe { component.get(name) };
        let hevc = config.codec == VideoCodec::Hevc;
        let ltr = config.recovery && hevc && get("HevcMaxOfLTRFrames") == Some(1);
        let mode = if hevc {
            "HevcRateControlMethod"
        } else {
            "RateControlMethod"
        };
        let rate_control = get(mode).and_then(|v| u32::try_from(v).ok());
        let rate = LiveRate::open(&component, names, &config).map_err(classify)?;
        let mut parameter_sets = CachedParameterSets::default();
        if let Some(bytes) = unsafe { component.bytes(names.parameter_sets) } {
            parameter_sets.update_from_annex_b(config.codec, &bytes);
        }
        let grid = LumaGrid::new(device)
            .inspect_err(|error| tracing::warn!(%error, "no scene change detection"))
            .ok();
        tracing::info!(
            runtime = runtime.version(),
            codec = config.codec.label(),
            width = config.width,
            height = config.height,
            fps = config.fps,
            bitrate_bps = config.bitrate_bps,
            ?rate_control,
            vbv_bits = rate.vbv_bits,
            ltr,
            retry_used,
            scene_cuts = grid.is_some(),
            "configured AMF video encoder"
        );
        let encoder = Self {
            component,
            context,
            _device: device.clone(),
            names,
            config,
            parameter_sets,
            rate_control,
            rate,
            grid,
            detector: Detector::default(),
            ltr,
            plan: Recovery::Normal,
            slot: None,
            since_mark: 0,
        };
        Ok((encoder, retry_used))
    }

    fn retire(&mut self, error: &EncodeError) {
        self.rate.state = RateState::Retired;
        tracing::warn!(%error, "AMF session failed, entering cooldown");
        let mut failure = FAILURE.lock().unwrap_or_else(|e| e.into_inner());
        *failure = Failure(Some(Instant::now()));
    }

    fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        timestamp: u64,
        mut key: bool,
    ) -> Result<EncodedVideoFrame, EncodeError> {
        let mut plan = std::mem::take(&mut self.plan);
        let mut property = None;
        self.since_mark = self.since_mark.saturating_add(1);
        if let Recovery::Ltr(stamp) = plan {
            if !key && self.holds(stamp) {
                property = Some(("HevcForceLTRReferenceBitfield", 1));
            } else {
                key = true;
                plan = Recovery::Compact;
            }
        } else if self.ltr && !key && (self.since_mark == 2 || self.since_mark >= 8) {
            plan = Recovery::Mark(timestamp);
            property = Some(("HevcMarkCurrentWithLTRIndex", 0));
        }

        let (width, height) = (self.config.width, self.config.height);
        let surface = unsafe { self.context.surface(texture.as_raw(), width, height) }
            .map_err(EncodeError::Backend)?;
        if let Some((name, value)) = property {
            if let Err(error) = unsafe { surface.set(name, Value::Int64(value)) } {
                tracing::warn!(%error, "AMF long-term reference unavailable");
                self.ltr = false;
                // A lost picture still needs its repair.
                key = !matches!(plan, Recovery::Mark(_));
                plan = if key {
                    Recovery::Compact
                } else {
                    Recovery::Normal
                };
            }
        }
        if matches!(plan, Recovery::Mark(_)) {
            // The hardware replaces the old reference with this picture.
            self.slot = None;
            self.since_mark = 2;
        }
        let new_scene = self.new_scene(
            texture,
            match plan {
                _ if key => Reference::None,
                Recovery::Ltr(_) => Reference::LongTerm,
                _ => Reference::Previous,
            },
        );
        if matches!(plan, Recovery::Mark(_)) {
            self.detector.mark();
        }
        unsafe { self.label(&surface, timestamp, key) }.map_err(EncodeError::Backend)?;

        let compact = key && plan == Recovery::Compact;
        let floor = match (compact, new_scene) {
            (true, _) => Some(self.names.min_qp_key),
            (_, true) => Some(self.names.min_qp_delta),
            _ => None,
        };
        let (output, limited) = match floor {
            Some(name) => with_qp_floor(&self.component, name, |limited| {
                Ok((self.submit(&surface)?, limited))
            })?,
            None => (self.submit(&surface)?, false),
        };
        // An unlimited key is not a compact one.
        let plan = if compact && !limited {
            Recovery::Normal
        } else {
            plan
        };
        self.finish(output, timestamp, plan)
    }

    /// The hardware still has the picture that the client confirmed.
    fn holds(&self, stamp: u64) -> bool {
        self.ltr && self.slot.is_some_and(|(at, _)| at == stamp)
    }

    fn new_scene(&mut self, texture: &ID3D11Texture2D, reference: Reference) -> bool {
        let Some(grid) = &mut self.grid else {
            return false;
        };
        match grid.sample(texture) {
            Ok(tiles) => {
                let (change, limit) = self.detector.observe(tiles, reference);
                if limit {
                    tracing::debug!(?change, ?reference, "new scene, limiting one picture");
                }
                limit
            }
            Err(error) => {
                tracing::warn!(%error, "scene change detection stopped");
                self.grid = None;
                false
            }
        }
    }

    unsafe fn label(&self, surface: &Data, timestamp: u64, key: bool) -> Result<(), String> {
        surface.set_pts(timestamp as i64);
        surface.set(TIMESTAMP, Value::Int64(timestamp as i64))?;
        if key {
            surface.set(self.names.picture_type, Value::Int64(PICTURE_TYPE_IDR))?;
            for name in self.names.headers {
                // `ensure_idr_inline` adds what a driver leaves out.
                let _ = surface.set(name, Value::Bool(true));
            }
        }
        Ok(())
    }

    /// Hands one picture to the hardware and waits for its bitstream.
    fn submit(&self, surface: &Data) -> Result<Data, EncodeError> {
        let deadline = Instant::now() + STALLED;
        loop {
            match unsafe { self.component.submit(surface) } {
                AMF_OK => break,
                AMF_INPUT_FULL if Instant::now() < deadline => std::thread::sleep(POLL),
                code => check("SubmitInput", code).map_err(EncodeError::Backend)?,
            }
        }
        loop {
            if let Some(output) =
                unsafe { self.component.output() }.map_err(EncodeError::Backend)?
            {
                return Ok(output);
            }
            if Instant::now() >= deadline {
                return Err(EncodeError::Backend("AMF output stalled".into()));
            }
            std::thread::sleep(POLL);
        }
    }

    fn finish(
        &mut self,
        output: Data,
        submitted: u64,
        plan: Recovery,
    ) -> Result<EncodedVideoFrame, EncodeError> {
        let mut annex_b = unsafe { output.bytes() }.map_err(EncodeError::Backend)?;
        let get = |name| unsafe { output.get(name) };
        let timestamp = get(TIMESTAMP).unwrap_or_else(|| unsafe { output.pts() }) as u64;
        if timestamp != submitted {
            let error = format!("AMF returned picture {timestamp} for {submitted}");
            return Err(EncodeError::Backend(error));
        }
        self.parameter_sets
            .update_from_annex_b(self.config.codec, &annex_b);
        let is_idr = annex_b_contains_idr(self.config.codec, &annex_b);
        if is_idr {
            annex_b = self
                .parameter_sets
                .ensure_idr_inline(self.config.codec, annex_b);
            self.slot = None;
            self.since_mark = 0;
        }
        // Only announce what both the driver and the bitstream confirm.
        let poc = |mark| hevc_ltr::poc(&self.parameter_sets, &annex_b, mark);
        let done = match plan {
            Recovery::Mark(id) if !is_idr && get("HevcMarkedLTRIndex") == Some(0) => {
                self.slot = poc(None).map(|poc| (id, poc));
                self.slot.is_some()
            }
            Recovery::Ltr(_) if !is_idr && get("HevcReferencedLTRIndexBitfield") == Some(1) => {
                self.slot.is_some_and(|(_, mark)| poc(Some(mark)).is_some())
            }
            Recovery::Compact => is_idr,
            _ => false,
        };
        if !done && matches!(plan, Recovery::Mark(_) | Recovery::Ltr(_)) {
            tracing::debug!(?plan, is_idr, "long-term reference not confirmed");
        }
        Ok(EncodedVideoFrame {
            recovery: if done { plan } else { Recovery::Normal },
            codec: self.config.codec,
            is_idr,
            capture_ts_us: timestamp,
            width: self.config.width,
            height: self.config.height,
            annex_b,
        })
    }
}

fn open(
    component: Component,
    config: &EncoderConfig,
    names: &Names,
    plan: &Plan,
) -> Result<Component, String> {
    let apply = |properties: &[Property]| {
        for &(name, value) in properties {
            if let Err(error) = unsafe { component.set(name, value) } {
                if names.required.contains(&name) {
                    return Err(error);
                }
                // Older hardware lacks B pictures, VBAQ and others.
                tracing::debug!(%error, ?value, "optional AMF property");
            }
        }
        Ok(())
    };
    apply(&plan.before)?;
    unsafe { component.init(config.width, config.height) }?;
    apply(&plan.after)?;
    Ok(component)
}

impl HardwareVideoEncoder for AmfEncoder {
    fn tier(&self) -> EncoderTier {
        EncoderTier::Amf
    }

    fn codec(&self) -> VideoCodec {
        self.config.codec
    }

    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn game_buffer(&mut self, game: bool) -> Option<u32> {
        game.then_some(self.rate.vbv_bits)
    }

    fn rate_control(&self) -> (bool, Option<u32>) {
        (true, self.rate_control)
    }

    fn prepare(&mut self, plan: Recovery) -> bool {
        self.plan = plan;
        matches!(plan, Recovery::Ltr(stamp) if self.holds(stamp))
    }

    fn encode_nv12(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        capture_ts_us: u64,
        force_idr: bool,
    ) -> Result<Vec<EncodedVideoFrame>, EncodeError> {
        let result = self
            .rate
            .before_encode()
            .and_then(|()| self.encode(nv12_texture, capture_ts_us, force_idr));
        match result {
            Ok(frame) => Ok(vec![frame]),
            Err(error) => {
                self.retire(&error);
                Err(error)
            }
        }
    }

    fn reconfigure_bitrate(&mut self, new_bitrate_bps: u32) -> Result<(), EncodeError> {
        if let Err(error) = self.rate.change_rate(
            &self.component,
            self.names,
            &mut self.config,
            new_bitrate_bps,
        ) {
            if matches!(error, EncodeError::SessionLost(_)) {
                self.retire(&error);
            } else {
                tracing::warn!(%error, new_bitrate_bps, "AMF rate rejected, restored previous settings");
            }
            return Err(error);
        }
        tracing::info!(
            target_bps = self.config.bitrate_bps,
            vbv_bits = self.rate.vbv_bits,
            "AMF bitrate changed"
        );
        Ok(())
    }
}
