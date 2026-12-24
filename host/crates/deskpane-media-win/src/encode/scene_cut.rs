//! Cheap detection of a full scene change before a picture is encoded.
//!
//! Single-pass hardware rate control enters a hard cut with the quantizer of
//! the previous scene and emits a picture of several megabytes. The encoder can
//! only be told in advance, so compare a tiny luma grid of the new picture with
//! the grid of its reference. `changed_permille` cannot do this: a camera pan
//! changes every pixel, too, but predicts well.

/// 64 x 36 tiles are 60 x 60 pixels each at 4K.
pub(crate) const GRID_W: usize = 64;
pub(crate) const GRID_H: usize = 36;
pub(crate) const TILES: usize = GRID_W * GRID_H;

/// Whole tiles of camera motion that do not count as a change. Two tiles are
/// 120 pixels per picture at 4K, about the reach of motion estimation.
const REACH: usize = 2;
/// Tile distance that stays invisible to rate control: noise and slow fades.
const MIN_RESIDUAL: f32 = 4.0;
/// Two unrelated pictures differ by about 1.4 times their own contrast.
const MIN_RATIO: f32 = 0.8;
/// Less than half of the picture is a window or a panel, not a scene.
const MIN_CHANGED: f32 = 0.5;
/// A cut stands out from the pictures before it. Moving noise or water changes
/// the grid as much, but does so all the time.
const MIN_SPIKE: f32 = 2.0;
/// How fast earlier changes are forgotten: by half in seven pictures.
const DECAY: f32 = 0.9;

/// Mean luma and mean absolute deviation of one tile, both in 0..=255.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Tile {
    pub mean: f32,
    pub detail: f32,
}

impl Tile {
    /// The shader stores both values as 8.8 fixed point.
    pub(crate) fn unpack(raw: u32) -> Self {
        Self {
            mean: (raw & 0xffff) as f32 / 256.0,
            detail: (raw >> 16) as f32 / 256.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Change {
    /// Mean tile distance after the best motion match, without global brightness.
    pub residual: f32,
    /// Contrast of the two pictures themselves.
    pub activity: f32,
    /// Share of tiles that are clearly different.
    pub changed: f32,
}

impl Change {
    pub(crate) fn is_cut(self) -> bool {
        self.residual >= MIN_RESIDUAL
            && self.residual >= MIN_RATIO * self.activity
            && self.changed >= MIN_CHANGED
    }
}

pub(crate) fn compare(prev: &[Tile], curr: &[Tile]) -> Change {
    if prev.len() != TILES || curr.len() != TILES {
        return Change::default();
    }
    let activity = (activity(prev) + activity(curr)) / 2.0;
    let differs = (0.35 * activity).max(3.0);
    let inner = || {
        (REACH..GRID_H - REACH).flat_map(|y| (REACH..GRID_W - REACH).map(move |x| y * GRID_W + x))
    };
    let count = ((GRID_W - 2 * REACH) * (GRID_H - 2 * REACH)) as f32;

    let mut best = Change {
        residual: f32::MAX,
        activity,
        changed: 1.0,
    };
    for dy in 0..=2 * REACH {
        for dx in 0..=2 * REACH {
            // `at + shift - origin` never leaves the grid for inner tiles.
            let shift = dy * GRID_W + dx;
            let origin = REACH * GRID_W + REACH;
            let pairs = || inner().map(|at| (prev[at + shift - origin], curr[at]));
            // A flash or fade moves all tiles together and predicts well.
            let light = pairs().map(|(p, c)| c.mean - p.mean).sum::<f32>() / count;
            let (mut sum, mut changed) = (0.0, 0u32);
            for (p, c) in pairs() {
                let d = (c.mean - p.mean - light).abs() + (c.detail - p.detail).abs();
                sum += d;
                changed += u32::from(d >= differs);
            }
            let residual = sum / count;
            if residual < best.residual {
                best.residual = residual;
                best.changed = changed as f32 / count;
            }
        }
    }
    best
}

fn activity(grid: &[Tile]) -> f32 {
    let count = grid.len() as f32;
    let deviation = |value: fn(&Tile) -> f32| {
        let mean = grid.iter().map(value).sum::<f32>() / count;
        grid.iter().map(|t| (value(t) - mean).abs()).sum::<f32>() / count
    };
    deviation(|t| t.mean) + deviation(|t| t.detail)
}

/// Follows the reference pictures of one encoder session.
#[derive(Debug, Default)]
pub(crate) struct Detector {
    prev: Vec<Tile>,
    mark: Vec<Tile>,
    limited: bool,
    /// Residual that the content causes without a cut.
    usual: f32,
}

/// Picture that the next one is predicted from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reference {
    /// An IDR. Nothing is predicted, but later pictures compare with it.
    None,
    Previous,
    /// The picture stored by `mark`, after a loss.
    LongTerm,
}

impl Detector {
    /// Returns the measured change and whether this one picture must be limited.
    pub(crate) fn observe(&mut self, curr: &[Tile], reference: Reference) -> (Change, bool) {
        let base = match reference {
            Reference::None => &[][..],
            Reference::Previous => &self.prev,
            Reference::LongTerm => &self.mark,
        };
        let change = compare(base, curr);
        // The picture after a limited one is safe: rate control has already
        // raised its quantizer. Never hold low quality over a flicker.
        let repeated = self.limited && reference == Reference::Previous;
        let spike = change.residual >= MIN_SPIKE * self.usual;
        let limit = change.is_cut() && spike && !repeated;
        self.limited = limit;
        self.usual *= DECAY;
        if reference == Reference::Previous && !limit {
            self.usual = self.usual.max(change.residual);
        }
        self.prev.clear();
        self.prev.extend_from_slice(curr);
        (change, limit)
    }

    /// The picture passed to the last `observe` becomes the long-term reference.
    pub(crate) fn mark(&mut self) {
        self.mark.clone_from(&self.prev);
    }
}

#[cfg(windows)]
pub(crate) use gpu::LumaGrid;

#[cfg(windows)]
mod gpu {
    use std::mem::size_of;

    use windows::core::{s, Interface, PCSTR};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_SRV_DIMENSION_TEXTURE2D};
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Buffer, ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext, ID3D11SamplerState,
        ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
        D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS, D3D11_BUFFER_DESC,
        D3D11_CPU_ACCESS_READ, D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_FLOAT32_MAX,
        D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED,
        D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
        D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC};

