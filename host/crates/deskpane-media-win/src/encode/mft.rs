use std::mem::ManuallyDrop;
use std::sync::Arc;

use deskpane_protocol::VideoCodec;
use windows::core::{implement, Interface, GUID, VARIANT};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult,
    IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample,
    IMFShutdown, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFShutdown, MFStartup, MFTEnumEx,
    MFT_FRIENDLY_NAME_Attribute, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::async_wait::{AsyncWaitState, AsyncWaiter, WaitError};
use super::Recovery;
use crate::color::ColorMatrix;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncVideoLTRBufferControl as BUFFER, CODECAPI_AVEncVideoMarkLTRFrame as MARK,
    CODECAPI_AVEncVideoMinQP as MIN_QP, CODECAPI_AVEncVideoUseLTRFrame as USE,
    MFSampleExtension_LongTermReferenceFrameInfo as INFO,
};
fn read_u32(api: &ICodecAPI, key: &GUID) -> Option<u32> {
    unsafe { api.GetValue(key) }
        .ok()
        .and_then(|v| u32::try_from(&v).ok())
}
use crate::encode::{
    annex_b_contains_idr, CachedParameterSets, EncodeError, EncodedVideoFrame, EncoderConfig,
    EncoderTier, HardwareVideoEncoder,
};

use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
};

#[implement(IMFAsyncCallback)]
struct MftEventCallback {
    state: Arc<AsyncWaitState<Option<IMFAsyncResult>>>,
}

impl IMFAsyncCallback_Impl for MftEventCallback_Impl {
    fn GetParameters(&self, _pdwflags: *mut u32, _pdwqueue: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, pasyncresult: Option<&IMFAsyncResult>) -> windows::core::Result<()> {
        self.state.deliver(pasyncresult.cloned());
        Ok(())
    }
}

struct MfGuard(bool);

impl Drop for MfGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

// Diagnostic reads are opt-in. A successful SetValue (even accompanied by
// matching GetValue) does not establish what the bitstream actually costs.
fn trace_rate(phase: &str, transform: &IMFTransform, api: Option<&ICodecAPI>) {
    if !tracing::enabled!(target: "mft_rate", tracing::Level::TRACE) {
        return;
    }
    unsafe {
        if let Some(api) = api {
            for (field, key) in [
                ("mode", CODECAPI_AVEncCommonRateControlMode),
                (
                    "max_qp",
                    windows::Win32::Media::MediaFoundation::CODECAPI_AVEncVideoMaxQP,
                ),
                ("mean", CODECAPI_AVEncCommonMeanBitRate),
            ] {
                let supported = (api.vtable().IsSupported)(api.as_raw(), &key);
                let modifiable = api.IsModifiable(&key);
                let read = api
                    .GetValue(&key)
                    .and_then(|v| u32::try_from(&v))
                    .map_err(|e| e.code());
                tracing::trace!(target: "mft_rate", phase, field, ?supported, ?modifiable, ?read);
            }
        }
        if let Ok(mt) = transform.GetOutputCurrentType(0) {
            let subtype = mt.GetGUID(&MF_MT_SUBTYPE).ok();
            let avg = mt.GetUINT32(&MF_MT_AVG_BITRATE).ok();
            let fps = mt
                .GetUINT64(&MF_MT_FRAME_RATE)
                .ok()
                .map(|v| (v >> 32, v as u32));
            tracing::trace!(target: "mft_rate", phase, ?subtype, ?avg, ?fps);
        }
    }
}

fn configure(api: &ICodecAPI, key: &GUID, value: VARIANT) -> Result<(), String> {
    let support = unsafe { (api.vtable().IsSupported)(api.as_raw(), key) };
    let result = super::set_codec_property(support.0, || unsafe {
        let hr = (api.vtable().SetValue)(api.as_raw(), key, std::ptr::from_ref(&value).cast());
        tracing::trace!(target: "mft_rate", ?key, set = ?hr);
        hr.0
    });
    if let Err(ref error) = result {
        tracing::warn!(?key, %error, "MFT property unavailable, retaining driver setting");
    }
    result
}

// MFNominalRange_0_255 = 1 (Full Range 420f)
const MF_NOMINAL_RANGE_0_255: u32 = 1;
// MFVideoTransferMatrix_BT709 = 1, MFVideoTransferMatrix_BT601 = 2
const MF_VIDEO_TRANSFER_MATRIX_BT709: u32 = 1;
const MF_VIDEO_TRANSFER_MATRIX_BT601: u32 = 2;
// eAVEncH264VProfile_Main = 77, eAVEncH264VProfile_High = 100
const E_AVENC_H264_PROFILE_MAIN: u32 = 77;
const E_AVENC_H264_PROFILE_HIGH: u32 = 100;

fn pack_u32_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MftMode {
    Hardware,
    Software,
}

