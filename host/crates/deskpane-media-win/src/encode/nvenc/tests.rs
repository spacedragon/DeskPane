use super::*;
use crate::encode::{create_hardware_encoder, split_annex_b_nalus, CachedParameterSets};
use crate::ColorMatrix;

// Independent expected values from nvEncodeAPI.h, SDK 11.1 (n11.1.5.2), Win64.
// The driver consumes whole structures, even when we only set a few fields.
#[cfg(target_pointer_width = "64")]
#[test]
fn sdk_11_1_win64_layouts() {
    use std::mem::{align_of, offset_of, size_of};

    macro_rules! layout {
        ($ty:ty, $size:expr, $align:expr, $($field:ident = $offset:expr),+ $(,)?) => {
            assert_eq!((size_of::<$ty>(), align_of::<$ty>()), ($size, $align), stringify!($ty));
            $(assert_eq!(offset_of!($ty, $field), $offset, stringify!($ty.$field));)+
        };
    }
    layout!(
        NV_ENCODE_API_FUNCTION_LIST,
        2552,
        8,
        nvEncInitializeEncoder = 96,
        nvEncCreateBitstreamBuffer = 120,
        nvEncEncodePicture = 136,
        nvEncLockBitstream = 144,
        nvEncMapInputResource = 208,
        nvEncDestroyEncoder = 224,
        nvEncOpenEncodeSessionEx = 240,
        nvEncRegisterResource = 248,
        nvEncReconfigureEncoder = 264,
        nvEncGetLastErrorString = 304,
        nvEncGetEncodePresetConfigEx = 320
    );
    layout!(
        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS,
        1552,
        8,
        device = 8,
        apiVersion = 24
    );
    layout!(NV_ENC_PRESET_CONFIG, 5128, 8, presetCfg = 8);
    layout!(
        NV_ENC_CONFIG,
        3584,
        8,
        rcParams = 40,
        encodeCodecConfig = 168
    );
    layout!(
        NV_ENC_RC_PARAMS,
        128,
        4,
        flags = 36,
        lookaheadDepth = 90,
        multiPass = 100
    );
    layout!(
        NV_ENC_CONFIG_H264,
        1792,
        8,
        flags = 0,
        idrPeriod = 8,
        h264VUIParameters = 72
    );
    layout!(
        NV_ENC_CONFIG_HEVC,
        1560,
        8,
        flags = 16,
        idrPeriod = 20,
        hevcVUIParameters = 64
    );
    layout!(
        NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE,
        16,
        4,
        reserved1 = 4
    );
    layout!(
        NV_ENC_INITIALIZE_PARAMS,
        1808,
        8,
        encodeConfig = 88,
        maxMEHintCountsPerBlock = 104,
        tuningInfo = 136,
        bufferFormat = 140
    );
    layout!(
        NV_ENC_RECONFIGURE_PARAMS,
        1824,
        8,
        reInitEncodeParams = 8,
        flags = 1816
    );
    layout!(NV_ENC_CREATE_BITSTREAM_BUFFER, 776, 8, bitstreamBuffer = 16);
    layout!(
        NV_ENC_REGISTER_RESOURCE,
        1536,
        8,
        resourceToRegister = 24,
        registeredResource = 32,
        bufferFormat = 40,
        pInputFencePoint = 48,
        reserved1 = 64
    );
    layout!(
        NV_ENC_MAP_INPUT_RESOURCE,
        1544,
        8,
        registeredResource = 16,
        mappedResource = 24,
        mappedBufferFmt = 32
    );
    layout!(NV_ENC_CODEC_PIC_PARAMS, 1536, 8, opaque = 0);
    layout!(
        NV_ENC_PIC_PARAMS,
        3344,
        8,
        inputBuffer = 40,
        outputBitstream = 48,
        codecPicParams = 80,
        meHintCountsPerBlock = 1616,
        meExternalHints = 1648,
        qpDeltaMap = 1696,
        alphaBuffer = 1720
    );
    layout!(
        NV_ENC_LOCK_BITSTREAM,
        1544,
        8,
        bitstreamSizeInBytes = 36,
        bitstreamBufferPtr = 56,
        pictureType = 64,
        temporalId = 88
    );
    layout!(NV_ENC_CAPS_PARAM, 256, 4, version = 0, capsToQuery = 4);
}

