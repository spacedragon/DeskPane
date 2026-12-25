//! A copied image is read by a future that only the session polls. While it
//! waits its turn for the state, the session must not wait behind it.
use super::*;
use deskpane_protocol::{
    read_message, write_message, ClipboardUpdate, ControlState, SessionRequest, WireMessage,
};
use tokio::{io::DuplexStream, sync::oneshot, time::timeout};

const LIMIT: Duration = Duration::from_secs(5);

/// Lets everything that can run on this single thread do so.
async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

async fn send(stream: &mut DuplexStream, body: MessageBody) {
    write_message(stream, &WireMessage::v1(body)).await.unwrap();
}

async fn next(stream: &mut DuplexStream) -> MessageBody {
    let read = timeout(LIMIT, read_message(stream)).await;
    let body = read.expect("the session is stuck").unwrap().unwrap().body;
    if let MessageBody::ClipboardPolicy { .. } = body {
        send(stream, body.clone()).await;
    }
    body
}

/// A session of a client that may share the clipboard, in control and settled.
async fn session(dir: &std::path::Path) -> (Arc<MockDesktopBackend>, Arc<HostRuntime>, DuplexStream) {
    let r = Reader::new().await;
    // A session compares the pairing with the saved one.
    let store = HostStore::new(dir).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients = r.images.runtime.state.lock().await.paired_clients.clone();
    store.save_state(&state).unwrap();
    let runtime = Arc::new(HostRuntime::new(store, state, r.board.clone(), false, None));
    let (mut stream, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(crate::session::handle_connection(server, runtime.clone()));
    let mut hello = r.images.hello.clone();
    hello.session = Some(SessionRequest::Desktop);
    hello.capabilities = Capabilities {
        clipboard_text: true,
        clipboard_image: true,
        clipboard_policy: Some(0),
        control_state: true,
        ..Default::default()
    };
    send(&mut stream, MessageBody::Hello(hello)).await;
    send(&mut stream, MessageBody::ControlState(ControlState { active: true, reason: "test".into(), text_control_epoch: None })).await;
    while !matches!(next(&mut stream).await, MessageBody::ClipboardImageState { enabled: true, .. }) {}
    settle().await;
    (r.board, runtime, stream)
}

/// Takes the state once it is free and keeps it until told otherwise, like
/// saving a setting does.
fn occupy(runtime: &Arc<HostRuntime>) -> oneshot::Sender<()> {
    let (release, wait) = oneshot::channel();
    let runtime = runtime.clone();
    tokio::spawn(async move {
        let _state = runtime.state.lock().await;
        let _ = wait.await;
    });
    release
}

#[tokio::test]
async fn a_session_never_waits_behind_its_own_image() {
    let dir = tempfile::tempdir().unwrap();
    let (board, runtime, mut stream) = session(dir.path()).await;

    // The state is always handed over in the order of asking. First the
    // session asks because of the copy, and then somebody else does.
    let first = occupy(&runtime);
    settle().await;
    board.simulate_local_clipboard_image_copy(pixel(5));
    settle().await;
    let second = occupy(&runtime);
    settle().await;
    // The session accepts the copy, and the read of it asks third.
    first.send(()).unwrap();
    settle().await;
    // Anything else that needs the state makes the session itself ask fourth.
    send(&mut stream, MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: "text".into(),
        source_device_id: "peer".into(),
        host_seq: None,
        text: "T".into(),
    })).await;
    settle().await;
    second.send(()).unwrap();

    // Everybody gets the state, and the session goes on.
    drop(timeout(LIMIT, runtime.state.lock()).await.expect("the state is never free again"));
    while !matches!(next(&mut stream).await, MessageBody::ClipboardAck(ack) if ack.update_id == "text") {}
    board.simulate_local_clipboard_image_copy(pixel(6));
    while !matches!(next(&mut stream).await, MessageBody::ClipboardImageOffer(_)) {}
}

#[tokio::test]
async fn permission_that_ends_after_its_check_still_prevents_the_read() {
    use std::{future::Future, sync::atomic::Ordering, task::Poll};
    let mut r = Reader::new().await;
    r.board.simulate_local_clipboard_image_copy(pixel(1));
    r.notice().await;
    // The session looks once and is then busy while the check completes.
    std::future::poll_fn(|cx| {
        assert!(std::pin::pin!(r.images.next()).poll(cx).is_pending());
        Poll::Ready(())
    }).await;
    settle().await;
    for enabled in [false, true] {
        r.control(enabled).await;
    }
    assert!(matches!(r.images.next().await, Event::Read(None)));
    assert_eq!(r.board.image_reads.load(Ordering::SeqCst), 0);
}
