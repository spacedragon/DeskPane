use std::mem::size_of;

use windows::core::{Interface, PCSTR};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_SRV_DIMENSION_TEXTURE2D};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_SRV, D3D11_TEX2D_UAV, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC,
    D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
    DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

use crate::color::{ColorMatrix, YuvMatrixCoefficients};

/// Optional Plan 1 hardware cursor bitmap to composite directly onto the frame in D3D11
/// before BGRA -> NV12 `420f` Full-Range conversion.
#[derive(Debug, Clone)]
pub struct Plan1CursorOverlay {
    pub masked: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub shape_id: u64,
    pub bgra_pixels: Vec<u8>,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ConvertParamsCBuffer {
    y_row: [f32; 4],
    cb_row: [f32; 4],
    cr_row: [f32; 4],
    frame_size: [u32; 2],
    cursor_pos: [i32; 2],
    cursor_size: [u32; 2],
    cursor_enabled: u32,
    half_size: u32,
}

const HLSL_BGRA_TO_NV12: &str = r#"
cbuffer ConvertParams : register(b0) {
    float4 y_row;
    float4 cb_row;
    float4 cr_row;
    uint2  frame_size;
    int2   cursor_pos;
    uint2  cursor_size;
    uint   cursor_enabled;
    uint   half_size;
};

Texture2D<float4> src_bgra : register(t0);
Texture2D<float4> cursor_bgra : register(t1);
RWTexture2D<unorm float> dst_y : register(u0);
RWTexture2D<unorm float2> dst_uv : register(u1);

float3 composite(uint2 clamped) {
    float3 rgb = src_bgra.Load(int3(clamped, 0)).rgb;
    if (cursor_enabled != 0) {
        int2 rel = int2(clamped) - cursor_pos;
        if (rel.x >= 0 && rel.y >= 0 && rel.x < int(cursor_size.x) && rel.y < int(cursor_size.y)) {
            float4 cur = cursor_bgra.Load(int3(rel, 0));
            if (cursor_enabled == 2) {
                // DXGI masked color selects replacement or byte-wise XOR.
                uint3 background = uint3(round(rgb * 255.0));
                uint3 mask = uint3(round(cur.rgb * 255.0));
                rgb = cur.a == 0 ? cur.rgb : float3(background ^ mask) / 255.0;
            } else {
                rgb = lerp(rgb, cur.rgb, cur.a);
            }
        }
    }
    return rgb;
}

float3 sample_composited(uint2 coord) {
    coord = min(coord, frame_size - uint2(1, 1));
    if (half_size == 0) return composite(coord);
    // Composite in desktop pixels before averaging each 2x2 block.
    uint2 p = coord * 2;
    return 0.25 * (composite(p) + composite(p + uint2(1, 0)) +
                   composite(p + uint2(0, 1)) + composite(p + uint2(1, 1)));
}

[numthreads(16, 16, 1)]
void cs_main(uint3 tid : SV_DispatchThreadID) {
    uint2 uv_coord = tid.xy;
    uint2 base = uv_coord * 2;
    if (base.x >= frame_size.x || base.y >= frame_size.y) {
        return;
    }

    float3 rgb00 = sample_composited(base + uint2(0, 0));
    float3 rgb10 = sample_composited(base + uint2(1, 0));
    float3 rgb01 = sample_composited(base + uint2(0, 1));
    float3 rgb11 = sample_composited(base + uint2(1, 1));

    dst_y[base + uint2(0, 0)] = saturate(dot(y_row.xyz, rgb00) + y_row.w);
    if (base.x + 1 < frame_size.x) {
        dst_y[base + uint2(1, 0)] = saturate(dot(y_row.xyz, rgb10) + y_row.w);
    }
    if (base.y + 1 < frame_size.y) {
        dst_y[base + uint2(0, 1)] = saturate(dot(y_row.xyz, rgb01) + y_row.w);
    }
    if (base.x + 1 < frame_size.x && base.y + 1 < frame_size.y) {
        dst_y[base + uint2(1, 1)] = saturate(dot(y_row.xyz, rgb11) + y_row.w);
    }

    float3 avg = 0.25 * (rgb00 + rgb10 + rgb01 + rgb11);
    float cb = saturate(dot(cb_row.xyz, avg) + cb_row.w);
    float cr = saturate(dot(cr_row.xyz, avg) + cr_row.w);
    dst_uv[uv_coord] = float2(cb, cr);
}
"#;

enum ConverterBackend {
    ComputeShader {
        shader: ID3D11ComputeShader,
        cbuffer: ID3D11Buffer,
        y_uav: ID3D11UnorderedAccessView,
        uv_uav: ID3D11UnorderedAccessView,
        cursor_tex: Option<ID3D11Texture2D>,
        cursor_srv: Option<ID3D11ShaderResourceView>,
        cursor_shape_id: u64,
        cursor_dims: (u32, u32),
    },
    VideoProcessor {
        video_device: ID3D11VideoDevice,
        video_context: ID3D11VideoContext,
        enumerator: ID3D11VideoProcessorEnumerator,
        processor: ID3D11VideoProcessor,
        output_view: ID3D11VideoProcessorOutputView,
    },
}

/// Shared-`ID3D11Device` BGRA8 -> NV12 Full-Range (`420f`) GPU converter.
///
/// Primary path: HLSL Compute Shader with exact BT.601 Full-Range (GPUI zero-color-shift) or
/// BT.709 Full-Range matrix and integrated single-pass Plan 1 DXGI cursor compositing.
/// Fallback path: `ID3D11VideoProcessor` (`Nominal_Range = 2` Full-Range) for GPUs without NV12 UAV support.
pub struct D3d11Nv12Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    color_matrix: ColorMatrix,
    coeffs: YuvMatrixCoefficients,
    nv12_output: ID3D11Texture2D,
    backend: ConverterBackend,
    has_converted: bool,
    half_size: bool,
}

