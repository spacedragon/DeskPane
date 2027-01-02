//! Unified Host-side preview image processing for both desktop previews and
//! remote application window tiles.
//!
//! Blurring happens once on the Host so clients render the decoded image
//! directly without double-blurring. The blur is intentionally light so window
//! layouts and rough content remain recognizable while keeping a soft frosted
//! aesthetic. Legacy 16x10 `FrostedPreview` fields remain supported for older
//! clients.

use deskpane_protocol::{
    DesktopSnapshot, FrostedPreview, PreviewImage, RemoteWindowRect, PREVIEW_IMAGE_MAX_HEIGHT,
    PREVIEW_IMAGE_MAX_PNG_BYTES, PREVIEW_IMAGE_MAX_WIDTH, PREVIEW_IMAGE_MIN_HEIGHT,
    PREVIEW_IMAGE_MIN_WIDTH, REMOTE_APP_SNAPSHOT_MAX_HEIGHT, REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES,
    REMOTE_APP_SNAPSHOT_MAX_WIDTH,
};

pub fn frost_bgra(width: u32, height: u32, stride: usize, pixels: &[u8]) -> Option<FrostedPreview> {
    FrostedPreview::from_bgra(width, height, stride, pixels)
}

/// Builds both the legacy 16x10 field (for older clients) and a lightly-frosted
/// PNG preview (for current clients) from a single top-down BGRA desktop frame.
pub fn desktop_snapshot_from_bgra(
    width: u32,
    height: u32,
    stride: usize,
    pixels: &[u8],
) -> Option<DesktopSnapshot> {
    let preview = FrostedPreview::from_bgra(width, height, stride, pixels)?;
    let image = soft_frost_bgra(
        width,
        height,
        stride,
        pixels,
        PREVIEW_IMAGE_MAX_WIDTH,
        PREVIEW_IMAGE_MAX_HEIGHT,
        PREVIEW_IMAGE_MAX_PNG_BYTES,
    );
    Some(DesktopSnapshot { preview, image })
}

/// Builds a lightly-frosted static PNG snapshot for a remote application window.
pub fn remote_app_snapshot_from_bgra(
    width: u32,
    height: u32,
    stride: usize,
    pixels: &[u8],
) -> Option<PreviewImage> {
    soft_frost_bgra(
        width,
        height,
        stride,
        pixels,
        REMOTE_APP_SNAPSHOT_MAX_WIDTH,
        REMOTE_APP_SNAPSHOT_MAX_HEIGHT,
        REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES,
    )
}

/// Downscales a top-down BGRA buffer preserving aspect ratio within
/// `(max_width, max_height)`, applies a single light frosted blur (2-pass
/// separable box blur), and encodes a bounded RGB PNG.
pub fn soft_frost_bgra(
    width: u32,
    height: u32,
    stride: usize,
    pixels: &[u8],
    max_width: u32,
    max_height: u32,
    max_png_bytes: usize,
) -> Option<PreviewImage> {
    let (sw, sh) = (width as usize, height as usize);
    let row_bytes = sw.checked_mul(4)?;
    let required_len = sh
        .checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(row_bytes)?;
    if !(PREVIEW_IMAGE_MIN_WIDTH..=16384).contains(&width)
        || !(PREVIEW_IMAGE_MIN_HEIGHT..=16384).contains(&height)
        || stride < row_bytes
        || pixels.len() < required_len
    {
        return None;
    }

    let (mut tw, mut th) = fit_dimensions(width, height, max_width, max_height);
    let mut rgb = downsample_bgra_to_rgb(sw, sh, stride, pixels, tw as usize, th as usize);
    // Light frosted blur: radius 2 on ~480px desktop, radius 1 on ~280px tiles.
    let radius = ((tw.max(th) + 120) / 240).clamp(1, 2) as usize;
    separable_box_blur_rgb(&mut rgb, tw as usize, th as usize, radius, 2);

    if let Some(png_bytes) = encode_rgb_png(tw, th, &rgb, png::Compression::Fast) {
        if png_bytes.len() <= max_png_bytes {
            return PreviewImage::from_png_bytes(tw, th, &png_bytes).ok();
        }
    }

    // Gentle 6-bit rounding (imperceptible on softly blurred pixels) + balanced
    // compression keeps even high-entropy frames comfortably within the budget.
    for v in &mut rgb {
        *v = v.saturating_add(2) & 0xFC;
    }
    if let Some(png_bytes) = encode_rgb_png(tw, th, &rgb, png::Compression::Balanced) {
        if png_bytes.len() <= max_png_bytes {
            return PreviewImage::from_png_bytes(tw, th, &png_bytes).ok();
        }
    }

    // Final fallback: step down to 75% dimensions and re-encode.
    tw = ((tw * 3) / 4).max(PREVIEW_IMAGE_MIN_WIDTH);
    th = ((th * 3) / 4).max(PREVIEW_IMAGE_MIN_HEIGHT);
    let mut smaller = downsample_bgra_to_rgb(sw, sh, stride, pixels, tw as usize, th as usize);
    separable_box_blur_rgb(&mut smaller, tw as usize, th as usize, 1, 2);
    for v in &mut smaller {
        *v = v.saturating_add(4) & 0xF8;
    }
    let png_bytes = encode_rgb_png(tw, th, &smaller, png::Compression::Balanced)?;
    if png_bytes.len() <= max_png_bytes {
        PreviewImage::from_png_bytes(tw, th, &png_bytes).ok()
    } else {
        None
    }
}

