//! Drive the production select loop one poll at a time. No HWND, timers or worker races.
use super::*;
use crate::desktop::windows::selection::{BusyCursor, ImageEcho, Kind};

use crate::{
    clipboard::ClipboardCoordinator, clipboard_image::ClipboardImage,
    desktop::mock::MockDesktopBackend, service_clipboard::LocalCopy,
};
use std::{cell::{Cell, RefCell}, collections::VecDeque};
use tokio::sync::broadcast;

mod desktop;
mod text_baseline;
mod text_loss;

const LISTENER: isize = 10;
const EXTERNAL: isize = 20;

fn picture() -> ClipboardImage {
    ClipboardImage::new(1, 1, vec![3, 2, 1, 255]).unwrap()
}

type Queue<T> = RefCell<VecDeque<oneshot::Sender<Option<T>>>>;

#[derive(Default)]
struct Sequence(std::sync::atomic::AtomicU32);

impl Sequence {
    fn get(&self) -> u32 { self.0.load(std::sync::atomic::Ordering::SeqCst) }
    fn set(&self, n: u32) { self.0.store(n, std::sync::atomic::Ordering::SeqCst); }
}

struct Board {
    desktop: Arc<MockDesktopBackend>,
    current: Arc<Sequence>,
    owner: Cell<isize>,
    echo: ImageEcho,
    text: Cell<u32>,
    received: RefCell<Vec<Selection>>,
    image: Cell<u32>,
    hints: RefCell<Vec<Option<Selection>>>,
    busy: broadcast::Sender<Selection>,
    reads: RefCell<Vec<(Kind, u64, Selection)>>,
    pictures: Queue<EncodedImage>,
    texts: Queue<String>,
}

impl Board {
    fn new() -> Self {
        let current = Arc::new(Sequence::default());
        current.set(1);
        Self {
            desktop: Default::default(), current, owner: Cell::new(EXTERNAL),
            echo: ImageEcho::default(),
            received: Default::default(), hints: Default::default(),
            text: Cell::new(0), image: Cell::new(0), busy: broadcast::channel(8).0,
            reads: Default::default(), pictures: Default::default(), texts: Default::default(),
        }
    }

    fn relay(&self) -> ServiceClipboard {
        self.relay_on(|| true)
    }

    fn relay_on(&self, ordinary: fn() -> bool) -> ServiceClipboard {
        let relay = self.text_relay_on(ordinary);
        relay.want_images(true);
        relay
    }

    fn text_relay_on(&self, ordinary: fn() -> bool) -> ServiceClipboard {
        let mut relay = ServiceClipboard::new(true, ordinary).with_foreground(self.desktop.clone());
        let busy = self.busy.clone();
        let current = self.current.clone();
        let image = self.current.clone();
        relay.test_image_sequence = Some(Box::new(move || image.get()));
        relay.test_busy = Some(Box::new(move || BusyCursor::new(busy.subscribe(), current.get())));
        relay.requested(true);
        relay
    }

    fn hint(&self, stamp: u32) {
        self.image.set(stamp);
        self.desktop.simulate_local_clipboard_image_copy(picture());
    }

    fn notify(&self, stamp: u32, value: &str) {
        self.text.set(stamp);
        self.desktop.simulate_local_clipboard_copy(value);
    }

    // The Host has placed its image at 2. The other app copies T as
    // soon as CloseClipboard releases the board, before the return sample.
    fn copy_on_close(&self) {
        self.current.set(2);
        self.owner.set(LISTENER);
        let returned = self.echo.finish(
            1, LISTENER, || self.current.get(), || self.owner.get(),
            || {
                self.owner.set(EXTERNAL);
                self.current.set(3);
            },
        );
        assert_eq!(returned, 3);
    }

    fn finish(&self, success: bool) {
        let result = success.then(|| EncodedImage::encode(&picture()).unwrap());
        self.pictures.borrow_mut().pop_front().unwrap().send(result).unwrap();
    }
}

fn park<T>(queue: &Queue<T>) -> oneshot::Receiver<Option<T>> {
    let (tx, rx) = oneshot::channel();
    queue.borrow_mut().push_back(tx);
    rx
}