    use super::{Tile, GRID_H, GRID_W, TILES};

    // 64 bilinear taps per tile average 256 pixels. Single pixels would turn
    // every camera pan over fine texture into a different picture.
    const SHADER: &str = r#"
Texture2D<float> luma : register(t0);
SamplerState bilinear : register(s0);
RWStructuredBuffer<uint> grid : register(u0);

[numthreads(8, 4, 1)]
void cs_main(uint3 tile : SV_DispatchThreadID) {
    const float2 cells = float2(64, 36);
    float taps[64];
    float mean = 0;
    uint i;
    [unroll] for (i = 0; i < 64; ++i) {
        float2 at = (float2(tile.xy) + (float2(i % 8, i / 8) + 0.5) / 8) / cells;
        taps[i] = luma.SampleLevel(bilinear, at, 0) * 255;
        mean += taps[i] / 64;
    }
    float detail = 0;
    [unroll] for (i = 0; i < 64; ++i) {
        detail += abs(taps[i] - mean) / 64;
    }
    uint2 fixed8 = uint2(clamp(float2(mean, detail) * 256 + 0.5, 0, 65535));
    grid[tile.y * 64 + tile.x] = fixed8.x | (fixed8.y << 16);
}
"#;

    /// Reads the tile grid of an NV12 texture. The conversion that fills the
    /// texture is already queued on the same context, so the wait replaces a
    /// part of the encoder's own wait for it.
    pub(crate) struct LumaGrid {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        shader: ID3D11ComputeShader,
        sampler: ID3D11SamplerState,
        output: ID3D11Buffer,
        view: ID3D11UnorderedAccessView,
        readback: ID3D11Buffer,
        // Owning the texture keeps its address unique while it is the key.
        input: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
        copy: Option<ID3D11Texture2D>,
        tiles: Vec<Tile>,
    }

