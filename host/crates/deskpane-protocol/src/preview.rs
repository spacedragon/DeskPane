//! A fixed-size color field, not an image container. No dimensions, EXIF,
//! thumbnails, alpha, arbitrary bytes or alternative encodings on the wire.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const TAG: &str = "frost1:";
const W: usize = 16;
const H: usize = 10;
const SIZE: usize = W * H * 3 / 2;

/// Lightly-frosted static PNG preview bounds. Every single preview fits well
/// inside `MAX_FRAME_BYTES` (128 KiB) even after base64 expansion.
pub const PREVIEW_IMAGE_MIN_WIDTH: u32 = 32;
pub const PREVIEW_IMAGE_MIN_HEIGHT: u32 = 32;
pub const PREVIEW_IMAGE_MAX_WIDTH: u32 = 480;
pub const PREVIEW_IMAGE_MAX_HEIGHT: u32 = 300;
pub const PREVIEW_IMAGE_MAX_PNG_BYTES: usize = 64 * 1024;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// A lightly-frosted static preview image (PNG bytes in base64) produced on the
/// Host for desktop previews and remote application window tiles.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewImage {
    pub width: u32,
    pub height: u32,
    pub png_base64: String,
}

impl std::fmt::Debug for PreviewImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "PreviewImage({}x{}, {} b64 bytes)",
            self.width,
            self.height,
            self.png_base64.len()
        )
    }
}

impl PreviewImage {
    pub fn from_png_bytes(width: u32, height: u32, png_bytes: &[u8]) -> Result<Self, String> {
        let image = Self {
            width,
            height,
            png_base64: STANDARD.encode(png_bytes),
        };
        image.validate_with_limits(
            PREVIEW_IMAGE_MAX_WIDTH,
            PREVIEW_IMAGE_MAX_HEIGHT,
            PREVIEW_IMAGE_MAX_PNG_BYTES,
        )?;
        Ok(image)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_with_limits(
            PREVIEW_IMAGE_MAX_WIDTH,
            PREVIEW_IMAGE_MAX_HEIGHT,
            PREVIEW_IMAGE_MAX_PNG_BYTES,
        )
    }

    pub fn validate_with_limits(
        &self,
        max_width: u32,
        max_height: u32,
        max_png_bytes: usize,
    ) -> Result<(), String> {
        if !(PREVIEW_IMAGE_MIN_WIDTH..=max_width).contains(&self.width)
            || !(PREVIEW_IMAGE_MIN_HEIGHT..=max_height).contains(&self.height)
        {
            return Err(format!(
                "preview image dimensions {}x{} outside {}..={} by {}..={}",
                self.width,
                self.height,
                PREVIEW_IMAGE_MIN_WIDTH,
                max_width,
                PREVIEW_IMAGE_MIN_HEIGHT,
                max_height
            ));
        }
        let max_b64 = max_png_bytes.div_ceil(3) * 4;
        if self.png_base64.is_empty() || self.png_base64.len() > max_b64 {
            return Err(format!(
                "preview image payload exceeds {max_png_bytes} bytes"
            ));
        }
        let bytes = STANDARD
            .decode(self.png_base64.as_bytes())
            .map_err(|_| "preview image is not valid base64".to_string())?;
        if bytes.len() > max_png_bytes || bytes.len() < PNG_SIGNATURE.len() {
            return Err(format!(
                "preview image PNG size {} outside valid range",
                bytes.len()
            ));
        }
        if &bytes[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
            return Err("preview image is not a PNG payload".into());
        }
        Ok(())
    }

    pub fn decode_png_bytes(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        STANDARD
            .decode(self.png_base64.as_bytes())
            .map_err(|_| "preview image is not valid base64".to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FrostedPreview([u8; SIZE]);

impl std::fmt::Debug for FrostedPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FrostedPreview")
    }
}

impl FrostedPreview {
    pub const WIDTH: u32 = W as u32;
    pub const HEIGHT: u32 = H as u32;

    /// Applies to the original display as well as any intermediate bitmap.
    pub fn supports_source(width: u32, height: u32) -> bool {
        (Self::WIDTH * 8..=16384).contains(&width) && (Self::HEIGHT * 8..=16384).contains(&height)
    }