unsafe impl Send for D3d11Nv12Converter {}

impl D3d11Nv12Converter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        color_matrix: ColorMatrix,
    ) -> Result<Self, String> {
        let aligned_w = (width.max(2) + 1) & !1;
        let aligned_h = (height.max(2) + 1) & !1;
        let coeffs = color_matrix.coefficients();

        // Try Compute Shader path first (supports exact BT.601/BT.709 Full-Range + Plan 1 cursor composite).
        if let Ok((nv12_output, backend)) =
            try_init_compute_backend(device, aligned_w, aligned_h)
        {
            tracing::debug!(
                width = aligned_w,
                height = aligned_h,
                ?color_matrix,
                "initialized D3D11 Compute Shader BGRA->NV12 420f converter"
            );
            return Ok(Self {
                device: device.clone(),
                context: context.clone(),
                width: aligned_w,
                height: aligned_h,
                color_matrix,
                coeffs,
                nv12_output,
                backend,
                has_converted: false,
                half_size: false,
            });
        }

        // Fallback: D3D11 VideoProcessor (Full-Range BT.601 / BT.709).
        let (nv12_output, backend) =
            init_video_processor_backend(device, context, aligned_w, aligned_h, color_matrix)?;
        tracing::info!(
            width = aligned_w,
            height = aligned_h,
            ?color_matrix,
            "initialized D3D11 VideoProcessor fallback BGRA->NV12 420f converter"
        );
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            width: aligned_w,
            height: aligned_h,
            color_matrix,
            coeffs,
            nv12_output,
            backend,
            has_converted: false,
            half_size: false,
        })
    }

    pub(crate) fn enable_half_size(&mut self) -> Result<(), String> {
        if !matches!(self.backend, ConverterBackend::ComputeShader { .. }) {
            return Err("half-size encoding requires a compute converter".into());
        }
        self.half_size = true;
        Ok(())
    }

    pub fn color_matrix(&self) -> ColorMatrix {
        self.color_matrix
    }

    pub fn last_output_texture(&self) -> Option<&ID3D11Texture2D> {
        self.has_converted.then_some(&self.nv12_output)
    }

    pub fn convert(
        &mut self,
        bgra_src: &ID3D11Texture2D,
        cursor_overlay: Option<&Plan1CursorOverlay>,
    ) -> Result<ID3D11Texture2D, String> {
        match &mut self.backend {
            ConverterBackend::ComputeShader {
                shader,
                cbuffer,
                y_uav,
                uv_uav,
                cursor_tex,
                cursor_srv,
                cursor_shape_id,
                cursor_dims,
            } => {
                // Create SRV for input BGRA texture.
                let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    },
                };
                let mut src_srv: Option<ID3D11ShaderResourceView> = None;
                unsafe {
                    self.device
                        .CreateShaderResourceView(bgra_src, Some(&srv_desc), Some(&mut src_srv))
                        .map_err(|e| format!("CreateShaderResourceView BGRA failed: {e}"))?;
                }

                // Upload cursor texture only when shape changes.
                let mut cursor_enabled = 0u32;
                let mut cur_pos = [0i32; 2];
                let mut cur_size = [0u32; 2];
                if let Some(overlay) = cursor_overlay {
                    if overlay.width > 0
                        && overlay.height > 0
                        && overlay.bgra_pixels.len()
                            >= (overlay.width as usize) * (overlay.height as usize) * 4
                    {
                        if *cursor_shape_id != overlay.shape_id
                            || *cursor_dims != (overlay.width, overlay.height)
                            || cursor_srv.is_none()
                        {
                            let (tex, srv) = upload_cursor_texture(
                                &self.device,
                                overlay.width,
                                overlay.height,
                                &overlay.bgra_pixels,
                            )?;
                            *cursor_tex = Some(tex);
                            *cursor_srv = Some(srv);
                            *cursor_shape_id = overlay.shape_id;
                            *cursor_dims = (overlay.width, overlay.height);
                        }
                        cursor_enabled = if overlay.masked { 2 } else { 1 };
                        cur_pos = [overlay.x, overlay.y];
                        cur_size = [overlay.width, overlay.height];
                    }
                }

                let params = ConvertParamsCBuffer {
                    y_row: self.coeffs.y_row,
                    cb_row: self.coeffs.cb_row,
                    cr_row: self.coeffs.cr_row,
                    frame_size: [self.width, self.height],
                    cursor_pos: cur_pos,
                    cursor_size: cur_size,
                    cursor_enabled,
                    half_size: u32::from(self.half_size),
                };
                unsafe {
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(&*cbuffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                        .map_err(|e| format!("Map cbuffer failed: {e}"))?;
                    std::ptr::copy_nonoverlapping(
                        &params as *const ConvertParamsCBuffer,
                        mapped.pData.cast::<ConvertParamsCBuffer>(),
                        1,
                    );
                    self.context.Unmap(&*cbuffer, 0);

                    let srvs = [src_srv, cursor_srv.clone()];
                    let uavs = [Some(y_uav.clone()), Some(uv_uav.clone())];
                    let cbs = [Some(cbuffer.clone())];

                    self.context.CSSetShader(&*shader, None);
                    self.context.CSSetConstantBuffers(0, Some(&cbs));
                    self.context.CSSetShaderResources(0, Some(&srvs));
                    self.context.CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);

                    let groups_x = (self.width / 2).div_ceil(16);
                    let groups_y = (self.height / 2).div_ceil(16);
                    self.context.Dispatch(groups_x, groups_y, 1);

                    // Unbind UAVs/SRVs so NVENC/MFT can immediately read `nv12_output` without hazard.
                    let empty_uavs: [Option<ID3D11UnorderedAccessView>; 2] = [None, None];
                    let empty_srvs: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
                    self.context
                        .CSSetUnorderedAccessViews(0, 2, Some(empty_uavs.as_ptr()), None);
                    self.context.CSSetShaderResources(0, Some(&empty_srvs));
                }
            }
            ConverterBackend::VideoProcessor {
                video_device,
                video_context,
                enumerator,
                processor,
                output_view,
            } => {
                let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
                unsafe {
                    video_device
                        .CreateVideoProcessorInputView(
                            bgra_src,
                            &*enumerator,
                            &in_desc,
                            Some(&mut input_view),
                        )
                        .map_err(|e| format!("CreateVideoProcessorInputView failed: {e}"))?;
                    let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                        Enable: true.into(),
                        pInputSurface: std::mem::ManuallyDrop::new(input_view),
                        ..Default::default()
                    }];
                    let blt_res = video_context.VideoProcessorBlt(
                        &*processor,
                        &*output_view,
                        0,
                        &streams,
                    );
                    // Drop the ManuallyDrop COM pointer cleanly.
                    std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                    blt_res.map_err(|e| format!("VideoProcessorBlt failed: {e}"))?;
                }
            }
        }

        self.has_converted = true;
        Ok(self.nv12_output.clone())
    }
}