impl NativeSource for Board {
    fn recognizes(&self, _: &broadcast::Receiver<String>, _: Option<&broadcast::Receiver<()>>) -> bool {
        true
    }
    fn live_text(&self, changes: &broadcast::Receiver<String>) -> Option<BusyCursor> {
        changes.same_channel(&self.desktop.subscribe_clipboard_changes()).then(|| BusyCursor {
            notices: self.busy.subscribe(),
            baseline: None,
        })
    }
    fn current(&self, kind: Kind) -> u32 {
        self.echo.external(kind, || self.current.get(), || self.owner.get(), || LISTENER)
    }
    fn text(&self, rx: &broadcast::Receiver<String>) -> Option<Selection> {
        let stamp = Selection::new(self.text.get()).filter(|_| rx.is_empty())?;
        self.received.borrow_mut().push(stamp);
        Some(stamp)
    }
    fn image(&self, rx: &broadcast::Receiver<()>) -> Option<Selection> {
        let stamp = Selection::new(self.image.get()).filter(|_| rx.is_empty());
        self.hints.borrow_mut().push(stamp);
        stamp
    }
    fn read_image(&self, grant: u64, stamp: Selection) -> oneshot::Receiver<Option<EncodedImage>> {
        self.reads.borrow_mut().push((Kind::Image, grant, stamp));
        assert_eq!(Some(stamp), Selection::new(self.current(Kind::Image)));
        park(&self.pictures)
    }
    fn read_text(&self, grant: u64, stamp: Selection) -> oneshot::Receiver<Option<String>> {
        self.reads.borrow_mut().push((Kind::Text, grant, stamp));
        assert_eq!(Some(stamp), Selection::new(self.current(Kind::Text)));
        park(&self.texts)
    }
}

async fn poll(f: std::pin::Pin<&mut impl std::future::Future<Output = ()>>) {
    tokio::select! {
        biased;
        () = f => panic!("relay exited"),
        () = std::future::ready(()) => (),
    }
}

#[tokio::test]
async fn a_real_echo_stays_private_but_an_independent_copy_replaces_the_picture_once() {
    for (echo_current, split) in [(false, false), (true, false), (false, true), (true, true)] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        let relay = board.relay();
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
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        poll(forward.as_mut()).await;
        let mut clip = ClipboardCoordinator::default();
        let update = deskpane_protocol::ClipboardUpdate {
            update_id: "write".into(), source_device_id: "peer".into(), host_seq: None, text: "X".into(),
        };
        let (mut ack, write) = clip.prepare_remote_update(&update, true);
        assert!(write);
        clip.forget_last();
        board.text.set(1);
        board.owner.set(LISTENER);
        let (result, ()) = tokio::join!(biased;
            relay.write_at(text_grant, "X"),
            async { relay.take_foreground_write().unwrap()(desktop.as_ref()) },
        );
        assert!(result.is_ok());
        clip.finish_write(&mut ack, "X".into(), result);
        clip.owner_filtered(&ack);
        if echo_current {
            poll(forward.as_mut()).await;
            assert!(copies.try_recv().is_err());
        }
        board.owner.set(EXTERNAL);
        board.current.set(2); // B is on the board before its notice.
        poll(forward.as_mut()).await;
        assert!(copies.try_recv().is_err());
        board.hint(2);
        poll(forward.as_mut()).await;
        board.finish(true);
        poll(forward.as_mut()).await;
        let (tag, LocalCopy::Image(image)) = copies.try_recv().unwrap() else { panic!() };
        assert_eq!(tag, image_grant);
        assert_eq!(image.decode().unwrap(), picture());
        clip.forget_last();
        assert_eq!(clip.next_seq(), 2);
        let mut offered = Some(image);
        board.current.set(3);
        for _ in 0..2 {
            board.notify(3, "X");
            poll(forward.as_mut()).await;
        }
        let (tag, LocalCopy::Text(text)) = copies.try_recv().unwrap() else { panic!() };
        assert_eq!(tag, text_grant);
        // The same two decisions as queue_local_text.
        if clip.is_news(&text) {
            offered.take();
            clip.forget_last();
        }
        assert!(offered.is_none());
        let sent = clip.handle_local_change("host", text, true).unwrap();
        assert_eq!((sent.text.as_str(), sent.host_seq), ("X", Some(3)));
        assert!(copies.try_recv().is_err());
    }
}

#[tokio::test]
async fn a_busy_window_can_recover_text_without_reviving_a_stale_image() {
    for action in ["keep", "changed", "regrant", "late", "cancel", "duplicate"] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        board.current.set(u32::MAX);
        let relay = board.relay();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        poll(forward.as_mut()).await;
        board.current.set(1);
        board.hint(1);
        poll(forward.as_mut()).await;
        board.current.set(2);
        board.busy.send(Selection::new(2).unwrap()).unwrap();
        if action == "changed" { board.current.set(3); }
        if action == "regrant" {
            relay.allow(false);
            relay.allow(true);
        }
        poll(forward.as_mut()).await;
        if matches!(action, "changed" | "regrant") {
            assert!(board.texts.borrow().is_empty());
            continue;
        }
        let text = board.texts.borrow_mut().pop_front().unwrap();
        if action == "cancel" {
            drop(forward);
            assert!(text.is_closed());
            assert!(board.pictures.borrow()[0].is_closed());
            continue;
        }
        if action == "late" { relay.allow(false); }
        if action == "duplicate" { board.notify(2, "T"); }
        text.send(Some("T".into())).unwrap();
        board.finish(true);
        poll(forward.as_mut()).await;
        if action != "late" {
            assert_eq!(copies.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("T".into())));
        }
        assert!(copies.try_recv().is_err());
    }
}

