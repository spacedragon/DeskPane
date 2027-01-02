//! The Host ends control while the UI still acts on the old state. Whatever
//! the UI sends then must not leave, not even after control has returned.
use super::shutdown::{Pipe, connect, text_grant};
use super::*;
use tokio::io::{AsyncReadExt, DuplexStream};

fn text(id: &str) -> WireMessage {
    WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: id.into(),
        source_device_id: "client".into(),
        host_seq: None,
        text: id.into(),
    }))
}

fn ack(id: &str, size: usize) -> WireMessage {
    WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
        update_id: id.into(),
        host_seq: 0,
        applied: true,
        reason: Some("x".repeat(size)),
    }))
}

fn control(active: bool, reason: &str) -> WireMessage {
    WireMessage::v1(MessageBody::ControlState(WireControlState { text_control_epoch: None, active, reason: reason.into() }))
}

struct Link {
    client: HostSessionClient,
    peer: DuplexStream,
    events: Receiver<HostClientEvent>,
}

impl Link {
    async fn new() -> Self {
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let peer = connect(&client, &peers, "host", true).await;
        Self { client, peer, events }
    }

    /// The network loop has handled it. Nothing else has.
    async fn host_says(&mut self, active: bool, reason: &str) {
        write_message(&mut self.peer, &control(active, reason)).await.unwrap();
        while !matches!(
            self.events.recv().await.unwrap(),
            HostClientEvent::ControlStateChanged(_, _, state) if state.active == active
        ) {}
    }

    /// The texts that left, up to now.
    async fn texts(&mut self) -> Vec<String> {
        self.client.send(ack("marker", 0));
        let mut texts = Vec::new();
        loop {
            match read_message(&mut self.peer).await.unwrap().unwrap().body {
                MessageBody::ClipboardUpdate(update) => texts.push(update.text),
                MessageBody::ClipboardAck(ack) if ack.update_id == "marker" => return texts,
                _ => {}
            }
        }
    }
}

