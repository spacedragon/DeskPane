pub mod client;
pub mod media;
pub mod terminal;
pub mod tls;
mod iroh;
mod routes;
pub use routes::RouteRefresh;
pub use iroh::{DeskPaneTransport, IrohTransport, discover};
pub use media::{NetworkVideoMetrics, spawn_iroh_media_receiver};

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::model::state::TransportKind;

pub use client::{HostClientEvent, HostSessionClient, PairOutcome};
pub use terminal::{
    InputRejected, TerminalClientEvent, TerminalConnection, TerminalEvent, TerminalResumeState,
};
pub use tls::TlsTcpTransport;

/// Type-erased bidirectional async byte stream returned by any `HostTransport` implementation
/// over TLS/TCP or iroh QUIC.
pub trait AsyncHostStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncHostStream for T {}

pub type BoxedHostStream = Box<dyn AsyncHostStream>;
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Target endpoint parameters for establishing a control session.
#[derive(Debug, Clone)]
pub struct TransportTarget {
    pub address: String,
    pub port: u16,
    /// Optional SHA-256 hex certificate fingerprint to pin (empty = TOFU during pairing only).
    pub expected_fingerprint: Option<String>,
    pub(crate) lan_approval: bool,
    pub connect_timeout: Duration,
}

impl TransportTarget {
    pub fn new(address: impl Into<String>, port: u16, expected_fingerprint: Option<String>) -> Self {
        Self {
            address: address.into(),
            port,
            expected_fingerprint: expected_fingerprint.filter(|s| !s.trim().is_empty()),
            lan_approval: false,
            connect_timeout: Duration::from_secs(5),
        }
    }
}

pub struct ConnectedTransport {
    pub stream: BoxedHostStream,
    pub transport_kind: TransportKind,
    /// SHA-256 for TLS or the authenticated EndpointId for QUIC.
    pub peer_fingerprint: String,
    /// Keep the endpoint alive for the lifetime of the QUIC stream.
    pub endpoint: Option<iroh::EndpointGuard>,
    /// Underlying iroh QUIC connection for per-frame video Uni-Streams / Datagrams.
    pub iroh_connection: Option<deskpane_iroh::Connection>,
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("连接超时（{timeout_secs}s）：无法连接到 {endpoint}，请检查 Host 是否运行及网络连通性")]
    Timeout { endpoint: String, timeout_secs: u64 },
    #[error("TCP 连接失败 ({endpoint}): {source}")]
    Connect {
        endpoint: String,
        #[source]
        source: std::io::Error,
    },
    #[error("TLS 证书指纹不匹配：期望 {expected}，实际 {actual}")]
    FingerprintMismatch { expected: String, actual: String },
    #[error("TLS 握手失败: {0}")]
    TlsHandshake(String),
    #[error("QUIC 连接失败: {0}")]
    Iroh(String),
    #[error("配置错误: {0}")]
    Config(String),
}

/// Pluggable control-plane transport abstraction.
pub trait HostTransport: Send + Sync {
    fn name(&self) -> &'static str;
    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>>;
}