#[tokio::test]
async fn a_duplicate_before_harvest_buys_one_retry_only_on_failure() {
    for action in ["retry", "success", "failed_twice", "changed", "revoked", "regrant", "cancel", "text"] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        board.current.set(u32::MAX);
        let relay = board.relay();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        poll(forward.as_mut()).await;
        board.current.set(1);
        board.hint(1);
        poll(forward.as_mut()).await;
        if matches!(action, "changed" | "revoked" | "regrant" | "cancel" | "text") {
            board.hint(1);
            poll(forward.as_mut()).await;
            assert_eq!(board.pictures.borrow().len(), 1);
        }
        if action == "cancel" {
            drop(forward);
            assert!(board.pictures.borrow()[0].is_closed());
            continue;
        }
        board.finish(action == "success");
        match action {
            "changed" => board.current.set(2),
            "revoked" => relay.want_images(false),
            "regrant" => { relay.allow(false); relay.allow(true); }
            "text" => { board.current.set(2); board.notify(2, "new"); }
            _ => {
                // Both the completed handle and these notices are ready.
                for _ in 0..3 { board.hint(1); }
            }
        }
        poll(forward.as_mut()).await;
        if matches!(action, "retry" | "failed_twice") {
            assert_eq!(board.pictures.borrow().len(), 1);
            board.hint(1); // A duplicate during the retry cannot extend this batch.
            board.finish(action == "retry");
            poll(forward.as_mut()).await;
        }
        if matches!(action, "retry" | "success") {
            board.hint(1);
            poll(forward.as_mut()).await;
            assert!(matches!(copies.try_recv().unwrap().1, LocalCopy::Image(_)));
        } else if action == "text" {
            assert_eq!(copies.try_recv().unwrap().1, LocalCopy::Text("new".into()));
        }
        assert!(board.pictures.borrow().is_empty(), "{action}");
        assert!(copies.try_recv().is_err(), "{action}");
    }
}

#[tokio::test]
async fn neither_delayed_text_nor_an_old_worker_can_publish_the_new_selection() {
    for early in [true, false] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        board.current.set(u32::MAX);
        let relay = board.relay();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        poll(forward.as_mut()).await;
        board.current.set(1);
        board.hint(1);
        poll(forward.as_mut()).await;
        board.current.set(2);
        if early { board.notify(2, "T"); }
        board.current.set(3);
        board.finish(true);
        poll(forward.as_mut()).await;
        assert!(copies.try_recv().is_err());
        board.hint(3);
        poll(forward.as_mut()).await;
        board.finish(true);
        if !early { board.notify(2, "T"); }
        poll(forward.as_mut()).await;
        assert!(matches!(copies.try_recv().unwrap().1, LocalCopy::Image(_)));
        assert!(copies.try_recv().is_err());
        board.current.set(4);
        board.notify(4, "new");
        poll(forward.as_mut()).await;
        assert_eq!(copies.try_recv().unwrap().1, LocalCopy::Text("new".into()));
        assert!(copies.try_recv().is_err());
    }
}

#[tokio::test]
async fn text_copied_on_image_close_is_forwarded_once() {
    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    let relay = board.relay();
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    poll(forward.as_mut()).await;

    board.copy_on_close();
    board.hint(2); // Late image notice must not start a read of T.
    for _ in 0..2 {
        board.notify(3, "T");
        poll(forward.as_mut()).await;
    }
    assert_eq!(copies.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("T".into())));
    assert!(copies.try_recv().is_err());
    assert!(board.pictures.borrow().is_empty());
    assert!(board.texts.borrow().is_empty());
}

#[tokio::test]
async fn busy_text_copied_on_image_close_still_needs_its_original_stamp_and_grant() {
    for action in ["keep", "changed", "revoked", "regrant", "owned"] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        let relay = board.relay();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        poll(forward.as_mut()).await;
        board.copy_on_close();
        let t = Selection::new(3).unwrap();
        board.busy.send(t).unwrap();
        board.busy.send(t).unwrap();
        poll(forward.as_mut()).await;
        let pending = board.texts.borrow_mut().pop_front().expect("one recovery read");
        pending.send(Some("T".into())).unwrap();
        match action {
            "changed" => board.current.set(4),
            "revoked" => relay.allow(false),
            "regrant" => { relay.allow(false); relay.allow(true); }
            "owned" => board.owner.set(LISTENER),
            _ => (),
        }
        poll(forward.as_mut()).await;
        if action == "keep" {
            board.busy.send(t).unwrap();
            board.notify(3, "T");
            poll(forward.as_mut()).await;
            assert_eq!(copies.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("T".into())));
        }
        assert!(board.texts.borrow().is_empty(), "{action}");
        assert!(copies.try_recv().is_err(), "{action}");
    }
}