#[cfg(deskpane_isolated_tests)]
impl HostSessionClient {
    pub(crate) fn memory_text_session(policy: Option<u64>) -> (Self, Receiver<HostClientEvent>) {
        let (tx, _peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let out = Arc::new(Mutex::new(DesktopOutbound {
            host_control: true, clipboard_policy: policy, ..Default::default()
        }));
        client.active_session_id.store(1, Ordering::SeqCst);
        *client.active.lock() = Some(ActiveSessionHandle {
            dial: Arc::new(Dial {
                transport: client.transport(),
                record: PairedHostRecord {
                    host_id: "host".into(), host_name: "host".into(), address: String::new(),
                    port: 0, cert_fingerprint: String::new(), auth_token: String::new(),
                    clipboard_enabled: true, selected_display_id: None, client_id: None,
                },
                client_id: "client".into(), client_name: "client".into(),
                wake_interfaces: Vec::new(),
                power_capable: None,
            }),
            ending: Default::default(),
            input_times: Default::default(), outbound: out.clone(),
            outbound_notify: Default::default(), cancel_tx: mpsc::unbounded_channel().0,
        });
        (client, events)
    }

    pub(crate) fn memory_welcome(&self, enabled: bool, epoch: Option<u64>) {
        let active = self.active.lock();
        let mut out = active.as_ref().unwrap().outbound.lock();
        out.host_control = enabled;
        out.text_control = TextControl::welcome(enabled, epoch);
    }

    pub(crate) fn memory_receive(&self, msg: MessageBody) {
        let id = self.active_session_id.load(Ordering::SeqCst);
        let active = self.active.lock();
        let mut out = active.as_ref().unwrap().outbound.lock();
        let event = match msg {
            MessageBody::ControlState(state) => out.control_event(id, state),
            MessageBody::ClipboardUpdate(update) => HostClientEvent::ClipboardUpdate(id, out.arrived(), update),
            MessageBody::ClipboardAck(ack) => HostClientEvent::ClipboardAck(id, ack),
            _ => unreachable!(),
        };
        self.event_tx.try_send(event).unwrap();
    }

    /// Hands one frame to the writer and leaves the rest queued.
    pub(crate) fn memory_take(&self) -> Option<MessageBody> {
        let active = self.active.lock();
        let msg = active.as_ref().unwrap().outbound.lock().pop();
        msg.map(|m| m.body)
    }

    pub(crate) fn memory_sent(&self) -> Vec<MessageBody> {
        let active = self.active.lock();
        let mut out = active.as_ref().unwrap().outbound.lock();
        std::iter::from_fn(|| out.pop().map(|m| m.body)).collect()
    }
}

/// Drive the reader and the UI in a chosen order. No connection, owner file,
/// runtime or native clipboard: the only writes are to this vector.
#[cfg(deskpane_isolated_tests)]
#[test]
fn received_text_cannot_borrow_a_later_grant() {
    NativeBridge::isolate_test_process();
    use crate::model::clipboard::ClipboardSyncController;

    for policy in [Some(1), None] {
        let (client, events) = HostSessionClient::memory_text_session(policy);
        let out = client.active.lock().as_ref().unwrap().outbound.clone();
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        let mut board = Vec::new();
        let receive = |seq: u64| {
            let arrived = out.lock().arrived();
            let update = ClipboardUpdate {
                update_id: seq.to_string(), source_device_id: "host".into(),
                host_seq: policy.map(|_| seq), text: format!("copy-{seq}"),
            };
            client.event_tx.try_send(HostClientEvent::ClipboardUpdate(1, arrived, update)).unwrap();
            arrived
        };
        // Model a negotiated session. A current confirmation may precede
        // acquisition of the UI lease, but has to follow the new permission.
        out.lock().text_control = TextControl::Confirmed(1);
        let mut epoch = 1;
        let mut control = |active| {
            let mut q = out.lock();
            if active { epoch += 1; }
            q.host_control(&WireControlState {
                text_control_epoch: Some(if active { epoch } else { 0 }), active, reason: "fixture".into(),
            });
            if active {
                assert!(q.arrived().text_generation.is_none());
                q.push_from_ui(WireMessage::v1(MessageBody::ControlState(WireControlState {
                    text_control_epoch: None, active: true, reason: "ready".into(),
                })), Some(epoch));
                assert!(matches!(q.pop().unwrap().body, MessageBody::ControlState(s)
                    if s.active && s.text_control_epoch == Some(epoch)));
            }
        };
        let mut deliver = |grant: &TextGrant, expected: bool| {
            let HostClientEvent::ClipboardUpdate(id, arrived, update) = events.try_recv().unwrap()
                else { panic!() };
            let current = client.clipboard_still_holds(id, arrived);
            // Also try the final write independently, as if withdrawal came
            // after the initial check but before the UI refreshed its grant.
            let before = (board.len(), clip.last_confirmed_host_seq);
            if let Some(ack) = clip.handle_remote_update(&update, |text| {
                client.write_clipboard_text(id, arrived, grant, || {
                    board.push(text.to_owned());
                    Some(board.len() as i64)
                })
            }) {
                client.send(ack);
            }
            let ack = out.lock().pop();
            let seq = update.host_seq.unwrap_or(before.1);
            assert_eq!(
                (current, board.len() - before.0, clip.last_confirmed_host_seq, ack.is_some()),
                (expected, usize::from(expected), if expected { seq } else { before.1 }, expected),
                "precheck, writes, confirmed sequence, ACK for {} under {policy:?}", update.update_id,
            );
            if expected {
                assert_eq!(board.last(), Some(&update.text));
                assert_eq!(ack, Some(WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
                    update_id: update.update_id, host_seq: seq, applied: true, reason: None,
                }))));
            }
        };

        // A withdrawal counts even before the first UI grant. With no
        // withdrawal the first copy of the current permission still works.
        let early = out.lock().arrived();
        assert!(client.clipboard_still_holds(1, early));
        control(false);
        control(true);
        receive(1);
        let first = client.grant_clipboard_text().unwrap();
        assert!(!client.clipboard_still_holds(1, early));
        assert_eq!(client.write_clipboard_text(1, early, &first, || panic!("expired before grant")), None);
        deliver(&first, true);
        let old = receive(2);
        assert!(client.clipboard_still_holds(1, old));
        control(false);
        assert!(!first.is_live());
        receive(3); // During the pause.
        control(true);
        receive(4); // Fresh Host text can precede the UI's refresh.
        client.withdraw_clipboard_text();
        let next = client.grant_clipboard_text().unwrap();
        assert_eq!((old.policy, old.turn), (policy, Some(0)));
        deliver(&next, false);
        deliver(&next, false);
        deliver(&next, true);
        receive(5);
        deliver(&next, true);

        receive(6);
        client.withdraw_clipboard_text();
        receive(7); // Locally paused.
        let replacement = client.grant_clipboard_text().unwrap();
        deliver(&replacement, false);
        deliver(&replacement, false);
        receive(8);
        let renewed = client.grant_clipboard_text().unwrap();
        deliver(&renewed, false);
        receive(9);
        assert!(client.send_clipboard_text(&renewed, text("pending")));
        let current = client.cancel_pending_text(&renewed, "pending").unwrap();
        deliver(&current, false);
        receive(10);
        deliver(&current, true);
        receive(11);
        client.active_session_id.store(2, Ordering::SeqCst);
        deliver(&current, false);
    }
}

