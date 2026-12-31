use super::selection::{Notices, Order, Selection};
use crate::{
    clipboard_image::{ClipboardImage, EncodedImage},
    service_clipboard::{LocalCopy, ServiceClipboard},
};
use std::cell::Cell;

fn image() -> EncodedImage {
    EncodedImage::encode(&ClipboardImage::new(1, 1, vec![3, 2, 1, 255]).unwrap()).unwrap()
}

#[test]
fn queued_or_delayed_text_cannot_follow_the_new_picture() {
    for (queued, split) in [(false, false), (true, false), (false, true), (true, true)] {
        let relay = ServiceClipboard::new(true, || true);
        relay.requested(true);
        relay.want_images(true);
        let text_grant = relay.generation();
        if split {
            relay.want_images(false);
            relay.want_images(true);
        }
        let image_grant = relay.image_generation();
        assert_ne!(image_grant, 0);
        if split {
            assert_ne!(image_grant, text_grant);
        }
        assert_eq!(relay.generation(), text_grant);
        let mut copies = relay.subscribe();
        let mut order = Order::default();
        let texts = Notices::<String>::new(2);
        let mut text = texts.tx.subscribe();
        let images = Notices::<()>::new(2);
        let mut hints = images.tx.subscribe();

        images.send(41, ()); // A started a worker.
        hints.try_recv().unwrap();
        let a = images.received(&hints).unwrap();
        // The window has finished reading T. It can pause before send.
        let t = Selection::stable(42, 42);
        if queued {
            texts.send(t, "T".into());
        }
        // B is already native, even if the window has not announced it.
        let mut read = || Some(image());
        assert!(a.read(|| 43, || false, &mut read).is_none());
        if !queued {
            texts.send(t, "T".into());
        }
        images.send(43, ());
        hints.try_recv().unwrap();
        let b = images.received(&hints).unwrap();
        let mut read = || Some(image());
        let picture = b.read(|| 43, || false, &mut read).unwrap();
        if order.accept(image_grant, b, 43) {
            relay.publish_image(image_grant, picture.clone());
        }
        let old = text.try_recv().unwrap();
        if order.accept(text_grant, texts.received(&text).unwrap(), 43) {
            relay.publish(text_grant, old);
        }
        assert_eq!(copies.try_recv().unwrap(), (image_grant, LocalCopy::Image(picture)));
        assert!(copies.try_recv().is_err(), "late text would clear B");

        texts.send(44, "new".into());
        let fresh = text.try_recv().unwrap();
        if order.accept(text_grant, texts.received(&text).unwrap(), 44) {
            relay.publish(text_grant, fresh);
        }
        assert_eq!(copies.try_recv().unwrap(), (text_grant, LocalCopy::Text("new".into())));
        assert!(!order.accept(image_grant, b, 44), "late completion");
    }
}

#[test]
fn a_notice_cannot_borrow_a_newer_stamp_even_after_lag() {
    let notices = Notices::new(2);
    let mut rx = notices.tx.subscribe();
    notices.send(1, ());
    rx.try_recv().unwrap();
    notices.send(2, ());
    assert!(notices.received(&rx).is_none());
    notices.send(3, ());
    notices.send(4, ());
    assert!(matches!(rx.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))));
    rx.try_recv().unwrap();
    assert!(notices.received(&rx).is_none());
    rx.try_recv().unwrap();
    assert_eq!(notices.received(&rx), Selection::new(4));
    assert!(notices.received(&Notices::new(1).tx.subscribe()).is_none());
}

#[test]
fn require_a_stable_nonzero_local_selection_not_a_pixel_hash() {
    let mut order = Order::default();
    assert_eq!(Selection::stable(8, 9), 0);
    assert!(Selection::new(0).is_none());
    let old = Selection::new(u32::MAX).unwrap();
    let new = Selection::new(1).unwrap();
    let seq = Cell::new(u32::MAX);
    let mut read = || {
        seq.set(1);
        Some(image())
    };
    assert!(old.read(|| seq.get(), || false, &mut read).is_none());
    let mut read = || panic!("own image read");
    assert!(new.read::<()>(|| 1, || true, &mut read).is_none());
    let mut read = || None::<()>;
    assert!(new.read(|| 1, || false, &mut read).is_none());
    let own = Cell::new(false);
    let mut read = || {
        own.set(true);
        Some(image())
    };
    assert!(new.read(|| 1, || own.get(), &mut read).is_none());
    assert!(!order.accept(0, old, u32::MAX));
    assert!(order.accept(7, old, u32::MAX));
    assert!(!order.accept(7, old, u32::MAX));
    assert!(!order.accept(7, new, 0));
    let mut read = || Some(image());
    assert_eq!(
        old.read(|| u32::MAX, || false, &mut read),
        new.read(|| 1, || false, &mut read)
    );
    assert!(order.accept(7, new, 1));
    assert!(!order.accept(7, old, 1));
    assert!(order.accept(8, new, 1));
}

