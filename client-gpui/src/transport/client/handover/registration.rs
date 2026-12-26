//! Exercise the instant between the final permit check and the actual write.
use super::*;
use std::{cell::RefCell, fs::File, path::Path, thread};

thread_local! {
    static BEFORE_WRITE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(in crate::transport::client) fn before_write() {
    if let Some(probe) = BEFORE_WRITE.take() {
        probe();
    }
}

fn busy(path: &Path) -> bool {
    let file = File::options().read(true).write(true).open(path).unwrap();
    match file.try_lock() {
        Ok(()) => {
            file.unlock().unwrap();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(err) => panic!("could not check lock: {err:?}"),
    }
}

// An independent thread attempts the very lock used for registration.
// Measure the records too: a failed takeover alone says nothing about
// whether the earlier focus registration succeeded.
fn register(file: &Path, next: &mut ClipboardOwner) -> bool {
    let focus = file.with_extension("focus");
    let prior = std::fs::read(&focus).unwrap();
    let owner = std::fs::read(file).unwrap();
    assert!(busy(&file.with_extension("lock")));
    let blocked = busy(&focus);
    assert!(matches!(next.check(|| true, None, true), Turn::Theirs));
    assert!(next.claim().is_none());
    assert_eq!(std::fs::read(file).unwrap(), owner);
    let now = std::fs::read(&focus).unwrap();
    assert_eq!(now.len(), 32);
    let registered = now[..16] != prior[..16];
    assert_eq!(registered, !blocked);
    registered
}

pub(super) async fn before_submission() {
    let mut escaped = Vec::new();
    for pixels in [false, true] {
        for cut in [0, 10] {
            let mut sessions = Sessions::new();
            let old = turn_to(&mut sessions.a);
            let mut out = allowed(old.clone());
            let _grant = out.grant_text().unwrap();
            let msg = text_copy(OLD);
            let (permit, data) = if pixels {
                (out.permit(&image_offer(OLD)).unwrap(), vec![7; 4096])
            } else {
                (out.permit(&msg.body).unwrap(), encode_frame(&msg).unwrap())
            };
            let out = Mutex::new(out);
            let (local, mut peer) = tokio::io::duplex(8192);
            let valve = Arc::new(Mutex::new(Valve {
                room: cut,
                ..Default::default()
            }));
            let mut stream = Narrow(local, valve.clone());
            let send = async {
                if pixels {
                    WhilePermitted::new(&mut stream, permit, &out)
                        .write_all(&data)
                        .await
                } else {
                    let draining = AtomicBool::new(false);
                    permit.send(&out, &mut stream, &data, &draining).await.map(|_| ())
                }
            };
            let mut send = Box::pin(send);
            tokio::select! {
                biased;
                _ = &mut send => panic!("gate did not stop the write"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(valve.lock().taken, data[..cut]);
            let file = sessions._dir.path().join("clipboard-owner");
            let checked = old.clone();
            let mut next = sessions.b;
            let (report, observed) = std::sync::mpsc::channel();
            // The permit is driven by this test's current-thread runtime.
            BEFORE_WRITE.set(Some(Box::new(move || {
                let result = thread::spawn(move || {
                    let registered = register(&file, &mut next);
                    assert_eq!(checked.holds(), !registered);
                    (registered, next)
                })
                .join()
                .unwrap();
                report.send(result).unwrap();
            })));
            // Allow exactly one fragment. The winner must be observable
            // before another poll can submit the remainder.
            valve.lock().room = 16;
            tokio::select! {
                biased;
                _ = &mut send => panic!("short write did not stop"),
                _ = std::future::ready(()) => {}
            }
            let (registered, mut next) = observed.try_recv().unwrap();
            let after = valve.lock().taken.len();
            assert_eq!(after, cut + 16);
            if registered {
                escaped.push((if pixels { "pixels" } else { "text" }, cut, after - cut));
                assert!(matches!(next.check(|| true, None, true), Turn::Taken { .. }));
            } else {
                assert!(old.holds());
                // Both locks have to be free immediately after the short write.
                let order = sessions._dir.path().join("clipboard-owner.order");
                let ticket = std::fs::read(&order).unwrap();
                claim_after_return(&sessions._dir, &mut next);
                assert_eq!(std::fs::read(order).unwrap(), ticket);
            }
            assert!(!old.holds());
            valve.lock().room = usize::MAX;
            let result = tokio::time::timeout(Duration::from_secs(2), send).await.unwrap();
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
            drop(stream);
            let mut received = Vec::new();
            peer.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, valve.lock().taken);
            assert_eq!(received, data[..after]);
        }
    }
    assert!(
        escaped.is_empty(),
        "bytes submitted after registration (kind, prefix, extra): {escaped:?}"
    );
    released_on_return().await;
    contention();
}

// No owner or focus lock may escape a Pending or failed poll.
async fn released_on_return() {
    for fail in [false, true] {
        let mut sessions = Sessions::new();
        let mut out = allowed(turn_to(&mut sessions.a));
        let _grant = out.grant_text().unwrap();
        let msg = text_copy(OLD);
        let permit = out.permit(&msg.body).unwrap();
        let out = Mutex::new(out);
        let (local, peer) = tokio::io::duplex(8192);
        let valve = Arc::new(Mutex::new(Valve::default()));
        let mut stream = Narrow(local, valve.clone());
        let data = encode_frame(&msg).unwrap();
        let draining = AtomicBool::new(false);
        let mut send = Box::pin(permit.send(&out, &mut stream, &data, &draining));
        if fail {
            drop(peer);
            valve.lock().room = usize::MAX;
            assert_eq!(send.await.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
            claim_after_return(&sessions._dir, &mut sessions.b);
        } else {
            tokio::select! {
                biased;
                _ = &mut send => panic!("closed gate accepted the frame"),
                _ = std::future::ready(()) => {}
            }
            assert!(valve.lock().blocked.is_some());
            claim_after_return(&sessions._dir, &mut sessions.b);
            valve.lock().room = usize::MAX;
            assert_eq!(send.await.unwrap(), Left::Over);
            drop(stream);
            let mut peer = peer;
            let mut raw = Vec::new();
            peer.read_to_end(&mut raw).await.unwrap();
            assert!(raw.is_empty());
        }
        assert!(valve.lock().taken.is_empty());
    }
}

fn contention() {
    use crate::model::clipboard_owner::Attempt;
    let mut sessions = Sessions::new();
    let owner = turn_to(&mut sessions.a);
    let file = sessions._dir.path().join("clipboard-owner");
    let focus = file.with_extension("focus");
    let locked = File::options().read(true).write(true).open(&focus).unwrap();
    let locked = crate::model::clipboard_owner::hold_record(locked);
    thread::scope(|scope| {
        scope
            .spawn(|| {
                assert!(matches!(owner.try_hold(), Attempt::Busy));
                assert!(!busy(&file.with_extension("lock")));
            })
            .join()
            .unwrap()
    });
    drop(locked);
    assert!(matches!(owner.try_hold(), Attempt::Held(_)));
    assert!(!owner.unreadable());

    let saved = sessions._dir.path().join("saved");
    std::fs::rename(&focus, &saved).unwrap();
    std::fs::create_dir(&focus).unwrap();
    assert!(matches!(owner.try_hold(), Attempt::Lost));
    assert!(owner.unreadable());
    std::fs::remove_dir(&focus).unwrap();
    std::fs::rename(&saved, &focus).unwrap();
    assert!(matches!(owner.try_hold(), Attempt::Lost));
    let fresh = turn_to(&mut sessions.a);
    assert!(matches!(fresh.try_hold(), Attempt::Held(_)));
}

pub(super) fn attempt(next: &mut ClipboardOwner) -> bool {
    thread::scope(|scope| {
        scope
            .spawn(|| {
                next.check(|| true, None, false);
                matches!(next.check(|| true, None, true), Turn::Taken { .. })
            })
            .join()
            .unwrap()
    })
}

fn claim_after_return(dir: &tempfile::TempDir, next: &mut ClipboardOwner) {
    let file = dir.path().join("clipboard-owner");
    thread::scope(|scope| {
        scope
            .spawn(|| {
                assert!(!busy(&file.with_extension("focus")));
                assert!(!busy(&file.with_extension("lock")));
                // Continue the focus observed inside poll_write, if any.
                focused_turn(next);
            })
            .join()
            .unwrap()
    });
}

// A board operation holds the main lock. B can register but cannot take
// the board yet. Do not call old.holds() here: the writer has to notice.
fn pending(s: &mut Sessions, back: bool) {
    let old = s.a.claim().unwrap().clone();
    let held = old.hold().unwrap();
    let file = s._dir.path().join("clipboard-owner");
    thread::scope(|scope| scope.spawn(|| assert!(register(&file, &mut s.b))).join().unwrap());
    drop(held);
    if back {
        // A turns to the board again before B retries. No transport or
        // permission updates tell the blocked writer of either focus.
        turn_to(&mut s.a);
        assert!(matches!(s.b.check(|| true, None, true), Turn::Theirs));
    }
}

fn fresh(s: &mut Sessions, back: bool) -> Arc<Claim> {
    if back {
        s.a.claim().unwrap().clone()
    } else {
        assert!(matches!(s.b.check(|| true, None, true), Turn::Taken { .. }));
        turn_to(&mut s.a)
    }
}

pub(super) async fn pending_frames() {
    for kind in ["text", "image", "files"] {
        for cut in [0, 10] {
            for back in [false, true] {
                let mut line = Line::new().await;
                let frame = copy_frame(kind);
                let before = stopped_at(&mut line, kind, &frame, cut).await;
                pending(&mut line.sessions, back);
                line.opens();
                if cut == 0 {
                    // The marker must still parse on this same stream.
                    assert!(line.arrives().await.is_empty());
                } else {
                    truncated(&mut line, before, &frame[..cut]).await;
                    line.reconnect(true).await;
                }
                let claim = fresh(&mut line.sessions, back);
                line.client.end_clipboard_turn();
                line.client.begin_clipboard_turn(Some(claim));
                line.copies(kind, "fresh").await;
                assert_eq!(line.arrives().await, ["fresh"]);
            }
        }
    }
}

pub(super) async fn pending_pixels() {
    let data = vec![7; 4096];
    for cut in [0, 10] {
        // Also register immediately after Pending, with no other operation.
        for back in [None, Some(false), Some(true)] {
            let mut sessions = Sessions::new();
            let out = allowed(turn_to(&mut sessions.a));
            let permit = out.permit(&image_offer(OLD)).unwrap();
            let out = Mutex::new(out);
            let (local, mut peer) = tokio::io::duplex(8192);
            let valve = Arc::new(Mutex::new(Valve {
                room: cut,
                ..Default::default()
            }));
            let mut stream = Narrow(local, valve.clone());
            let mut send = Box::pin(async {
                let mut pipe = WhilePermitted::new(&mut stream, permit, &out);
                send_image(&mut pipe, &data, &VideoQueuePressure::default()).await
            });
            tokio::select! {
                _ = &mut send => panic!("pixels finished at a closed gate"),
                _ = async {
                    while valve.lock().blocked.is_none() { tokio::task::yield_now().await; }
                } => {}
            }
            assert_eq!(valve.lock().taken, data[..cut]);
            match back {
                None => claim_after_return(&sessions._dir, &mut sessions.b),
                Some(back) => pending(&mut sessions, back),
            }
            valve.lock().room = usize::MAX;
            let err = tokio::time::timeout(Duration::from_secs(2), send)
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            drop(stream);
            let mut raw = Vec::new();
            peer.read_to_end(&mut raw).await.unwrap();
            assert_eq!(raw, data[..cut]);
            assert_eq!(valve.lock().taken, raw);

            let claim = match back {
                Some(back) => fresh(&mut sessions, back),
                None => turn_to(&mut sessions.a),
            };
            let out = allowed(claim);
            let permit = out.permit(&image_offer("fresh")).unwrap();
            let out = Mutex::new(out);
            let (mut local, mut peer) = tokio::io::duplex(8192);
            let mut pipe = WhilePermitted::new(&mut local, permit, &out);
            let pressure = VideoQueuePressure::default();
            let (sent, received) = tokio::join!(send_image(&mut pipe, &data, &pressure), async {
                let bytes = receive_image(&mut peer, data.len() as u32).await.unwrap();
                drop(peer);
                bytes
            });
            sent.unwrap();
            assert_eq!(received, data);
        }
    }
}