#[tokio::test]
async fn text_from_before_the_host_ended_control_never_leaves() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(20), async {
        for reason in ["paused", "display_changed"] {
            let mut link = Link::new().await;
            let old = text_grant(&link.client).await;
            assert!(link.client.send_clipboard_text(&old, text("first")));
            assert_eq!(link.texts().await, ["first"]);

            link.host_says(false, reason).await;
            assert!(!old.is_live());
            assert!(!link.client.send_clipboard_text(&old, text("late")));
            link.client.send(text("without a grant"));
            assert!(link.client.grant_clipboard_text().is_none(), "nothing to grant yet");
            assert_eq!(link.texts().await, [""; 0]);

            // The Host waits for this side to confirm control of new displays.
            if reason == "display_changed" {
                link.client.send(control(false, "signal_lost"));
                assert!(link.client.grant_clipboard_text().is_none());
                link.client.send(control(true, "ready"));
            } else {
                link.client.send(control(true, "ready"));
                assert!(link.client.grant_clipboard_text().is_none(), "only the Host can return it");
                link.host_says(true, "resumed").await;
                // This pipe deliberately has no epoch negotiation. Even a
                // new active is insufficient until a fresh connection.
                link.client.send(control(true, "ready"));
                assert!(link.client.grant_clipboard_text().is_none());
                assert_eq!(link.texts().await, [""; 0]);
                link.client.disconnect();
                link = Link::new().await;
            }
            assert!(!link.client.send_clipboard_text(&old, text("later")));
            let new = link.client.grant_clipboard_text().unwrap();
            assert!(!link.client.send_clipboard_text(&old, text("latest")));
            assert!(link.client.send_clipboard_text(&new, text("new")));
            assert_eq!(link.texts().await, ["new"]);
            assert!(new.is_live() && !old.is_live());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn queued_text_does_not_outlive_its_grant() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut link = Link::new().await;
        let old = text_grant(&link.client).await;
        // A long message fills the pipe, so the text waits behind it.
        link.client.send(ack("long", 8000));
        let mut first = [0];
        link.peer.read_exact(&mut first).await.unwrap();
        assert!(link.client.send_clipboard_text(&old, text("queued")));
        assert!(link.client.withdraw_clipboard_text());
        assert!(!link.client.withdraw_clipboard_text(), "said once");
        let new = link.client.grant_clipboard_text().unwrap();
        assert!(link.client.send_clipboard_text(&new, text("new")));
        let mut peer = (&first[..]).chain(&mut link.peer);
        let MessageBody::ClipboardAck(long) = read_message(&mut peer).await.unwrap().unwrap().body
        else {
            panic!()
        };
        assert_eq!(long.update_id, "long");
        assert_eq!(link.texts().await, ["new"]);

        // Another session does not honor it either.
        link.client.disconnect();
        assert!(!new.is_live());
        assert!(link.client.grant_clipboard_text().is_none());
    })
    .await
    .unwrap();
}

