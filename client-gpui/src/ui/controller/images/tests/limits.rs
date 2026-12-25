//! Only the offer crosses the frame boundary. Its declared PNG is never allocated.
use crate::bridge::NativeBridge;
use deskpane_protocol::{
    CLIPBOARD_IMAGE_MAX_BYTES, CLIPBOARD_IMAGE_MAX_PIXELS, CLIPBOARD_IMAGE_MAX_SIDE, ClipboardImageOffer, FrameError,
    MessageBody, WireMessage, decode_frame, encode_frame, validate_clipboard_image_size,
};

#[track_caller]
fn check(width: u32, height: u32, size_bytes: u32, allowed: bool) {
    let offer = ClipboardImageOffer {
        update_id: "image-1".into(),
        source_device_id: "client".into(),
        host_seq: None,
        width,
        height,
        size_bytes,
        sha256: "ab".repeat(32),
    };
    let message = WireMessage::v1(MessageBody::ClipboardImageOffer(offer));
    let frame = encode_frame(&message);
    if allowed {
        assert_eq!(decode_frame(&frame.unwrap()).unwrap(), message);
    } else {
        assert!(matches!(frame, Err(FrameError::Validation(_))), "{message:?}");
    }
}

#[test]
fn image_offers_limit_each_side_independently() {
    NativeBridge::isolate_test_process();
    assert_eq!(CLIPBOARD_IMAGE_MAX_SIDE, 16_384);
    for (side, allowed) in [(16_384, true), (16_385, false)] {
        check(side, 1, 1024, allowed);
        check(1, side, 1024, allowed);
    }
}

#[test]
fn image_offers_limit_the_pixel_count_with_both_sides_in_range() {
    NativeBridge::isolate_test_process();
    assert_eq!(CLIPBOARD_IMAGE_MAX_PIXELS, 33_177_600);
    // As in the protocol tests, +4 is the first attainable excess with legal sides.
    for (w, h, excess) in [(7680_u32, 4320_u32, 0), (2404, 13_801, 4)] {
        assert!(w < CLIPBOARD_IMAGE_MAX_SIDE && h < CLIPBOARD_IMAGE_MAX_SIDE);
        assert_eq!(u64::from(w) * u64::from(h), CLIPBOARD_IMAGE_MAX_PIXELS + excess);
        check(w, h, 1024, excess == 0);
    }
}

#[test]
fn image_offers_limit_encoded_bytes_for_a_single_pixel() {
    NativeBridge::isolate_test_process();
    assert_eq!(CLIPBOARD_IMAGE_MAX_BYTES, 33_554_432);
    validate_clipboard_image_size(1, 1).unwrap();
    check(1, 1, 33_554_432, true);
    check(1, 1, 33_554_433, false);
}
