//! Only loopback addresses and streams in memory.
use super::*;
use crate::{
    config::{HostStore, PairedClient},
    desktop::mock::MockDesktopBackend,
};
use deskpane_protocol::{
    read_message, write_message, Capabilities, Hello, MessageBody, PairRequest, WireMessage,
};
use std::time::Duration;
use tokio::{
    io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::TcpStream,
    time::{sleep, timeout, Instant},
};

struct Desk {
    _dir: tempfile::TempDir,
    identity: TlsIdentity,
    runtime: Arc<HostRuntime>,
    arrivals: Arrivals,
}

impl Desk {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let identity = store.load_or_generate_tls("localhost").unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients.push(PairedClient {
            kind: Default::default(),
            client_id: "paired".into(),
            client_name: "Paired".into(),
            auth_token: "token".into(),
            clipboard_enabled: false,
            file_transfer_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let runtime = Arc::new(HostRuntime::new(store, state, desktop, false, None));
        Self { _dir: dir, identity, runtime, arrivals: Arrivals::default() }
    }

    /// Like an accepted connection, but in memory. The clock can be paused.
    fn arrive(&self) -> (DuplexStream, tokio::task::JoinHandle<()>) {
        let (near, far) = duplex(1 << 16);
        let (arrival, closed) = self.arrivals.enter([127, 0, 0, 1].into()).unwrap();
        let acceptor = build_tls_acceptor(&self.identity).unwrap();
        let work = serve(far, acceptor, self.runtime.clone(), arrival);
        let task = tokio::spawn(async move {
            tokio::select! { biased; () = closed => (), () = work => () }
        });
        (near, task)
    }

    async fn secure<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: S,
    ) -> tokio_rustls::client::TlsStream<S> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.identity.cert_der.clone().into()).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(tls_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect("localhost".try_into().unwrap(), stream)
            .await
            .unwrap()
    }
}

/// The device signs in, and the Host lets it in.
async fn sign_in<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S) {
    let hello = WireMessage::v1(MessageBody::Hello(Hello {
        client_id: "paired".into(),
        client_name: "Paired".into(),
        auth_token: "token".into(),
        capabilities: Capabilities::default(),
        session: None,
    }));
    write_message(stream, &hello).await.unwrap();
    let answer = read_message(stream).await.unwrap().unwrap().body;
    assert!(matches!(answer, MessageBody::Welcome(_)), "{answer:?}");
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_says_nothing_gives_its_place_back() {
    let desk = Desk::new();
    let (silent, task) = desk.arrive();
    let start = Instant::now();
    assert_eq!(desk.arrivals.len(), 1);
    task.await.unwrap();
    assert_eq!(start.elapsed().as_secs(), 10);
    assert_eq!(desk.arrivals.len(), 0);
    drop(silent);

    // The same after the handshake.
    let (stream, task) = desk.arrive();
    let mut stream = desk.secure(stream).await;
    let start = Instant::now();
    task.await.unwrap();
    assert_eq!(start.elapsed().as_secs(), 10);
    assert_eq!(desk.arrivals.len(), 0);
    let end = read_message(&mut stream).await;
    assert!(!matches!(end, Ok(Some(_))), "{end:?}");
}

/// Three seconds for every flight, in both directions.
#[tokio::test(start_paused = true)]
async fn a_slow_network_has_the_time_to_sign_in_and_stays() {
    let desk = Desk::new();
    let (far, task) = desk.arrive();
    let (near, relay) = duplex(1 << 16);
    let ((mut far_read, mut far_write), (mut read, mut write)) =
        (tokio::io::split(far), tokio::io::split(relay));
    let slow = async |from: &mut (dyn AsyncRead + Send + Unpin), to: &mut (dyn AsyncWrite + Send + Unpin)| {
        let mut data = vec![0; 1 << 16];
        while let Ok(n @ 1..) = from.read(&mut data).await {
            sleep(Duration::from_secs(3)).await;
            if to.write_all(&data[..n]).await.is_err() {
                return;
            }
        }
    };
    let work = async {
        let mut stream = desk.secure(near).await;
        assert_eq!(desk.arrivals.len(), 1);
        sign_in(&mut stream).await;
        assert_eq!(desk.arrivals.len(), 0);
        // None of the limits is left. A terminal can be open for hours.
        assert!(!task.is_finished());
        stream
    };
    tokio::select! {
        _ = work => (),
        _ = async { tokio::join!(slow(&mut read, &mut far_write), slow(&mut far_read, &mut write)) } => {
            panic!("the connection ended")
        }
    }
}

/// The Host takes minutes to finish the pairing, while others keep coming.
#[tokio::test(start_paused = true)]
async fn a_pairing_under_way_is_neither_cut_off_nor_replaced() {
    let desk = Desk::new();
    let code = desk.runtime.start_pairing_window(None, crate::pairing::CODE_TTL).await;
    let (tx, redeemed) = oneshot::channel();
    *desk.runtime.saves.redeemed.lock().unwrap() = Some(tx);
    let (stream, _task) = desk.arrive();
    let mut stream = desk.secure(stream).await;
    let request = MessageBody::PairRequest(PairRequest {
        client_id: "new".into(),
        client_name: "New".into(),
        pairing_code: code,
    });
    write_message(&mut stream, &WireMessage::v1(request)).await.unwrap();
    let resume = redeemed.await.unwrap();
    let crowd: Vec<_> = (0..200).map(|_| desk.arrive()).collect();
    sleep(Duration::from_secs(300)).await;
    drop(crowd);
    resume.send(()).unwrap();
    let answer = read_message(&mut stream).await.unwrap().unwrap().body;
    assert!(matches!(answer, MessageBody::PairResponse(answer) if answer.approved));
}

/// Real connections. All come from the address of the paired device.
#[tokio::test]
async fn a_crowd_of_strangers_does_not_keep_a_paired_device_out() {
    timeout(Duration::from_secs(60), async {
        let desk = Desk::new();
        let server =
            start_tls_server("127.0.0.1:0", &desk.identity, desk.runtime.clone()).await.unwrap();
        let connect = || TcpStream::connect(server.local_addr);
        let mut crowd = Vec::new();
        for _ in 0..60 {
            crowd.push(connect().await.unwrap());
        }
        let mut device = desk.secure(connect().await.unwrap()).await;
        sign_in(&mut device).await;
        for _ in 0..60 {
            crowd.push(connect().await.unwrap());
        }
        // The oldest was closed, the newest still waits, and the device stays.
        assert!(!matches!(crowd[0].read(&mut [0]).await, Ok(1..)));
        let newest = crowd.last_mut().unwrap();
        assert!(timeout(Duration::from_millis(100), newest.read(&mut [0])).await.is_err());
        let ping = MessageBody::Ping(deskpane_protocol::Ping { seq: 7, sent_at_ms: 0 });
        write_message(&mut device, &WireMessage::v1(ping)).await.unwrap();
        loop {
            let body = read_message(&mut device).await.unwrap().unwrap().body;
            if matches!(body, MessageBody::Pong(pong) if pong.seq == 7) {
                break;
            }
        }
        server.shutdown().await;
    })
    .await
    .unwrap();
}