/// Turning sync off ends the grant for good. Turning it on again counts only
/// if the Host will hear of it.
#[test]
fn sync_has_to_be_turned_on_on_the_wire() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let toggle = |enabled| {
        WireMessage::v1(MessageBody::ClipboardToggle(deskpane_protocol::ClipboardToggle { enabled }))
    };
    let mut out = DesktopOutbound { host_control: true, ..Default::default() };
    let old = out.grant_text().unwrap();
    assert!(out.push_text(&old, text("queued")));
    out.push(toggle(false));
    assert_eq!(out.pop(), Some(toggle(false)), "without the text");
    assert!(out.grant_text().is_none());

    let filler = || WireMessage::v1(MessageBody::Ping(Ping { seq: 1, sent_at_ms: 0 }));
    while out.queue.len() < deskpane_protocol::MAX_OUTBOUND_QUEUE_LEN {
        out.push(filler());
    }
    out.push(toggle(true));
    assert!(out.grant_text().is_none(), "the message was dropped");
    out.host_policy(2);
    assert_eq!(out.clipboard_policy, Some(0), "no room for the echo");
    while let Some(message) = out.pop() {
        assert_eq!(message, filler());
    }
    out.host_policy(3);
    assert!(matches!(out.pop().unwrap().body, MessageBody::ClipboardPolicy { generation: 3 }));

    // The same for a click that takes control of new displays.
    out.push(toggle(true));
    out.host_control(&WireControlState { text_control_epoch: None, active: false, reason: "display_changed".into() });
    while out.queue.len() < deskpane_protocol::MAX_OUTBOUND_QUEUE_LEN {
        out.push(filler());
    }
    out.push(control(true, "user_toggle"));
    let new = out.grant_text();
    let heard = std::iter::from_fn(|| out.pop()).any(|m| m == control(true, "user_toggle"));
    assert_eq!(new.is_some(), heard);
    out.push(control(true, "user_toggle"));
    out.push(toggle(true));
    let new = out.grant_text().unwrap();
    assert!(!out.push_text(&old, text("old")));
    assert!(out.push_text(&new, text("new")));
}

#[tokio::test]
async fn a_legacy_host_gets_no_policy_messages() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(5), async {
        let (tx, peers) = async_channel::unbounded();
        let (client, _events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let mut peer = connect(&client, &peers, "legacy", false).await;
        let grant = client.grant_clipboard_text().unwrap();
        assert!(client.send_clipboard_text(&grant, text("legacy")));
        assert_eq!(read_message(&mut peer).await.unwrap(), Some(text("legacy")));
    }).await.unwrap();
}

/// Even text that somehow stayed in the queue does not get past its end.
#[test]
fn taking_from_the_queue_checks_the_grant() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let mut out = DesktopOutbound { host_control: true, ..Default::default() };
    let grant = out.grant_text().unwrap();
    assert!(out.push_text(&grant, text("queued")));
    out.text_grant = None;
    assert_eq!(out.pop(), None);
    assert!(out.text_withdrawn);
    #[cfg(deskpane_isolated_tests)]
    file_submission_order();
}