/// Windows Media Foundation (`IMFTransform`) video encoder supporting both:
/// - Tier-2 Hardware MFT (`MFT-HW`, D3D11 zero-copy via `IMFDXGIDeviceManager`)
/// - Tier-3 Software MFT (`MFT-SW`, sync or async MFT with D3D11 staging readback fallback)
pub struct MftHardwareEncoder {
    transform: IMFTransform,
    sample_clock: Option<super::sample_clock::SampleClock>,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    event_waiter: Option<(AsyncWaiter<Option<IMFAsyncResult>>, IMFAsyncCallback)>,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging_nv12: Option<ID3D11Texture2D>,
    uses_d3d11_input: bool,
    is_async: bool,
    pending_need_input: u32,
    rate: (bool, Option<u32>),
    output_provides_samples: bool,
    output_buffer_size: u32,
    tier: EncoderTier,
    friendly_name: String,
    cached_ps: CachedParameterSets,
    config: EncoderConfig,
    ltr: bool,
    slot: Option<(u64, u8)>,
    since_mark: u32,
    plan: Recovery,
    expected: Option<(u64, Recovery)>,
    // Keep last so MFShutdown runs after all Media Foundation COM references drop.
    _mf_guard: MfGuard,
}

unsafe impl Send for MftHardwareEncoder {}

impl MftHardwareEncoder {
    pub fn new(device: &ID3D11Device, config: EncoderConfig) -> Result<Self, EncodeError> {
        Self::new_hardware(device, config)
    }

    pub fn new_hardware(device: &ID3D11Device, config: EncoderConfig) -> Result<Self, EncodeError> {
        Self::new_with_mode(device, config, MftMode::Hardware)
    }