#[tokio::test]
async fn listener_owned_notices_do_not_start_reads_or_publish() {
    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    board.current.set(u32::MAX);
    let relay = board.relay();
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    poll(forward.as_mut()).await;
    board.owner.set(LISTENER);
    board.current.set(1);
    board.hint(1);
    poll(forward.as_mut()).await;
    board.current.set(2);
    board.notify(2, "own");
    board.busy.send(Selection::new(2).unwrap()).unwrap();
    poll(forward.as_mut()).await;
    assert!(board.pictures.borrow().is_empty());
    assert!(board.texts.borrow().is_empty());
    assert!(copies.try_recv().is_err());
}

#[tokio::test]
async fn an_image_stamp_cannot_hide_text_in_a_mixed_offer() {
    use crate::desktop::windows::clipboard_image_win32::{
        offers_image, take_raw_image, FormatSource, CF_DIBV5, CF_UNICODETEXT,
    };

    struct Mixed;
    impl FormatSource for Mixed {
        fn has(&self, format: u32) -> bool {
            matches!(format, CF_DIBV5 | CF_UNICODETEXT)
        }
        fn with_data(&self, _: u32, _: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
            panic!("mixed offers must not fetch image bytes")
        }
    }

    assert!(!offers_image(&Mixed, &[]));
    assert!(take_raw_image(&Mixed, &[]).is_none());
    for busy in [false, true] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        let relay = board.relay();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        poll(forward.as_mut()).await;

        // Simulate number reuse with no owner. Only the image filter
        // should recognize the previous successful write.
        board.echo.finish(1, 0, || 2, || 0, || ());
        board.current.set(2);
        board.owner.set(0);
        assert_eq!(board.current(Kind::Image), 0);
        if busy {
            board.busy.send(Selection::new(2).unwrap()).unwrap();
            poll(forward.as_mut()).await;
            board.texts.borrow_mut().pop_front().unwrap().send(Some("T".into())).unwrap();
        } else {
            board.notify(2, "T");
        }
        poll(forward.as_mut()).await;
        assert_eq!(copies.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("T".into())));
        assert!(copies.try_recv().is_err());
        assert!(board.pictures.borrow().is_empty());
    }
}

#[tokio::test]
async fn image_only_reopen_discards_unharvested_results_and_keeps_the_first_fresh_copy() {
    for success in [false, true] {
        for fresh_before_poll in [false, true] {
            let board = Board::new();
            let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
            board.current.set(u32::MAX);
            let relay = board.relay();
            let text = relay.generation();
            let old = relay.image_generation();
            let mut copies = relay.subscribe();
            let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));

            // Only the cursor captured at grant time can see this first notice.
            board.current.set(1);
            board.hint(1);
            poll(forward.as_mut()).await;
            board.hint(1);
            poll(forward.as_mut()).await;
            assert_eq!(board.pictures.borrow().len(), 1);
            board.finish(success); // Ready, with a duplicate, still unharvested.
            relay.want_images(false);
            assert_eq!(relay.image_generation(), 0);
            if fresh_before_poll {
                board.hint(1); // A private notice also awaits the old cursor.
            }
            relay.want_images(true);
            let fresh = relay.image_generation();
            assert_ne!(fresh, 0);
            assert_ne!(fresh, old);
            assert_ne!(fresh, text);
            assert_eq!(text, relay.generation());
            if !fresh_before_poll {
                poll(forward.as_mut()).await;
                assert!(copies.try_recv().is_err());
                assert!(board.pictures.borrow().is_empty());
            }
            // A fresh copy needs a new number even in a new epoch.
            board.current.set(2);
            board.hint(2);
            poll(forward.as_mut()).await;
            assert!(copies.try_recv().is_err());
            assert_eq!(board.pictures.borrow().len(), 1);
            board.finish(false);
            board.hint(2);
            poll(forward.as_mut()).await;
            assert_eq!(board.pictures.borrow().len(), 1);
            let pixel = ClipboardImage::new(1, 1, vec![9, 8, 7, 255]).unwrap();
            let new = EncodedImage::encode(&pixel).unwrap();
            board.pictures.borrow_mut().pop_front().unwrap().send(Some(new.clone())).unwrap();
            poll(forward.as_mut()).await;
            board.hint(2);
            poll(forward.as_mut()).await;
            assert_eq!(copies.try_recv().unwrap(), (fresh, LocalCopy::Image(new)));
            assert!(copies.try_recv().is_err());
            assert!(board.pictures.borrow().is_empty());
            let stamp = Selection::new(2).unwrap();
            assert!(*board.reads.borrow() == [
                (Kind::Image, old, Selection::new(1).unwrap()), (Kind::Image, fresh, stamp), (Kind::Image, fresh, stamp),
            ]);
        }
    }
}