#[tokio::test]
async fn clipboard_withdrawal_and_a_dispatched_write() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    let link = Link::new().await;
    let client = &link.client;
    let id = client.active_session_id.load(Ordering::SeqCst);
    let old = text_grant(client).await;
    let outbound = client.active.lock().as_ref().unwrap().outbound.clone();
    let before = outbound.lock().arrived();
    let (entered, started) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let limit = Duration::from_secs(5);
    std::thread::scope(|scope| {
        let grant = &old;
        let writer = scope.spawn(move || {
            client.write_clipboard_text(id, before, grant, || {
                entered.send(()).unwrap();
                resume.recv_timeout(limit).unwrap();
                Some(41)
            })
        });
        started.recv_timeout(limit).unwrap();
        // An operation already started can finish. Windows lets the reader
        // invalidate the channel while the callback is still waiting.
        #[cfg(windows)]
        {
            outbound.try_lock().expect("blocked during dispatch").host_policy(0);
            assert!(!old.is_live());
        }
        #[cfg(not(windows))]
        assert!(outbound.try_lock().is_none());
        release.send(()).unwrap();
        #[cfg(not(windows))]
        outbound.lock().host_policy(0);
        assert_eq!(writer.join().unwrap(), Some(41));
    });
    assert!(!old.is_live());
    assert!(client.grant_clipboard_text().is_none());
    let rejected = || panic!("a stale write reached the native clipboard");
    assert_eq!(client.write_clipboard_text(id, before, &old, rejected), None);
    outbound.lock().host_policy(2);
    let new = client.grant_clipboard_text().unwrap();
    let after = outbound.lock().arrived();
    assert_eq!(client.write_clipboard_text(id, before, &new, rejected), None);
    assert_eq!(client.write_clipboard_text(id, after, &old, rejected), None);
    assert_eq!(client.write_clipboard_text(id, after, &new, || Some(42)), Some(42));
}

#[tokio::test]
async fn a_policy_change_waiting_behind_a_write_retires_unsent_text() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut link = Link::new().await;
        let old = text_grant(&link.client).await;
        link.client.send(ack("long", 8000));
        let mut first = [0];
        link.peer.read_exact(&mut first).await.unwrap();
        assert!(link.client.send_clipboard_text(&old, text("queued")));
        let changed = WireMessage::v1(MessageBody::ClipboardPolicy { generation: 3 });
        write_message(&mut link.peer, &changed).await.unwrap();
        let mut peer = (&first[..]).chain(&mut link.peer);
        assert_eq!(read_message(&mut peer).await.unwrap(), Some(ack("long", 8000)));
        assert_eq!(read_message(&mut peer).await.unwrap(), Some(changed));
        assert!(!old.is_live());
        assert!(link.client.withdraw_clipboard_text());
        assert_eq!(link.texts().await, [""; 0]);
    }).await.unwrap();
}

