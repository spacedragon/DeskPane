use deskpane_i18n as tr;
use std::{
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};

use deskpane_iroh::{
    ALPN, ALPN_V2, Connection, Endpoint, PREFIX, RelayMode, device_id, iroh::endpoint::presets,
    load_secret, mdns, media_transport_config, parse_ticket,
};

use super::{
    BoxFuture, ConnectedTransport, HostTransport, TlsTcpTransport, TransportError, TransportTarget,
};
use crate::model::state::TransportKind;

/// Every session gets its own QUIC connection, but connections that are open at
/// the same time share one endpoint. Two endpoints using the same key would
/// compete for this device's single slot on a relay and cut each other off.
pub struct IrohTransport {
    key_path: PathBuf,
    shared: tokio::sync::Mutex<Vec<(Vec<String>, Weak<SharedEndpoint>)>>,
}

impl IrohTransport {
    pub fn new(key_path: PathBuf) -> Self {
        Self {
            key_path,
            shared: Default::default(),
        }
    }

    async fn dial(&self, target: &TransportTarget) -> Result<ConnectedTransport, String> {
        let mut addr = parse_ticket(
            target
                .address
                .strip_prefix(PREFIX)
                .ok_or(tr::ticket_missing())?,
        ).map_err(|_| tr::invalid_ticket())?;
        // Serialized tickets cannot retain the receiving interface index. The live
        // resolver supplies scoped link-local candidates for this machine instead.
        addr.addrs.retain(|a| {
            !matches!(a, deskpane_iroh::iroh::TransportAddr::Ip(
            std::net::SocketAddr::V6(v)
        ) if v.ip().is_unicast_link_local() && v.scope_id() == 0)
        });
        let host_id = addr.id;
        if target.lan_approval {
            if target.expected_fingerprint.is_none() {
                return Err(tr::reselect_discovered().into());
            }
            addr.addrs.retain(|a| {
                matches!(a, deskpane_iroh::iroh::TransportAddr::Ip(sa)
                if deskpane_iroh::approval::nearby(sa.ip()))
            });
            if addr.addrs.is_empty() {
                return Err(tr::lan_only().into());
            }
        }
        if let Some(pin) = &target.expected_fingerprint
            && *pin != host_id.to_string()
        {
            return Err(tr::host_device_identity_changed().into());
        }
        // LAN tickets contain only IP routes. Don't wait for WAN connectivity.
        let relays: Vec<String> = addr.relay_urls().map(ToString::to_string).collect();
        let endpoint = if target.lan_approval {
            Arc::new(SharedEndpoint(self.bind(RelayMode::Disabled, false).await?))
        } else {
            let mut shared = self.shared.lock().await;
            shared.retain(|(_, endpoint)| endpoint.strong_count() != 0);
            let current = shared
                .iter()
                .find(|(key, _)| *key == relays)
                .and_then(|(_, endpoint)| endpoint.upgrade());
            match current {
                Some(endpoint) => endpoint,
                None => {
                    let mode = if relays.is_empty() {
                        RelayMode::Disabled
                    } else {
                        RelayMode::custom(addr.relay_urls().cloned())
                    };
                    let endpoint = Arc::new(SharedEndpoint(self.bind(mode, true).await?));
                    shared.push((relays, Arc::downgrade(&endpoint)));
                    endpoint
                }
            }
        };
        // Prefer ALPN v2 (control + media Uni-Streams), falling back transparently to v1 hosts.
        let conn = if target.lan_approval {
            let c = endpoint
                .0
                .connect(addr.clone(), deskpane_iroh::approval::ALPN)
                .await
                .map_err(|_| tr::direct_pairing_unavailable())?;
            if !deskpane_iroh::approval::wait_direct(&c)
                .await
                .is_ok_and(|sa| addr.ip_addrs().any(|a| *a == sa))
            {
                return Err(tr::lan_direct_unverifiable().into());
            }
            c
        } else if let Some(c) = dial_lan_first(&endpoint.0, &addr).await {
            c
        } else {
            match endpoint.0.connect(addr.clone(), ALPN_V2).await {
                Ok(c) => c,
                Err(_) => endpoint
                    .0
                    .connect(addr, ALPN)
                    .await
                    .map_err(|_| tr::network_error())?,
            }
        };
        let guard = EndpointGuard {
            endpoint,
            connection: conn.clone(),
        };
        if conn.remote_id() != host_id {
            return Err(tr::host_identity_unverified().into());
        }
        let (send, recv) = conn.open_bi().await.map_err(|_| tr::network_error())?;
        let priority = target
            .stream_priority
            .unwrap_or(deskpane_iroh::CONTROL_STREAM_PRIORITY);
        let _ = send.set_priority(priority);
        if priority == deskpane_iroh::FILE_STREAM_PRIORITY {
            deskpane_iroh::configure_file_transfer_stream(&send);
        }
        Ok(ConnectedTransport {
            stream: Box::new(tokio::io::join(recv, send)),
            transport_kind: TransportKind::Iroh,
            peer_fingerprint: conn.remote_id().to_string(),
            endpoint: Some(guard),
            iroh_connection: Some(conn),
        })
    }

    /// Binds and checks the endpoint of a test without connecting anywhere.
    #[cfg(all(test, target_os = "macos"))]
    pub async fn rehearse(&self) -> Endpoint {
        assert!(test_address().is_some());
        self.bind(RelayMode::Disabled, true).await.unwrap()
    }