#[tokio::test]
async fn text_survives_an_image_only_pause_without_resampling_the_old_picture() {
    for busy in [false, true] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        board.current.set(u32::MAX);
        let relay = board.relay();
        let text = relay.generation();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        relay.want_images(false);
        relay.want_images(true);
        let old = relay.image_generation();
        assert_ne!(old, text);
        board.current.set(1);
        board.hint(1);
        poll(forward.as_mut()).await;
        let pending = board.pictures.borrow_mut().pop_front().unwrap();
        assert!(!pending.is_closed());
        board.current.set(2);
        if busy {
            board.busy.send(Selection::new(2).unwrap()).unwrap();
            poll(forward.as_mut()).await;
            assert_eq!(board.texts.borrow().len(), 1);
        }
        relay.want_images(false);
        if busy {
            board.texts.borrow_mut().pop_front().unwrap().send(Some("T".into())).unwrap();
        } else {
            board.notify(2, "T");
        }
        relay.want_images(true);
        let fresh = relay.image_generation();
        assert_ne!(fresh, 0);
        assert_ne!(fresh, old);
        assert_eq!(text, relay.generation());
        poll(forward.as_mut()).await;
        assert!(pending.is_closed());
        assert!(pending.send(Some(EncodedImage::encode(&picture()).unwrap())).is_err());
        assert_eq!(copies.try_recv().unwrap(), (text, LocalCopy::Text("T".into())));
        assert!(copies.try_recv().is_err());
        assert!(board.pictures.borrow().is_empty());
        board.current.set(3);
        board.hint(3);
        poll(forward.as_mut()).await;
        board.finish(true);
        poll(forward.as_mut()).await;
        assert_eq!(copies.try_recv().unwrap(), (fresh, LocalCopy::Image(EncodedImage::encode(&picture()).unwrap())));
        let mut expected = vec![(Kind::Image, old, Selection::new(1).unwrap())];
        if busy {
            expected.push((Kind::Text, text, Selection::new(2).unwrap()));
        }
        expected.push((Kind::Image, fresh, Selection::new(3).unwrap()));
        assert!(*board.reads.borrow() == expected);
        assert!(board.pictures.borrow().is_empty());
        assert!(board.texts.borrow().is_empty());
        assert!(copies.try_recv().is_err());
    }
}

#[tokio::test]
async fn the_only_busy_copy_between_grant_and_poll_is_recovered_once() {
    for action in ["first", "allow", "request", "image_cycle"] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        let relay = board.relay();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        if matches!(action, "allow" | "request") {
            poll(forward.as_mut()).await;
            let old = relay.generation();
            if action == "allow" { relay.allow(false); } else { relay.requested(false); }
            // Wake the old select deterministically, without a second shared event.
            board.notify(1, "private");
            if action == "allow" { relay.allow(true); } else { relay.requested(true); }
            assert_ne!(old, relay.generation());
        }
        let grant = relay.generation();
        let stamp = Selection::new(2).unwrap();
        board.current.set(2);
        // The window ignores send errors. The board becomes readable silently.
        let _ = board.busy.send(stamp);
        if action == "image_cycle" {
            let old_image = relay.image_generation();
            relay.want_images(false);
            relay.want_images(true);
            assert_ne!(old_image, relay.image_generation());
            assert_eq!(grant, relay.generation());
        }
        poll(forward.as_mut()).await;
        assert!(*board.reads.borrow() == [(Kind::Text, grant, stamp)], "{action}");
        assert!(copies.try_recv().is_err());
        board.texts.borrow_mut().pop_front().unwrap().send(Some("T".into())).unwrap();
        poll(forward.as_mut()).await;
        assert_eq!(copies.try_recv().unwrap(), (grant, LocalCopy::Text("T".into())));
        board.busy.send(stamp).unwrap();
        board.notify(2, "T");
        poll(forward.as_mut()).await;
        assert!(copies.try_recv().is_err());
        assert_eq!(board.reads.borrow().len(), 1);
    }
}

#[tokio::test]
async fn old_busy_samples_cannot_start_under_a_new_grant() {
    for action in ["stock", "old", "private", "delayed", "changed", "owned", "revoked"] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        let relay = board.relay();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        poll(forward.as_mut()).await;
        let stamp = Selection::new(2).unwrap();
        board.current.set(2);
        if action == "old" { board.busy.send(stamp).unwrap(); }
        relay.allow(false);
        board.notify(1, "private");
        if action == "private" { let _ = board.busy.send(stamp); }
        if matches!(action, "changed" | "owned" | "revoked") {
            board.current.set(3);
        }
        relay.allow(true);
        if matches!(action, "delayed" | "changed" | "owned" | "revoked") {
            // In the delayed case the window had already sampled 2 before grant.
            board.current.set(2);
            let _ = board.busy.send(stamp);
        }
        match action {
            "changed" => board.current.set(4),
            "owned" => board.owner.set(LISTENER),
            "revoked" => relay.allow(false),
            _ => (),
        }
        poll(forward.as_mut()).await;
        assert!(board.reads.borrow().is_empty(), "{action}");
        assert!(copies.try_recv().is_err());
        if action == "revoked" { continue; }
        board.owner.set(EXTERNAL);
        board.current.set(5);
        board.hint(5);
        poll(forward.as_mut()).await;
        board.finish(true);
        poll(forward.as_mut()).await;
        assert_eq!(copies.try_recv().unwrap(),
            (relay.image_generation(), LocalCopy::Image(EncodedImage::encode(&picture()).unwrap())));
        board.current.set(6);
        board.notify(6, "new");
        poll(forward.as_mut()).await;
        assert_eq!(copies.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("new".into())));
        assert!(copies.try_recv().is_err());
        assert!(*board.reads.borrow() == [(Kind::Image, relay.image_generation(), Selection::new(5).unwrap())]);
    }
}