#[test]
fn a_new_copy_of_identical_pixels_can_publish_but_a_withdrawn_read_cannot() {
    let relay = ServiceClipboard::new(true, || true);
    relay.requested(true);
    relay.want_images(true);
    let mut rx = relay.subscribe();
    let mut order = Order::default();
    let grant = relay.image_generation();
    let picture = image();
    for seq in [12, 12, 13] {
        let selection = Selection::new(seq).unwrap();
        if order.accept(grant, selection, seq) {
            relay.publish_image(grant, picture.clone());
        }
    }
    for _ in 0..2 {
        assert_eq!(rx.try_recv().unwrap(), (grant, LocalCopy::Image(picture.clone())));
    }
    assert!(rx.try_recv().is_err());
    relay.allow(false);
    relay.allow(true);
    relay.publish_image(grant, picture);
    assert!(rx.try_recv().is_err());
}

#[test]
fn every_open_attempt_and_locked_read_needs_the_same_live_grant_and_stamp() {
    let selection = Selection::new(7).unwrap();
    for stop in ["stale", "revoked", "changed", "cancel", "locked", "during", "busy", "ok"] {
        let current = Cell::new(stop != "stale" && stop != "revoked");
        let opens = Cell::new(0);
        let reads = Cell::new(0);
        let sample = selection.sample(
            5,
            || if current.get() { 7 } else { 0 },
            || {
                opens.set(opens.get() + 1);
                // Lost while this attempt gets the lock, not on an earlier one.
                if stop == "locked" && opens.get() == 2 {
                    current.set(false);
                }
                (opens.get() >= 2 && stop != "busy").then_some(())
            },
            || {
                if stop == "changed" || stop == "cancel" {
                    current.set(false);
                }
            },
            || {
                reads.set(reads.get() + 1);
                if stop == "during" {
                    current.set(false);
                }
                Some("sample")
            },
        );
        let expected = match stop {
            "stale" | "revoked" => (0, 0),
            "changed" | "cancel" => (1, 0),
            "locked" => (2, 0),
            "busy" => (5, 0),
            _ => (2, 1),
        };
        assert_eq!((opens.get(), reads.get()), expected, "{stop}");
        assert_eq!(sample, (stop == "ok").then_some("sample"), "{stop}");
    }
}

/// An owner that renders on demand returns a null handle on the first
/// look. The read must be tried again while the selection still stands,
/// and must give up once the attempts run out or the selection moves.
#[test]
fn a_null_handle_is_looked_at_again_while_the_selection_stands() {
    let selection = Selection::new(7).unwrap();
    for (render_on, expected) in [(1, Some("rendered")), (3, Some("rendered")), (9, None)] {
        let reads = Cell::new(0);
        let sample = selection.sample(
            5,
            || 7,
            || Some(()),
            || {},
            || {
                reads.set(reads.get() + 1);
                (reads.get() == render_on).then_some("rendered")
            },
        );
        assert_eq!(sample, expected, "render_on={render_on}");
        assert_eq!(reads.get(), render_on.min(5), "render_on={render_on}");
    }
    // A selection that moves while the owner renders is never read.
    let current = Cell::new(7);
    let reads = Cell::new(0);
    let sample: Option<&str> = selection.sample(
        5,
        || current.get(),
        || Some(()),
        || {},
        || {
            reads.set(reads.get() + 1);
            current.set(8);
            None
        },
    );
    assert_eq!(sample, None);
    assert_eq!(reads.get(), 1);
}

#[test]
fn only_a_verified_locked_image_can_filter_an_ownerless_image_notice() {
    use super::selection::{ImageEcho, Kind};
    for (writer, owner, before, after, recorded) in [
        (10, 10, 2, 2, true),
        (0, 0, 2, 2, true), // Successful write without a listener, still locked.
        (10, 0, 2, 2, false),
        (10, 20, 2, 2, false),
        (0, 20, 2, 2, false),
        (10, 10, 0, 0, false),
        (10, 10, 1, 1, false), // Still the pre-write number.
        (10, 10, 2, 3, false),
    ] {
        let echo = ImageEcho::default();
        let seq = Cell::new(before);
        let returned = echo.finish(1, writer, || seq.get(), || {
            seq.set(after);
            owner
        }, || seq.set(4));
        assert_eq!(returned, 4);
        for n in [1, 2, 3, 4] {
            let external = |kind, hwnd| echo.external(kind, || n, || hwnd, || 10);
            assert_eq!(external(Kind::Image, 0), if recorded && n == 2 { 0 } else { n });
            assert_eq!(external(Kind::Image, 20), n);
            // An image stamp cannot consume text, even in a mixed offer.
            assert_eq!(external(Kind::Text, 0), n);
            assert_eq!(external(Kind::Text, 20), n);
            assert_eq!(external(Kind::Text, 10), 0);
            assert_eq!(external(Kind::Image, 10), 0);
        }
    }
}

#[test]
fn an_owner_sample_cannot_be_paired_with_a_different_selection() {
    use super::selection::{ImageEcho, Kind};
    let echo = ImageEcho::default();
    for kind in [Kind::Image, Kind::Text] {
        for (before, after) in [(0, 0), (0, 9), (9, 0), (8, 9)] {
            let seq = Cell::new(before);
            assert_eq!(echo.external(kind, || seq.get(), || {
                seq.set(after);
                20
            }, || 10), 0);
        }
    }
}