#[test]
fn sdk_11_1_version_words() {
    assert_eq!(NVENCAPI_VERSION, 0x0100_000b);
    assert_eq!(NV_ENCODE_API_FUNCTION_LIST_VER, 0x7102_000b);
    assert_eq!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER, 0x7101_000b);
    assert_eq!(NV_ENC_PRESET_CONFIG_VER, 0xf104_000b);
    assert_eq!(NV_ENC_CONFIG_VER, 0xf107_000b);
    assert_eq!(NV_ENC_INITIALIZE_PARAMS_VER, 0xf105_000b);
    assert_eq!(NV_ENC_RECONFIGURE_PARAMS_VER, 0xf101_000b);
    assert_eq!(NV_ENC_CREATE_BITSTREAM_BUFFER_VER, 0x7101_000b);
    assert_eq!(NV_ENC_REGISTER_RESOURCE_VER, 0x7103_000b);
    assert_eq!(NV_ENC_MAP_INPUT_RESOURCE_VER, 0x7104_000b);
    assert_eq!(NV_ENC_PIC_PARAMS_VER, 0xf104_000b);
    assert_eq!(NV_ENC_LOCK_BITSTREAM_VER, 0x7101_000b);
    assert_eq!(NV_ENC_CAPS_PARAM_VER, 0x7101_000b);
}

#[test]
fn hevc_444_profile_flags_and_buffer_format() {
    use deskpane_protocol::VideoChroma;

    let (codec_guid, profile_guid) =
        select_codec_and_profile(VideoCodec::Hevc, VideoChroma::Yuv444).unwrap();
    assert_eq!(codec_guid, NV_ENC_CODEC_HEVC_GUID);
    assert_eq!(profile_guid, NV_ENC_HEVC_PROFILE_FREXT_GUID);
    assert!(select_codec_and_profile(VideoCodec::H264, VideoChroma::Yuv444).is_err());

    let cfg = EncoderConfig::for_display_with_chroma(
        VideoCodec::Hevc,
        2560,
        1440,
        60,
        ColorMatrix::Bt601FullRange,
        VideoChroma::Yuv444,
    );
    let mut enc: NV_ENC_CONFIG = unsafe { std::mem::zeroed() };
    configure_codec(&cfg, &mut enc.encodeCodecConfig);
    unsafe {
        // repeatSPSPPS (bit 7 = 0x80) | chromaFormatIDC=3 (bits 9..10 = 0x600), pixelBitDepthMinus8=0.
        assert_eq!(enc.encodeCodecConfig.hevcConfig.flags, 0x0680);
        assert_eq!(
            enc.encodeCodecConfig.hevcConfig.hevcVUIParameters.videoFullRangeFlag,
            1
        );
        assert_eq!(
            enc.encodeCodecConfig.hevcConfig.hevcVUIParameters.colourMatrix,
            5
        );
    }
    assert_eq!(nvenc_buffer_format(VideoChroma::Yuv420), 0x0000_0001);
    assert_eq!(nvenc_buffer_format(VideoChroma::Yuv444), 0x0400_0000);
    assert_eq!(nvenc_input_pitch(VideoChroma::Yuv420, 2560), 2560);
    assert_eq!(nvenc_input_pitch(VideoChroma::Yuv444, 2560), 2560 * 4);
}

#[test]
fn d3d11_p3_tuning_and_repeat_headers() {
    for (codec, guid) in [
        (VideoCodec::Hevc, NV_ENC_CODEC_HEVC_GUID),
        (VideoCodec::H264, NV_ENC_CODEC_H264_GUID),
    ] {
        let config = EncoderConfig::for_display(codec, 2560, 1440, 60, ColorMatrix::Bt709FullRange);
        let mut enc: NV_ENC_CONFIG = unsafe { std::mem::zeroed() };
        configure_codec(&config, &mut enc.encodeCodecConfig);
        let init = build_init_params(guid, &config, &mut enc);
        assert_eq!(init.presetGUID, NV_ENC_PRESET_P3_GUID);
        assert_eq!(init.tuningInfo, 3);
        assert_eq!(init.bufferFormat, 0);
        assert_eq!(init.enablePTD, 1);
        unsafe {
            match codec {
                VideoCodec::Hevc => assert_eq!(enc.encodeCodecConfig.hevcConfig.flags, 0x80),
                VideoCodec::H264 => assert_eq!(enc.encodeCodecConfig.h264Config.flags, 0x1000),
                VideoCodec::Av1 => unreachable!(),
            }
        }
    }
}