    async fn bind(&self, mode: RelayMode, discover: bool) -> Result<Endpoint, String> {
        // First use can block in key protection and sync_all. Keep the shared
        // network workers available for cancellation and existing sessions.
        let path = self.key_path.clone();
        let secret = tokio::task::spawn_blocking(move || load_secret(&path))
            .await
            .map_err(|_| tr::network_error())?
            .map_err(|e| tr::local_key_read_failed(&e))?;
        let builder = Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .secret_key(secret);
        let builder = deskpane_iroh::confine(builder, mode, 0).map_err(|_| tr::network_error())?;
        #[cfg(test)]
        let (builder, discover) = match test_address() {
            Some(ip) => (
                builder.relay_mode(RelayMode::Disabled).clear_ip_transports().bind_addr((ip, 0)).unwrap(),
                false,
            ),
            None => (builder, discover),
        };
        let endpoint = builder
            .bind()
            .await
            .map_err(|_| tr::network_error())?;
        #[cfg(test)]
        if let Some(ip) = test_address() {
            let sockets = endpoint.bound_sockets();
            assert!(matches!(sockets[..], [socket] if socket.ip() == ip), "{sockets:?}");
            assert!(endpoint.address_lookup().unwrap().is_empty() && !discover);
            assert_eq!(endpoint.addr().relay_urls().count(), 0);
        }
        // The endpoint sends initial packets to known paths immediately, while this resolver
        // contributes IP hints to the same remote state. Only one connection gets a Hello.
        if discover && let Ok(service) = mdns(endpoint.id(), false) {
            endpoint
                .address_lookup()
                .map_err(|_| tr::network_error())?
                .add(service);
        }
        Ok(endpoint)
    }
}

/// The only address that a test with another computer uses, without relays or
/// discovery. Loopback stays the rule for all other tests.
#[cfg(test)]
fn test_address() -> Option<std::net::Ipv4Addr> {
    let ip = std::env::var("DESKPANE_TEST_ADDRESS").ok()?.parse().unwrap();
    assert!(std::net::Ipv4Addr::is_private(&ip) && !deskpane_iroh::loopback_only());
    Some(ip)
}

/// A ticket may list VPN or routed addresses next to the LAN one, and the first to
/// answer would carry the session. Give the LAN address a short head start.
async fn dial_lan_first(endpoint: &Endpoint, addr: &deskpane_iroh::EndpointAddr) -> Option<Connection> {
    let lan = tokio::time::timeout(
        Duration::from_millis(150),
        deskpane_iroh::pcm::preferred(addr.clone()),
    )
    .await
    .ok()??;
    tokio::time::timeout(Duration::from_millis(350), async {
        let c = endpoint.connect(lan, ALPN_V2).await.ok()?;
        if deskpane_iroh::approval::wait_direct(&c).await.is_ok() {
            return Some(c);
        }
        // Only the relay answered. Dial every address instead.
        c.close(0u32.into(), b"lan unavailable");
        None
    })
    .await
    .ok()?
}

impl HostTransport for IrohTransport {
    fn name(&self) -> &'static str {
        "QUIC"
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let wait = target.connect_timeout.max(Duration::from_secs(12));
            tokio::time::timeout(wait, self.dial(target))
                .await
                .map_err(|_| TransportError::Timeout {
                    endpoint: tr::remote_host().into(),
                    timeout_secs: wait.as_secs(),
                })?
                .map_err(TransportError::Iroh)
        })
    }
}

pub struct DeskPaneTransport(pub IrohTransport);

impl HostTransport for DeskPaneTransport {
    fn name(&self) -> &'static str {
        "DeskPane"
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        if target.address.starts_with(PREFIX) {
            self.0.connect(target)
        } else {
            TlsTcpTransport.connect(target)
        }
    }
}

/// Ends this session's connection when dropped, and only this one.
pub struct EndpointGuard {
    endpoint: Arc<SharedEndpoint>,
    connection: Connection,
}

impl Drop for EndpointGuard {
    fn drop(&mut self) {
        self.connection.close(0u32.into(), b"session ended");
    }
}

/// Let QUIC deliver the connection close before releasing the UDP sockets.
/// Otherwise the Host can keep the session busy until its heartbeat expires.
struct SharedEndpoint(Endpoint);

impl Drop for SharedEndpoint {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let endpoint = self.0.clone();
            runtime.spawn(async move { endpoint.close().await });
        }
    }
}

impl ConnectedTransport {
    pub fn client_id(&self, legacy: String) -> String {
        self.endpoint
            .as_ref()
            .map(|ep| device_id(ep.endpoint.0.id()))
            .unwrap_or(legacy)
    }
}

pub type DiscoveryUpdate =
    Result<(deskpane_iroh::EndpointId, Option<deskpane_iroh::LanHost>), String>;

/// The multicast browser runs only while the main window holds the receiver.
pub fn discover() -> async_channel::Receiver<DiscoveryUpdate> {
    let (tx, rx) = async_channel::bounded(128);
    super::client::shared_runtime().spawn(async move {
        tokio::select! {
            _ = tx.closed() => {}
            result = deskpane_iroh::browse(|id, host| {
                let _ = tx.try_send(Ok((id, host)));
            }) => {
                if let Err(e) = result {
                    let _ = tx.try_send(Err(e));
                }
            }
        }
    });
    rx
}
