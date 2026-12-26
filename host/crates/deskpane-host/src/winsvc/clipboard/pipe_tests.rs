//! The SYSTEM side of both pipes, with the tray's part spoken by hand. No
//! clipboard is involved.
use super::*;
use crate::{clipboard_image::ClipboardImage, service_clipboard::LocalCopy};
use std::{future::Future, pin::Pin};
use tokio::io::duplex;

fn relay() -> ServiceClipboard {
    let relay = ServiceClipboard::new(true, || true);
    relay.requested(true);
    relay.want_images(true);
    relay
}

fn picture(shade: u8) -> EncodedImage {
    let image = ClipboardImage::new(3, 1, [shade, 2, 3, 255].repeat(3)).unwrap();
    EncodedImage::encode(&image).unwrap()
}

/// Runs `work` until it waits for something.
async fn start<T>(work: &mut Pin<Box<impl Future<Output = T>>>) {
    tokio::select! {
        biased;
        _ = work => panic!("done already"),
        () = std::future::ready(()) => (),
    }
}

/// The tray passes on text that the user copied, and hears that it arrived.
async fn copy_text(relay: &ServiceClipboard, text: &str) {
    let (mut system, mut tray) = duplex(1 << 10);
    let (served, ()) = tokio::join!(exchange(&mut system, relay), async {
        assert_eq!(tray.read_u64().await.unwrap(), relay.generation());
        assert_eq!(receive(&mut tray).await.unwrap(), None);
        tray.write_u8(0).await.unwrap();
        send(&mut tray, Some(text)).await.unwrap();
        assert_eq!(tray.read_u8().await.unwrap(), 1);
    });
    served.unwrap();
}

/// From the answer on, the tray takes the text for something the session knows
/// about. The session may not have looked at its queue yet.
#[tokio::test]
async fn text_ends_an_image_on_its_way_before_the_tray_accounts_for_it() {
    for converting in [false, true] {
        let relay = relay();
        let mut copies = relay.subscribe();
        let mut write = Box::pin(relay.write_image(picture(1)));
        start(&mut write).await;
        let (mut system, mut tray) = duplex(1 << 10);
        let mut images = Box::pin(exchange_image(&mut system, &relay));
        if converting {
            tokio::select! {
                biased;
                _ = &mut images => panic!("done already"),
                image = async {
                    tray.read_u64().await.unwrap();
                    receive_image(&mut tray).await.unwrap()
                } => assert_eq!(image, Some(picture(1))),
            }
        }
        copy_text(&relay, "newer").await;
        let (served, ()) = tokio::join!(images, async {
            if converting {
                tray.write_u8(DONE).await.unwrap();
                assert_eq!(tray.read_u8().await.unwrap(), 0, "the older image may be written");
            } else {
                tray.read_u64().await.unwrap();
                assert_eq!(receive_image(&mut tray).await.unwrap(), None);
            }
            send_image(&mut tray, None).await.unwrap();
            assert_eq!(tray.read_u8().await.unwrap(), 1);
        });
        served.unwrap();
        // The reason that the client gets to hear.
        assert_eq!(write.await, Err("superseded".into()));
        assert!(matches!(copies.try_recv(), Ok((_, LocalCopy::Text(text))) if text == "newer"));
    }
}

/// Permission ends and comes back while the tray has yet to read the number of
/// the round. An image of the new round must not go out under the old number.
#[tokio::test]
async fn an_image_never_goes_out_under_the_number_of_an_earlier_round() {
    let relay = relay();
    let first = relay.image_generation();
    let (mut system, mut tray) = duplex(1);
    let mut images = Box::pin(exchange_image(&mut system, &relay));
    start(&mut images).await;
    relay.allow(false);
    relay.allow(true);
    let second = relay.image_generation();
    assert!(second != 0 && second != first);
    let mut write = Box::pin(relay.write_image(picture(1)));
    start(&mut write).await;
    let (served, ()) = tokio::join!(images, async {
        assert_eq!(tray.read_u64().await.unwrap(), first);
        assert_eq!(receive_image(&mut tray).await.unwrap(), None);
        send_image(&mut tray, None).await.unwrap();
        assert_eq!(tray.read_u8().await.unwrap(), 1);
    });
    served.unwrap();

    // The next exchange still has it.
    let (mut system, mut tray) = duplex(1 << 10);
    let (served, ()) = tokio::join!(exchange_image(&mut system, &relay), async {
        assert_eq!(tray.read_u64().await.unwrap(), second);
        assert_eq!(receive_image(&mut tray).await.unwrap(), Some(picture(1)));
        tray.write_u8(DONE).await.unwrap();
        assert_eq!(tray.read_u8().await.unwrap(), 1);
        tray.write_u8(DONE).await.unwrap();
        send_image(&mut tray, None).await.unwrap();
        assert_eq!(tray.read_u8().await.unwrap(), 1);
    });
    served.unwrap();
    assert_eq!(write.await, Ok(()));
}

/// The helper may be waiting for a busy clipboard. The end of the pipe tells
/// it to give up.
#[tokio::test]
async fn the_pipe_ends_with_the_session_while_the_helper_writes() {
    let relay = relay();
    let mut write = Box::pin(relay.write_image(picture(1)));
    start(&mut write).await;
    let (mut system, mut tray) = duplex(1 << 10);
    let served = tokio::time::timeout(Duration::from_secs(5), exchange_image(&mut system, &relay));
    let (served, ()) = tokio::join!(served, async {
        tray.read_u64().await.unwrap();
        assert_eq!(receive_image(&mut tray).await.unwrap(), Some(picture(1)));
        tray.write_u8(DONE).await.unwrap();
        assert_eq!(tray.read_u8().await.unwrap(), 1);
        drop(write);
    });
    assert!(served.expect("waits for the helper").is_err());
}

/// Nothing but the first bytes is read of what is no PNG, or of a copy that
/// belongs to an earlier round, whatever length it announces.
#[tokio::test]
async fn a_copy_is_checked_before_it_is_read() {
    let good = picture(1).png().to_vec();
    let mut huge = good.clone();
    huge[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
    for (what, start, over) in [("no png", vec![7; 24], false), ("too wide", huge[..24].into(), false),
        ("over", Vec::new(), true)] {
        let relay = relay();
        let (mut system, mut tray) = duplex(1 << 10);
        let served = tokio::time::timeout(Duration::from_secs(5), exchange_image(&mut system, &relay));
        let (served, ()) = tokio::join!(served, async {
            tray.read_u64().await.unwrap();
            assert_eq!(receive_image(&mut tray).await.unwrap(), None);
            if over {
                relay.allow(false);
                relay.allow(true);
            }
            tray.write_u32(CLIPBOARD_IMAGE_MAX_BYTES).await.unwrap();
            tray.write_all(&start).await.unwrap();
            // Without waiting for the rest, which never comes.
        });
        let served = served.unwrap_or_else(|_| panic!("{what}: waits for the rest"));
        assert_eq!(served.unwrap_err().kind(), denied().kind(), "{what}");
    }
    for size in [0, 23, CLIPBOARD_IMAGE_MAX_BYTES + 1] {
        assert!(receive_png(&mut &good[..], size).await.is_err());
    }
    // Cut off, and whole with something else after it.
    let size = good.len() as u32;
    assert!(receive_png(&mut &good[..good.len() - 1], size).await.is_err());
    let more = [&good[..], b"next"].concat();
    let mut pipe = &more[..];
    assert_eq!(receive_png(&mut pipe, size).await.unwrap(), picture(1));
    assert_eq!(pipe, b"next");
}