pub fn fit_dimensions(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale = (f64::from(max_width) / f64::from(width))
        .min(f64::from(max_height) / f64::from(height))
        .min(1.0);
    let tw = ((f64::from(width) * scale).round() as u32).clamp(PREVIEW_IMAGE_MIN_WIDTH, max_width);
    let th =
        ((f64::from(height) * scale).round() as u32).clamp(PREVIEW_IMAGE_MIN_HEIGHT, max_height);
    (tw, th)
}

/// Computes the visible sub-rectangle `(crop_x, crop_y, crop_w, crop_h)` inside
/// a `PrintWindow` DIB (`raw_rect`, from `GetWindowRect`) by trimming invisible
/// DWM shadow/resize borders (`vis_rect`, from `DWMWA_EXTENDED_FRAME_BOUNDS`).
///
/// Guards against DPI coordinate-space mismatches (e.g. logical `GetWindowRect`
/// vs physical `DWMWA_EXTENDED_FRAME_BOUNDS`): if `vis_rect` falls outside
/// `raw_rect`, shrinks by more than half, or has implausibly huge insets, this
/// falls back safely to the uncropped `(0, 0, raw_rect.width, raw_rect.height)`.
pub fn compute_dwm_crop_region(
    raw_rect: RemoteWindowRect,
    vis_rect: RemoteWindowRect,
) -> (u32, u32, u32, u32) {
    let fallback = (0, 0, raw_rect.width, raw_rect.height);
    if raw_rect.width < PREVIEW_IMAGE_MIN_WIDTH || raw_rect.height < PREVIEW_IMAGE_MIN_HEIGHT {
        return fallback;
    }
    if vis_rect.width < PREVIEW_IMAGE_MIN_WIDTH || vis_rect.height < PREVIEW_IMAGE_MIN_HEIGHT {
        return fallback;
    }
    if vis_rect.x < raw_rect.x
        || vis_rect.y < raw_rect.y
        || vis_rect.right() > raw_rect.right()
        || vis_rect.bottom() > raw_rect.bottom()
    {
        return fallback;
    }
    let inset_left = (vis_rect.x - raw_rect.x) as u32;
    let inset_top = (vis_rect.y - raw_rect.y) as u32;
    let inset_right = (raw_rect.right() - vis_rect.right()) as u32;
    let inset_bottom = (raw_rect.bottom() - vis_rect.bottom()) as u32;
    // DWM invisible shadow/resize borders are thin even at 300% DPI (~<= 48px).
    // Larger gaps indicate mismatched DPI coordinate spaces; do not mis-crop.
    let max_x_inset = (raw_rect.width / 6).min(64);
    let max_y_inset = (raw_rect.height / 6).min(64);
    if inset_left > max_x_inset
        || inset_right > max_x_inset
        || inset_top > max_y_inset
        || inset_bottom > max_y_inset
    {
        return fallback;
    }
    if vis_rect.width * 2 < raw_rect.width || vis_rect.height * 2 < raw_rect.height {
        return fallback;
    }
    (inset_left, inset_top, vis_rect.width, vis_rect.height)
}