    pub fn new_software(device: &ID3D11Device, config: EncoderConfig) -> Result<Self, EncodeError> {
        Self::new_with_mode(device, config, MftMode::Software)
    }

    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    pub fn new_with_mode(
        device: &ID3D11Device,
        config: EncoderConfig,
        mode: MftMode,
    ) -> Result<Self, EncodeError> {
        let out_subtype = match config.codec {
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Av1 => return Err(EncodeError::UnsupportedCodec(VideoCodec::Av1)),
        };

        let context = unsafe {
            device
                .GetImmediateContext()
                .map_err(|e| EncodeError::Backend(format!("GetImmediateContext failed: {e}")))?
        };

        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| EncodeError::Unavailable(format!("MFStartup failed: {e}")))?;
        }

        let res = (|| -> Result<Self, EncodeError> {
            let output_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: out_subtype,
            };
            let enum_flags = match mode {
                MftMode::Hardware => MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                MftMode::Software => {
                    MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
                }
            };
            let mode_label = match mode {
                MftMode::Hardware => "MFT-HW",
                MftMode::Software => "MFT-SW",
            };

            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;

            unsafe {
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    enum_flags,
                    None,
                    Some(&output_info),
                    &mut activates_ptr,
                    &mut count,
                )
                .map_err(|e| {
                    EncodeError::Unavailable(format!("MFTEnumEx ({mode_label}) failed: {e}"))
                })?;
            }

            if count == 0 || activates_ptr.is_null() {
                if !activates_ptr.is_null() {
                    unsafe { CoTaskMemFree(Some(activates_ptr.cast())) };
                }
                return Err(EncodeError::Unavailable(format!(
                    "no {mode_label} video encoder found for {:?}",
                    config.codec
                )));
            }

            let activates_slice =
                unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
            let mut candidates: Vec<(String, IMFActivate)> = Vec::with_capacity(count as usize);
            for slot in activates_slice.iter_mut() {
                if let Some(act) = slot.take() {
                    let name = read_friendly_name(&act);
                    candidates.push((name, act));
                }
            }
            unsafe { CoTaskMemFree(Some(activates_ptr.cast())) };

            tracing::debug!(
                mode = mode_label,
                codec = config.codec.label(),
                candidates = candidates.len(),
                names = ?candidates.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
                "enumerated Media Foundation video encoder candidates"
            );

            let mut last_err: Option<EncodeError> = None;
            for (name, act) in candidates {
                match Self::try_init_candidate(
                    &act,
                    &name,
                    device,
                    &context,
                    &config,
                    out_subtype,
                    mode,
                ) {
                    Ok(enc) => return Ok(enc),
                    Err(e) => {
                        tracing::debug!(
                            mode = mode_label,
                            mft_name = %name,
                            codec = config.codec.label(),
                            "MFT candidate rejected: {e}"
                        );
                        last_err = Some(e);
                    }
                }
            }

            Err(last_err.unwrap_or_else(|| {
                EncodeError::Unavailable(format!(
                    "failed to configure any {mode_label} encoder for {:?}",
                    config.codec
                ))
            }))
        })();

        if res.is_err() {
            unsafe {
                let _ = MFShutdown();
            }
        }
        res
    }

    fn try_init_candidate(
        act: &IMFActivate,
        friendly_name: &str,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        config: &EncoderConfig,
        out_subtype: GUID,
        mode: MftMode,
    ) -> Result<Self, EncodeError> {
        let transform: IMFTransform = unsafe {
            act.ActivateObject().map_err(|e| {
                EncodeError::Unavailable(format!("ActivateObject({friendly_name}): {e}"))
            })?
        };

        let mut is_async = false;
        let mut d3d11_aware_attr = false;
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0 {
                is_async = true;
                unsafe {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .map_err(|e| {
                            EncodeError::Backend(format!(
                                "MF_TRANSFORM_ASYNC_UNLOCK({friendly_name}) failed: {e}"
                            ))
                        })?;
                }
            }
            d3d11_aware_attr = unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) != 0;
        }

        let event_gen = if is_async {
            Some(transform.cast::<IMFMediaEventGenerator>().map_err(|e| {
                EncodeError::Backend(format!(
                    "async MFT {friendly_name} missing IMFMediaEventGenerator: {e}"
                ))
            })?)
        } else {
            None
        };

        // Bind shared ID3D11Device via IMFDXGIDeviceManager when MFT supports D3D11 surfaces.
        let mut dxgi_manager_opt: Option<IMFDXGIDeviceManager> = None;
        let mut uses_d3d11_input = false;
        if mode == MftMode::Hardware || d3d11_aware_attr {
            let mut reset_token: u32 = 0;
            let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
            if unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager) }.is_ok() {
                if let Some(mgr) = dxgi_manager {
                    if unsafe { mgr.ResetDevice(device, reset_token) }.is_ok() {
                        let raw_mgr: usize = Interface::as_raw(&mgr) as usize;
                        if unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr) }
                            .is_ok()
                        {
                            uses_d3d11_input = true;
                            dxgi_manager_opt = Some(mgr);
                        }
                    }
                }
            }
        }

        let codec_api = transform.cast::<ICodecAPI>().ok();
        // Opt into the one-slot contract only on the verified hardware path.
        let ltr = config.recovery
            && mode == MftMode::Hardware
            && friendly_name == "AMDh265Encoder"
            && codec_api.as_ref().is_some_and(|api| {
                [MARK, USE]
                    .iter()
                    .all(|key| unsafe { (api.vtable().IsSupported)(api.as_raw(), key) }.0 == 0)
                    && configure(api, &BUFFER, 0x10001u32.into()).is_ok()
            });
        let requested = eAVEncCommonRateControlMode_CBR.0 as u32;
        let rate_set = codec_api.as_ref().is_some_and(|api| {
            let _ = configure(api, &CODECAPI_AVLowLatencyMode, true.into());
            let _ = configure(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            let set =
                configure(api, &CODECAPI_AVEncCommonRateControlMode, requested.into()).is_ok();
            let _ = configure(
                api,
                &CODECAPI_AVEncCommonMeanBitRate,
                config.bitrate_bps.into(),
            );
            // A key frame grows with the bitrate and shows as a gap. A client
            // with recovery asks for one when it needs it, so spare it the
            // periodic ones. Ten minutes fit into 16 bits up to 100 fps.
            let usual = config.delivered_fps.saturating_mul(10).max(300);
            let rare = config.delivered_fps.saturating_mul(600).min(60_000);
            let spared = config.recovery
                && configure(api, &CODECAPI_AVEncMPVGOPSize, rare.into()).is_ok()
                && read_u32(api, &CODECAPI_AVEncMPVGOPSize).is_none_or(|gop| gop == rare);
            if !spared {
                let _ = configure(api, &CODECAPI_AVEncMPVGOPSize, usual.into());
            }
            set
        });

        trace_rate("before_types", &transform, codec_api.as_ref());
        let yuv_matrix = match config.color_matrix {
            ColorMatrix::Bt601FullRange => MF_VIDEO_TRANSFER_MATRIX_BT601,
            ColorMatrix::Bt709FullRange => MF_VIDEO_TRANSFER_MATRIX_BT709,
        };

        // Configure output compressed type first (required by MF video encoders).
        // Try full metadata first, then progressively relax optional profile/color tags for SW MFT compatibility.
        let output_attempts: &[(Option<u32>, bool)] = match config.codec {
            VideoCodec::H264 => &[
                (Some(E_AVENC_H264_PROFILE_HIGH), true),
                (Some(E_AVENC_H264_PROFILE_MAIN), true),
                (Some(E_AVENC_H264_PROFILE_MAIN), false),
                (None, true),
                (None, false),
            ],
            VideoCodec::Hevc => &[(None, true), (None, false)],
            VideoCodec::Av1 => &[(None, false)],
        };

        let mut output_err = None;
        let mut output_configured = false;
        for &(profile, with_color_tags) in output_attempts {
            let out_type =
                build_output_media_type(out_subtype, config, yuv_matrix, profile, with_color_tags)?;
            match unsafe { transform.SetOutputType(0, &out_type, 0) } {
                Ok(()) => {
                    output_configured = true;
                    break;
                }
                Err(e) => {
                    output_err = Some(format!(
                        "SetOutputType({friendly_name}, profile={profile:?}, color={with_color_tags}) failed: {e}"
                    ));
                }
            }
        }
        if !output_configured {
            return Err(EncodeError::Backend(output_err.unwrap_or_else(|| {
                format!("SetOutputType({friendly_name}) failed")
            })));
        }

        // Configure NV12 Full-Range input type (with minimal fallback if SW MFT rejects color tags).
        let mut input_err = None;
        trace_rate("after_output", &transform, codec_api.as_ref());
        let mut input_configured = false;
        for &with_color_tags in &[true, false] {
            let in_type = build_input_media_type(config, yuv_matrix, with_color_tags)?;
            match unsafe { transform.SetInputType(0, &in_type, 0) } {
                Ok(()) => {
                    input_configured = true;
                    break;
                }
                Err(e) => {
                    input_err = Some(format!(
                        "SetInputType({friendly_name}, color={with_color_tags}) failed: {e}"
                    ));
                }
            }
        }
        if !input_configured {
            return Err(EncodeError::Backend(input_err.unwrap_or_else(|| {
                format!("SetInputType({friendly_name}) failed")
            })));
        }

        trace_rate("after_types", &transform, codec_api.as_ref());
        // Pre-seed cached parameter sets if MFT exposes MF_MT_MPEG_SEQUENCE_HEADER on output type.
        let mut cached_ps = CachedParameterSets::default();
        if let Ok(cur_out) = unsafe { transform.GetOutputCurrentType(0) } {
            if let Ok(blob_len) = unsafe { cur_out.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) } {
                if blob_len > 0 && blob_len <= 16 * 1024 {
                    let mut blob = vec![0u8; blob_len as usize];
                    let mut copied = 0u32;
                    if unsafe {
                        cur_out.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, Some(&mut copied))
                    }
                    .is_ok()
                    {
                        blob.truncate(copied as usize);
                        cached_ps.update_from_annex_b(config.codec, &blob);
                    }
                }
            }
        }

        let stream_info = unsafe {
            transform
                .GetOutputStreamInfo(0)
                .map_err(|e| EncodeError::Backend(format!("GetOutputStreamInfo: {e}")))?
        };
        let output_provides_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buffer_size = stream_info.cbSize.max(1024 * 1024);

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        trace_rate("streaming", &transform, codec_api.as_ref());
        // Read after media type negotiation: drivers may change their defaults.
        let actual = codec_api.as_ref().and_then(|api| unsafe {
            api.GetValue(&CODECAPI_AVEncCommonRateControlMode)
                .and_then(|v| u32::try_from(&v))
                .ok()
        });
        if !rate_set || actual.is_some_and(|mode| mode != requested) {
            tracing::warn!(
                ?actual,
                rate_set,
                "CBR not applied, using negotiated media type and driver rate control"
            );
        } else {
            tracing::info!(
                ?actual,
                rate_set,
                "CBR requested; absent readback means unverified"
            );
        }
        let tier = match mode {
            MftMode::Hardware => EncoderTier::MediaFoundationHw,
            MftMode::Software => EncoderTier::MediaFoundationSw,
        };

        tracing::info!(
            tier = tier.name(),
            mft_name = %friendly_name,
            codec = config.codec.label(),
            width = config.width,
            height = config.height,
            fps = config.fps,
            is_async,
            uses_d3d11_input,
            output_provides_samples,
            "configured Media Foundation video encoder"
        );

        let event_waiter = is_async.then(|| {
            let (waiter, state) = AsyncWaiter::new();
            let callback: IMFAsyncCallback = MftEventCallback { state }.into();
            (waiter, callback)
        });
        let fixed_samples = config.recovery
            && mode == MftMode::Software
            && !is_async
            && config.codec == VideoCodec::Hevc
            && friendly_name == "HEVCVideoExtensionEncoder";
        Ok(Self {
            sample_clock: fixed_samples.then(Default::default),
            transform,
            codec_api,
            event_gen,
            event_waiter,
            _dxgi_manager: dxgi_manager_opt,
            device: device.clone(),
            context: context.clone(),
            staging_nv12: None,
            uses_d3d11_input,
            is_async,
            pending_need_input: 0,
            rate: (rate_set, actual),
            output_provides_samples,
            output_buffer_size,
            tier,
            friendly_name: friendly_name.to_string(),
            cached_ps,
            config: config.clone(),
            ltr,
            slot: None,
            since_mark: 0,
            plan: Recovery::Normal,
            expected: None,
            _mf_guard: MfGuard(true),
        })
    }

    fn build_input_sample(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        capture_ts_us: u64,
    ) -> Result<IMFSample, EncodeError> {
        let sample: IMFSample = unsafe {
            MFCreateSample().map_err(|e| EncodeError::Backend(format!("MFCreateSample: {e}")))?
        };

        let buffer: IMFMediaBuffer = if self.uses_d3d11_input {
            unsafe {
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_texture, 0, false)
                    .map_err(|e| EncodeError::Backend(format!("MFCreateDXGISurfaceBuffer: {e}")))?
            }
        } else {
            self.copy_nv12_to_memory_buffer(nv12_texture)?
        };

        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|e| EncodeError::Backend(format!("AddBuffer: {e}")))?;
            // Media Foundation timestamps are in 100-nanosecond units.
            sample
                .SetSampleTime((capture_ts_us.saturating_mul(10)) as i64)
                .map_err(|e| EncodeError::Backend(format!("SetSampleTime: {e}")))?;
            let dur_100ns = 10_000_000i64 / (self.config.fps.max(1) as i64);
            sample
                .SetSampleDuration(dur_100ns)
                .map_err(|e| EncodeError::Backend(format!("SetSampleDuration: {e}")))?;
        }
        Ok(sample)
    }

    fn copy_nv12_to_memory_buffer(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
    ) -> Result<IMFMediaBuffer, EncodeError> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { nv12_texture.GetDesc(&mut src_desc) };
        let w = src_desc.Width as usize;
        let h = src_desc.Height as usize;
        let uv_h = h / 2;
        let expected_bytes = w * h + w * uv_h;

        let need_new_staging = match &self.staging_nv12 {
            Some(tex) => {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { tex.GetDesc(&mut d) };
                d.Width != src_desc.Width || d.Height != src_desc.Height
            }
            None => true,
        };
        if need_new_staging {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: src_desc.Width,
                Height: src_desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut staging))
                    .map_err(|e| {
                        EncodeError::Backend(format!("CreateTexture2D staging NV12 failed: {e}"))
                    })?;
            }
            self.staging_nv12 = staging;
        }
        let staging = self
            .staging_nv12
            .as_ref()
            .ok_or_else(|| EncodeError::Backend("staging NV12 texture missing".into()))?;

        let mem_buf: IMFMediaBuffer = unsafe {
            MFCreateMemoryBuffer(expected_bytes as u32)
                .map_err(|e| EncodeError::Backend(format!("MFCreateMemoryBuffer in: {e}")))?
        };

        unsafe {
            self.context.CopyResource(staging, nv12_texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| EncodeError::Backend(format!("Map staging NV12 failed: {e}")))?;

            let mut dst_ptr: *mut u8 = std::ptr::null_mut();
            let lock_res = mem_buf.Lock(&mut dst_ptr, None, None);
            if let Err(e) = lock_res {
                self.context.Unmap(staging, 0);
                return Err(EncodeError::Backend(format!("MF input buffer Lock: {e}")));
            }

            let src_base = mapped.pData.cast::<u8>();
            let pitch = mapped.RowPitch as usize;
            let dst = std::slice::from_raw_parts_mut(dst_ptr, expected_bytes);

            // Copy Y plane (h rows of w bytes)
            for row in 0..h {
                let src_row = std::slice::from_raw_parts(src_base.add(row * pitch), w);
                dst[row * w..(row + 1) * w].copy_from_slice(src_row);
            }
            // Copy interleaved UV plane (h/2 rows of w bytes)
            let src_uv_base = src_base.add(h * pitch);
            let dst_uv_base = w * h;
            for row in 0..uv_h {
                let src_row = std::slice::from_raw_parts(src_uv_base.add(row * pitch), w);
                dst[dst_uv_base + row * w..dst_uv_base + (row + 1) * w].copy_from_slice(src_row);
            }

            let _ = mem_buf.Unlock();
            let _ = mem_buf.SetCurrentLength(expected_bytes as u32);
            self.context.Unmap(staging, 0);
        }

        Ok(mem_buf)
    }

    fn pull_output_frame(&mut self) -> Result<Option<EncodedVideoFrame>, EncodeError> {
        loop {
            let out_sample = if self.output_provides_samples {
                None
            } else {
                let s = unsafe {
                    MFCreateSample()
                        .map_err(|e| EncodeError::Backend(format!("MFCreateSample out: {e}")))?
                };
                let b = unsafe {
                    MFCreateMemoryBuffer(self.output_buffer_size)
                        .map_err(|e| EncodeError::Backend(format!("MFCreateMemoryBuffer: {e}")))?
                };
                unsafe {
                    s.AddBuffer(&b)
                        .map_err(|e| EncodeError::Backend(format!("AddBuffer out: {e}")))?;
                }
                Some(s)
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(out_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status: u32 = 0;
            let hr = unsafe { self.transform.ProcessOutput(0, &mut out_buf, &mut status) };

            let produced = unsafe { ManuallyDrop::take(&mut out_buf[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut out_buf[0].pEvents) };

            match hr {
                Ok(()) => {
                    let Some(out_s) = produced else {
                        return Ok(None);
                    };
                    let contig = unsafe {
                        out_s.ConvertToContiguousBuffer().map_err(|e| {
                            EncodeError::Backend(format!("ConvertToContiguous: {e}"))
                        })?
                    };
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut current_len: u32 = 0;
                    unsafe {
                        contig
                            .Lock(&mut ptr, None, Some(&mut current_len))
                            .map_err(|e| EncodeError::Backend(format!("Buffer Lock: {e}")))?;
                    }
                    let mut annex_b = if current_len > 0 && !ptr.is_null() {
                        unsafe { std::slice::from_raw_parts(ptr, current_len as usize) }.to_vec()
                    } else {
                        Vec::new()
                    };
                    unsafe {
                        let _ = contig.Unlock();
                    }
                    if annex_b.is_empty() {
                        return Ok(None);
                    }
                    self.cached_ps
                        .update_from_annex_b(self.config.codec, &annex_b);
                    let is_idr = annex_b_contains_idr(self.config.codec, &annex_b);
                    if is_idr {
                        annex_b = self.cached_ps.ensure_idr_inline(self.config.codec, annex_b);
                    }
                    // Never attribute a delayed output to the next input. Zero = unknown.
                    let pts_us = unsafe { out_s.GetSampleTime() }.unwrap_or(0).max(0) as u64 / 10;
                    let capture_ts_us = match &mut self.sample_clock {
                        Some(clock) => clock.restore(pts_us)?,
                        None => pts_us,
                    };
                    tracing::trace!(target: "mft_samples", pts_us, capture_ts_us,
                        qp = ?unsafe { out_s.GetUINT64(&windows::Win32::Media::MediaFoundation::MFSampleExtension_VideoEncodeQP) }.ok(),
                        duration_100ns = ?unsafe { out_s.GetSampleDuration() }.ok());
                    let mut recovery = Recovery::Normal;
                    if is_idr {
                        self.slot = None;
                        self.since_mark = 0;
                    }
                    if let Some((ts, intent)) = self.expected {
                        if ts == capture_ts_us {
                            self.expected = None;
                            let info = unsafe { out_s.GetUINT32(&INFO) }.ok();
                            match intent {
                                Recovery::Mark if !is_idr && info == Some(0) => {
                                    if let Some(poc) =
                                        super::ltr::poc(&self.cached_ps, &annex_b, None)
                                    {
                                        self.slot = Some((ts, poc));
                                        recovery = Recovery::Mark;
                                    }
                                }
                                Recovery::Ltr(key) if !is_idr && info == Some(0x1ffff) => {
                                    if let Some((slot, poc)) = self.slot {
                                        if slot == key
                                            && super::ltr::poc(&self.cached_ps, &annex_b, Some(poc))
                                                .is_some()
                                        {
                                            recovery = intent;
                                        }
                                    }
                                }
                                Recovery::Compact if is_idr => recovery = intent,
                                _ => {}
                            }
                        } else if capture_ts_us == 0 || capture_ts_us > ts {
                            self.expected = None;
                        }
                    }
                    return Ok(Some(EncodedVideoFrame {
                        recovery,
                        codec: self.config.codec,
                        is_idr,
                        capture_ts_us,
                        width: self.config.width,
                        height: self.config.height,
                        annex_b,
                    }));
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Ok(None);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Ok(avail) = unsafe { self.transform.GetOutputAvailableType(0, 0) } {
                        let _ = unsafe { self.transform.SetOutputType(0, &avail, 0) };
                        if let Ok(info) = unsafe { self.transform.GetOutputStreamInfo(0) } {
                            self.output_provides_samples =
                                (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                            self.output_buffer_size = info.cbSize.max(1024 * 1024);
                        }
                    }
                    continue;
                }
                Err(e) => {
                    return Err(EncodeError::Backend(format!(
                        "MFT ProcessOutput failed: {e}"
                    )));
                }
            }
        }
    }
}

impl HardwareVideoEncoder for MftHardwareEncoder {
    fn tier(&self) -> EncoderTier {
        self.tier
    }

    fn codec(&self) -> VideoCodec {
        self.config.codec
    }

    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn drain_ready(&mut self) -> Result<Vec<EncodedVideoFrame>, EncodeError> {
        let mut frames = Vec::new();
        if self.is_async {
            self.pump(&mut frames, false, false)?;
        }
        Ok(frames)
    }

    fn intel_hevc(&self) -> bool {
        // Intel HEVC on a hybrid desktop stalled for >1 s per cold change
        // without reducing bytes/frame. Still allow recovery from a low start.
        self.tier == EncoderTier::MediaFoundationHw
            && self.config.codec == VideoCodec::Hevc
            && self.friendly_name.starts_with("Intel")
    }

    fn keep_on_rate_rejection(&self, desired: u32) -> bool {
        self.intel_hevc() && desired <= self.config.bitrate_bps
    }

    fn rate_control(&self) -> (bool, Option<u32>) {
        self.rate
    }

    fn prepare(&mut self, plan: Recovery) -> bool {
        self.plan = plan;
        matches!(plan,Recovery::Ltr(ts) if self.slot.is_some_and(|(stamp,_)|stamp==ts) && self.expected.is_none())
    }

    fn encode_nv12(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        capture_ts_us: u64,
        force_idr: bool,
    ) -> Result<Vec<EncodedVideoFrame>, EncodeError> {
        let mut frames = Vec::new();
        if self.is_async && self.pending_need_input == 0 {
            self.pump(&mut frames, true, true)?;
        }
        let mut force_idr = force_idr;
        let mut plan = std::mem::take(&mut self.plan);
        let mut restore = None;
        if let Some(api) = &self.codec_api {
            self.since_mark = self.since_mark.saturating_add(1);
            if let Recovery::Ltr(key) = plan {
                if !force_idr
                    && self.slot.is_some_and(|(ts, _)| ts == key)
                    && self.expected.is_none()
                    && configure(api, &USE, 0x10001u32.into()).is_ok()
                {
                    self.expected = Some((capture_ts_us, plan));
                } else {
                    force_idr = true;
                    plan = Recovery::Compact;
                }
            } else if self.ltr
                && !force_idr
                && self.expected.is_none()
                && (self.since_mark == 2 || self.since_mark >= 8)
            {
                self.slot = None;
                if configure(api, &MARK, 0u32.into()).is_ok() {
                    self.expected = Some((capture_ts_us, Recovery::Mark));
                    self.since_mark = 2;
                } else {
                    self.ltr = false;
                }
            }
            if force_idr && plan == Recovery::Compact {
                if let Some(qp) = read_u32(api, &MIN_QP).filter(|v| *v < 40) {
                    if configure(api, &MIN_QP, 40u32.into()).is_ok() {
                        restore = Some(qp);
                        if read_u32(api, &MIN_QP) == Some(40) {
                            self.expected = Some((capture_ts_us, Recovery::Compact));
                        }
                    }
                }
            }
        }
        if force_idr {
            if let Some(api) = &self.codec_api {
                let _ = configure(api, &CODECAPI_AVEncVideoForceKeyFrame, 1u32.into());
            }
        }
        let pts_us = match &mut self.sample_clock {
            Some(clock) => clock.submit(capture_ts_us, self.config.fps)?,
            None => capture_ts_us,
        };
        let sample = self.build_input_sample(nv12_texture, pts_us)?;
        self.pending_need_input = self.pending_need_input.saturating_sub(1);
        unsafe { self.transform.ProcessInput(0, &sample, 0) }
            .map_err(|e| EncodeError::Backend(format!("MFT ProcessInput: {e}")))?;
        if self.is_async {
            self.pump(&mut frames, false, true)?;
        } else {
            frames.extend(self.pull_output_frame()?);
        }
        // Errors above retire this transform. Never keep streaming at reduced
        // quality if the driver did not restore the exact previous setting.
        if let (Some(api), Some(qp)) = (&self.codec_api, restore) {
            configure(api, &MIN_QP, qp.into()).map_err(EncodeError::Backend)?;
            if read_u32(api, &MIN_QP) != Some(qp) {
                return Err(EncodeError::Backend("recovery QP restore failed".into()));
            }
        }
        Ok(frames)
    }

    fn reconfigure_bitrate(&mut self, new_bitrate_bps: u32) -> Result<(), EncodeError> {
        let clamped = new_bitrate_bps.clamp(1_000_000, super::MAX_BITRATE_BPS);
        let api = self
            .codec_api
            .as_ref()
            .ok_or_else(|| EncodeError::Unavailable("ICodecAPI".into()))?;
        configure(api, &CODECAPI_AVEncCommonMeanBitRate, clamped.into())
            .map_err(EncodeError::Backend)?;
        trace_rate("dynamic", &self.transform, Some(api));
        let actual = read_u32(api, &CODECAPI_AVEncCommonMeanBitRate);
        if actual.is_some_and(|value| value != clamped) {
            return Err(EncodeError::Backend(format!("bitrate readback {actual:?}")));
        }
        tracing::info!(target_bps = clamped, readback_bps = ?actual, "MFT mean bitrate (None is unverified)");
        self.config.bitrate_bps = clamped;
        Ok(())
    }
}

impl MftHardwareEncoder {
    fn pump(
        &mut self,
        frames: &mut Vec<EncodedVideoFrame>,
        need_input: bool,
        wait: bool,
    ) -> Result<(), EncodeError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(350);
        let mut seen = 0u32;
        loop {
            if frames.len() >= 8 || seen >= 64 {
                return Err(EncodeError::Backend(
                    "MFT output stalled or excessive backlog".into(),
                ));
            }
            let event = {
                let generator = self
                    .event_gen
                    .as_ref()
                    .ok_or_else(|| EncodeError::Backend("missing event generator".into()))?;
                let (waiter, callback) = self
                    .event_waiter
                    .as_ref()
                    .ok_or_else(|| EncodeError::Backend("missing event waiter".into()))?;
                let async_res = match waiter.next(wait, deadline, || unsafe {
                    generator.BeginGetEvent(callback, None)
                }) {
                    Ok(Some(res)) => res,
                    Ok(None) => return Ok(()),
                    Err(WaitError::Timeout) => {
                        return Err(EncodeError::Backend(
                            "MFT output stalled or excessive backlog".into(),
                        ));
                    }
                    Err(WaitError::Closed) => {
                        return Err(EncodeError::Backend("MFT event waiter closed".into()));
                    }
                    Err(WaitError::Arm(e)) => {
                        return Err(EncodeError::Backend(format!("MFT BeginGetEvent: {e}")));
                    }
                };
                let async_res = async_res.ok_or_else(|| {
                    EncodeError::Backend("MFT Invoke missing IMFAsyncResult".into())
                })?;
                unsafe { generator.EndGetEvent(&async_res) }
                    .map_err(|e| EncodeError::Backend(format!("MFT EndGetEvent: {e}")))?
            };
            seen += 1;
            let kind =
                unsafe { event.GetType() }.map_err(|e| EncodeError::Backend(e.to_string()))?;
            if kind == METransformNeedInput.0 as u32 {
                self.pending_need_input = self.pending_need_input.saturating_add(1);
                return Ok(());
            }
            if kind == METransformHaveOutput.0 as u32 {
                frames.extend(self.pull_output_frame()?);
                if !need_input {
                    return Ok(());
                }
            }
        }
    }
}

impl Drop for MftHardwareEncoder {
    fn drop(&mut self) {
        if let Some((waiter, _)) = &self.event_waiter {
            waiter.close();
        }
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        if self.is_async {
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = unsafe { shutdown.Shutdown() };
            }
        }
        // Release event/codec COM references before `_mf_guard` calls MFShutdown.
        self.event_waiter = None;
        self.event_gen = None;
        self.codec_api = None;
    }
}

fn build_output_media_type(
    out_subtype: GUID,
    config: &EncoderConfig,
    yuv_matrix: u32,
    profile: Option<u32>,
    with_color_tags: bool,
) -> Result<IMFMediaType, EncodeError> {
    let out_type: IMFMediaType = unsafe {
        MFCreateMediaType()
            .map_err(|e| EncodeError::Backend(format!("MFCreateMediaType out: {e}")))?
    };
    unsafe {
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &out_subtype)
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        out_type
            .SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps)
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        out_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        out_type
            .SetUINT64(
                &MF_MT_FRAME_SIZE,
                pack_u32_pair(config.width, config.height),
            )
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps.max(1), 1))
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        let _ = out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));
        if let Some(p) = profile {
            let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, p);
        }
        if with_color_tags {
            let _ = out_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MF_NOMINAL_RANGE_0_255);
            let _ = out_type.SetUINT32(&MF_MT_YUV_MATRIX, yuv_matrix);
        }
    }
    Ok(out_type)
}

