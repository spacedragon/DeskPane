use super::*;
use crate::{
    clipboard::ClipboardCoordinator, image_transfer::ImageTransfers,
    linux::clipboard::synthetic::Reader, session::DesktopControls,
};
use deskpane_protocol::{MessageBody, PrioritizedOutboundQueue, WireMessage};
use std::sync::atomic::Ordering;
use tokio::sync::broadcast;

#[test]
fn text_only() {
    missed_withdrawal(false);
}

#[test]
fn with_images() {
    missed_withdrawal(true);
}

fn missed_withdrawal(images: bool) {
    for disabled in [false, true] {
        transition(images, disabled);
    }
}

fn transition(images: bool, disabled: bool) {
    // Each Host has one desktop slot. Replay the same settings transition
    // with each device as the sole owner of its own slot.
    let previous = two_devices();
    let mut next = previous.clone();
    let slots = ["one", "two"].map(|id| {
        let (tx, rx) = broadcast::channel(8);
        let mut controls = DesktopControls::new(rx, id);
        let transfers = ImageTransfers::default();
        let mut reader = Reader::new();
        assert!(!reader.update(true));
        let old = previous.portal_clipboard_policy(id);
        controls.register_reader(&transfers, images, old, old, Some(reader.live()));
        (id, tx, controls, transfers, reader, old)
    });
    slots[0].4.begin(1)("queued");
    let mut finish = (!disabled).then(|| slots[0].4.begin(2));
    let device = Credential::of(&next, "one").unwrap();
    assert!(Withdrawal::DeviceClipboard(device.clone()).apply(&mut next));
    assert_eq!(next.portal_clipboard_policy("one"), 0);
    if disabled {
        finish = Some(slots[0].4.begin(2));
    }
    device.grant_clipboard(&mut next, 0).unwrap();

    for (id, tx, mut controls, transfers, mut reader, old) in slots {
        let original = reader.live();
        let current = next.portal_clipboard_policy(id);
        let files = Default::default();
        for (a, b) in previous.paired_clients.iter().zip(&next.paired_clients) {
            next.apply_clipboard_change(&previous, a, b, &files, &transfers, &tx);
        }
        if id == "two" {
            assert_eq!(current, old);
            assert!(controls.keep_route(current, old));
            assert!(reader.update(true));
            assert!(Arc::ptr_eq(&original, &reader.live()));
            assert!(original.load(Ordering::Acquire));
        } else {
            assert_ne!(current, old);
            let mut notice = std::pin::pin!(controls.recv());
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(
                matches!(std::future::Future::poll(notice.as_mut(), &mut cx),
                std::task::Poll::Ready(Ok(HostControlCommand::SetClipboardEnabled {
                    client_id, enabled: true
                })) if client_id == id)
            );
        }
        assert!(controls.keep_route(current, current));
        let continued = reader.update(true);
        controls.register_reader(&transfers, images, current, current, Some(reader.live()));
        let mut queue = PrioritizedOutboundQueue::default();
        if current != old {
            reader.rx = reader.rx.resubscribe();
            assert!(queue.push(WireMessage::v1(MessageBody::ClipboardPolicy {
                generation: current
            })));
            assert!(matches!(
                reader.rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            finish.take().unwrap()(if disabled { "while disabled" } else { "old" });
            assert!(matches!(
                reader.rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            assert!(!continued);
            assert!(!original.load(Ordering::Acquire));
            assert!(!Arc::ptr_eq(&original, &reader.live()));
        }
        assert!(reader.update(true));
        reader.begin(3)("fresh");
        let mut clipboard = ClipboardCoordinator::default();
        let update = clipboard
            .handle_local_change("model", reader.rx.try_recv().unwrap(), true)
            .unwrap();
        assert!(queue.push(WireMessage::v1(MessageBody::ClipboardUpdate(update))));
        if current != old {
            assert!(
                matches!(queue.pop().unwrap().body, MessageBody::ClipboardPolicy { generation } if generation == current)
            );
        }
        assert!(
            matches!(queue.pop().unwrap().body, MessageBody::ClipboardUpdate(u) if u.text == "fresh")
        );
        assert!(queue.pop().is_none());
        assert!(matches!(
            reader.rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let mut closed = next.clone();
        assert!(Withdrawal::Clipboard.apply(&mut closed));
        assert_eq!(closed.portal_clipboard_policy(id), 0);
        transfers.withdraw();
        assert!(!reader.live().load(Ordering::Acquire));
    }
}

#[test]
fn withdrawal_before_registration() {
    registration_order(false);
}

#[test]
fn registration_before_withdrawal() {
    registration_order(true);
}

fn registration_order(register_first: bool) {
    for images in [false, true] {
        let previous = two_devices();
        let old = previous.portal_clipboard_policy("one");
        let (tx, rx) = broadcast::channel(8);
        let mut controls = DesktopControls::new(rx, "one");
        let transfers = ImageTransfers::default();
        let mut candidate = Reader::new();
        assert!(!candidate.update(true));
        let live = candidate.live();
        let finish = candidate.begin(1);
        if register_first {
            let route = controls.register_reader(&transfers, images, old, old, Some(live.clone()));
            assert_eq!(route.is_some(), images);
            assert!(live.load(Ordering::Acquire));
            assert!(transfers.route.lock().unwrap().is_some());
        }

        let mut next = previous.clone();
        let device = Credential::of(&next, "one").unwrap();
        assert!(Withdrawal::DeviceClipboard(device.clone()).apply(&mut next));
        device.grant_clipboard(&mut next, 0).unwrap();
        let current = next.portal_clipboard_policy("one");
        assert_ne!(current, old);
        next.apply_clipboard_change(
            &previous,
            &previous.paired_clients[0],
            &next.paired_clients[0],
            &Default::default(),
            &transfers,
            &tx,
        );
        assert_eq!(live.load(Ordering::Acquire), !register_first);
        if !register_first {
            assert!(controls
                .register_reader(&transfers, images, current, old, Some(live.clone()))
                .is_none());
        }
        assert!(!live.load(Ordering::Acquire));
        assert!(transfers.route.lock().unwrap().is_none());
        {
            let mut notice = std::pin::pin!(controls.recv());
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(matches!(
                std::future::Future::poll(notice.as_mut(), &mut cx),
                std::task::Poll::Ready(Ok(HostControlCommand::SetClipboardEnabled {
                    client_id, enabled: true
                })) if client_id == "one"
            ));
        }
        candidate.rx = candidate.rx.resubscribe();
        assert!(!candidate.update(true));
        let fresh = candidate.live();
        assert!(!Arc::ptr_eq(&live, &fresh));
        candidate.begin(2)("first");
        let route = controls.register_reader(&transfers, images, current, current, Some(fresh.clone()));
        assert_eq!(route.is_some(), images);
        finish("late");
        assert_eq!(candidate.rx.try_recv().unwrap(), "first");
        assert!(matches!(
            candidate.rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(!live.load(Ordering::Acquire));
        assert!(fresh.load(Ordering::Acquire));
        transfers.clear_client("one");
        assert!(!fresh.load(Ordering::Acquire));
    }
}

#[test]
fn first_copy_on_open() {
    for images in [false, true] {
        startup(images, false);
    }
}

#[test]
fn first_copy_on_regrant() {
    for images in [false, true] {
        startup(images, true);
    }
}

fn startup(images: bool, regrant: bool) {
    let previous = two_devices();
    let mut next = previous.clone();
    let (tx, rx) = broadcast::channel(8);
    let mut controls = DesktopControls::new(rx, "one");
    let transfers = ImageTransfers::default();
    let mut reader = Reader::new();
    let old = previous.portal_clipboard_policy("one");
    let late = regrant.then(|| {
        let source = reader.open_with_copy("revoked");
        let buffered = reader.rx.len();
        let live = reader.live();
        controls.register_reader(&transfers, images, old, old, Some(live.clone()));
        let finish = reader.begin(12);
        let device = Credential::of(&next, "one").unwrap();
        assert!(Withdrawal::DeviceClipboard(device.clone()).apply(&mut next));
        device.grant_clipboard(&mut next, 0).unwrap();
        next.apply_clipboard_change(
            &previous,
            &previous.paired_clients[0],
            &next.paired_clients[0],
            &Default::default(),
            &transfers,
            &tx,
        );
        assert!(!live.load(Ordering::Acquire));
        assert_ne!(next.portal_clipboard_policy("one"), old);
        let mut notice = std::pin::pin!(controls.recv());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            std::future::Future::poll(notice.as_mut(), &mut cx),
            std::task::Poll::Ready(Ok(HostControlCommand::SetClipboardEnabled {
                client_id, enabled: true
            })) if client_id == "one"
        ));
        reader.rx = reader.rx.resubscribe();
        (finish, source, buffered)
    });
    let current = next.portal_clipboard_policy("one");
    let source = reader.open_with_copy("first");
    let route = controls.register_reader(&transfers, images, current, current, Some(reader.live()));
    assert_eq!(route.is_some(), images);
    if let Some((finish, old_source, buffered)) = late {
        finish("late");
        assert_eq!(old_source.receiver_count(), 0);
        assert_eq!(buffered, 1);
    }
    assert!(reader.update(true));
    let mut another = source.subscribe();
    assert!(matches!(another.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    drop(another);
    assert_eq!(source.receiver_count(), 1);
    assert_eq!(reader.rx.try_recv().unwrap(), "first");
    assert!(matches!(reader.rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    assert!(!reader.update(false));
    assert_eq!(source.receiver_count(), 0);
}

#[test]
fn first_image_on_open() {
    image_startup(false);
}

#[test]
fn first_image_on_regrant() {
    image_startup(true);
}

fn image_startup(regrant: bool) {
    let previous = two_devices();
    let mut next = previous.clone();
    let (tx, rx) = broadcast::channel(8);
    let mut controls = DesktopControls::new(rx, "one");
    let transfers = ImageTransfers::default();
    let mut reader = Reader::new();
    let old = previous.portal_clipboard_policy("one");
    let late = regrant.then(|| {
        assert!(!reader.update(true));
        controls.register_reader(&transfers, true, old, old, Some(reader.live()));
        let queued = reader.subscribe_images();
        let (selection, finish) = reader.offer_image(2);
        assert_eq!(queued.len(), 1);
        let device = Credential::of(&next, "one").unwrap();
        assert!(Withdrawal::DeviceClipboard(device.clone()).apply(&mut next));
        device.grant_clipboard(&mut next, 0).unwrap();
        next.apply_clipboard_change(
            &previous, &previous.paired_clients[0], &next.paired_clients[0],
            &Default::default(), &transfers, &tx,
        );
        assert!(!selection.current());
        let mut notice = std::pin::pin!(controls.recv());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            std::future::Future::poll(notice.as_mut(), &mut cx),
            std::task::Poll::Ready(Ok(HostControlCommand::SetClipboardEnabled {
                client_id, enabled: true
            })) if client_id == "one"
        ));
        (queued, selection, finish)
    });
    let current = next.portal_clipboard_policy("one");
    assert_eq!(old != current, regrant);
    assert!(controls.keep_route(current, current));
    let initial = reader.open_with_image(current);
    let route = controls.register_reader(&transfers, true, current, current, Some(reader.live()));
    assert!(route.is_some());
    let mut copies = initial.receiver(current, route.as_ref()).unwrap_or_else(|| reader.subscribe_images());
    if let Some((queued, selection, finish)) = late {
        finish();
        assert_eq!(queued.len(), 1);
        let owner = Arc::new(());
        assert!(selection.read(&Arc::downgrade(&owner)).is_err());
    }
    copies.try_recv().expect("first new image after baseline");
    reader.check_pixel();
    assert!(reader.update(true));
    assert!(matches!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    let mut extra = reader.subscribe_images();
    assert!(matches!(extra.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    let (old, finish) = reader.offer_image(12);
    copies.try_recv().unwrap();
    reader.begin(13)("next");
    finish();
    assert!(!old.current());
    assert_eq!(reader.rx.try_recv().unwrap(), "next");
    let (old, finish) = reader.offer_image(14);
    assert!(!reader.update(false));
    assert!(!reader.update(true));
    let mut fresh = reader.subscribe_images();
    finish();
    assert!(!old.current());
    assert!(matches!(fresh.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
}

#[test]
fn other_device_keeps_image_listener() {
    let previous = two_devices();
    let mut next = previous.clone();
    let (tx, rx) = broadcast::channel(8);
    let mut controls = DesktopControls::new(rx, "two");
    let transfers = ImageTransfers::default();
    let mut reader = Reader::new();
    let generation = previous.portal_clipboard_policy("two");
    let initial = reader.open_with_image(generation);
    let route = controls.register_reader(&transfers, true, generation, generation, Some(reader.live()));
    let mut copies = initial.receiver(generation, route.as_ref()).unwrap();
    let device = Credential::of(&next, "one").unwrap();
    assert!(Withdrawal::DeviceClipboard(device).apply(&mut next));
    next.apply_clipboard_change(
        &previous, &previous.paired_clients[0], &next.paired_clients[0],
        &Default::default(), &transfers, &tx,
    );
    assert!(controls.keep_route(next.portal_clipboard_policy("two"), generation));
    assert!(reader.update(true));
    assert!(Arc::ptr_eq(&route.unwrap(), &reader.live()));
    copies.try_recv().unwrap();
    reader.check_pixel();
    reader.begin(12)("same");
    reader.begin(13)("same");
    assert_eq!(reader.rx.try_recv().unwrap(), "same");
    assert_eq!(reader.rx.try_recv().unwrap(), "same");
    assert!(matches!(copies.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
}