    impl LumaGrid {
        pub(crate) fn new(device: &ID3D11Device) -> Result<Self, String> {
            let fail = |what: &'static str| move |e: windows::core::Error| format!("{what}: {e}");
            let buffer = |desc: D3D11_BUFFER_DESC| {
                let mut buffer = None;
                unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }
                    .map_err(fail("CreateBuffer"))?;
                buffer.ok_or_else(|| "CreateBuffer returned null".to_string())
            };
            let bytes = (TILES * size_of::<u32>()) as u32;
            let output = buffer(D3D11_BUFFER_DESC {
                ByteWidth: bytes,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
                StructureByteStride: size_of::<u32>() as u32,
                ..Default::default()
            })?;
            let readback = buffer(D3D11_BUFFER_DESC {
                ByteWidth: bytes,
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            })?;
            let code = compile()?;
            let (mut shader, mut sampler, mut view) = (None, None, None);
            unsafe {
                let code = std::slice::from_raw_parts(
                    code.GetBufferPointer().cast::<u8>(),
                    code.GetBufferSize(),
                );
                device
                    .CreateComputeShader(code, None, Some(&mut shader))
                    .map_err(fail("CreateComputeShader"))?;
                let desc = D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: D3D11_FLOAT32_MAX,
                    ..Default::default()
                };
                device
                    .CreateSamplerState(&desc, Some(&mut sampler))
                    .map_err(fail("CreateSamplerState"))?;
                device
                    .CreateUnorderedAccessView(&output, None, Some(&mut view))
                    .map_err(fail("CreateUnorderedAccessView"))?;
            }
            Ok(Self {
                device: device.clone(),
                context: unsafe { device.GetImmediateContext() }
                    .map_err(fail("GetImmediateContext"))?,
                shader: shader.ok_or("null compute shader")?,
                sampler: sampler.ok_or("null sampler")?,
                view: view.ok_or("null unordered access view")?,
                output,
                readback,
                input: None,
                copy: None,
                tiles: vec![Tile::default(); TILES],
            })
        }

        pub(crate) fn sample(&mut self, nv12: &ID3D11Texture2D) -> Result<&[Tile], String> {
            let input = self.view_of(nv12)?;
            unsafe {
                let context = &self.context;
                context.CSSetShader(&self.shader, None);
                context.CSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                context.CSSetShaderResources(0, Some(&[Some(input)]));
                let view = Some(self.view.clone());
                context.CSSetUnorderedAccessViews(0, 1, Some(&view), None);
                context.Dispatch(GRID_W as u32 / 8, GRID_H as u32 / 4, 1);
                // The encoder and the next conversion use the texture again.
                context.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
                context.CSSetShaderResources(0, Some(&[None]));
                context.CopyResource(&self.readback, &self.output);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                context
                    .Map(&self.readback, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("Map: {e}"))?;
                let raw = std::slice::from_raw_parts(mapped.pData.cast::<u32>(), TILES);
                for (tile, &raw) in self.tiles.iter_mut().zip(raw) {
                    *tile = Tile::unpack(raw);
                }
                context.Unmap(&self.readback, 0);
            }
            Ok(&self.tiles)
        }

        fn view_of(&mut self, nv12: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView, String> {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { nv12.GetDesc(&mut desc) };
            // Output of the D3D11 video processor cannot be bound to a shader.
            let source = if desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0 {
                nv12.clone()
            } else {
                if self.copy.is_none() {
                    let desc = D3D11_TEXTURE2D_DESC {
                        MipLevels: 1,
                        ArraySize: 1,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                        ..desc
                    };
                    unsafe {
                        self.device
                            .CreateTexture2D(&desc, None, Some(&mut self.copy))
                    }
                    .map_err(|e| format!("CreateTexture2D: {e}"))?;
                }
                let copy = self.copy.clone().ok_or("null texture copy")?;
                unsafe { self.context.CopyResource(&copy, nv12) };
                copy
            };
            if let Some((texture, view)) = &self.input {
                if texture.as_raw() == source.as_raw() {
                    return Ok(view.clone());
                }
            }
            let luma = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8_UNORM,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut view = None;
            unsafe {
                self.device
                    .CreateShaderResourceView(&source, Some(&luma), Some(&mut view))
                    .map_err(|e| format!("CreateShaderResourceView: {e}"))?;
            }
            let view = view.ok_or("null shader resource view")?;
            self.input = Some((source, view.clone()));
            Ok(view)
        }
    }

    fn compile() -> Result<ID3DBlob, String> {
        let (mut code, mut errors) = (None, None);
        let result = unsafe {
            D3DCompile(
                SHADER.as_ptr().cast(),
                SHADER.len(),
                PCSTR::null(),
                None,
                None,
                s!("cs_main"),
                s!("cs_5_0"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        result.map_err(|e| {
            let text = errors.map(|b: ID3DBlob| unsafe {
                let text = std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                );
                String::from_utf8_lossy(text).into_owned()
            });
            format!("D3DCompile: {e} {}", text.unwrap_or_default())
        })?;
        code.ok_or_else(|| "D3DCompile returned null".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(x: i64, y: i64, seed: u64) -> f32 {
        let mut h = ((x as u64) << 32) ^ (y as u64 & 0xffff_ffff) ^ seed.wrapping_mul(0x9e37_79b9);
        h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((h ^ (h >> 31)) & 0xff) as f32
    }

    /// Smooth world texture. `x` and `y` are in tiles, `size` is the feature size.
    fn world(x: f32, y: f32, size: f32, seed: u64) -> f32 {
        let (x, y) = (x / size, y / size);
        let (ix, iy) = (x.floor(), y.floor());
        let (fx, fy) = (x - ix, y - iy);
        let at = |dx: i64, dy: i64| hash(ix as i64 + dx, iy as i64 + dy, seed);
        let top = at(0, 0) * (1.0 - fx) + at(1, 0) * fx;
        let low = at(0, 1) * (1.0 - fx) + at(1, 1) * fx;
        top * (1.0 - fy) + low * fy
    }

    fn scene(seed: u64, pan: (f32, f32), scale: f32, light: f32) -> Vec<Tile> {
        (0..TILES)
            .map(|at| {
                let x = (at % GRID_W) as f32 + pan.0 + 1000.0;
                let y = (at / GRID_W) as f32 + pan.1 + 1000.0;
                let mean = world(x, y, 7.0, seed) * 0.7 + world(x, y, 2.0, seed + 1) * 0.3;
                Tile {
                    mean: mean * scale + light,
                    detail: world(x, y, 4.0, seed + 2) * 0.1 * scale,
                }
            })
            .collect()
    }

    fn cut(prev: &[Tile], curr: &[Tile]) -> bool {
        compare(prev, curr).is_cut()
    }

    #[test]
    fn unrelated_scenes_are_cuts_at_any_brightness() {
        for seed in 0..20 {
            for scale in [1.0, 0.3, 0.15] {
                let prev = scene(seed * 10, (0.0, 0.0), scale, 8.0);
                let curr = scene(seed * 10 + 5, (0.0, 0.0), scale, 8.0);
                assert!(
                    cut(&prev, &curr),
                    "{seed} {scale} {:?}",
                    compare(&prev, &curr)
                );
            }
            // Loading screen to game.
            let black = vec![Tile::default(); TILES];
            assert!(cut(&black, &scene(seed, (0.0, 0.0), 1.0, 0.0)));
        }
    }

    #[test]
    fn motion_light_and_partial_changes_are_not_cuts() {
        for seed in 0..20 {
            let seed = seed * 10;
            let still = scene(seed, (0.0, 0.0), 1.0, 0.0);
            assert_eq!(compare(&still, &still).residual, 0.0);
            // Up to two and a half tiles per picture: 9000 pixels per second at 4K60.
            for pan in [(0.1, 0.0), (0.5, 0.5), (1.5, 0.3), (-2.5, 0.0), (0.4, -2.0)] {
                let next = scene(seed, pan, 1.0, 0.0);
                assert!(
                    !cut(&still, &next),
                    "{seed} {pan:?} {:?}",
                    compare(&still, &next)
                );
            }
            assert!(!cut(&still, &scene(seed, (0.0, 0.0), 1.0, 70.0)), "flash");
            assert!(!cut(&still, &scene(seed, (0.0, 0.0), 0.8, 0.0)), "fade");
            let mut window = still.clone();
            let other = scene(seed + 5, (0.0, 0.0), 1.0, 0.0);
            for y in 0..GRID_H {
                window[y * GRID_W..][..GRID_W * 2 / 5]
                    .copy_from_slice(&other[y * GRID_W..][..GRID_W * 2 / 5]);
            }
            assert!(
                !cut(&still, &window),
                "{seed} {:?}",
                compare(&still, &window)
            );
        }
        // Film grain on a flat picture.
        let grain = |seed| -> Vec<Tile> {
            (0..TILES)
                .map(|at| Tile {
                    mean: 60.0 + hash(at as i64, 0, seed) / 128.0,
                    detail: 12.0,
                })
                .collect()
        };
        assert!(!cut(&grain(1), &grain(2)));
    }

    #[test]
    fn replaced_texture_with_equal_brightness_is_a_cut() {
        let flat = |detail| {
            vec![
                Tile {
                    mean: 128.0,
                    detail
                };
                TILES
            ]
        };
        assert!(cut(&flat(2.0), &flat(20.0)));
        assert!(!cut(&flat(18.0), &flat(20.0)));
    }

    #[test]
    fn limits_one_picture_per_cut_and_never_a_key() {
        let view = |seed| scene(seed, (0.0, 0.0), 1.0, 0.0);
        let mut d = Detector::default();
        let mut limit = |seed, reference| d.observe(&view(seed), reference).1;
        assert!(
            !limit(0, Reference::Previous),
            "first picture has no reference"
        );
        assert!(!limit(0, Reference::Previous));
        assert!(limit(50, Reference::Previous));
        assert!(!limit(50, Reference::Previous), "only the cut itself");
        assert!(!limit(0, Reference::None), "an IDR does not predict");
        assert!(!limit(0, Reference::Previous));
        // A strobe may not hold the quality down.
        assert!(limit(50, Reference::Previous));
        for _ in 0..20 {
            assert!(!limit(0, Reference::Previous));
            assert!(!limit(50, Reference::Previous));
        }
        // Once it ends, the next cut counts again.
        for _ in 0..20 {
            assert!(!limit(50, Reference::Previous));
        }
        assert!(limit(0, Reference::Previous));
    }

    #[test]
    fn constantly_changing_content_is_limited_once_at_most() {
        // Every picture of this noise is unrelated to the one before.
        let noise = |seed: u64| scene(seed * 10, (0.0, 0.0), 0.2, 60.0);
        let mut d = Detector::default();
        let limited = (0..60u64)
            .filter(|&n| d.observe(&noise(n), Reference::Previous).1)
            .count();
        assert_eq!(limited, 1);
        assert!(
            d.observe(&scene(5, (0.0, 0.0), 1.0, 0.0), Reference::Previous)
                .1,
            "real cut"
        );
    }

    #[test]
    fn long_term_reference_is_compared_with_the_marked_picture() {
        let view = |seed| scene(seed, (0.0, 0.0), 1.0, 0.0);
        let mut d = Detector::default();
        d.observe(&view(0), Reference::None);
        d.mark();
        assert!(d.observe(&view(50), Reference::Previous).1);
        assert!(!d.observe(&view(50), Reference::Previous).1);
        assert!(
            d.observe(&view(50), Reference::LongTerm).1,
            "the cut was lost"
        );
        d.mark();
        assert!(!d.observe(&view(50), Reference::LongTerm).1);
    }

    #[test]
    fn unpacks_fixed_point_tiles() {
        let tile = Tile::unpack(0x0340_8080);
        assert_eq!(
            tile,
            Tile {
                mean: 128.5,
                detail: 3.25
            }
        );
    }
}
