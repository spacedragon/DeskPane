//! A small, independent copy of one decoded frame, for the device page.

use image::{Rgb, RgbImage};

/// The longest side. Sharp enough for the preview card, small enough to keep.
pub const MAX_SIDE: u32 = 960;

#[cfg(any(not(target_os = "linux"), test))]
/// 8-bit NV12 in memory, as every platform decoder delivers it.
pub struct Nv12<'a> {
    pub width: u32,
    pub height: u32,
    pub luma: &'a [u8],
    pub luma_stride: usize,
    pub chroma: &'a [u8],
    pub chroma_stride: usize,
    pub bt709: bool,
    pub limited: bool,
}

fn scaled(width: u32, height: u32) -> Option<(u32, u32)> {
    if width < 2 || height < 2 {
        return None;
    }
    let side = width.max(height).max(MAX_SIDE) as u64;
    let fit = |n: u32| ((u64::from(n) * u64::from(MAX_SIDE) / side) as u32).max(1);
    Some((fit(width), fit(height)))
}

/// Averages the source pixels behind every target pixel, so that text stays
/// readable instead of losing strokes.
fn shrink(
    (width, height): (u32, u32),
    pixel: impl Fn(u32, u32) -> [u32; 3],
) -> Option<RgbImage> {
    let (w, h) = scaled(width, height)?;
    let span = |i: u32, n: u32, of: u32| {
        let at = |i: u32| (u64::from(i) * u64::from(of) / u64::from(n)) as u32;
        at(i)..at(i + 1).max(at(i) + 1)
    };
    Some(RgbImage::from_fn(w, h, |x, y| {
        let (mut sum, mut count) = ([0u32; 3], 0);
        for sy in span(y, h, height) {
            for sx in span(x, w, width) {
                for (total, value) in sum.iter_mut().zip(pixel(sx, sy)) {
                    *total += value;
                }
                count += 1;
            }
        }
        Rgb(sum.map(|total| (total / count) as u8))
    }))
}

#[cfg(any(not(target_os = "linux"), test))]
pub fn nv12(frame: &Nv12) -> Option<RgbImage> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let (cw, ch) = (w.div_ceil(2) * 2, h.div_ceil(2));
    if w < 2
        || h < 2
        || frame.luma_stride < w
        || frame.chroma_stride < cw
        || frame.luma.len() < frame.luma_stride * (h - 1) + w
        || frame.chroma.len() < frame.chroma_stride * (ch - 1) + cw
    {
        return None;
    }
    // Average in YCbCr and convert once per target pixel.
    let mut picture = shrink((frame.width, frame.height), |x, y| {
        let (x, y) = (x as usize, y as usize);
        let c = y / 2 * frame.chroma_stride + x / 2 * 2;
        [
            frame.luma[y * frame.luma_stride + x],
            frame.chroma[c],
            frame.chroma[c + 1],
        ]
        .map(u32::from)
    })?;
    let [rv, gu, gv, bu] = if frame.bt709 {
        [1.5748, 0.1873, 0.4681, 1.8556]
    } else {
        [1.402, 0.344136, 0.714136, 1.772]
    };
    for Rgb(p) in picture.pixels_mut() {
        let [mut y, mut u, mut v] = [f32::from(p[0]), f32::from(p[1]) - 128., f32::from(p[2]) - 128.];
        if frame.limited {
            y = (y - 16.) * 255. / 219.;
            u *= 255. / 224.;
            v *= 255. / 224.;
        }
        *p = [y + rv * v, y - gu * u - gv * v, y + bu * u].map(|c| c.round().clamp(0., 255.) as u8);
    }
    Some(picture)
}

#[cfg(any(not(target_os = "linux"), test))]
/// 8-bit bi-planar 4:4:4 YCbCr (`444f` / `444v`, full-resolution Y + interleaved CbCr).
pub struct Yuv444BiPlanar<'a> {
    pub width: u32,
    pub height: u32,
    pub luma: &'a [u8],
    pub luma_stride: usize,
    pub chroma: &'a [u8],
    pub chroma_stride: usize,
    pub bt709: bool,
    pub limited: bool,
}

#[cfg(any(not(target_os = "linux"), test))]
pub fn biplanar_444(frame: &Yuv444BiPlanar) -> Option<RgbImage> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let cw = w * 2;
    if w < 2
        || h < 2
        || frame.luma_stride < w
        || frame.chroma_stride < cw
        || frame.luma.len() < frame.luma_stride * (h - 1) + w
        || frame.chroma.len() < frame.chroma_stride * (h - 1) + cw
    {
        return None;
    }
    let mut picture = shrink((frame.width, frame.height), |x, y| {
        let (x, y) = (x as usize, y as usize);
        let c = y * frame.chroma_stride + x * 2;
        [
            frame.luma[y * frame.luma_stride + x],
            frame.chroma[c],
            frame.chroma[c + 1],
        ]
        .map(u32::from)
    })?;
    let [rv, gu, gv, bu] = if frame.bt709 {
        [1.5748, 0.1873, 0.4681, 1.8556]
    } else {
        [1.402, 0.344136, 0.714136, 1.772]
    };
    for Rgb(p) in picture.pixels_mut() {
        let [mut y, mut u, mut v] = [f32::from(p[0]), f32::from(p[1]) - 128., f32::from(p[2]) - 128.];
        if frame.limited {
            y = (y - 16.) * 255. / 219.;
            u *= 255. / 224.;
            v *= 255. / 224.;
        }
        *p = [y + rv * v, y - gu * u - gv * v, y + bu * u].map(|c| c.round().clamp(0., 255.) as u8);
    }
    Some(picture)
}

