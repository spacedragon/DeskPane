//! Checked images for the clipboard, shared by Host and client.
//!
//! The wire format is PNG. Native backends exchange plain pixels with this
//! module, so that limits, transparency and hostile input are handled once.
//! Encoding again also drops metadata such as the location of a photo.

use std::{io::Cursor, sync::Arc};

use deskpane_protocol::{
    validate_clipboard_image_size, ClipboardImageOffer, CLIPBOARD_IMAGE_MAX_BYTES,
    CLIPBOARD_IMAGE_MAX_PIXELS,
};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ImageError {
    #[error("the image is too large")]
    TooLarge,
    #[error("the image cannot be read: {0}")]
    Invalid(String),
}

fn invalid(error: impl ToString) -> ImageError {
    ImageError::Invalid(error.to_string())
}

/// sRGB pixels, 8 bits each of red, green, blue and alpha, top row first and
/// without padding. Color is not multiplied by alpha.
#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl std::fmt::Debug for ClipboardImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClipboardImage({}x{})", self.width, self.height)
    }
}

impl ClipboardImage {
    pub fn new(width: u32, height: u32, mut rgba: Vec<u8>) -> Result<Self, ImageError> {
        validate_clipboard_image_size(width, height).map_err(|_| ImageError::TooLarge)?;
        if rgba.len() as u64 != u64::from(width) * u64::from(height) * 4 {
            return Err(invalid("pixel data has the wrong length"));
        }
        // Color under full transparency is invisible to the person copying.
        for pixel in rgba.as_chunks_mut::<4>().0 {
            if pixel[3] == 0 {
                pixel.fill(0);
            }
        }
        Ok(Self { width, height, rgba })
    }

    /// Reads any PNG, for example one that another program put on the
    /// clipboard. Checks the size before allocating pixels.
    pub fn from_png(bytes: &[u8]) -> Result<Self, ImageError> {
        let (width, height) = png_size(bytes)?;
        let limits = png::Limits { bytes: CLIPBOARD_IMAGE_MAX_PIXELS as usize * 8 };
        let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), limits);
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().map_err(invalid)?;
        let size = reader.output_buffer_size().ok_or(ImageError::TooLarge)?;
        let mut data = vec![0; size];
        let frame = reader.next_frame(&mut data).map_err(invalid)?;
        // A cut-off file must not pass as a complete picture.
        reader.finish().map_err(invalid)?;
        if (frame.width, frame.height) != (width, height) {
            return Err(invalid("the first frame does not cover the image"));
        }
        data.truncate(frame.buffer_size());
        let rgba = match frame.color_type {
            png::ColorType::Rgba => data,
            png::ColorType::Rgb => {
                data.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect()
            }
            png::ColorType::GrayscaleAlpha => {
                data.as_chunks::<2>().0.iter().flat_map(|&[v, a]| [v, v, v, a]).collect()
            }
            png::ColorType::Grayscale => data.iter().flat_map(|&v| [v, v, v, 255]).collect(),
            png::ColorType::Indexed => return Err(invalid("unexpected palette")),
        };
        Self::new(width, height, rgba)
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
    pub fn into_rgba(self) -> Vec<u8> {
        self.rgba
    }
}

/// As much of a PNG as `png_size` looks at.
pub(crate) const PNG_START_BYTES: usize = 24;

/// Width and height from the header alone, within the limits.
pub(crate) fn png_size(bytes: &[u8]) -> Result<(u32, u32), ImageError> {
    const START: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    if !bytes.starts_with(START) || bytes.len() < PNG_START_BYTES {
        return Err(invalid("not a PNG image"));
    }
    let number = |at: usize| u32::from_be_bytes(std::array::from_fn(|i| bytes[at + i]));
    let (width, height) = (number(16), number(20));
    if width == 0 || height == 0 {
        return Err(invalid("the image is empty"));
    }
    validate_clipboard_image_size(width, height).map_err(|_| ImageError::TooLarge)?;
    Ok((width, height))
}

/// A PNG within the limits, ready to send. Cheap to clone.
#[derive(Clone, PartialEq, Eq)]
pub struct EncodedImage {
    png: Arc<[u8]>,
    width: u32,
    height: u32,
    sha256: String,
}

impl std::fmt::Debug for EncodedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EncodedImage({}x{}, {} bytes)", self.width, self.height, self.png.len())
    }
}

