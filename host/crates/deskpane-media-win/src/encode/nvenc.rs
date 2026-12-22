#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_char, c_void, CStr};
use std::ptr::null_mut;

use deskpane_protocol::VideoCodec;
use windows::core::{GUID, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::encode::{
    annex_b_contains_idr, EncodeError, EncodedVideoFrame, EncoderConfig, EncoderTier,
    HardwareVideoEncoder,
};

#[cfg(test)]
mod tests;

// NVIDIA Video Codec SDK 11.1 ABI. Keep the layouts and version words together.
// https://github.com/FFmpeg/nv-codec-headers/blob/n11.1.5.2/include/ffnvcodec/nvEncodeAPI.h
const NVENCAPI_MAJOR_VERSION: u32 = 11;
const NVENCAPI_MINOR_VERSION: u32 = 1;
const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

const fn nvenc_struct_version(ver: u32) -> u32 {
    NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}

const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = nvenc_struct_version(2);
const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = nvenc_struct_version(1);
const NV_ENC_PRESET_CONFIG_VER: u32 = nvenc_struct_version(4) | (1 << 31);
const NV_ENC_CONFIG_VER: u32 = nvenc_struct_version(7) | (1 << 31);
const NV_ENC_INITIALIZE_PARAMS_VER: u32 = nvenc_struct_version(5) | (1 << 31);
const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = nvenc_struct_version(1);
const NV_ENC_REGISTER_RESOURCE_VER: u32 = nvenc_struct_version(3);
const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = nvenc_struct_version(4);
const NV_ENC_PIC_PARAMS_VER: u32 = nvenc_struct_version(4) | (1 << 31);
const NV_ENC_LOCK_BITSTREAM_VER: u32 = nvenc_struct_version(1);
const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = nvenc_struct_version(1) | (1 << 31);

const NV_ENC_SUCCESS: u32 = 0;
const NV_ENC_ERR_OUT_OF_MEMORY: u32 = 10;
const NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY: u32 = 21;

const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
const NV_ENC_PARAMS_RC_CBR: u32 = 2;
const NV_ENC_MULTI_PASS_DISABLED: u32 = 0;
const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
const NV_ENC_PIC_TYPE_IDR: u32 = 0x3;
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
const H264_REPEAT_SPS_PPS: u32 = 1 << 12;
const HEVC_REPEAT_SPS_PPS: u32 = 1 << 7;
const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;

const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_values(
    0x6bc82762,
    0x4e63,
    0x4ca4,
    [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
);
const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_values(
    0x790cdc88,
    0x4522,
    0x4d7b,
    [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
);
const NV_ENC_PRESET_P3_GUID: GUID = GUID::from_values(
    0x36850110,
    0x3a07,
    0x441f,
    [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
);
const NV_ENC_H264_PROFILE_HIGH_GUID: GUID = GUID::from_values(
    0xe7cbc309,
    0x4f7a,
    0x4b89,
    [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
);
const NV_ENC_HEVC_PROFILE_MAIN_GUID: GUID = GUID::from_values(
    0xb514c39a,
    0xb55b,
    0x40fa,
    [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
);

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_QP {
    qpInterP: u32,
    qpInterB: u32,
    qpIntra: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_RC_PARAMS {
    version: u32,
    rateControlMode: u32,
    constQP: NV_ENC_QP,
    averageBitRate: u32,
    maxBitRate: u32,
    vbvBufferSize: u32,
    vbvInitialDelay: u32,
    /// Bit 5 = enableLookahead, Bit 9 = zeroReorderDelay
    flags: u32,
    minQP: NV_ENC_QP,
    maxQP: NV_ENC_QP,
    initialRCQP: NV_ENC_QP,
    temporallayerIdxMask: u32,
    temporalLayerQP: [u8; 8],
    targetQuality: u8,
    targetQualityLSB: u8,
    lookaheadDepth: u16,
    lowDelayKeyFrameScale: u8,
    reserved1: [u8; 3],
    qpMapMode: u32,
    multiPass: u32,
    alphaLayerBitrateRatio: u32,
    cbQPIndexOffset: i8,
    crQPIndexOffset: i8,
    reserved2: u16,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_VUI_PARAMETERS {
    overscanInfoPresentFlag: u32,
    overscanInfo: u32,
    videoSignalTypePresentFlag: u32,
    videoFormat: u32,
    videoFullRangeFlag: u32,
    colourDescriptionPresentFlag: u32,
    colourPrimaries: u32,
    transferCharacteristics: u32,
    colourMatrix: u32,
    chromaSampleLocationFlag: u32,
    chromaSampleLocationTop: u32,
    chromaSampleLocationBot: u32,
    bitstreamRestrictionFlag: u32,
    reserved: [u32; 15],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_H264 {
    flags: u32,
    level: u32,
    idrPeriod: u32,
    separateColourPlaneFlag: u32,
    disableDeblockingFilterIDC: u32,
    numTemporalLayers: u32,
    spsId: u32,
    ppsId: u32,
    adaptiveTransformMode: u32,
    fmoMode: u32,
    bdirectMode: u32,
    entropyCodingMode: u32,
    stereoMode: u32,
    intraRefreshPeriod: u32,
    intraRefreshCnt: u32,
    maxNumRefFrames: u32,
    sliceMode: u32,
    sliceModeData: u32,
    h264VUIParameters: NV_ENC_VUI_PARAMETERS,
    ltrNumFrames: u32,
    ltrTrustMode: u32,
    chromaFormatIDC: u32,
    maxTemporalLayers: u32,
    useBFramesAsRef: u32,
    numRefL0: u32,
    numRefL1: u32,
    reserved1: [u32; 267],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_HEVC {
    level: u32,
    tier: u32,
    minCUSize: u32,
    maxCUSize: u32,
    flags: u32,
    idrPeriod: u32,
    intraRefreshPeriod: u32,
    intraRefreshCnt: u32,
    maxNumRefFramesInDPB: u32,
    ltrNumFrames: u32,
    vpsId: u32,
    spsId: u32,
    ppsId: u32,
    sliceMode: u32,
    sliceModeData: u32,
    maxTemporalLayersMinus1: u32,
    hevcVUIParameters: NV_ENC_VUI_PARAMETERS,
    ltrTrustMode: u32,
    useBFramesAsRef: u32,
    numRefL0: u32,
    numRefL1: u32,
    reserved1: [u32; 214],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
union NV_ENC_CODEC_CONFIG {
    h264Config: NV_ENC_CONFIG_H264,
    hevcConfig: NV_ENC_CONFIG_HEVC,
    reserved: [u32; 320],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG {
    version: u32,
    profileGUID: GUID,
    gopLength: u32,
    frameIntervalP: i32,
    monoChromeEncoding: u32,
    frameFieldMode: u32,
    mvPrecision: u32,
    rcParams: NV_ENC_RC_PARAMS,
    encodeCodecConfig: NV_ENC_CODEC_CONFIG,
    reserved: [u32; 278],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_PRESET_CONFIG {
    version: u32,
    presetCfg: NV_ENC_CONFIG,
    reserved1: [u32; 255],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
    version: u32,
    deviceType: u32,
    device: *mut c_void,
    reserved: *mut c_void,
    apiVersion: u32,
    reserved1: [u32; 253],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE {
    counts: u32,
    reserved1: [u32; 3],
}

#[repr(C)]
struct NV_ENC_INITIALIZE_PARAMS {
    version: u32,
    encodeGUID: GUID,
    presetGUID: GUID,
    encodeWidth: u32,
    encodeHeight: u32,
    darWidth: u32,
    darHeight: u32,
    frameRateNum: u32,
    frameRateDen: u32,
    enableEncodeAsync: u32,
    enablePTD: u32,
    flags: u32,
    privDataSize: u32,
    privData: *mut c_void,
    encodeConfig: *mut NV_ENC_CONFIG,
    maxEncodeWidth: u32,
    maxEncodeHeight: u32,
    maxMEHintCountsPerBlock: [NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE; 2],
    tuningInfo: u32,
    bufferFormat: u32,
    reserved: [u32; 287],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NV_ENC_RECONFIGURE_PARAMS {
    version: u32,
    reInitEncodeParams: NV_ENC_INITIALIZE_PARAMS,
    /// Bit 0 = resetEncoder, Bit 1 = forceIDR
    flags: u32,
}

#[repr(C)]
struct NV_ENC_CREATE_BITSTREAM_BUFFER {
    version: u32,
    size: u32,
    memoryHeap: u32,
    reserved: u32,
    bitstreamBuffer: *mut c_void,
    bitstreamBufferPtr: *mut c_void,
    reserved1: [u32; 58],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NV_ENC_REGISTER_RESOURCE {
    version: u32,
    resourceType: u32,
    width: u32,
    height: u32,
    pitch: u32,
    subResourceIndex: u32,
    resourceToRegister: *mut c_void,
    registeredResource: *mut c_void,
    bufferFormat: u32,
    bufferUsage: u32,
    pInputFencePoint: *mut c_void,
    pOutputFencePoint: *mut c_void,
    reserved1: [u32; 247],
    reserved2: [*mut c_void; 60],
}

#[repr(C)]
struct NV_ENC_MAP_INPUT_RESOURCE {
    version: u32,
    subResourceIndex: u32,
    inputResource: *mut c_void,
    registeredResource: *mut c_void,
    mappedResource: *mut c_void,
    mappedBufferFmt: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 63],
}

// PTD leaves this union zeroed. Both codec members include pointers and
// exceed the header's uint32_t reserved[256] member. Preserve their alignment.
#[repr(C)]
struct NV_ENC_CODEC_PIC_PARAMS {
    #[cfg(target_pointer_width = "64")]
    opaque: [u64; 192],
    #[cfg(target_pointer_width = "32")]
    opaque: [u32; 320],
}

#[repr(C)]
struct NV_ENC_PIC_PARAMS {
    version: u32,
    inputWidth: u32,
    inputHeight: u32,
    inputPitch: u32,
    encodePicFlags: u32,
    frameIdx: u32,
    inputTimeStamp: u64,
    inputDuration: u64,
    inputBuffer: *mut c_void,
    outputBitstream: *mut c_void,
    completionEvent: *mut c_void,
    bufferFmt: u32,
    pictureStruct: u32,
    pictureType: u32,
    codecPicParams: NV_ENC_CODEC_PIC_PARAMS,
    meHintCountsPerBlock: [NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE; 2],
    meExternalHints: *mut c_void,
    reserved1: [u32; 6],
    reserved2: [*mut c_void; 2],
    qpDeltaMap: *mut i8,
    qpDeltaMapSize: u32,
    reservedBitFields: u32,
    meHintRefPicDist: [u16; 2],
    alphaBuffer: *mut c_void,
    reserved3: [u32; 286],
    reserved4: [*mut c_void; 59],
}

#[repr(C)]
struct NV_ENC_LOCK_BITSTREAM {
    version: u32,
    /// Bit 0 = doNotWait
    flags: u32,
    outputBitstream: *mut c_void,
    sliceOffsets: *mut u32,
    frameIdx: u32,
    hwEncodeStatus: u32,
    numSlices: u32,
    bitstreamSizeInBytes: u32,
    outputTimeStamp: u64,
    outputDuration: u64,
    bitstreamBufferPtr: *mut c_void,
    pictureType: u32,
    pictureStruct: u32,
    frameAvgQP: u32,
    frameSatd: u32,
    ltrFrameIdx: u32,
    ltrFrameBitmap: u32,
    temporalId: u32,
    reserved: [u32; 12],
    intraMBCount: u32,
    interMBCount: u32,
    averageMVX: i32,
    averageMVY: i32,
    alphaLayerSizeInBytes: u32,
    reserved1: [u32; 218],
    reserved2: [*mut c_void; 64],
}

type FnNvEncodeAPICreateInstance =
    unsafe extern "system" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> u32;
type FnNvEncodeAPIGetMaxSupportedVersion = unsafe extern "system" fn(*mut u32) -> u32;

#[repr(C)]
struct NV_ENCODE_API_FUNCTION_LIST {
    version: u32,
    reserved: u32,
    nvEncOpenEncodeSession: Option<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> u32>,
    nvEncGetEncodeGUIDCount: Option<unsafe extern "system" fn(*mut c_void, *mut u32) -> u32>,
    nvEncGetEncodeProfileGUIDCount: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> u32>,
    nvEncGetEncodeProfileGUIDs: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut GUID, u32, *mut u32) -> u32>,
    nvEncGetEncodeGUIDs: Option<unsafe extern "system" fn(*mut c_void, *mut GUID, u32, *mut u32) -> u32>,
    nvEncGetInputFormatCount: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> u32>,
    nvEncGetInputFormats: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32, u32, *mut u32) -> u32>,
    nvEncGetEncodeCaps: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut c_void, *mut i32) -> u32>,
    nvEncGetEncodePresetCount: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> u32>,
    nvEncGetEncodePresetGUIDs: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut GUID, u32, *mut u32) -> u32>,
    nvEncGetEncodePresetConfig: Option<unsafe extern "system" fn(*mut c_void, GUID, GUID, *mut NV_ENC_PRESET_CONFIG) -> u32>,
    nvEncInitializeEncoder: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_INITIALIZE_PARAMS) -> u32>,
    nvEncCreateInputBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncDestroyInputBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncCreateBitstreamBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_CREATE_BITSTREAM_BUFFER) -> u32>,
    nvEncDestroyBitstreamBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncEncodePicture: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_PIC_PARAMS) -> u32>,
    nvEncLockBitstream: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_LOCK_BITSTREAM) -> u32>,
    nvEncUnlockBitstream: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncLockInputBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncUnlockInputBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncGetEncodeStats: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncGetSequenceParams: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncRegisterAsyncEvent: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncUnregisterAsyncEvent: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncMapInputResource: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_MAP_INPUT_RESOURCE) -> u32>,
    nvEncUnmapInputResource: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncDestroyEncoder: Option<unsafe extern "system" fn(*mut c_void) -> u32>,
    nvEncInvalidateRefFrames: Option<unsafe extern "system" fn(*mut c_void, u64) -> u32>,
    nvEncOpenEncodeSessionEx: Option<unsafe extern "system" fn(*mut NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, *mut *mut c_void) -> u32>,
    nvEncRegisterResource: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_REGISTER_RESOURCE) -> u32>,
    nvEncUnregisterResource: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncReconfigureEncoder: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_RECONFIGURE_PARAMS) -> u32>,
    reserved1: *mut c_void,
    nvEncCreateMVBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncDestroyMVBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32>,
    nvEncRunMotionEstimationOnly: Option<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> u32>,
    nvEncGetLastErrorString: Option<unsafe extern "system" fn(*mut c_void) -> *const c_char>,
    nvEncSetIOCudaStreams: Option<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> u32>,
    nvEncGetEncodePresetConfigEx: Option<unsafe extern "system" fn(*mut c_void, GUID, GUID, u32, *mut NV_ENC_PRESET_CONFIG) -> u32>,
    nvEncGetSequenceParamEx: Option<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> u32>,
    reserved2: [*mut c_void; 277],
}

/// Pure-Rust dynamically loaded Tier-1 NVIDIA NVENC D3D11 hardware encoder (`nvEncodeAPI64.dll`).
///
/// Zero external C SDK or CMake dependency; strictly configured for Ultra-Low-Latency (`P3`),
/// zero B-frames (`frameIntervalP = 1`), zero reorder delay, disabled lookahead, single-frame CBR
/// VBV, infinite GOP + `repeatSPSPPS = 1`, Full-Range VUI, and dynamic `nvEncReconfigureEncoder`.
pub struct NvencEncoder {
    dll: HMODULE,
    api: Box<NV_ENCODE_API_FUNCTION_LIST>,
    encoder: *mut c_void,
    bitstream_buffer: *mut c_void,
    // Keep the external D3D11 resource alive until NVENC unregisters it.
    registered_tex: Option<ID3D11Texture2D>,
    registered_resource: *mut c_void,
    enc_config: Box<NV_ENC_CONFIG>,
    config: EncoderConfig,
    codec_guid: GUID,
    frame_idx: u32,
}

unsafe impl Send for NvencEncoder {}

impl NvencEncoder {
    pub fn new(device: &ID3D11Device, config: EncoderConfig) -> Result<Self, EncodeError> {
        let (codec_guid, profile_guid) = match config.codec {
            VideoCodec::Hevc => (NV_ENC_CODEC_HEVC_GUID, NV_ENC_HEVC_PROFILE_MAIN_GUID),
            VideoCodec::H264 => (NV_ENC_CODEC_H264_GUID, NV_ENC_H264_PROFILE_HIGH_GUID),
            VideoCodec::Av1 => return Err(EncodeError::UnsupportedCodec(VideoCodec::Av1)),
        };

        let dll_name: Vec<u16> = "nvEncodeAPI64.dll\0".encode_utf16().collect();
        let dll = unsafe { LoadLibraryW(PCWSTR(dll_name.as_ptr())) }
            .map_err(|e| EncodeError::Unavailable(format!("nvEncodeAPI64.dll not found: {e}")))?;

        let init_result = (|| -> Result<Self, EncodeError> {
            let max_ver_sym = unsafe {
                GetProcAddress(
                    dll,
                    PCSTR(c"NvEncodeAPIGetMaxSupportedVersion".as_ptr().cast()),
                )
            };
            if let Some(sym) = max_ver_sym {
                let get_max: FnNvEncodeAPIGetMaxSupportedVersion =
                    unsafe { std::mem::transmute(sym) };
                let mut driver_ver = 0u32;
                let st = unsafe { get_max(&mut driver_ver) };
                if st == NV_ENC_SUCCESS {
                    let drv_major = driver_ver >> 4;
                    let drv_minor = driver_ver & 0xF;
                    if (drv_major, drv_minor) < (NVENCAPI_MAJOR_VERSION, NVENCAPI_MINOR_VERSION) {
                        return Err(EncodeError::Unavailable(format!(
                            "NVENC driver API {drv_major}.{drv_minor} < required {NVENCAPI_MAJOR_VERSION}.{NVENCAPI_MINOR_VERSION}"
                        )));
                    }
                }
            }

            let create_sym = unsafe {
                GetProcAddress(dll, PCSTR(c"NvEncodeAPICreateInstance".as_ptr().cast()))
            }
            .ok_or_else(|| {
                EncodeError::Unavailable("NvEncodeAPICreateInstance symbol missing".into())
            })?;
            let create_fn: FnNvEncodeAPICreateInstance = unsafe { std::mem::transmute(create_sym) };

            let mut api: Box<NV_ENCODE_API_FUNCTION_LIST> =
                Box::new(unsafe { std::mem::zeroed() });
            api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
            let st = unsafe { create_fn(api.as_mut()) };
            if st != NV_ENC_SUCCESS {
                return Err(EncodeError::Unavailable(format!(
                    "NvEncodeAPICreateInstance failed with status {st}"
                )));
            }

            let open_ex = api
                .nvEncOpenEncodeSessionEx
                .ok_or_else(|| EncodeError::Unavailable("nvEncOpenEncodeSessionEx missing".into()))?;
            let get_preset_ex = api
                .nvEncGetEncodePresetConfigEx
                .ok_or_else(|| EncodeError::Unavailable("nvEncGetEncodePresetConfigEx missing".into()))?;
            let init_fn = api
                .nvEncInitializeEncoder
                .ok_or_else(|| EncodeError::Unavailable("nvEncInitializeEncoder missing".into()))?;
            let create_bs = api.nvEncCreateBitstreamBuffer.ok_or_else(|| {
                EncodeError::Unavailable("nvEncCreateBitstreamBuffer missing".into())
            })?;
            let mut open_params: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS =
                unsafe { std::mem::zeroed() };
            open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
            open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
            open_params.device = windows::core::Interface::as_raw(device);
            open_params.apiVersion = NVENCAPI_VERSION;

            let mut encoder: *mut c_void = null_mut();
            let st = unsafe { open_ex(&mut open_params, &mut encoder) };
            if st == NV_ENC_ERR_OUT_OF_MEMORY || st == NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY {
                return Err(EncodeError::SessionLimit(format!(
                    "nvEncOpenEncodeSessionEx failed with status {st}"
                )));
            }
            if st != NV_ENC_SUCCESS || encoder.is_null() {
                return Err(EncodeError::Unavailable(format!(
                    "nvEncOpenEncodeSessionEx failed with status {st}"
                )));
            }

            // Read the driver-owned string before any cleanup call can replace it.
            // Keep that detail in local logs only, never in a remote error message.
            let fail = |operation: &'static str, status: u32| {
                if let Some(last_error) = api.nvEncGetLastErrorString {
                    let message = unsafe { last_error(encoder) };
                    if !message.is_null() {
                        let detail = unsafe { CStr::from_ptr(message) }.to_string_lossy();
                        tracing::warn!(
                            operation, status, codec = config.codec.label(),
                            detail = ?detail.trim(), "NVENC driver diagnostic"
                        );
                    }
                }
                destroy_encoder_raw(&api, encoder);
                init_error(operation, status)
            };

            // Query Ultra-Low-Latency P3 preset config as baseline.
            let mut preset_cfg: NV_ENC_PRESET_CONFIG = unsafe { std::mem::zeroed() };
            preset_cfg.version = NV_ENC_PRESET_CONFIG_VER;
            preset_cfg.presetCfg.version = NV_ENC_CONFIG_VER;
            let st = unsafe {
                get_preset_ex(
                    encoder,
                    codec_guid,
                    NV_ENC_PRESET_P3_GUID,
                    NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                    &mut preset_cfg,
                )
            };
            if st != NV_ENC_SUCCESS {
                return Err(fail("nvEncGetEncodePresetConfigEx", st));
            }

            let mut enc_config = Box::new(preset_cfg.presetCfg);
            enc_config.version = NV_ENC_CONFIG_VER;
            enc_config.profileGUID = profile_guid;
            // Infinite GOP + zero B-frames + zero reorder delay + disabled lookahead + tight 1-frame CBR VBV.
            enc_config.gopLength = NVENC_INFINITE_GOPLENGTH;
            enc_config.frameIntervalP = 1;
            enc_config.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
            enc_config.rcParams.averageBitRate = config.bitrate_bps;
            enc_config.rcParams.maxBitRate = config.bitrate_bps;
            let vbv = config.single_frame_vbv_bits();
            enc_config.rcParams.vbvBufferSize = vbv;
            enc_config.rcParams.vbvInitialDelay = vbv;
            enc_config.rcParams.multiPass = NV_ENC_MULTI_PASS_DISABLED;
            enc_config.rcParams.lowDelayKeyFrameScale = 1;
            enc_config.rcParams.lookaheadDepth = 0;
            // Clear enableLookahead (bit 5), set zeroReorderDelay (bit 9).
            enc_config.rcParams.flags &= !(1 << 5);
            enc_config.rcParams.flags |= 1 << 9;

            configure_codec(&config, &mut enc_config.encodeCodecConfig);

            let mut init_params = build_init_params(codec_guid, &config, enc_config.as_mut());
            let st = unsafe { init_fn(encoder, &mut init_params) };
            if st != NV_ENC_SUCCESS {
                return Err(fail("nvEncInitializeEncoder", st));
            }

            let mut bs_params: NV_ENC_CREATE_BITSTREAM_BUFFER = unsafe { std::mem::zeroed() };
            bs_params.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
            let st = unsafe { create_bs(encoder, &mut bs_params) };
            if st != NV_ENC_SUCCESS || bs_params.bitstreamBuffer.is_null() {
                return Err(fail("nvEncCreateBitstreamBuffer", st));
            }

            Ok(Self {
                dll,
                api,
                encoder,
                bitstream_buffer: bs_params.bitstreamBuffer,
                registered_tex: None,
                registered_resource: null_mut(),
                enc_config,
                config,
                codec_guid,
                frame_idx: 0,
            })
        })();

        if init_result.is_err() {
            unsafe {
                let _ = FreeLibrary(dll);
            }
        }
        init_result
    }

    fn ensure_registered(&mut self, nv12_tex: &ID3D11Texture2D) -> Result<*mut c_void, EncodeError> {
        let raw_tex = windows::core::Interface::as_raw(nv12_tex);
        if self.registered_tex.as_ref() == Some(nv12_tex) {
            return Ok(self.registered_resource);
        }

        if !self.registered_resource.is_null() {
            let unreg = self.api.nvEncUnregisterResource.ok_or_else(|| {
                EncodeError::Backend("nvEncUnregisterResource missing".into())
            })?;
            let st = unsafe { unreg(self.encoder, self.registered_resource) };
            if st != NV_ENC_SUCCESS {
                return Err(EncodeError::Backend(format!(
                    "nvEncUnregisterResource failed with status {st}"
                )));
            }
            self.registered_resource = null_mut();
            self.registered_tex = None;
        }

        let reg_fn = self
            .api
            .nvEncRegisterResource
            .ok_or_else(|| EncodeError::Backend("nvEncRegisterResource missing".into()))?;
        let mut reg: NV_ENC_REGISTER_RESOURCE = unsafe { std::mem::zeroed() };
        reg.version = NV_ENC_REGISTER_RESOURCE_VER;
        reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.width = self.config.width;
        reg.height = self.config.height;
        reg.pitch = 0;
        reg.resourceToRegister = raw_tex;
        reg.bufferFormat = NV_ENC_BUFFER_FORMAT_NV12;

        let st = unsafe { reg_fn(self.encoder, &mut reg) };
        if st != NV_ENC_SUCCESS || reg.registeredResource.is_null() {
            return Err(EncodeError::Backend(format!(
                "nvEncRegisterResource failed with status {st}"
            )));
        }
        self.registered_tex = Some(nv12_tex.clone());
        self.registered_resource = reg.registeredResource;
        Ok(self.registered_resource)
    }
}

impl HardwareVideoEncoder for NvencEncoder {
    fn tier(&self) -> EncoderTier {
        EncoderTier::Nvenc
    }

    fn codec(&self) -> VideoCodec {
        self.config.codec
    }

    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn encode_nv12(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        capture_ts_us: u64,
        force_idr: bool,
    ) -> Result<Vec<EncodedVideoFrame>, EncodeError> {
        let reg_handle = self.ensure_registered(nv12_texture)?;

        let map_fn = self
            .api
            .nvEncMapInputResource
            .ok_or_else(|| EncodeError::Backend("nvEncMapInputResource missing".into()))?;
        let unmap_fn = self
            .api
            .nvEncUnmapInputResource
            .ok_or_else(|| EncodeError::Backend("nvEncUnmapInputResource missing".into()))?;
        let encode_fn = self
            .api
            .nvEncEncodePicture
            .ok_or_else(|| EncodeError::Backend("nvEncEncodePicture missing".into()))?;
        let lock_fn = self
            .api
            .nvEncLockBitstream
            .ok_or_else(|| EncodeError::Backend("nvEncLockBitstream missing".into()))?;
        let unlock_fn = self
            .api
            .nvEncUnlockBitstream
            .ok_or_else(|| EncodeError::Backend("nvEncUnlockBitstream missing".into()))?;

        let mut map_params: NV_ENC_MAP_INPUT_RESOURCE = unsafe { std::mem::zeroed() };
        map_params.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
        map_params.registeredResource = reg_handle;
        let st = unsafe { map_fn(self.encoder, &mut map_params) };
        if st != NV_ENC_SUCCESS || map_params.mappedResource.is_null() {
            return Err(EncodeError::Backend(format!(
                "nvEncMapInputResource failed with status {st}"
            )));
        }

        let mut pic: NV_ENC_PIC_PARAMS = unsafe { std::mem::zeroed() };
        pic.version = NV_ENC_PIC_PARAMS_VER;
        pic.inputWidth = self.config.width;
        pic.inputHeight = self.config.height;
        pic.inputPitch = self.config.width;
        pic.inputBuffer = map_params.mappedResource;
        pic.outputBitstream = self.bitstream_buffer;
        pic.bufferFmt = NV_ENC_BUFFER_FORMAT_NV12;
        pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        pic.frameIdx = self.frame_idx;
        pic.inputTimeStamp = capture_ts_us;
        if force_idr || self.frame_idx == 0 {
            pic.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }
        self.frame_idx = self.frame_idx.wrapping_add(1);

        let enc_status = unsafe { encode_fn(self.encoder, &mut pic) };
        // The driver can still read the mapped texture after EncodePicture.
        // In synchronous mode LockBitstream is the completion barrier.
        let unmap = || unsafe { unmap_fn(self.encoder, map_params.mappedResource) };
        if enc_status != NV_ENC_SUCCESS {
            unmap();
            return Err(EncodeError::Backend(format!(
                "nvEncEncodePicture failed with status {enc_status}"
            )));
        }

        let mut lock_params: NV_ENC_LOCK_BITSTREAM = unsafe { std::mem::zeroed() };
        lock_params.version = NV_ENC_LOCK_BITSTREAM_VER;
        lock_params.outputBitstream = self.bitstream_buffer;
        let st = unsafe { lock_fn(self.encoder, &mut lock_params) };
        if st != NV_ENC_SUCCESS {
            unmap();
            return Err(EncodeError::Backend(format!(
                "nvEncLockBitstream failed with status {st}"
            )));
        }

        let size = lock_params.bitstreamSizeInBytes as usize;
        let annex_b = if size > 0 && !lock_params.bitstreamBufferPtr.is_null() {
            unsafe { std::slice::from_raw_parts(lock_params.bitstreamBufferPtr.cast::<u8>(), size) }
                .to_vec()
        } else {
            Vec::new()
        };
        let is_idr = lock_params.pictureType == NV_ENC_PIC_TYPE_IDR
            || annex_b_contains_idr(self.config.codec, &annex_b);

        let unlock_status = unsafe { unlock_fn(self.encoder, self.bitstream_buffer) };
        let unmap_status = unmap();
        if unlock_status != NV_ENC_SUCCESS {
            return Err(EncodeError::Backend(format!(
                "nvEncUnlockBitstream failed with status {unlock_status}"
            )));
        }
        if unmap_status != NV_ENC_SUCCESS {
            return Err(EncodeError::Backend(format!(
                "nvEncUnmapInputResource failed with status {unmap_status}"
            )));
        }

        if annex_b.is_empty() {
            return Ok(Vec::new());
        }

        Ok(vec![EncodedVideoFrame {
            recovery: Default::default(),
            codec: self.config.codec,
            is_idr,
            capture_ts_us,
            width: self.config.width,
            height: self.config.height,
            annex_b,
        }])
    }

    fn reconfigure_bitrate(&mut self, new_bitrate_bps: u32) -> Result<(), EncodeError> {
        let clamped = new_bitrate_bps.clamp(1_000_000, super::MAX_BITRATE_BPS);
        let mut config = self.config.clone();
        let mut enc_config = self.enc_config.clone();
        config.bitrate_bps = clamped;
        enc_config.rcParams.averageBitRate = clamped;
        enc_config.rcParams.maxBitRate = clamped;
        let vbv = config.single_frame_vbv_bits();
        enc_config.rcParams.vbvBufferSize = vbv;
        enc_config.rcParams.vbvInitialDelay = vbv;

        let reconfig_fn = self
            .api
            .nvEncReconfigureEncoder
            .ok_or_else(|| EncodeError::Backend("nvEncReconfigureEncoder missing".into()))?;
        let mut params = NV_ENC_RECONFIGURE_PARAMS {
            version: NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: build_init_params(
                self.codec_guid,
                &config,
                enc_config.as_mut(),
            ),
            flags: 0,
        };
        let st = unsafe { reconfig_fn(self.encoder, &mut params) };
        if st != NV_ENC_SUCCESS {
            return Err(EncodeError::Backend(format!(
                "nvEncReconfigureEncoder failed with status {st}"
            )));
        }
        self.config = config;
        self.enc_config = enc_config;
        Ok(())
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        if !self.registered_resource.is_null() {
            if let Some(unreg) = self.api.nvEncUnregisterResource {
                unsafe {
                    let _ = unreg(self.encoder, self.registered_resource);
                }
            }
            self.registered_resource = null_mut();
        }
        if !self.bitstream_buffer.is_null() {
            if let Some(destroy_bs) = self.api.nvEncDestroyBitstreamBuffer {
                unsafe {
                    let _ = destroy_bs(self.encoder, self.bitstream_buffer);
                }
            }
            self.bitstream_buffer = null_mut();
        }
        destroy_encoder_raw(&self.api, self.encoder);
        self.encoder = null_mut();
        unsafe {
            let _ = FreeLibrary(self.dll);
        }
    }
}

fn init_error(operation: &str, status: u32) -> EncodeError {
    let reason = match status {
        0 => "null handle",
        8 => "NV_ENC_ERR_INVALID_PARAM",
        12 => "NV_ENC_ERR_UNSUPPORTED_PARAM",
        15 => "NV_ENC_ERR_INVALID_VERSION",
        _ => "NVENC failure",
    };
    EncodeError::Backend(format!("{operation} failed with status {status} ({reason})"))
}

fn configure_codec(config: &EncoderConfig, codec_config: &mut NV_ENC_CODEC_CONFIG) {
    let vui = NV_ENC_VUI_PARAMETERS {
        overscanInfoPresentFlag: 0,
        overscanInfo: 0,
        videoSignalTypePresentFlag: 1,
        videoFormat: 5, // Unspecified
        videoFullRangeFlag: 1,
        colourDescriptionPresentFlag: 1,
        colourPrimaries: config.color_matrix.vui_colour_primaries(),
        transferCharacteristics: config.color_matrix.vui_transfer_characteristics(),
        colourMatrix: config.color_matrix.vui_matrix_coefficients(),
        chromaSampleLocationFlag: 0,
        chromaSampleLocationTop: 0,
        chromaSampleLocationBot: 0,
        bitstreamRestrictionFlag: 0,
        reserved: [0; 15],
    };

    match config.codec {
        VideoCodec::Hevc => unsafe {
            codec_config.hevcConfig.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            codec_config.hevcConfig.flags |= HEVC_REPEAT_SPS_PPS;
            codec_config.hevcConfig.hevcVUIParameters = vui;
        },
        VideoCodec::H264 => unsafe {
            codec_config.h264Config.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            codec_config.h264Config.flags |= H264_REPEAT_SPS_PPS;
            codec_config.h264Config.h264VUIParameters = vui;
        },
        VideoCodec::Av1 => unreachable!(),
    }
}

fn build_init_params(
    codec_guid: GUID,
    config: &EncoderConfig,
    enc_config: *mut NV_ENC_CONFIG,
) -> NV_ENC_INITIALIZE_PARAMS {
    let mut init: NV_ENC_INITIALIZE_PARAMS = unsafe { std::mem::zeroed() };
    init.version = NV_ENC_INITIALIZE_PARAMS_VER;
    init.encodeGUID = codec_guid;
    init.presetGUID = NV_ENC_PRESET_P3_GUID;
    init.encodeWidth = config.width;
    init.encodeHeight = config.height;
    init.darWidth = config.width;
    init.darHeight = config.height;
    init.frameRateNum = config.fps.max(1);
    init.frameRateDen = 1;
    init.enableEncodeAsync = 0;
    init.enablePTD = 1;
    init.encodeConfig = enc_config;
    init.maxEncodeWidth = config.max_width.max(config.width);
    init.maxEncodeHeight = config.max_height.max(config.height);
    init.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
    // init.bufferFormat is D3D12-only. D3D11 supplies NV12 at registration.
    init
}

fn destroy_encoder_raw(api: &NV_ENCODE_API_FUNCTION_LIST, encoder: *mut c_void) {
    if !encoder.is_null() {
        if let Some(destroy) = api.nvEncDestroyEncoder {
            unsafe {
                let _ = destroy(encoder);
            }
        }
    }
}
