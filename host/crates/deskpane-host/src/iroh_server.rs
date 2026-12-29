#[cfg(any(windows, test))]
mod relay_dns;

use std::{
    fs,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::Duration,
};

use deskpane_iroh::{
    iroh::endpoint::presets, load_secret, mdns, relay_mode, BindError,
    BindOpts, Endpoint, EndpointTicket, RelayMode, SecretKey, ALPN, ALPN_V2, DEFAULT_QUIC_PORT,
};
#[cfg(not(windows))]
use deskpane_iroh::media_transport_config;
#[cfg(windows)]
use deskpane_iroh::video_sender_transport_config as media_transport_config;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::session::{handle_peer, HostRuntime};

#[derive(Deserialize)]
#[serde(default)]
pub struct IrohConfig {
    pub enabled: bool,
    pub directory_url: String,
    /// Absent uses the public relay pool, "off" is LAN only.
    pub relay_url: Option<String>,
    /// Optional fixed QUIC UDP bind port.
    ///
    /// - `None`: uses the caller's default port (normally [`DEFAULT_QUIC_PORT`] = `39450`).
    /// - `Some(0)`: binds an OS-assigned ephemeral UDP port.
    /// - `Some(port)`: attempts to bind `0.0.0.0:port` (and optional `[::]:port`),
    ///   falling back to ephemeral port `0` with a warning if it cannot be had.
    pub bind_port: Option<u16>,
    /// Optional STUN server for WebRTC public IPv4 discovery: `host[:port]`,
    /// `stun:host[:port]`, or `"off"` to disable external STUN queries.
    pub stun_server: Option<String>,
}

impl IrohConfig {
    fn load(state_dir: &std::path::Path, no_relay: bool) -> Result<Self, String> {
        let mut config: Self = match fs::read(state_dir.join("iroh.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.to_string()),
        };
        if no_relay {
            config.relay_url = Some("off".into());
        }
        Ok(config)
    }
}

impl Default for IrohConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            directory_url: if cfg!(test) { "off" } else { "https://id.deskpane.app" }.into(),
            relay_url: None,
            bind_port: None,
            stun_server: None,
        }
    }
}

/// Derives the default QUIC UDP bind port from a `--listen` address string.
///
/// For example, `"0.0.0.0:39450"` yields `39450`, `"127.0.0.1:0"` yields `0`,
/// and any unparseable address falls back to [`DEFAULT_QUIC_PORT`].
pub fn default_udp_port_for_listen(listen: &str) -> u16 {
    if let Ok(addr) = listen.parse::<SocketAddr>() {
        return addr.port();
    }
    listen
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .unwrap_or(DEFAULT_QUIC_PORT)
}

fn bind_error_kind(err: &BindError) -> std::io::ErrorKind {
    match err {
        BindError::Sockets { source, .. } | BindError::CreateQuicEndpoint { source, .. } => {
            source.kind()
        }
        _ => std::io::ErrorKind::Other,
    }
}

/// Whether only this port is the problem, so that another one can still work.
/// Windows reserves blocks of ports for its own services. It answers "access
/// denied" for those, and for some ports that another program holds alone.
fn port_unavailable(kind: std::io::ErrorKind) -> bool {
    matches!(kind, std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied)
}

fn bind_failure(port: u16, first: impl std::fmt::Display, fallback: impl std::fmt::Display) -> String {
    format!("UDP port {port} failed ({first}), automatic port failed ({fallback})")
}

async fn bind_endpoint(
    secret: SecretKey,
    mode: RelayMode,
    host_name: &str,
    port: u16,
    approvals: bool,
) -> std::io::Result<Endpoint> {
    let mut alpns = vec![ALPN_V2.to_vec(), ALPN.to_vec()];
    alpns.push(crate::short_id::ALPN.to_vec());
    if approvals {
        alpns.push(deskpane_iroh::approval::ALPN.to_vec());
    }
    let mut builder = Endpoint::builder(presets::Minimal)
        .transport_config(media_transport_config())
        .secret_key(secret)
        .alpns(alpns);
    if let Ok(data) = host_name.parse() {
        builder = builder.user_data_for_address_lookup(data);
    }
    if port != 0 {
        let v4 = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
        let v6 = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0);
        builder = builder
            .bind_addr(v4)
            .expect("valid IPv4 wildcard socket address")
            .bind_addr_with_opts(v6, BindOpts::default().set_is_required(false))
            .expect("valid IPv6 wildcard socket address");
    }
    #[cfg(windows)]
    if let Some(dns) = relay_dns::resolver(&mode, deskpane_iroh::loopback_only()) {
        builder = builder.dns_resolver(dns);
    }
    deskpane_iroh::confine(builder, mode, port)?
        .bind()
        .await
        .map_err(|err| std::io::Error::new(bind_error_kind(&err), err))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IrohStatus {
    pub endpoint_id: String,
    pub ticket: Option<String>,
    pub relay_url: Option<String>,
    pub mdns: bool,
}