impl EncodedImage {
    /// Slow for large images. Call it from a worker.
    pub fn encode(image: &ClipboardImage) -> Result<Self, ImageError> {
        let opaque = image.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let rgb: Vec<u8>;
        let (color, data) = if opaque {
            rgb = image.rgba.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect();
            (png::ColorType::Rgb, rgb.as_slice())
        } else {
            (png::ColorType::Rgba, image.rgba.as_slice())
        };
        for compression in [png::Compression::Fast, png::Compression::Balanced] {
            let mut out = Vec::new();
            let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
            encoder.set_compression(compression);
            let mut writer = encoder.write_header().map_err(invalid)?;
            writer.write_image_data(data).map_err(invalid)?;
            writer.finish().map_err(invalid)?;
            if out.len() <= CLIPBOARD_IMAGE_MAX_BYTES as usize {
                return Self::from_png_bytes(out);
            }
        }
        Err(ImageError::TooLarge)
    }

    /// Checks the length and header, but not the pixels. The Windows service
    /// uses this to pass bytes on, since it must not decode them itself.
    pub fn from_png_bytes(png: Vec<u8>) -> Result<Self, ImageError> {
        if png.len() > CLIPBOARD_IMAGE_MAX_BYTES as usize {
            return Err(ImageError::TooLarge);
        }
        let (width, height) = png_size(&png)?;
        let sha256 = format!("{:x}", Sha256::digest(&png));
        Ok(Self { png: png.into(), width, height, sha256 })
    }

    /// Received bytes must be exactly what the offer announced.
    pub fn from_offer(offer: &ClipboardImageOffer, png: Vec<u8>) -> Result<Self, ImageError> {
        let image = Self::from_png_bytes(png)?;
        if image.png.len() != offer.size_bytes as usize
            || (image.width, image.height) != (offer.width, offer.height)
            || !image.sha256.eq_ignore_ascii_case(&offer.sha256)
        {
            return Err(invalid("the received image does not match its offer"));
        }
        Ok(image)
    }

    pub fn offer(&self, update_id: String, source: String, host_seq: Option<u64>) -> ClipboardImageOffer {
        ClipboardImageOffer {
            update_id,
            source_device_id: source,
            host_seq,
            width: self.width,
            height: self.height,
            size_bytes: self.png.len() as u32,
            sha256: self.sha256.clone(),
        }
    }

    /// Verifies every pixel. Slow for large images. Call it from a worker.
    pub fn decode(&self) -> Result<ClipboardImage, ImageError> {
        ClipboardImage::from_png(&self.png)
    }

