use deskpane_gpui::{
    model::store::{PairedHostRecord, PairingStore},
    transport::{
        HostClientEvent, HostSessionClient, HostTransport, IrohTransport, TransportTarget,
    },
};
use deskpane_iroh::{
    ALPN_V2, Endpoint, EndpointAddr, EndpointTicket, RelayMode, SecretKey, device_id,
    iroh::endpoint::presets,
    parse_ticket,
};
use deskpane_protocol::{MessageBody, read_message};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};

fn record(addr: EndpointAddr) -> PairedHostRecord {
    PairedHostRecord {
        host_id: device_id(addr.id),
        host_name: "Test".into(),
        port: 0,
        cert_fingerprint: addr.id.to_string(),
        address: format!("iroh:{}", EndpointTicket::new(addr)),
        auth_token: "fixture".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    }
}

fn target(record: &PairedHostRecord) -> TransportTarget {
    TransportTarget::new(&record.address, 0, Some(record.cert_fingerprint.clone()))
}

async fn listener(key: SecretKey, mode: RelayMode) -> Endpoint {
    deskpane_iroh::confine(
        Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(vec![ALPN_V2.to_vec()]),
        mode,
        0,
    )
    .unwrap()
    .bind()
    .await
    .unwrap()
}

fn socket(ep: &Endpoint) -> std::net::SocketAddr {
    let port = ep
        .bound_sockets()
        .into_iter()
        .find(|a| a.is_ipv4())
        .unwrap()
        .port();
    ([127, 0, 0, 1], port).into()
}

// These deadlines measure QUIC. Creating a new device key includes a
// synchronous flush and, on Windows, protecting it with DPAPI.
fn session(dir: &tempfile::TempDir) -> (HostSessionClient, async_channel::Receiver<HostClientEvent>) {
    let key = dir.path().join("client.key");
    deskpane_iroh::load_secret(&key).unwrap();
    HostSessionClient::new(Arc::new(IrohTransport::new(key)))
}

#[tokio::test]
async fn simultaneous_cached_paths_without_discovery_send_just_one_hello() {
    let key = SecretKey::generate();
    let a = listener(key.clone(), RelayMode::Disabled).await;
    let b = listener(key, RelayMode::Disabled).await;
    let peer = record(
        EndpointAddr::new(a.id())
            .with_ip_addr(socket(&a))
            .with_ip_addr(socket(&b)),
    );
    let dir = tempfile::tempdir().unwrap();
    let (client, _events) = session(&dir);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = tokio::task::JoinSet::new();
    for ep in [a, b] {
        let tx = tx.clone();
        tasks.spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let Ok(c) = incoming.await else { continue };
                while let Ok((send, mut recv)) = c.accept_bi().await {
                    if let Ok(Some(msg)) = read_message(&mut recv).await {
                        assert!(matches!(msg.body, MessageBody::Hello(_)));
                        tx.send(()).unwrap();
                    }
                    drop(send);
                }
            }
        });
    }
    client.connect(peer, "legacy".into(), "Test".into());
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(Duration::from_millis(500), rx.recv())
            .await
            .is_err()
    );
    client.disconnect();
}