pub struct IrohServer {
    endpoint: Endpoint,
    mdns: bool,
    _publisher: Option<deskpane_iroh::LanPublisher>,
    listener: tokio::task::JoinHandle<()>,
    maintenance: tokio::task::JoinHandle<()>,
    runtime: Arc<HostRuntime>,
    directory: Option<crate::directory::Directory>,
    pub(crate) relay_off: bool,
    configured_port: Option<u16>,
}

impl IrohServer {
    /// Optional side listener. A broken config or key must not take down TLS.
    ///
    /// Defaults to binding fixed QUIC UDP port [`DEFAULT_QUIC_PORT`] (`39450`)
    /// unless overridden by `bind_port` in `iroh.json`.
    pub async fn start(runtime: Arc<HostRuntime>) -> Result<Option<Self>, String> {
        Self::start_with_default_port(runtime, DEFAULT_QUIC_PORT).await
    }

    /// Starts the QUIC listener using `default_port` unless `iroh.json` explicitly sets `bind_port`.
    ///
    /// Pass `0` in tests or automated harnesses to bind an ephemeral UDP port without conflicts.
    pub async fn start_with_default_port(
        runtime: Arc<HostRuntime>,
        default_port: u16,
    ) -> Result<Option<Self>, String> {
        Self::start_with_options(runtime, default_port, false).await
    }

    /// `no_relay` applies to the configuration that is actually bound, so an
    /// edited or missing `iroh.json` cannot turn a relay back on.
    pub async fn start_with_options(
        runtime: Arc<HostRuntime>,
        default_port: u16,
        no_relay: bool,
    ) -> Result<Option<Self>, String> {
        let config = IrohConfig::load(runtime.store.dir(), no_relay)?;
        if !config.enabled {
            return Ok(None);
        }
        let target_port = config.bind_port.unwrap_or(default_port);
        Self::bind(runtime, config, target_port).await.map(Some)
    }