fn downsample_bgra_to_rgb(
    sw: usize,
    sh: usize,
    stride: usize,
    pixels: &[u8],
    tw: usize,
    th: usize,
) -> Vec<u8> {
    let mut out = vec![0u8; tw * th * 3];
    let samples_x = (sw / tw).clamp(1, 8);
    let samples_y = (sh / th).clamp(1, 8);
    let count = (samples_x * samples_y) as u32;
    for ty in 0..th {
        for tx in 0..tw {
            let mut sum = [0u32; 3];
            for sy in 0..samples_y {
                let row = ((ty * samples_y + sy) * 2 + 1) * sh / (2 * th * samples_y);
                let row = row.min(sh - 1);
                let row_off = row * stride;
                for sx in 0..samples_x {
                    let col = ((tx * samples_x + sx) * 2 + 1) * sw / (2 * tw * samples_x);
                    let col = col.min(sw - 1);
                    let at = row_off + col * 4;
                    sum[0] += u32::from(pixels[at + 2]);
                    sum[1] += u32::from(pixels[at + 1]);
                    sum[2] += u32::from(pixels[at]);
                }
            }
            let dst = (ty * tw + tx) * 3;
            out[dst] = ((sum[0] + count / 2) / count) as u8;
            out[dst + 1] = ((sum[1] + count / 2) / count) as u8;
            out[dst + 2] = ((sum[2] + count / 2) / count) as u8;
        }
    }
    out
}

fn separable_box_blur_rgb(rgb: &mut [u8], w: usize, h: usize, radius: usize, passes: usize) {
    if radius == 0 || w == 0 || h == 0 {
        return;
    }
    let window = (radius * 2 + 1) as u32;
    let mut tmp = vec![0u8; rgb.len()];

    for _ in 0..passes {
        // Horizontal pass: rgb -> tmp
        for y in 0..h {
            let row = y * w * 3;
            let mut sum = [0u32; 3];
            for dx in -(radius as isize)..=(radius as isize) {
                let x = dx.clamp(0, (w - 1) as isize) as usize;
                let idx = row + x * 3;
                for c in 0..3 {
                    sum[c] += u32::from(rgb[idx + c]);
                }
            }
            for x in 0..w {
                let out_idx = row + x * 3;
                for c in 0..3 {
                    tmp[out_idx + c] = ((sum[c] + window / 2) / window) as u8;
                }
                let remove_x = x.saturating_sub(radius);
                let add_x = (x + radius + 1).min(w - 1);
                let rem_idx = row + remove_x * 3;
                let add_idx = row + add_x * 3;
                for c in 0..3 {
                    sum[c] = sum[c] + u32::from(rgb[add_idx + c]) - u32::from(rgb[rem_idx + c]);
                }
            }
        }

        // Vertical pass: tmp -> rgb
        for x in 0..w {
            let mut sum = [0u32; 3];
            for dy in -(radius as isize)..=(radius as isize) {
                let y = dy.clamp(0, (h - 1) as isize) as usize;
                let idx = (y * w + x) * 3;
                for c in 0..3 {
                    sum[c] += u32::from(tmp[idx + c]);
                }
            }
            for y in 0..h {
                let out_idx = (y * w + x) * 3;
                for c in 0..3 {
                    rgb[out_idx + c] = ((sum[c] + window / 2) / window) as u8;
                }
                let remove_y = y.saturating_sub(radius);
                let add_y = (y + radius + 1).min(h - 1);
                let rem_idx = (remove_y * w + x) * 3;
                let add_idx = (add_y * w + x) * 3;
                for c in 0..3 {
                    sum[c] = sum[c] + u32::from(tmp[add_idx + c]) - u32::from(tmp[rem_idx + c]);
                }
            }
        }
    }
}