#[tokio::test]
async fn unreachable_direct_uses_local_trusted_relay() {
    use iroh_relay::server::{RelayConfig, Server, ServerConfig};
    let mut relay_config = RelayConfig::new(([127, 0, 0, 1], 0));
    relay_config.key_cache_capacity = Some(128);
    let mut config = ServerConfig::default();
    config.relay = Some(relay_config);
    let relay = Server::spawn(config).await.unwrap();
    let url: deskpane_iroh::RelayUrl = format!("http://{}", relay.http_addr().unwrap())
        .parse()
        .unwrap();
    let host = listener(SecretKey::generate(), RelayMode::custom([url.clone()])).await;
    timeout(Duration::from_secs(8), host.online())
        .await
        .unwrap();
    let peer = record(
        EndpointAddr::new(host.id())
            .with_relay_url(url)
            .with_ip_addr(([127, 0, 0, 1], 1).into()),
    );
    let dir = tempfile::tempdir().unwrap();
    let transport = IrohTransport::new(dir.path().join("client.key"));
    let accept = async { host.accept().await.unwrap().await.unwrap() };
    let target = target(&peer);
    let (result, server) = timeout(Duration::from_secs(12), async {
        tokio::join!(transport.connect(&target), accept)
    })
    .await
    .unwrap();
    let connected = result.unwrap();
    let conn = connected.iroh_connection.as_ref().unwrap();
    assert_eq!(conn.remote_id(), host.id());
    assert!(conn.paths().iter().any(|p| p.is_relay()));
    drop(connected);
    drop(server);
    host.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn pin_mismatch_never_reaches_the_advertised_listener() {
    let host = listener(SecretKey::generate(), RelayMode::Disabled).await;
    let mut peer = record(EndpointAddr::new(host.id()).with_ip_addr(socket(&host)));
    peer.cert_fingerprint = SecretKey::generate().public().to_string();
    let dir = tempfile::tempdir().unwrap();
    let transport = IrohTransport::new(dir.path().join("client.key"));
    assert!(transport.connect(&target(&peer)).await.is_err());
    assert!(
        timeout(Duration::from_millis(200), host.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn disconnect_cancels_pending_quic_before_hello() {
    let host = listener(SecretKey::generate(), RelayMode::Disabled).await;
    let peer = record(EndpointAddr::new(host.id()).with_ip_addr(socket(&host)));
    let dir = tempfile::tempdir().unwrap();
    let (client, events) = session(&dir);
    client.connect(peer, "legacy".into(), "Test".into());
    assert!(matches!(
        events.recv().await.unwrap(),
        HostClientEvent::Connecting { .. }
    ));
    let incoming = timeout(Duration::from_secs(4), host.accept())
        .await
        .unwrap()
        .unwrap();
    client.disconnect();
    let got_stream = timeout(Duration::from_millis(800), async {
        let conn = incoming.await.ok()?;
        conn.accept_bi().await.ok()
    })
    .await;
    assert!(!matches!(got_stream, Ok(Some(_))));
    assert!(events.is_empty());
}

#[tokio::test]
#[ignore = "needs a multicast-enabled interface"]
async fn stale_ticket_recovers_through_discovery_and_refreshes_after_authentication() {
    use deskpane_host::{
        config::{HostStore, PairedClient},
        desktop::mock::MockDesktopBackend,
        iroh_server::IrohServer,
        session::HostRuntime,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    std::fs::write(path.join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let store = HostStore::new(path).unwrap();
    let key = path.join("client.key");
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: device_id(deskpane_iroh::load_secret(&key).unwrap().public()),
        client_name: "Test".into(),
        auth_token: "fixture".into(),
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        file_transfer_enabled: false,
        clipboard_enabled: false,
        paired_at_unix: 0,
    });
    store.save_state(&state).unwrap();
    let runtime = Arc::new(HostRuntime::new(
        store,
        state,
        Arc::new(MockDesktopBackend::default()),
        None,
    ));
    let host = IrohServer::start_with_default_port(runtime, 0)
        .await
        .unwrap()
        .unwrap();
    let live = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(ticket) = host.status().ticket {
                let a = parse_ticket(&ticket).unwrap();
                if let Some(sa) = a.ip_addrs().find(|sa| sa.is_ipv4()) {
                    break (a.id, *sa);
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let mut stale = live.1;
    stale.set_port(1);
    let mut peer = record(EndpointAddr::new(live.0).with_ip_addr(stale));
    let pairs = PairingStore::new(path.join("pairs.json"));
    pairs.upsert_host(peer.clone(), &pairs.load()).unwrap();
    let (client, events) = HostSessionClient::new(Arc::new(IrohTransport::new(key)));
    client.connect(peer.clone(), "legacy".into(), "Test".into());
    assert!(matches!(
        events.recv().await.unwrap(),
        HostClientEvent::Connecting { .. }
    ));
    let event = timeout(Duration::from_secs(14), events.recv())
        .await
        .unwrap()
        .unwrap();
    let HostClientEvent::Connected {
        routes: Some(routes),
        ..
    } = event
    else {
        panic!("expected authenticated route refresh")
    };
    assert!(routes.apply(&pairs, &mut peer).unwrap());
    let saved = pairs.load().hosts.remove(0);
    let addr = parse_ticket(saved.address.strip_prefix("iroh:").unwrap()).unwrap();
    assert!(addr.ip_addrs().any(|sa| *sa == live.1));
    assert!(!addr.ip_addrs().any(|sa| *sa == stale));
    assert!(saved.auth_token == peer.auth_token && saved.host_id == peer.host_id);
    client.disconnect();
    host.shutdown().await;
}