/// Exercise the same grant and offer section as Basis::try_submit, without
/// a filesystem claim or a connection. Only this fake poll waits on a barrier.
#[cfg(deskpane_isolated_tests)]
fn file_submission_order() {
    use crate::model::{clipboard_owner::Attempt, file_clipboard::{Basis, FileGrant, FileSource}};
    use std::{io, pin::Pin, sync::mpsc, task::{Context, Poll, Waker}};
    use tokio::io::AsyncWrite;

    struct Sink {
        bytes: Vec<u8>,
        polls: usize,
        trace: Arc<Mutex<Vec<&'static str>>>,
        pending: bool,
        entered: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }
    impl AsyncWrite for Sink {
        fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
            self.trace.lock().push("write entry");
            self.polls += 1;
            if let Some((entered, release)) = self.entered.take() {
                entered.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            if std::mem::take(&mut self.pending) {
                return Poll::Pending;
            }
            self.bytes.push(bytes[0]);
            Poll::Ready(Ok(1))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            unreachable!()
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            unreachable!()
        }
    }

    fn wait_for_close(handle: &FileGrant) {
        let start = Instant::now();
        while !handle.closing() {
            assert!(start.elapsed() < Duration::from_secs(2), "cancellation did not start");
            std::thread::yield_now();
        }
        // The closer is now committed to closing, but the active poll
        // must return before the source can finish dropping its sender.
        assert!(handle.has_changed().is_ok());
    }

    for prefix in [0, 10] {
        for cancel_grant in [true, false] {
            for order in ["cancel first", "submit first", "pending", "before entry"] {
                let mut grant = Some(FileSource::new());
                let mut offer = Some(FileSource::new());
                let original = grant.as_ref().unwrap().subscribe();
                let offered = offer.as_ref().unwrap().subscribe();
                let cancel = if cancel_grant { &mut grant } else { &mut offer };
                let (entered, wait) = mpsc::channel();
                let (release, resume) = mpsc::channel();
                let first = order == "submit first";
                let before = order == "before entry";
                let trace = Arc::new(Mutex::new(Vec::new()));
                let (checked, ready) = mpsc::channel();
                let (go, proceed) = mpsc::channel();
                let proceed = Mutex::new(proceed);
                let mut sink = Sink {
                    bytes: vec![0; prefix],
                    polls: 0,
                    trace: trace.clone(),
                    pending: order == "pending",
                    entered: first.then_some((entered, resume)),
                };
                let submit = |sink: &mut Sink| {
                    Basis::submit_held(&original, &offered, || {
                        if before {
                            checked.send(()).unwrap();
                            proceed.lock().recv_timeout(Duration::from_secs(2)).unwrap();
                        }
                        let result = Pin::new(sink).poll_write(&mut Context::from_waker(Waker::noop()), b"ab");
                        trace.lock().push("write return");
                        result
                    })
                };
                // The earlier eligibility check succeeded for both channels.
                assert!(original.has_changed().is_ok() && offered.has_changed().is_ok());
                if first || before {
                    std::thread::scope(|scope| {
                        let worker = scope.spawn(|| {
                            assert!(matches!(submit(&mut sink), Ok(Poll::Ready(Ok(1)))));
                        });
                        let (reached, resume) = if before { (ready, go) } else { (wait, release) };
                        reached.recv_timeout(Duration::from_secs(2)).unwrap();
                        // Never wait for cancellation to finish from inside the poll.
                        let closer = scope.spawn(|| {
                            trace.lock().push("cancel started");
                            *cancel = None;
                            trace.lock().push("cancel completed");
                        });
                        wait_for_close(if cancel_grant { &original } else { &offered });
                        resume.send(()).unwrap();
                        worker.join().unwrap();
                        closer.join().unwrap();
                    });
                } else {
                    if order == "pending" {
                        assert!(matches!(submit(&mut sink), Ok(Poll::Pending)));
                        // Both permits are already available for another poll.
                        Basis::submit_held(&original, &offered, || ()).unwrap();
                    }
                    trace.lock().push("cancel started");
                    *cancel = None;
                    trace.lock().push("cancel completed");
                }
                assert!(matches!(submit(&mut sink), Err(Attempt::Lost)),
                    "{order}, grant={cancel_grant}");
                assert_eq!(sink.polls, usize::from(order != "cancel first"));
                assert_eq!(sink.bytes.len(), prefix + usize::from(first || before));
                let expected: &[&str] = match order {
                    "cancel first" => &["cancel started", "cancel completed"],
                    "before entry" => &["cancel started", "write entry", "write return", "cancel completed"],
                    "submit first" => &["write entry", "cancel started", "write return", "cancel completed"],
                    "pending" => &["write entry", "write return", "cancel started", "cancel completed"],
                    _ => unreachable!(),
                };
                assert_eq!(&*trace.lock(), expected, "{order}, grant={cancel_grant}, prefix={prefix}");
                // A new lifetime is usable independently of a stale handle.
                *cancel = Some(FileSource::new());
                assert!(submit(&mut sink).is_err());
                let current = grant.as_ref().unwrap().subscribe();
                let next = offer.as_ref().unwrap().subscribe();
                Basis::submit_held(&current, &next, || ()).unwrap();
            }
        }
    }

    // A nested submission cannot bypass exclusivity. A source dropped by
    // the active call itself need not wait for its own stack to unwind.
    let grant = FileSource::new();
    let offer = FileSource::new();
    let (g, o) = (grant.subscribe(), offer.subscribe());
    Basis::submit_held(&g, &o, || {
        assert!(matches!(Basis::submit_held(&g, &o, || ()), Err(Attempt::Busy)));
        drop(grant);
        assert!(matches!(Basis::submit_held(&g, &o, || ()), Err(Attempt::Lost)));
    }).unwrap();

    // Both cancellations can wait independently for the same call. Each
    // watcher gets a notification when its source has finished.
    struct Notified(AtomicBool);
    impl std::task::Wake for Notified {
        fn wake(self: Arc<Self>) { self.0.store(true, Ordering::Release); }
    }
    let grant = FileSource::new();
    let offer = FileSource::new();
    let (g, o) = (grant.subscribe(), offer.subscribe());
    let (mut a, mut b) = (g.signal.clone(), o.signal.clone());
    let (mut grant_end, mut offer_end) = (std::pin::pin!(a.changed()), std::pin::pin!(b.changed()));
    let notified = || Arc::new(Notified(AtomicBool::new(false)));
    let (left, right) = (notified(), notified());
    let (wa, wb) = (Waker::from(left.clone()), Waker::from(right.clone()));
    assert!(grant_end.as_mut().poll(&mut Context::from_waker(&wa)).is_pending());
    assert!(offer_end.as_mut().poll(&mut Context::from_waker(&wb)).is_pending());
    std::thread::scope(|scope| {
        Basis::submit_held(&g, &o, || {
            scope.spawn(move || drop(grant));
            scope.spawn(move || drop(offer));
            wait_for_close(&g);
            wait_for_close(&o);
        }).unwrap();
    });
    assert!(left.0.load(Ordering::Acquire) && right.0.load(Ordering::Acquire));
    assert!(matches!(grant_end.as_mut().poll(&mut Context::from_waker(&wa)), Poll::Ready(Err(_))));
    assert!(matches!(offer_end.as_mut().poll(&mut Context::from_waker(&wb)), Poll::Ready(Err(_))));
}