    async fn bind(
        runtime: Arc<HostRuntime>,
        config: IrohConfig,
        target_port: u16,
    ) -> Result<Self, String> {
        let secret =
            load_secret(&runtime.store.dir().join("host_iroh.key")).map_err(|e| e.to_string())?;
        let mode = relay_mode(config.relay_url.as_deref())?;
        let stun = crate::webrtc::ice::StunConfig::parse(config.stun_server.as_deref())?;
        runtime.set_stun_server(stun);
        let relay_off = matches!(mode, RelayMode::Disabled);
        let use_relay = !relay_off && !deskpane_iroh::loopback_only();
        #[cfg(test)]
        let use_relay = use_relay || (!matches!(mode, RelayMode::Disabled)
            && deskpane_iroh::loopback_only() && config.directory_url.starts_with("http://127.0.0.1:"));
        if matches!(mode, RelayMode::Disabled) {
            let marker = runtime.store.dir().join(crate::directory::DISABLED);
            let _ = tokio::fs::write(marker, b"off").await;
        }
        let name = runtime.state.lock().await.host_name.clone();
        let approvals = runtime.service_gate.is_some()
            && runtime.approval_tx.is_some()
            && !runtime.auto_approve_pairing;
        let (endpoint, fallback) = match bind_endpoint(
            secret.clone(),
            mode.clone(),
            &name,
            target_port,
            approvals,
        )
        .await
        {
            Ok(ep) => (ep, None),
            Err(err) if target_port != 0 && port_unavailable(err.kind()) => {
                let ep = bind_endpoint(secret.clone(), mode, &name, 0, approvals)
                    .await
                    .map_err(|fallback| bind_failure(target_port, &err, fallback))?;
                (ep, Some(err))
            }
            Err(err) => return Err(err.to_string()),
        };
        let bound_sockets = endpoint.bound_sockets();
        if let Some(err) = fallback {
            let ports = bound_sockets
                .iter()
                .map(|addr| {
                    let family = if addr.is_ipv4() { "IPv4" } else { "IPv6" };
                    format!("{family} UDP {}", addr.port())
                })
                .collect::<Vec<_>>()
                .join(", ");
            tracing::warn!(
                port = target_port,
                error = %err,
                "fixed QUIC UDP port {target_port} unavailable, using {ports}"
            );
        }
        runtime.codes().custom_relay = config.relay_url.is_some() && !relay_off;
        runtime.codes().endpoint =
            crate::pairing::CodeEndpoint::from_sockets(endpoint.id(), &bound_sockets);
        tracing::info!(
            requested_port = target_port,
            ?bound_sockets,
            endpoint_id = %endpoint.id(),
            "QUIC endpoint bound"
        );
        let publisher = deskpane_iroh::advertise(&endpoint, name)
            .map_err(|err| tracing::warn!("DNS-SD unavailable: {err}"))
            .ok();
        let advertising = match mdns(endpoint.id(), true) {
            Ok(service) => {
                endpoint
                    .address_lookup()
                    .map_err(|e| e.to_string())?
                    .add(service);
                true
            }
            Err(e) => {
                tracing::warn!("mDNS unavailable: {e}");
                false
            }
        };
        let directory = use_relay.then(|| crate::directory::Directory::start(
            runtime.clone(), endpoint.clone(), secret, config.directory_url,
        )).flatten();
        let owner = runtime.clone();
        let maintenance = tokio::spawn(crate::short_id::maintain(runtime.clone()));
        let acceptor = endpoint.clone();
        let listener = tokio::spawn(async move {
            while let Some(incoming) = acceptor.accept().await {
                let runtime = runtime.clone();
                let local = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(Ok(conn)) = timeout(Duration::from_secs(10), incoming).await else {
                        return;
                    };
                    let Ok(Ok((mut send, recv))) =
                        timeout(Duration::from_secs(10), conn.accept_bi()).await
                    else {
                        // End visit from a disconnected tab. QUIC already
                        // authenticated the guest. Opening a desktop just to
                        // end it could interrupt another session.
                        if deskpane_iroh::ended_session(&conn) {
                            runtime.end_session(Some(&deskpane_iroh::device_id(conn.remote_id()))).await;
                        }
                        return;
                    };
                    let _ = send.set_priority(deskpane_iroh::CONTROL_STREAM_PRIORITY);
                    // Primary reliable bidirectional control stream; video frames travel on per-frame QUIC Uni-Streams.
                    let mut stream = tokio::io::join(recv, &mut send);
                    let addr = deskpane_iroh::public_routes(local.addr());
                    let ticket = (!addr.is_empty()).then(|| EndpointTicket::new(addr).to_string());
                    handle_peer(&mut stream, runtime.clone(), Some(conn.clone()), ticket).await;
                    let _ = send.finish();
                    // The visitor left for good, unlike after a lost network.
                    if deskpane_iroh::ended_session(&conn) {
                        runtime.end_session(Some(&deskpane_iroh::device_id(conn.remote_id()))).await;
                    }
                    // Allow the peer to receive the final response before dropping QUIC.
                    let _ = timeout(deskpane_iroh::approval::RESPONSE_DRAIN, send.stopped()).await;
                });
            }
        });
        // Bound the initial ticket wait even on an isolated network.
        if use_relay {
            let _ = timeout(Duration::from_secs(2), endpoint.online()).await;
        }
        Ok(Self {
            endpoint,
            mdns: advertising || publisher.is_some(),
            _publisher: publisher,
            listener,
            maintenance,
            runtime: owner,
            directory,
            relay_off,
            configured_port: config.bind_port,
        })
    }

    /// A fixed route must survive replacement. Hosts already using
    /// ephemeral ports may acquire a different port after restarting.
    pub(crate) fn fixed_port(&self, default_port: u16) -> Option<u16> {
        let port = self.configured_port.unwrap_or(default_port);
        (port != 0 && self.bound_sockets().iter().any(|addr| addr.port() == port))
            .then_some(port)
    }

    pub(crate) fn listening(&self) -> bool {
        !self.listener.is_finished() && !self.bound_sockets().is_empty()
    }

    /// Returns the local UDP socket addresses currently bound by this QUIC endpoint.
    pub fn bound_sockets(&self) -> Vec<SocketAddr> {
        self.endpoint.bound_sockets()
    }

    /// Read a fresh snapshot when displaying or copying. Routes may change.
    pub fn status(&self) -> IrohStatus {
        let addr = deskpane_iroh::public_routes(self.endpoint.addr());
        let relay_url = addr.relay_urls().next().map(ToString::to_string);
        IrohStatus {
            endpoint_id: addr.id.to_string(),
            ticket: (!addr.is_empty()).then(|| EndpointTicket::new(addr).to_string()),
            relay_url,
            mdns: self.mdns,
        }
    }

    /// The text to paste into a browser, which can only reach this Host through
    /// a relay. `None` while there is none.
    pub fn session_key(&self, secret: deskpane_protocol::session_key::Secret) -> Option<String> {
        let key = deskpane_protocol::session_key::SessionKey {
            host: *self.endpoint.id().as_bytes(),
            relay: self.status().relay_url?,
            secret,
        };
        key.to_text()
    }

    pub(crate) fn directory(&self) -> Option<&crate::directory::Directory> {
        self.directory.as_ref()
    }

    pub(crate) fn change_number(&self) -> crate::directory::ChangeReply {
        match &self.directory {
            Some(directory) => directory.change(),
            None => Box::pin(async { "Directory unavailable.".into() }),
        }
    }

    pub async fn shutdown(self) {
        self.endpoint.close().await;
    }
}