fn build_input_media_type(
    config: &EncoderConfig,
    yuv_matrix: u32,
    with_color_tags: bool,
) -> Result<IMFMediaType, EncodeError> {
    let in_type: IMFMediaType = unsafe {
        MFCreateMediaType()
            .map_err(|e| EncodeError::Backend(format!("MFCreateMediaType in: {e}")))?
    };
    unsafe {
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        in_type
            .SetUINT64(
                &MF_MT_FRAME_SIZE,
                pack_u32_pair(config.width, config.height),
            )
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps.max(1), 1))
            .map_err(|e| EncodeError::Backend(e.to_string()))?;
        let _ = in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));
        if with_color_tags {
            let _ = in_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MF_NOMINAL_RANGE_0_255);
            let _ = in_type.SetUINT32(&MF_MT_YUV_MATRIX, yuv_matrix);
        }
    }
    Ok(in_type)
}

fn read_friendly_name(act: &IMFActivate) -> String {
    let Ok(len) = (unsafe { act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) }) else {
        return "Unknown MFT".to_string();
    };
    if len == 0 || len > 512 {
        return "Unknown MFT".to_string();
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    let mut actual = 0u32;
    if unsafe { act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut actual)) }.is_ok() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(actual as usize);
        return String::from_utf16_lossy(&buf[..end]);
    }
    "Unknown MFT".to_string()
}