#[tokio::test]
async fn early_busy_work_cannot_publish_after_a_switch() {
    for action in ["number", "revoke", "regrant", "owner"] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        let relay = board.relay();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        board.current.set(2);
        let _ = board.busy.send(Selection::new(2).unwrap());
        poll(forward.as_mut()).await;
        let started = board.texts.borrow_mut().pop_front().expect("busy recovery");
        match action {
            "number" => board.current.set(3),
            "owner" => board.owner.set(LISTENER),
            "revoke" => relay.allow(false),
            _ => { relay.requested(false); relay.requested(true); }
        }
        started.send(Some("late".into())).unwrap();
        poll(forward.as_mut()).await;
        assert!(copies.try_recv().is_err(), "{action}");
        assert_eq!(board.reads.borrow().len(), 1);
    }
}

#[tokio::test]
async fn a_queued_image_hint_does_not_follow_busy_text_across_an_image_pause() {
    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    let relay = board.relay();
    let grant = relay.generation();
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    board.hint(1);
    relay.want_images(false);
    board.hint(1);
    board.current.set(2);
    let stamp = Selection::new(2).unwrap();
    board.busy.send(stamp).unwrap();
    relay.want_images(true);
    poll(forward.as_mut()).await;
    assert!(*board.reads.borrow() == [(Kind::Text, grant, stamp)]);
    board.texts.borrow_mut().pop_front().unwrap().send(Some("T".into())).unwrap();
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv().unwrap(), (grant, LocalCopy::Text("T".into())));
    assert!(copies.try_recv().is_err());
    board.current.set(3);
    board.hint(3);
    poll(forward.as_mut()).await;
    board.finish(true);
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv().unwrap(),
        (relay.image_generation(), LocalCopy::Image(EncodedImage::encode(&picture()).unwrap())));
    assert!(copies.try_recv().is_err());
    assert_eq!(board.reads.borrow().len(), 2);
}

#[tokio::test]
async fn a_foreign_text_channel_cannot_trigger_a_native_busy_read() {
    let board = Board::new();
    let foreign = Arc::new(MockDesktopBackend::default());
    let desktop: Arc<dyn DesktopBackend> = foreign.clone();
    let changes = desktop.subscribe_clipboard_changes();
    assert!(BusyCursor::capture(&changes).is_none());
    assert!(BusyCursor::live(&changes).is_none());
    assert!(BusyCursor::new(board.busy.subscribe(), 0).is_none());
    let relay = ServiceClipboard::new(true, || true).with_foreground(desktop.clone());
    relay.requested(true);
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    board.current.set(2);
    poll(forward.as_mut()).await;
    assert!(board.busy.send(Selection::new(2).unwrap()).is_err());
    board.text.set(2);
    foreign.simulate_local_clipboard_copy("ordinary");
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv().unwrap(), (relay.generation(), LocalCopy::Text("ordinary".into())));
    assert!(board.reads.borrow().is_empty());
    assert!(copies.try_recv().is_err());
}

#[tokio::test]
async fn a_delayed_grant_selection_is_private_on_both_text_channels() {
    for grant_kind in ["first", "allow", "request"] {
        for order in ["ordinary", "ordinary_first", "busy_first"] {
            let board = Board::new();
            let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
            let relay = board.relay();
            let mut copies = relay.subscribe();
            let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
            if grant_kind != "first" {
                poll(forward.as_mut()).await;
                let old = relay.generation();
                if grant_kind == "allow" { relay.allow(false); } else { relay.requested(false); }
                board.notify(1, "wake old cursor");
                board.current.set(2); // Copied while closed, no window delivery yet.
                if grant_kind == "allow" { relay.allow(true); } else { relay.requested(true); }
                assert_ne!(old, relay.generation());
                poll(forward.as_mut()).await;
                assert_eq!(*board.received.borrow(), [Selection::new(1).unwrap()]);
                board.received.borrow_mut().clear();
            }
            let grant = relay.generation();
            let n = board.current.get();
            let private = Selection::new(n).unwrap();
            // All delayed sends go to the live grant. Keep the selection current
            // until the relay has consumed the stamped value and any busy hint.
            if order == "busy_first" {
                assert_eq!(board.busy.send(private).unwrap(), 1);
                poll(forward.as_mut()).await;
                assert!(board.busy.is_empty());
            }
            board.notify(n, "same");
            poll(forward.as_mut()).await;
            assert_eq!(*board.received.borrow(), [private]);
            if order == "ordinary_first" {
                assert_eq!(board.busy.send(private).unwrap(), 1);
                poll(forward.as_mut()).await;
                assert!(board.busy.is_empty());
            }
            assert!(board.reads.borrow().is_empty());
            assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));

            board.current.set(n + 1);
            board.notify(n + 1, "same");
            let image = relay.image_generation();
            relay.want_images(false);
            relay.want_images(true);
            assert_ne!(image, relay.image_generation());
            assert_eq!(grant, relay.generation());
            poll(forward.as_mut()).await;
            assert_eq!(board.busy.send(Selection::new(n + 1).unwrap()).unwrap(), 1);
            board.notify(n + 1, "same");
            poll(forward.as_mut()).await;
            let fresh = Selection::new(n + 1).unwrap();
            assert_eq!(*board.received.borrow(), [private, fresh, fresh]);
            assert!(board.busy.is_empty());
            assert!(board.reads.borrow().is_empty());
            assert_eq!(copies.try_recv().unwrap(), (grant, LocalCopy::Text("same".into())));
            assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));
        }
    }
}