impl Drop for IrohServer {
    fn drop(&mut self) {
        self.listener.abort();
        self.maintenance.abort();
        self.runtime.codes().endpoint = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_fallback_keeps_the_requested_port_and_both_causes() {
        let message = bind_failure(12345, "already in use", "unavailable");
        assert!(message.contains("12345") && message.contains("already in use"));
        assert!(message.contains("unavailable"));
    }

    #[test]
    fn no_relay_overrides_missing_and_replaced_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let mode = |no_relay| {
            let config = IrohConfig::load(dir.path(), no_relay).unwrap();
            relay_mode(config.relay_url.as_deref()).unwrap()
        };
        assert!(matches!(mode(true), RelayMode::Disabled));
        assert!(!matches!(mode(false), RelayMode::Disabled));
        fs::write(
            dir.path().join("iroh.json"),
            r#"{"relay_url":"https://relay.example.invalid/"}"#,
        )
        .unwrap();
        assert!(matches!(mode(true), RelayMode::Disabled));
        assert!(!matches!(mode(false), RelayMode::Disabled));
    }

    #[test]
    fn iroh_config_parses_optional_stun_server() {
        let dir = tempfile::tempdir().unwrap();
        let default_cfg = IrohConfig::load(dir.path(), false).unwrap();
        assert_eq!(
            crate::webrtc::ice::StunConfig::parse(default_cfg.stun_server.as_deref()).unwrap(),
            crate::webrtc::ice::StunConfig::Default
        );

        fs::write(
            dir.path().join("iroh.json"),
            r#"{"stun_server":"stun:stun.example.org:5349"}"#,
        )
        .unwrap();
        let custom_cfg = IrohConfig::load(dir.path(), false).unwrap();
        assert_eq!(
            crate::webrtc::ice::StunConfig::parse(custom_cfg.stun_server.as_deref()).unwrap(),
            crate::webrtc::ice::StunConfig::Custom {
                host: "stun.example.org".into(),
                port: 5349,
            }
        );

        fs::write(dir.path().join("iroh.json"), r#"{"stun_server":"off"}"#).unwrap();
        let off_cfg = IrohConfig::load(dir.path(), false).unwrap();
        assert_eq!(
            crate::webrtc::ice::StunConfig::parse(off_cfg.stun_server.as_deref()).unwrap(),
            crate::webrtc::ice::StunConfig::Disabled
        );

        fs::write(
            dir.path().join("iroh.json"),
            r#"{"stun_server":"turn:turn.example.org:3478"}"#,
        )
        .unwrap();
        let bad_cfg = IrohConfig::load(dir.path(), false).unwrap();
        assert!(crate::webrtc::ice::StunConfig::parse(bad_cfg.stun_server.as_deref()).is_err());
    }
}