fn try_init_compute_backend(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, ConverterBackend), String> {
    let nv12_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut nv12_tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))
            .map_err(|e| format!("CreateTexture2D NV12 UAV failed: {e}"))?;
    }
    let nv12_tex = nv12_tex.ok_or("CreateTexture2D NV12 returned null")?;

    let y_uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R8_UNORM,
        ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
        },
    };
    let mut y_uav: Option<ID3D11UnorderedAccessView> = None;
    unsafe {
        device
            .CreateUnorderedAccessView(&nv12_tex, Some(&y_uav_desc), Some(&mut y_uav))
            .map_err(|e| format!("CreateUnorderedAccessView Y failed: {e}"))?;
    }
    let y_uav = y_uav.ok_or("Y UAV null")?;

    let uv_uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8_UNORM,
        ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
        },
    };
    let mut uv_uav: Option<ID3D11UnorderedAccessView> = None;
    unsafe {
        device
            .CreateUnorderedAccessView(&nv12_tex, Some(&uv_uav_desc), Some(&mut uv_uav))
            .map_err(|e| format!("CreateUnorderedAccessView UV failed: {e}"))?;
    }
    let uv_uav = uv_uav.ok_or("UV UAV null")?;

    let bytecode = compile_cs50(HLSL_BGRA_TO_NV12)?;
    let mut shader: Option<ID3D11ComputeShader> = None;
    unsafe {
        let slice = std::slice::from_raw_parts(
            bytecode.GetBufferPointer().cast::<u8>(),
            bytecode.GetBufferSize(),
        );
        device
            .CreateComputeShader(slice, None, Some(&mut shader))
            .map_err(|e| format!("CreateComputeShader failed: {e}"))?;
    }
    let shader = shader.ok_or("CreateComputeShader returned null")?;

    let cb_desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<ConvertParamsCBuffer>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut cbuffer: Option<ID3D11Buffer> = None;
    unsafe {
        device
            .CreateBuffer(&cb_desc, None, Some(&mut cbuffer))
            .map_err(|e| format!("CreateBuffer cbuffer failed: {e}"))?;
    }
    let cbuffer = cbuffer.ok_or("CreateBuffer cbuffer returned null")?;

    Ok((
        nv12_tex,
        ConverterBackend::ComputeShader {
            shader,
            cbuffer,
            y_uav,
            uv_uav,
            cursor_tex: None,
            cursor_srv: None,
            cursor_shape_id: 0,
            cursor_dims: (0, 0),
        },
    ))
}