    pub fn png(&self) -> &Arc<[u8]> {
        &self.png
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(alpha: impl Fn(u32) -> u8) -> ClipboardImage {
        let rgba = (0..37 * 11)
            .flat_map(|i: u32| [i as u8, (i / 3) as u8, (i * 7) as u8, alpha(i)])
            .collect();
        ClipboardImage::new(37, 11, rgba).unwrap()
    }

    fn encode(width: u32, height: u32, color: png::ColorType, depth: png::BitDepth, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(color);
        encoder.set_depth(depth);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(data).unwrap();
        writer.finish().unwrap();
        out
    }

    #[test]
    fn pixels_survive_with_and_without_transparency() {
        for image in [sample(|_| 255), sample(|i| (i * 5) as u8)] {
            let sent = EncodedImage::encode(&image).unwrap();
            let offer = sent.offer("a".into(), "b".into(), None);
            let got = EncodedImage::from_offer(&offer, sent.png().to_vec()).unwrap();
            assert_eq!(got.decode().unwrap(), image);
        }
    }

    #[test]
    fn hidden_colors_are_not_sent() {
        let image = ClipboardImage::new(1, 2, vec![9, 8, 7, 0, 9, 8, 7, 1]).unwrap();
        assert_eq!(image.rgba(), [0, 0, 0, 0, 9, 8, 7, 1]);
    }

    #[test]
    fn other_png_layouts_become_rgba() {
        use png::{BitDepth::*, ColorType::*};
        let read = |bytes: Vec<u8>| ClipboardImage::from_png(&bytes).unwrap().into_rgba();
        assert_eq!(read(encode(1, 1, Rgb, Eight, &[1, 2, 3])), [1, 2, 3, 255]);
        assert_eq!(read(encode(1, 1, Grayscale, Eight, &[4])), [4, 4, 4, 255]);
        assert_eq!(read(encode(1, 1, GrayscaleAlpha, Eight, &[4, 5])), [4, 4, 4, 5]);
        assert_eq!(read(encode(1, 1, Rgba, Sixteen, &[1, 9, 2, 9, 3, 9, 4, 9])), [1, 2, 3, 4]);
        assert_eq!(read(encode(2, 1, Grayscale, One, &[0b0100_0000])), [0, 0, 0, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn valid_pngs_obey_side_and_pixel_limits() {
        // Packed grayscale keeps the largest input below 4 MiB.
        let png = |width: u32, height: u32| {
            let data = vec![0; (width.div_ceil(8) * height) as usize];
            encode(width, height, png::ColorType::Grayscale, png::BitDepth::One, &data)
        };
        for (w, h) in [(16384, 1), (1, 16384), (7680, 4320)] {
            let image = EncodedImage::from_png_bytes(png(w, h)).unwrap();
            assert_eq!((image.width(), image.height()), (w, h));
            if w == 1 || h == 1 {
                image.decode().unwrap();
            }
        }
        for (w, h) in [(16385, 1), (1, 16385), (2404, 13801)] {
            let bytes = png(w, h);
            assert_eq!(ClipboardImage::from_png(&bytes), Err(ImageError::TooLarge));
            assert_eq!(EncodedImage::from_png_bytes(bytes), Err(ImageError::TooLarge));
        }
        let small = sample(|i| i as u8);
        assert_eq!(EncodedImage::encode(&small).unwrap().decode().unwrap(), small);
    }

    #[test]
    fn valid_pngs_obey_the_encoded_byte_limit() {
        const LIMIT: usize = 32 * 1024 * 1024;
        let pixel = [42];
        let bare = encode(1, 1, png::ColorType::Grayscale, png::BitDepth::Eight, &pixel);
        let expected = ClipboardImage::new(1, 1, vec![42, 42, 42, 255]).unwrap();
        // Reuse one small payload for repeatable private ancillary chunks before IDAT.
        // Each chunk adds 12 bytes for length, type and CRC, all written by png.
        let padding = [0; 64 * 1024];
        for size in [LIMIT, LIMIT + 1] {
            let mut bytes = Vec::with_capacity(size);
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            let mut remaining = size - bare.len();
            while remaining > 0 {
                let len = (remaining - 12).min(padding.len());
                writer.write_chunk(png::chunk::ChunkType(*b"dpAd"), &padding[..len]).unwrap();
                remaining -= len + 12;
            }
            writer.write_image_data(&pixel).unwrap();
            writer.finish().unwrap();
            assert_eq!(bytes.len(), size);

            // Prove that both inputs decode to the same pixel before testing the wire limit.
            assert_eq!(ClipboardImage::from_png(&bytes).unwrap(), expected);
            let result = EncodedImage::from_png_bytes(bytes);
            if size == LIMIT {
                let accepted = result.unwrap();
                assert_eq!(accepted.png().len(), LIMIT);
                assert_eq!(accepted.decode().unwrap(), expected);
            } else {
                assert_eq!(result, Err(ImageError::TooLarge));
            }
        }
        assert_eq!(EncodedImage::from_png_bytes(bare).unwrap().decode().unwrap(), expected);
    }

    #[test]
    fn oversized_images_are_refused_before_allocating() {
        assert_eq!(ClipboardImage::new(16_385, 1, vec![0; 16_385 * 4]), Err(ImageError::TooLarge));
        let mut bytes = encode(1, 1, png::ColorType::Rgb, png::BitDepth::Eight, &[1, 2, 3]);
        for (width, height) in [(16_385, 1), (8000, 8000), (u32::MAX, u32::MAX)] {
            bytes[16..20].copy_from_slice(&u32::to_be_bytes(width));
            bytes[20..24].copy_from_slice(&u32::to_be_bytes(height));
            assert_eq!(ClipboardImage::from_png(&bytes), Err(ImageError::TooLarge));
            assert_eq!(EncodedImage::from_png_bytes(bytes.clone()), Err(ImageError::TooLarge));
        }
        let huge = vec![0; CLIPBOARD_IMAGE_MAX_BYTES as usize + 1];
        assert_eq!(EncodedImage::from_png_bytes(huge), Err(ImageError::TooLarge));
    }

    #[test]
    fn damaged_images_are_refused() {
        let good = EncodedImage::encode(&sample(|i| i as u8)).unwrap();
        for cut in [0, 7, 23, 24, 60, good.png().len() - 13] {
            assert!(ClipboardImage::from_png(&good.png()[..cut]).is_err(), "{cut}");
        }
        let mut flipped = good.png().to_vec();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 1;
        assert!(ClipboardImage::from_png(&flipped).is_err());
        let offer = good.offer("a".into(), "b".into(), None);
        assert!(EncodedImage::from_offer(&offer, flipped).is_err());
        assert!(ClipboardImage::new(2, 2, vec![0; 15]).is_err());
    }
}