#[cfg(test)]
mod hw_tests {
    use super::*;
    use crate::color::d3d11_nv12::D3d11Nv12Converter;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Multithread, D3D11_BIND_SHADER_RESOURCE,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
        D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    fn make_bgra_frame(device: &ID3D11Device, w: u32, h: u32, seed: u32) -> ID3D11Texture2D {
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let row = (y * w * 4) as usize;
            let shift = (seed.wrapping_mul(17) + y) & 0xff;
            for x in 0..w {
                let off = row + (x * 4) as usize;
                let v = ((x.wrapping_mul(3) ^ y.wrapping_mul(5)).wrapping_add(shift)) as u8;
                pixels[off] = v;
                pixels[off + 1] = v.wrapping_add(seed as u8);
                pixels[off + 2] = v.wrapping_mul(3);
                pixels[off + 3] = 255;
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) }.unwrap();
        tex.unwrap()
    }

    fn summarize(label: &str, samples_us: &mut [u64], frames_out: usize, elapsed: Duration) {
        samples_us.sort_unstable();
        let n = samples_us.len();
        let pct = |p: usize| samples_us[(n.saturating_sub(1)) * p / 100];
        let fps = frames_out as f64 / elapsed.as_secs_f64().max(1e-6);
        println!(
            "{label}: calls={n} out={frames_out} fps={fps:.1} encode_us[min={}, p50={}, p95={}, max={}]",
            samples_us[0],
            pct(50),
            pct(95),
            samples_us[n - 1]
        );
    }

    /// Isolated hardware MFT 4K60 latency/throughput & shutdown probe for Windows.
    /// Run with: `cargo test -p deskpane-media-win --lib hw_mft_4k60_probe -- --ignored --nocapture`
    #[test]
    #[ignore = "requires Windows D3D11 hardware HEVC MFT"]
    fn hw_mft_4k60_probe() {
        let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE(std::ptr::null_mut()),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .expect("D3D11CreateDevice hardware");
        }
        let device = device.unwrap();
        let context = context.unwrap();
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let (w, h) = (3840, 2160);
        let mut conv =
            D3d11Nv12Converter::new(&device, &context, w, h, ColorMatrix::Bt601FullRange)
                .expect("NV12 converter");
        let bgra: Vec<_> = (0..4).map(|i| make_bgra_frame(&device, w, h, i + 1)).collect();
        let mut cfg =
            EncoderConfig::for_display(VideoCodec::Hevc, w, h, 60, ColorMatrix::Bt601FullRange);
        cfg.recovery = true;
        let mut enc = MftHardwareEncoder::new_hardware(&device, cfg).expect("HW HEVC MFT");
        println!(
            "MFT: name={} is_async={} d3d11={} rate={:?}",
            enc.friendly_name(),
            enc.is_async,
            enc.uses_d3d11_input,
            enc.rate_control()
        );
        let mut ts_us = 1_000_000u64;
        for &bps in &[45_000_000u32, 100_000_000, 160_000_000] {
            let reconf = enc.reconfigure_bitrate(bps);
            println!("=== bitrate={}M reconf={reconf:?} ===", bps / 1_000_000);
            for (name, count, interval_us) in [
                ("paced_60fps", 180usize, 16_667u64),
                ("sparse_2fps", 12usize, 500_000u64),
                ("unpaced_burst", 120usize, 0u64),
            ] {
                let start = Instant::now();
                let mut times = Vec::with_capacity(count);
                let mut produced = 0usize;
                for i in 0..count {
                    if interval_us > 0 && i > 0 {
                        let target = start + Duration::from_micros(interval_us * i as u64);
                        if let Some(wait) = target.checked_duration_since(Instant::now()) {
                            std::thread::sleep(wait);
                        }
                    }
                    let nv12 = conv.convert(&bgra[i % bgra.len()], None).unwrap();
                    let t0 = Instant::now();
                    let out = enc.encode_nv12(&nv12, ts_us, i == 0).unwrap();
                    times.push(t0.elapsed().as_micros() as u64);
                    produced += out.len();
                    ts_us += interval_us.max(16_667);
                }
                summarize(name, &mut times, produced, start.elapsed());
            }
        }
        // Leave a non-blocking drain armed, then verify Drop shuts down cleanly without hanging.
        let _ = enc.drain_ready();
        drop(enc);
        if com_ok {
            unsafe { CoUninitialize() };
        }
    }
}