pub(crate) fn compile_cs50(source: &str) -> Result<ID3DBlob, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let entry = b"cs_main\0";
    let target = b"cs_5_0\0";
    let hr = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry.as_ptr()),
            PCSTR(target.as_ptr()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = hr {
        let detail = errors
            .map(|b| unsafe {
                let s = std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                );
                String::from_utf8_lossy(s).into_owned()
            })
            .unwrap_or_default();
        return Err(format!("D3DCompile cs_5_0 failed: {e} {detail}"));
    }
    code.ok_or_else(|| "D3DCompile returned null blob".into())
}

pub(crate) fn upload_cursor_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), String> {
    let desc = D3D11_TEXTURE2D_DESC {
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
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: bgra.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
            .map_err(|e| format!("CreateTexture2D cursor failed: {e}"))?;
    }
    let tex = tex.ok_or("CreateTexture2D cursor returned null")?;
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    unsafe {
        device
            .CreateShaderResourceView(&tex, None, Some(&mut srv))
            .map_err(|e| format!("CreateShaderResourceView cursor failed: {e}"))?;
    }
    let srv = srv.ok_or("CreateShaderResourceView cursor returned null")?;
    Ok((tex, srv))
}

fn init_video_processor_backend(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    width: u32,
    height: u32,
    color_matrix: ColorMatrix,
) -> Result<(ID3D11Texture2D, ConverterBackend), String> {
    let video_device: ID3D11VideoDevice = device
        .cast()
        .map_err(|e| format!("ID3D11VideoDevice cast failed: {e}"))?;
    let video_context: ID3D11VideoContext = context
        .cast()
        .map_err(|e| format!("ID3D11VideoContext cast failed: {e}"))?;

    let nv12_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut nv12_tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))
            .map_err(|e| format!("CreateTexture2D NV12 VP failed: {e}"))?;
    }
    let nv12_tex = nv12_tex.ok_or("CreateTexture2D NV12 VP null")?;

    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        InputWidth: width,
        InputHeight: height,
        OutputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        OutputWidth: width,
        OutputHeight: height,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    };
    let enumerator = unsafe {
        video_device
            .CreateVideoProcessorEnumerator(&content_desc)
            .map_err(|e| format!("CreateVideoProcessorEnumerator failed: {e}"))?
    };
    let processor = unsafe {
        video_device
            .CreateVideoProcessor(&enumerator, 0)
            .map_err(|e| format!("CreateVideoProcessor failed: {e}"))?
    };

    // Configure Full-Range (`Nominal_Range = 2`) and BT.601 (`YCbCr_Matrix = 0`) or BT.709 (`1`).
    let mut out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
    let ycbcr_bit: u32 = match color_matrix {
        ColorMatrix::Bt601FullRange => 0,
        ColorMatrix::Bt709FullRange => 1,
    };
    // D3D11_VIDEO_PROCESSOR_COLOR_SPACE bitfield:
    // bit 0: Usage (0=playback), bit 1: RGB_Range (0=full), bit 2: YCbCr_Matrix (0=601,1=709),
    // bit 3: YCbCr_xvYCC (0), bits 4..5: Nominal_Range (2 = 0..255 Full Range)
    out_cs._bitfield = (ycbcr_bit << 2) | (2u32 << 4);
    unsafe {
        video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
    }

    let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
    unsafe {
        video_device
            .CreateVideoProcessorOutputView(
                &nv12_tex,
                &enumerator,
                &out_view_desc,
                Some(&mut output_view),
            )
            .map_err(|e| format!("CreateVideoProcessorOutputView failed: {e}"))?;
    }
    let output_view = output_view.ok_or("CreateVideoProcessorOutputView null")?;

    Ok((
        nv12_tex,
        ConverterBackend::VideoProcessor {
            video_device,
            video_context,
            enumerator,
            processor,
            output_view,
        },
    ))
}