#[test]
fn mixed_control_lock_preserves_other_formats_but_never_carries_text() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    for enabled in [false, true] {
        let mut out = DesktopOutbound {
            host_control: enabled, text_control: TextControl::welcome(enabled, None),
            other_formats: true, clipboard_policy: Some(1), ..Default::default()
        };
        if enabled {
            let old = out.grant_text().unwrap();
            assert!(out.push_text(&old, text("queued")));
            out.host_control(&WireControlState {
                active: false, reason: "host_paused".into(), text_control_epoch: None,
            });
            assert!(!old.is_live());
        }
        out.host_control(&WireControlState {
            active: true, reason: "ready".into(), text_control_epoch: None,
        });
        out.push_from_ui(control(true, "ready"), Some(9));
        assert_eq!(out.pop(), Some(control(true, "ready")));
        assert!(out.confirm(out.revision, true).is_some());
        assert!(out.grant_text().is_none());
        let shared = out.grant_lease().unwrap();
        assert!(!out.push_text(&shared, text("private")));
        assert!(out.arrived().text_generation.is_none());
        assert!(out.pop().is_none());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_native_text_permission_tracks_transport_before_ui_refresh() {
    let mut out = DesktopOutbound {
        host_control: true, clipboard_policy: Some(1), other_formats: true, ..Default::default()
    };
    let original = out.grant_text().unwrap();
    let native = original.linux_text_permission(out.text_access(&original));
    assert!(native.has_changed().is_ok());
    assert!(out.host_policy(2));
    assert!(native.has_changed().is_err());
    let fresh = out.grant_text().unwrap();
    assert!(fresh.linux_text_permission(out.text_access(&fresh)).has_changed().is_ok());
    assert!(native.has_changed().is_err());

    out.end_text();
    out.text_control = TextControl::Locked;
    let shared = out.grant_lease().unwrap();
    assert!(shared.is_live());
    assert!(shared.linux_text_permission(out.text_access(&shared)).has_changed().is_err());
}