#[cfg(any(target_os = "linux", test))]
pub fn bgra(bytes: &[u8], width: u32, height: u32) -> Option<RgbImage> {
    let stride = width as usize * 4;
    if bytes.len() < stride * height as usize {
        return None;
    }
    shrink((width, height), |x, y| {
        let at = y as usize * stride + x as usize * 4;
        [bytes[at + 2], bytes[at + 1], bytes[at]].map(u32::from)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(width: u32, height: u32, yuv: [u8; 3], bt709: bool, limited: bool) -> Option<RgbImage> {
        let stride = width as usize + 6; // Decoders pad their rows.
        let luma = vec![yuv[0]; stride * height as usize];
        let chroma: Vec<u8> = [yuv[1], yuv[2]].repeat(stride * height.div_ceil(2) as usize);
        nv12(&Nv12 {
            width,
            height,
            luma: &luma,
            luma_stride: stride,
            chroma: &chroma,
            chroma_stride: stride * 2,
            bt709,
            limited,
        })
    }

    #[test]
    fn any_shape_fits_without_distortion() {
        for (size, expected) in [
            ((3840, 2160), (960, 540)),
            ((1080, 1920), (540, 960)),
            ((5120, 1440), (960, 270)),
            ((640, 360), (640, 360)),
            ((63, 39), (63, 39)),
        ] {
            let picture = flat(size.0, size.1, [128, 128, 128], false, false).unwrap();
            assert_eq!(picture.dimensions(), expected);
            assert!(picture.pixels().all(|p| p.0 == [128; 3]));
        }
        assert!(flat(1, 1, [0; 3], false, false).is_none());
    }

    #[test]
    fn colors_follow_the_stream_encoding() {
        let pixel = |yuv, bt709, limited| flat(8, 8, yuv, bt709, limited).unwrap().get_pixel(3, 3).0;
        assert_eq!(pixel([235, 128, 128], false, true), [255; 3]);
        assert_eq!(pixel([16, 128, 128], true, true), [0; 3]);
        // Pure red in full-range BT.601 and BT.709.
        for (yuv, bt709) in [([76, 85, 255], false), ([54, 99, 255], true)] {
            let [r, g, b] = pixel(yuv, bt709, false);
            assert!(r > 250 && g < 5 && b < 5, "{r} {g} {b}");
        }
    }

    #[test]
    fn averaging_keeps_thin_strokes_and_short_buffers_are_refused() {
        let bytes: Vec<u8> = (0..1920 * 4)
            .flat_map(|i| if i % 2 == 0 { [255, 255, 255, 255] } else { [0, 0, 0, 255] })
            .collect();
        let picture = bgra(&bytes, 1920, 4).unwrap();
        assert!(picture.pixels().all(|p| p.0 == [127; 3]));
        assert!(bgra(&bytes, 1920, 5).is_none());
        assert_eq!(bgra(&[1, 2, 3, 0].repeat(4), 2, 2).unwrap().get_pixel(0, 0).0, [3, 2, 1]);
        let short = Nv12 {
            width: 64,
            height: 64,
            luma: &[0; 64 * 63],
            luma_stride: 64,
            chroma: &[0; 64 * 32],
            chroma_stride: 64,
            bt709: false,
            limited: false,
        };
        assert!(nv12(&short).is_none());
    }

    #[test]
    fn biplanar_444_preserves_per_pixel_chroma_and_colors() {
        // 4x2 alternating pure red / pure cyan columns in BT.601 full-range 444f.
        // At <= MAX_SIDE, shrink keeps 1:1 pixels so 4:4:4 retains distinct chroma per pixel.
        let (w, h) = (4usize, 2usize);
        let red = [76u8, 85, 255];
        let cyan = [179u8, 171, 0];
        let mut luma = Vec::with_capacity(w * h);
        let mut chroma = Vec::with_capacity(w * 2 * h);
        for _y in 0..h {
            for x in 0..w {
                let px = if x % 2 == 0 { red } else { cyan };
                luma.push(px[0]);
                chroma.push(px[1]);
                chroma.push(px[2]);
            }
        }
        let img = biplanar_444(&Yuv444BiPlanar {
            width: w as u32,
            height: h as u32,
            luma: &luma,
            luma_stride: w,
            chroma: &chroma,
            chroma_stride: w * 2,
            bt709: false,
            limited: false,
        })
        .unwrap();
        let p0 = img.get_pixel(0, 0).0;
        let p1 = img.get_pixel(1, 0).0;
        assert!(p0[0] > 250 && p0[1] < 5 && p0[2] < 5, "red pixel: {p0:?}");
        assert!(p1[0] < 5 && p1[1] > 250 && p1[2] > 250, "cyan pixel: {p1:?}");
        // Short chroma buffer must be refused safely.
        assert!(biplanar_444(&Yuv444BiPlanar {
            width: 4,
            height: 2,
            luma: &luma,
            luma_stride: 4,
            chroma: &chroma[..4],
            chroma_stride: 8,
            bt709: false,
            limited: false,
        })
        .is_none());
    }
}