#[test]
fn initialization_failure_identifies_stage_and_driver_code() {
    let error = init_error("nvEncInitializeEncoder", 8).to_string();
    assert!(
        error.contains("nvEncInitializeEncoder failed with status 8 (NV_ENC_ERR_INVALID_PARAM)")
    );
}

// Run explicitly on a Windows NVIDIA host. No desktop capture, service, or network.
#[test]
#[ignore = "requires an NVENC-capable default D3D11 adapter"]
fn native_hevc_frames() {
    native_frames(VideoCodec::Hevc);
}

#[test]
#[ignore = "requires an NVENC-capable default D3D11 adapter"]
fn native_h264_frames() {
    native_frames(VideoCodec::H264);
}

#[test]
#[ignore = "requires a non-NVIDIA Windows adapter to confirm 4:4:4 probe returns false"]
fn probe_reports_false_on_non_nvenc_444_adapter() {
    assert!(
        !probe_default_adapter_hevc_444(),
        "expected non-NVIDIA adapter to report HEVC 4:4:4 unsupported"
    );
}

#[test]
#[ignore = "requires an NVIDIA GPU with NVENC HEVC 4:4:4 and D3D11 AYUV UAV support"]
fn native_hevc_444_frames() {
    use deskpane_protocol::VideoChroma;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .unwrap();
    }
    let device = device.unwrap();
    let context = context.unwrap();
    probe_hevc_444_on_device(&device).expect("adapter does not support NVENC HEVC 4:4:4");
    crate::color::d3d11_ayuv::probe_ayuv_uav_support(&device)
        .expect("adapter does not support DXGI_FORMAT_AYUV UAV");

    // Structured synthetic BGRA8 pattern run through the real GPU D3d11AyuvConverter
    // (HLSL compute shader BGRA -> DXGI_FORMAT_AYUV BT.601 Full-Range) -> NVENC HEVC 4:4:4:
    // - Top half (y < 540): four solid color quadrants (Red, Green, Blue, Cyan)
    // - Bottom half (y >= 540): 1-pixel alternating vertical Red / Cyan stripes
    let (width, height) = (1920, 1080);
    // BGRA8 byte order: [B, G, R, A]
    let red: [u8; 4] = [0, 0, 255, 255];
    let green: [u8; 4] = [0, 255, 0, 255];
    let blue: [u8; 4] = [255, 0, 0, 255];
    let cyan: [u8; 4] = [255, 255, 0, 255];
    let mut bgra = vec![0u8; (width * height * 4) as usize];
    for y in 0..height {
        for x in 0..width {
            let px = if y < height / 2 {
                match x / (width / 4) {
                    0 => red,
                    1 => green,
                    2 => blue,
                    _ => cyan,
                }
            } else if x % 2 == 0 {
                red
            } else {
                cyan
            };
            let off = ((y * width + x) * 4) as usize;
            bgra[off..off + 4].copy_from_slice(&px);
        }
    }
    let bgra_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: bgra.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    let mut bgra_tex = None;
    unsafe { device.CreateTexture2D(&bgra_desc, Some(&init), Some(&mut bgra_tex)) }.unwrap();
    let bgra_tex = bgra_tex.unwrap();

    let mut converter = crate::color::d3d11_ayuv::D3d11AyuvConverter::new(
        &device,
        &context,
        width,
        height,
        ColorMatrix::Bt601FullRange,
    )
    .expect("D3d11AyuvConverter::new failed");
    let tex = converter
        .convert(&bgra_tex, None)
        .expect("D3d11AyuvConverter::convert failed");

    let mut cfg = EncoderConfig::for_display_with_chroma(
        VideoCodec::Hevc,
        width,
        height,
        60,
        ColorMatrix::Bt601FullRange,
        VideoChroma::Yuv444,
    );
    cfg.bitrate_bps = 45_000_000;
    let mut encoder = NvencEncoder::new(&device, cfg).unwrap();
    assert_eq!(encoder.tier(), EncoderTier::Nvenc);
    assert_eq!(encoder.config().chroma, VideoChroma::Yuv444);

    let dump_path = std::env::var_os("DESKPANE_DUMP_HEVC_444_PATH");
    for index in 0..4u64 {
        if index == 2 {
            encoder.reconfigure_bitrate(20_000_000).unwrap();
        }
        let ts = 1_000_000 + index * 16_667;
        let frames = encoder.encode_nv12(&tex, ts, index == 2).unwrap();
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        if index == 0 || index == 2 {
            assert!(frame.is_idr && annex_b_contains_idr(VideoCodec::Hevc, &frame.annex_b));
            let mut sets = CachedParameterSets::default();
            sets.update_from_annex_b(VideoCodec::Hevc, &frame.annex_b);
            assert!(sets.vps.is_some() && sets.pps.is_some());
            let sps = sets.sps.as_ref().expect("HEVC 4:4:4 IDR missing SPS");
            assert_eq!(
                crate::encode::hevc_sps_chroma_format_idc(sps),
                Some(3),
                "encoded HEVC SPS must advertise chroma_format_idc = 3 (4:4:4)"
            );
            if index == 0 {
                if let Some(ref path) = dump_path {
                    std::fs::write(path, &frame.annex_b)
                        .expect("failed to write DESKPANE_DUMP_HEVC_444_PATH");
                }
            }
        }
        eprintln!(
            "HEVC 4:4:4 NVENC frame {index}: {} bytes, IDR={}",
            frame.annex_b.len(),
            frame.is_idr
        );
    }
}