fn encode_rgb_png(
    width: u32,
    height: u32,
    rgb: &[u8],
    compression: png::Compression,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(compression);
        encoder.set_filter(png::Filter::Paeth);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(rgb).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_window_bgra(w: u32, h: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = if y < h / 10 {
                    [36, 42, 58] // title bar
                } else if x < w / 4 {
                    [28, 36, 52] // sidebar
                } else if y > h / 4 && y < (h * 3) / 5 && x > (w * 3) / 10 && x < (w * 9) / 10 {
                    [235, 240, 248] // light document panel
                } else {
                    [48, 56, 74] // workspace background
                };
                let i = ((y * w + x) * 4) as usize;
                buf[i] = b;
                buf[i + 1] = g;
                buf[i + 2] = r;
                buf[i + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn soft_frost_preserves_aspect_ratio_layout_and_size_caps() {
        let desktop_bgra = synthetic_window_bgra(1920, 1080);
        let desktop = desktop_snapshot_from_bgra(1920, 1080, 1920 * 4, &desktop_bgra).unwrap();
        let img = desktop.image.unwrap();
        assert_eq!((img.width, img.height), (480, 270));
        assert!(img.decode_png_bytes().unwrap().len() <= PREVIEW_IMAGE_MAX_PNG_BYTES);

        let app_bgra = synthetic_window_bgra(960, 640);
        let app_img = remote_app_snapshot_from_bgra(960, 640, 960 * 4, &app_bgra).unwrap();
        assert_eq!((app_img.width, app_img.height), (270, 180));
        let png_bytes = app_img.decode_png_bytes().unwrap();
        assert!(png_bytes.len() <= REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES);

        // Decode PNG and confirm distinct UI regions remain clearly recognizable.
        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        let px_at = |x: u32, y: u32| -> [u8; 3] {
            let i = ((y * info.width + x) * 3) as usize;
            [pixels[i], pixels[i + 1], pixels[i + 2]]
        };
        let sidebar = px_at(20, 100);
        let panel = px_at(160, 80);
        assert!(panel[0] > 200 && sidebar[0] < 60, "sidebar={sidebar:?} panel={panel:?}");
    }

    #[test]
    fn high_entropy_frame_still_fits_png_budget() {
        let (w, h) = (480u32, 300u32);
        let mut state = 0x9E37_79B9u32;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for chunk in bgra.as_chunks_mut::<4>().0 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            chunk[0] = (state >> 24) as u8;
            chunk[1] = (state >> 16) as u8;
            chunk[2] = (state >> 8) as u8;
            chunk[3] = 255;
        }
        let img = soft_frost_bgra(
            w,
            h,
            w as usize * 4,
            &bgra,
            REMOTE_APP_SNAPSHOT_MAX_WIDTH,
            REMOTE_APP_SNAPSHOT_MAX_HEIGHT,
            REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES,
        )
        .unwrap();
        assert!(img.decode_png_bytes().unwrap().len() <= REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES);
    }

    #[test]
    fn dwm_crop_trims_shadow_borders_and_guards_against_dpi_mismatch() {
        let raw = RemoteWindowRect {
            x: 100,
            y: 100,
            width: 814,
            height: 607,
        };
        // Typical Windows 11 7px left/right/bottom invisible resize shadow border.
        let vis = RemoteWindowRect {
            x: 107,
            y: 100,
            width: 800,
            height: 600,
        };
        assert_eq!(compute_dwm_crop_region(raw, vis), (7, 0, 800, 600));

        // DPI mismatch: physical DWM rect larger/outside logical GetWindowRect -> safe fallback.
        let dpi_outside = RemoteWindowRect {
            x: 150,
            y: 150,
            width: 1200,
            height: 900,
        };
        assert_eq!(compute_dwm_crop_region(raw, dpi_outside), (0, 0, 814, 607));

        // DPI mismatch: logical vis_rect shrunk by 2x inside physical raw_rect -> safe fallback.
        let dpi_shrunk = RemoteWindowRect {
            x: 200,
            y: 200,
            width: 400,
            height: 300,
        };
        assert_eq!(compute_dwm_crop_region(raw, dpi_shrunk), (0, 0, 814, 607));

        // Cropped sub-slice with left/right invisible black border and zero bottom inset
        // (slice length is strictly less than crop_h * raw_stride) must succeed and omit black borders.
        let (raw_w, raw_h) = (214u32, 140u32);
        let raw_stride = raw_w as usize * 4;
        let mut bgra = vec![0u8; raw_h as usize * raw_stride];
        for y in 0..raw_h as usize {
            for x in 7..(raw_w as usize - 7) {
                let i = y * raw_stride + x * 4;
                bgra[i] = 240;
                bgra[i + 1] = 220;
                bgra[i + 2] = 200;
                bgra[i + 3] = 255;
            }
        }
        let (cx, cy, cw, ch) = compute_dwm_crop_region(
            RemoteWindowRect {
                x: 0,
                y: 0,
                width: raw_w,
                height: raw_h,
            },
            RemoteWindowRect {
                x: 7,
                y: 0,
                width: 200,
                height: 140,
            },
        );
        assert_eq!((cx, cy, cw, ch), (7, 0, 200, 140));
        let offset = (cy as usize) * raw_stride + (cx as usize) * 4;
        let img = remote_app_snapshot_from_bgra(cw, ch, raw_stride, &bgra[offset..])
            .expect("cropped sub-slice with zero bottom inset must encode");
        let bytes = img.decode_png_bytes().unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert!(pixels[0] > 180 && pixels[(info.width as usize - 1) * 3] > 180);
    }
}
