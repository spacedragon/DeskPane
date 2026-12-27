use std::mem::size_of;

use windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEX2D_UAV, D3D11_TEXTURE2D_DESC, D3D11_UAV_DIMENSION_TEXTURE2D,
    D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};

use crate::color::d3d11_nv12::{compile_cs50, upload_cursor_texture, Plan1CursorOverlay};
use crate::color::{ColorMatrix, YuvMatrixCoefficients};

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

const HLSL_BGRA_TO_AYUV: &str = r#"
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
RWTexture2D<unorm float4> dst_ayuv : register(u0);

float3 composite(uint2 coord) {
    float3 rgb = src_bgra.Load(int3(coord, 0)).rgb;
    if (cursor_enabled != 0) {
        int2 rel = int2(coord) - cursor_pos;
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

[numthreads(16, 16, 1)]
void cs_main(uint3 tid : SV_DispatchThreadID) {
    uint2 coord = tid.xy;
    if (coord.x >= frame_size.x || coord.y >= frame_size.y) {
        return;
    }

    float3 rgb;
    if (half_size == 0) {
        rgb = composite(coord);
    } else {
        uint2 p = coord * 2;
        rgb = 0.25 * (composite(p) + composite(p + uint2(1, 0)) +
                      composite(p + uint2(0, 1)) + composite(p + uint2(1, 1)));
    }

    float y  = saturate(dot(y_row.xyz,  rgb) + y_row.w);
    float cb = saturate(dot(cb_row.xyz, rgb) + cb_row.w);
    float cr = saturate(dot(cr_row.xyz, rgb) + cr_row.w);

    // DXGI_FORMAT_AYUV viewed as DXGI_FORMAT_R8G8B8A8_UNORM:
    // byte 0 (.r) = V (Cr), byte 1 (.g) = U (Cb), byte 2 (.b) = Y, byte 3 (.a) = A.
    dst_ayuv[coord] = float4(cr, cb, y, 1.0);
}
"#;

/// Probes whether this D3D11 device can allocate a `DXGI_FORMAT_AYUV` texture and
/// bind a write-only `DXGI_FORMAT_R8G8B8A8_UNORM` UAV for zero-copy 4:4:4 conversion.
pub fn probe_ayuv_uav_support(device: &ID3D11Device) -> Result<(), String> {
    let (_tex, _uav) = create_ayuv_texture_and_uav(device, 64, 64)?;
    Ok(())
}

/// Shared-`ID3D11Device` BGRA8 -> AYUV Full-Range 4:4:4 GPU converter.
///
/// Runs a single HLSL compute pass with exact BT.601 Full-Range (GPUI zero-color-shift)
/// or BT.709 Full-Range coefficients and integrated Plan 1 DXGI cursor compositing.
pub struct D3d11AyuvConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    color_matrix: ColorMatrix,
    coeffs: YuvMatrixCoefficients,
    ayuv_output: ID3D11Texture2D,
    shader: ID3D11ComputeShader,
    cbuffer: ID3D11Buffer,
    ayuv_uav: ID3D11UnorderedAccessView,
    cursor_tex: Option<ID3D11Texture2D>,
    cursor_srv: Option<ID3D11ShaderResourceView>,
    cursor_shape_id: u64,
    cursor_dims: (u32, u32),
    has_converted: bool,
    pub(crate) half_size: bool,
}

unsafe impl Send for D3d11AyuvConverter {}

impl D3d11AyuvConverter {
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

        let (ayuv_output, ayuv_uav) = create_ayuv_texture_and_uav(device, aligned_w, aligned_h)?;
        let bytecode = compile_cs50(HLSL_BGRA_TO_AYUV)?;
        let mut shader: Option<ID3D11ComputeShader> = None;
        unsafe {
            let slice = std::slice::from_raw_parts(
                bytecode.GetBufferPointer().cast::<u8>(),
                bytecode.GetBufferSize(),
            );
            device
                .CreateComputeShader(slice, None, Some(&mut shader))
                .map_err(|e| format!("CreateComputeShader AYUV failed: {e}"))?;
        }
        let shader = shader.ok_or("CreateComputeShader AYUV returned null")?;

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
                .map_err(|e| format!("CreateBuffer AYUV cbuffer failed: {e}"))?;
        }
        let cbuffer = cbuffer.ok_or("CreateBuffer AYUV cbuffer returned null")?;

        tracing::debug!(
            width = aligned_w,
            height = aligned_h,
            ?color_matrix,
            "initialized D3D11 Compute Shader BGRA->AYUV 4:4:4 converter"
        );
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            width: aligned_w,
            height: aligned_h,
            color_matrix,
            coeffs,
            ayuv_output,
            shader,
            cbuffer,
            ayuv_uav,
            cursor_tex: None,
            cursor_srv: None,
            cursor_shape_id: 0,
            cursor_dims: (0, 0),
            has_converted: false,
            half_size: false,
        })
    }

    pub fn color_matrix(&self) -> ColorMatrix {
        self.color_matrix
    }

    pub fn last_output_texture(&self) -> Option<&ID3D11Texture2D> {
        self.has_converted.then_some(&self.ayuv_output)
    }

    pub fn convert(
        &mut self,
        bgra_src: &ID3D11Texture2D,
        cursor_overlay: Option<&Plan1CursorOverlay>,
    ) -> Result<ID3D11Texture2D, String> {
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

        let mut cursor_enabled = 0u32;
        let mut cur_pos = [0i32; 2];
        let mut cur_size = [0u32; 2];
        if let Some(overlay) = cursor_overlay {
            if overlay.width > 0
                && overlay.height > 0
                && overlay.bgra_pixels.len()
                    >= (overlay.width as usize) * (overlay.height as usize) * 4
            {
                if self.cursor_shape_id != overlay.shape_id
                    || self.cursor_dims != (overlay.width, overlay.height)
                    || self.cursor_srv.is_none()
                {
                    let (tex, srv) = upload_cursor_texture(
                        &self.device,
                        overlay.width,
                        overlay.height,
                        &overlay.bgra_pixels,
                    )?;
                    self.cursor_tex = Some(tex);
                    self.cursor_srv = Some(srv);
                    self.cursor_shape_id = overlay.shape_id;
                    self.cursor_dims = (overlay.width, overlay.height);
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
                .Map(&self.cbuffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(|e| format!("Map AYUV cbuffer failed: {e}"))?;
            std::ptr::copy_nonoverlapping(
                &params as *const ConvertParamsCBuffer,
                mapped.pData.cast::<ConvertParamsCBuffer>(),
                1,
            );
            self.context.Unmap(&self.cbuffer, 0);

            let srvs = [src_srv, self.cursor_srv.clone()];
            let uavs = [Some(self.ayuv_uav.clone())];
            let cbs = [Some(self.cbuffer.clone())];

            self.context.CSSetShader(&self.shader, None);
            self.context.CSSetConstantBuffers(0, Some(&cbs));
            self.context.CSSetShaderResources(0, Some(&srvs));
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);

            let groups_x = self.width.div_ceil(16);
            let groups_y = self.height.div_ceil(16);
            self.context.Dispatch(groups_x, groups_y, 1);

            // Unbind UAV/SRVs so NVENC can read `ayuv_output` without hazard.
            let empty_uavs: [Option<ID3D11UnorderedAccessView>; 1] = [None];
            let empty_srvs: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(empty_uavs.as_ptr()), None);
            self.context.CSSetShaderResources(0, Some(&empty_srvs));
        }

        self.has_converted = true;
        Ok(self.ayuv_output.clone())
    }
}

fn create_ayuv_texture_and_uav(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, ID3D11UnorderedAccessView), String> {
    let ayuv_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_AYUV,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut ayuv_tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&ayuv_desc, None, Some(&mut ayuv_tex))
            .map_err(|e| format!("CreateTexture2D AYUV UAV failed: {e}"))?;
    }
    let ayuv_tex = ayuv_tex.ok_or("CreateTexture2D AYUV returned null")?;

    // Per Microsoft DXGI spec, DXGI_FORMAT_AYUV binds as a write-only UAV via R8G8B8A8_UNORM.
    let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
        },
    };
    let mut ayuv_uav: Option<ID3D11UnorderedAccessView> = None;
    unsafe {
        device
            .CreateUnorderedAccessView(&ayuv_tex, Some(&uav_desc), Some(&mut ayuv_uav))
            .map_err(|e| format!("CreateUnorderedAccessView AYUV failed: {e}"))?;
    }
    let ayuv_uav = ayuv_uav.ok_or("AYUV UAV null")?;
    Ok((ayuv_tex, ayuv_uav))
}