#[tokio::test]
async fn the_first_new_text_before_refresh_wins_once_in_either_order() {
    for mode in ["ordinary_first", "busy_pending", "busy_finished"] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        let relay = board.relay();
        let grant = relay.generation();
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        board.current.set(2);
        let fresh = Selection::new(2).unwrap();
        if mode == "ordinary_first" {
            board.notify(2, "T");
            poll(forward.as_mut()).await;
            board.busy.send(fresh).unwrap();
            poll(forward.as_mut()).await;
            assert!(board.reads.borrow().is_empty());
        } else {
            board.busy.send(fresh).unwrap();
            poll(forward.as_mut()).await;
            let pending = board.texts.borrow_mut().pop_front().unwrap();
            if mode == "busy_finished" {
                pending.send(Some("T".into())).unwrap();
                poll(forward.as_mut()).await;
                board.notify(2, "T");
                poll(forward.as_mut()).await;
            } else {
                board.notify(2, "T");
                poll(forward.as_mut()).await;
                assert!(pending.is_closed());
            }
            assert!(*board.reads.borrow() == [(Kind::Text, grant, fresh)]);
        }
        assert_eq!(*board.received.borrow(), [fresh]);
        assert!(board.busy.is_empty());
        assert_eq!(copies.try_recv().unwrap(), (grant, LocalCopy::Text("T".into())));
        assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));
    }
}

#[tokio::test]
async fn a_late_image_at_the_grant_never_starts_a_read_even_on_the_new_cursor() {
    use crate::service_clipboard::ImageGrant;

    for mode in ["initial", "policy", "requested", "images", "client"] {
        for before_refresh in [false, true] {
            let board = Board::new();
            let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
            let relay = board.relay();
            let text = relay.generation();
            let old = relay.image_generation();
            let mut copies = relay.subscribe();
            let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
            if mode == "initial" {
                if !before_refresh { board.notify(1, "stale"); }
            } else {
                poll(forward.as_mut()).await;
                match mode {
                    "policy" => relay.allow(false),
                    "requested" => relay.requested(false),
                    _ => relay.want_images(false),
                }
                assert_eq!(relay.image_generation(), 0);
                // Only the old text cursor can see this wake-up on a full reopen.
                if !before_refresh { board.notify(1, "stale"); }
                board.current.set(2); // Private copy, window delivery still pending.
                match mode {
                    "policy" => relay.allow(true),
                    "requested" => relay.requested(true),
                    "client" => {
                        let grant = ImageGrant::default();
                        assert_ne!(relay.bind_images("peer", text, &grant), 0);
                        relay.stop_images_for("other");
                    }
                    _ => relay.want_images(true),
                }
                assert_ne!(old, relay.image_generation());
                assert_eq!(text == relay.generation(), matches!(mode, "images" | "client"));
            }
            let grant = relay.image_generation();
            let n = board.current.get();
            if !before_refresh {
                poll(forward.as_mut()).await;
                assert_eq!(*board.received.borrow(), [Selection::new(1).unwrap()]);
            }
            for _ in 0..2 {
                board.hint(n);
                poll(forward.as_mut()).await;
                // The tail was actually consumed under the new grant. If the
                // old code dispatched, let its pixels finish while still current.
                assert_eq!(board.hints.take(), [Selection::new(n)]);
                if !board.pictures.borrow().is_empty() {
                    board.finish(true);
                    poll(forward.as_mut()).await;
                }
                assert_eq!((board.reads.borrow().len(), copies.try_recv()),
                    (0, Err(broadcast::error::TryRecvError::Empty)), "{mode}");
                assert_eq!(board.desktop.image_reads.load(std::sync::atomic::Ordering::SeqCst), 0);
            }
            board.current.set(n + 1);
            board.hint(n); // Outdated sampling cannot authorize reading the new pixels.
            poll(forward.as_mut()).await;
            assert_eq!(board.hints.take(), [Selection::new(n)]);
            assert!(board.reads.borrow().is_empty());
            for i in 0..3 {
                board.hint(n + 1);
                poll(forward.as_mut()).await;
                assert_eq!(board.hints.take(), [Selection::new(n + 1)]);
                if i == 1 {
                    board.finish(true);
                    poll(forward.as_mut()).await;
                }
            }
            assert!(*board.reads.borrow() == [(Kind::Image, grant, Selection::new(n + 1).unwrap())]);
            assert_eq!(copies.try_recv().unwrap(),
                (grant, LocalCopy::Image(EncodedImage::encode(&picture()).unwrap())));
            assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));
        }
    }
}

