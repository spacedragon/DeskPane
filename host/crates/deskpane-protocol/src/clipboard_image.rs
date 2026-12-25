//! Small control messages for the image clipboard. Pixels never travel on the
//! control stream: each image uses its own authenticated connection.

use serde::{Deserialize, Serialize};

use crate::file_transfer::validate_sha256_hex;

/// Largest encoded image (PNG) that either side sends or accepts.
pub const CLIPBOARD_IMAGE_MAX_BYTES: u32 = 32 * 1024 * 1024;
/// One 8K display. Decoded, this is about 127 MiB.
pub const CLIPBOARD_IMAGE_MAX_PIXELS: u64 = 7680 * 4320;
pub const CLIPBOARD_IMAGE_MAX_SIDE: u32 = 16_384;

const MAX_ID_BYTES: usize = 128;

/// Announces a copied image. The receiver asks for the pixels separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardImageOffer {
    pub update_id: String,
    pub source_device_id: String,
    /// Set by the Host only, from the same sequence as `ClipboardUpdate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_seq: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u32,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardImageStage {
    /// The Host expects an upload of this offer now.
    Accepted,
    /// The image is on the receiver's clipboard.
    Applied,
    /// The receiver's clipboard was left alone. No later stage follows.
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardImageAck {
    pub update_id: String,
    pub host_seq: u64,
    pub stage: ClipboardImageStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Seen from the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardImageDirection {
    Upload,
    Download,
}

pub fn validate_clipboard_image_size(width: u32, height: u32) -> Result<(), String> {
    if width == 0
        || height == 0
        || width > CLIPBOARD_IMAGE_MAX_SIDE
        || height > CLIPBOARD_IMAGE_MAX_SIDE
        || u64::from(width) * u64::from(height) > CLIPBOARD_IMAGE_MAX_PIXELS
    {
        return Err(format!("clipboard image size {width}x{height} is not allowed"));
    }
    Ok(())
}

pub fn validate_clipboard_image_offer(offer: &ClipboardImageOffer) -> Result<(), String> {
    if offer.update_id.is_empty()
        || offer.update_id.len() > MAX_ID_BYTES
        || offer.source_device_id.len() > MAX_ID_BYTES
    {
        return Err("invalid clipboard image id".into());
    }
    validate_clipboard_image_size(offer.width, offer.height)?;
    if offer.size_bytes == 0 || offer.size_bytes > CLIPBOARD_IMAGE_MAX_BYTES {
        return Err(format!(
            "clipboard image must contain 1..={CLIPBOARD_IMAGE_MAX_BYTES} bytes"
        ));
    }
    validate_sha256_hex(&offer.sha256)
}

#[test]
fn image_offers_obey_inclusive_size_limits() {
    let check = |width, height, size_bytes| {
        validate_clipboard_image_offer(&ClipboardImageOffer {
            update_id: "image-1".into(),
            source_device_id: "client".into(),
            host_seq: None,
            width,
            height,
            size_bytes,
            sha256: "ab".repeat(32),
        })
    };
    check(7680, 4320, 33_554_432).unwrap();
    assert!(check(7680, 4320, 33_554_433).is_err());
    // The first attainable product above 33,177,600 with both sides in range.
    assert!(check(2404, 13801, 33_554_432).is_err());
    check(16384, 1, 1024).unwrap();
    check(1, 16384, 1024).unwrap();
    assert!(check(16385, 1, 1024).is_err());
    assert!(check(1, 16385, 1024).is_err());
}