fn native_frames(codec: VideoCodec) {
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .unwrap();
    }
    let device = device.unwrap();
    let (width, height) = (2560, 1440);
    let texture = |luma: u8| {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let area = (width * height) as usize;
        let mut pixels = vec![128u8; area + area / 2];
        pixels[..area].fill(luma);
        let initial = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe { device.CreateTexture2D(&desc, Some(&initial), Some(&mut tex)) }.unwrap();
        tex.unwrap()
    };
    let first = texture(32);
    let second = texture(192);
    let mut encoder = create_hardware_encoder(
        &device,
        width,
        height,
        60,
        &[codec],
        false,
        ColorMatrix::Bt709FullRange,
    )
    .unwrap();
    assert_eq!(
        encoder.tier(),
        EncoderTier::Nvenc,
        "unexpected MFT fallback"
    );
    assert_eq!(encoder.codec(), codec);
    for (index, tex) in [&first, &first, &second, &second].into_iter().enumerate() {
        if index == 2 {
            encoder.reconfigure_bitrate(16_000_000).unwrap();
        }
        let timestamp = 1_000_000 + index as u64 * 16_667;
        let frames = encoder.encode_nv12(tex, timestamp, index == 2).unwrap();
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.capture_ts_us, timestamp);
        assert_eq!(frame.codec, codec);
        let has_slice = split_annex_b_nalus(&frame.annex_b).into_iter().any(|nalu| {
            nalu.first().is_some_and(|&header| match codec {
                VideoCodec::Hevc => (header >> 1) & 0x3f <= 31,
                VideoCodec::H264 => matches!(header & 0x1f, 1 | 5),
                VideoCodec::Av1 => false,
            })
        });
        assert!(has_slice, "frame {index} contains no coded slice");
        if index == 0 || index == 2 {
            assert!(frame.is_idr && annex_b_contains_idr(codec, &frame.annex_b));
            let mut sets = CachedParameterSets::default();
            sets.update_from_annex_b(codec, &frame.annex_b);
            assert!(sets.sps.is_some() && sets.pps.is_some());
            assert!(codec != VideoCodec::Hevc || sets.vps.is_some());
        }
        eprintln!(
            "{codec:?} NVENC frame {index}: {} bytes, IDR={}",
            frame.annex_b.len(),
            frame.is_idr
        );
    }
}