    /// Top-down BGRA. Only a fresh frame of an authorized, unlocked and
    /// unmasked display may be submitted. Never fall back to a smaller input.
    pub fn from_bgra(width: u32, height: u32, stride: usize, pixels: &[u8]) -> Option<Self> {
        let (w, h) = (width as usize, height as usize);
        if !Self::supports_source(width, height)
            || stride < w * 4
            || pixels.len() < stride.checked_mul(h)?
        {
            return None;
        }

        // Average a regular grid of up to 32x32 samples per cell. Bound the
        // work even on 8K displays. Never read padding or the alpha channel.
        let mut cells = [[0u32; 3]; W * H];
        let (nx, ny) = ((w / W).min(32), (h / H).min(32));
        for (i, cell) in cells.iter_mut().enumerate() {
            for y in 0..ny {
                let row = ((i / W * ny + y) * 2 + 1) * h / (2 * H * ny);
                for x in 0..nx {
                    let col = ((i % W * nx + x) * 2 + 1) * w / (2 * W * nx);
                    let at = row * stride + col * 4;
                    for c in 0..3 {
                        cell[c] += u32::from(pixels[at + 2 - c]);
                    }
                }
            }
        }

        // Separable binomial blur, clamping at the edges. Quantize only
        // after blurring. Pack two RGB444 cells into three bytes.
        for vertical in [false, true] {
            let input = cells;
            for (i, cell) in cells.iter_mut().enumerate() {
                *cell = [0; 3];
                for (k, weight) in [1, 4, 6, 4, 1].into_iter().enumerate() {
                    let j = if vertical {
                        (i / W + k).saturating_sub(2).min(H - 1) * W + i % W
                    } else {
                        i / W * W + (i % W + k).saturating_sub(2).min(W - 1)
                    };
                    for c in 0..3 {
                        cell[c] += input[j][c] * weight;
                    }
                }
            }
        }
        let mut out = [0; SIZE];
        let divisor = (nx * ny * 256 * 17) as u32;
        for (i, sum) in cells.into_iter().flatten().enumerate() {
            let value = ((sum + divisor / 2) / divisor) as u8;
            out[i / 2] |= value << (4 * (1 - i % 2));
        }
        Some(Self(out))
    }

    pub fn rgb(&self) -> impl Iterator<Item = u8> + '_ {
        self.0.iter().flat_map(|v| [(v >> 4) * 17, (v & 15) * 17])
    }

    pub fn encode(&self) -> String {
        format!("{TAG}{}", STANDARD.encode(self.0))
    }

    pub fn decode(value: &str) -> Option<Self> {
        let data = value.strip_prefix(TAG)?;
        if data.len() != SIZE * 4 / 3 {
            return None;
        }
        let mut out = [0; SIZE];
        (STANDARD.decode_slice(data, &mut out).ok()? == SIZE).then_some(Self(out))
    }
}

impl Serialize for FrostedPreview {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.encode())
    }
}

impl<'de> Deserialize<'de> for FrostedPreview {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::decode(&String::deserialize(d)?)
            .ok_or_else(|| serde::de::Error::custom("invalid frosted preview"))
    }
}

// A malformed optional preview must blank the card without stopping video.
pub(crate) fn optional<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<FrostedPreview>, D::Error> {
    Ok(serde_json::Value::deserialize(d)?
        .as_str()
        .and_then(FrostedPreview::decode))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_or_malformed_preview_blanks_only_the_card() {
        for value in [
            serde_json::json!("jpeg"),
            serde_json::json!({"raw": "invalid"}),
            serde_json::Value::Null,
        ] {
            let h: crate::VideoHealth = serde_json::from_value(serde_json::json!({
                "epoch": 5, "latest": 9, "preview": value
            }))
            .unwrap();
            assert!(h.preview.is_none());
            assert_eq!(h.latest, Some(9));
        }
    }

    #[test]
    fn fixed_format_excludes_padding_alpha_and_extra_payloads() {
        let mut pixels = vec![0; 520 * 80];
        let make = |p: &[u8]| FrostedPreview::from_bgra(128, 80, 520, p);
        let field = make(&pixels).unwrap();
        for row in pixels.chunks_mut(520) {
            row[512..].fill(255);
            for pixel in row[..512].chunks_mut(4) {
                pixel[3] = 255;
            }
        }
        assert_eq!(make(&pixels), Some(field));
        assert_eq!(make(&pixels[1..]), None);
        assert!(FrostedPreview::from_bgra(128, 80, usize::MAX, &pixels).is_none());
        assert!(FrostedPreview::from_bgra(16, 10, 64, &pixels).is_none());
        let value = field.encode();
        assert_eq!(value.len(), 327);
        assert_eq!(FrostedPreview::decode(&value), Some(field));
        for invalid in [
            &value[1..],
            &value[..326],
            &format!("{value}AAAA"),
            &value.replace("frost1", "frost2"),
            "/9j/",
        ] {
            assert_eq!(FrostedPreview::decode(invalid), None);
        }
        assert_eq!(format!("{field:?}"), "FrostedPreview");
    }
}