#[tokio::test]
async fn an_in_flight_image_and_its_late_duplicate_cannot_borrow_a_new_grant() {
    for images_only in [false, true] {
        for success in [false, true] {
            let board = Board::new();
            let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
            let relay = board.relay();
            let mut copies = relay.subscribe();
            let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
            let old = relay.image_generation();
            board.current.set(2);
            for _ in 0..2 {
                board.hint(2);
                poll(forward.as_mut()).await;
                assert_eq!(board.hints.take(), [Selection::new(2)]);
            }
            let pending = board.pictures.borrow_mut().pop_front().unwrap();
            if images_only {
                relay.want_images(false);
                relay.want_images(true);
            } else {
                relay.allow(false);
                relay.allow(true);
            }
            assert_ne!(old, relay.image_generation());
            pending.send(success.then(|| EncodedImage::encode(&picture()).unwrap())).unwrap();
            // The biased select sees the old cursor first, then the new one.
            board.hint(2);
            poll(forward.as_mut()).await;
            assert_eq!(board.hints.take(), [Selection::new(2)]);
            assert!(*board.reads.borrow() == [(Kind::Image, old, Selection::new(2).unwrap())]);
            assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));
        }
    }
}

#[tokio::test]
async fn an_unknown_image_boundary_cannot_be_replaced_by_a_later_hint() {
    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    let relay = board.relay();
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    relay.want_images(false);
    board.current.set(0);
    relay.want_images(true);
    for n in [2, 3] {
        board.current.set(n);
        board.hint(n);
        poll(forward.as_mut()).await;
        assert_eq!(board.hints.take(), [Selection::new(n)]);
        assert!(board.reads.borrow().is_empty());
    }
    relay.want_images(false);
    relay.want_images(true);
    board.current.set(4);
    for n in [0, 3, 4] {
        board.hint(n);
        poll(forward.as_mut()).await;
        assert_eq!(board.hints.take(), [Selection::new(n)]);
        if n != 4 { assert!(board.reads.borrow().is_empty()); }
    }
    board.finish(true);
    poll(forward.as_mut()).await;
    assert_eq!(board.reads.borrow().len(), 1);
    assert_eq!(copies.try_recv().unwrap(),
        (relay.image_generation(), LocalCopy::Image(EncodedImage::encode(&picture()).unwrap())));
    assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));
}

#[tokio::test]
async fn a_policy_reopen_keeps_the_first_new_image_before_session_rebind() {
    use crate::service_clipboard::ImageGrant;

    let board = Board::new();
    let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
    let relay = board.relay();
    let old = ImageGrant::default();
    assert_ne!(relay.bind_images("peer", relay.generation(), &old), 0);
    let mut copies = relay.subscribe();
    let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
    poll(forward.as_mut()).await;
    relay.allow(false);
    assert!(!old.holds());
    board.current.set(2);
    relay.allow(true);
    let grant = relay.image_generation();
    assert_ne!(grant, 0);
    board.current.set(3);
    board.hint(3);
    let reader = ImageGrant::default();
    assert_eq!(relay.bind_images("peer", relay.generation(), &reader), grant);
    poll(forward.as_mut()).await;
    assert_eq!(board.hints.take(), [Selection::new(3)]);
    assert!(*board.reads.borrow() == [(Kind::Image, grant, Selection::new(3).unwrap())]);
    board.finish(true);
    poll(forward.as_mut()).await;
    assert_eq!(copies.try_recv().unwrap(),
        (grant, LocalCopy::Image(EncodedImage::encode(&picture()).unwrap())));
    assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));
}

#[tokio::test]
async fn an_unstable_or_foreign_image_boundary_cannot_enable_native_reads() {
    for unstable in [false, true] {
        let board = Board::new();
        let desktop: Arc<dyn DesktopBackend> = board.desktop.clone();
        let mut relay = ServiceClipboard::new(true, || true).with_foreground(desktop.clone());
        if unstable {
            let sequence = std::sync::atomic::AtomicU32::new(1);
            relay.test_image_sequence = Some(Box::new(move || {
                sequence.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            }));
        }
        relay.requested(true);
        relay.want_images(true);
        let mut copies = relay.subscribe();
        let mut forward = Box::pin(relay_loop(&relay, &desktop, Some(&board)));
        board.current.set(3);
        board.hint(3);
        poll(forward.as_mut()).await;
        assert_eq!(board.hints.take(), [Selection::new(3)]);
        assert!(board.reads.borrow().is_empty());
        assert_eq!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty));
    }
}
