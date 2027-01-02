use deskpane_i18n as tr;
pub mod client;
pub mod code;
pub mod directory;
pub mod file_transfer;
pub mod media;
pub mod terminal;
pub mod tls;
mod iroh;
pub mod presence;
mod routes;
pub mod power;
pub mod snapshot;
pub mod wake;
pub use routes::RouteRefresh;
pub use iroh::{DeskPaneTransport, IrohTransport, discover};
pub use media::{NetworkVideoMetrics, spawn_iroh_media_receiver};

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::model::state::TransportKind;

pub use client::{
    Arrived, HostClientEvent, HostSessionClient, ImageAccess, ImageGrant, ImageJob, ImageProblem, PairOutcome,
    ReadyImage, TextGrant,
};
pub use file_transfer::{
    FileTransferClientEvent, FileTransferCommand, FileTransferConnection, FileTransferEvent,
};
pub use terminal::{
    InputRejected, OutboundGuard, TerminalClientEvent, TerminalCloseOutcome, TerminalConnection,
    TerminalEvent, TerminalResumeState,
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
    /// Optional QUIC stream priority override (defaults to `CONTROL_STREAM_PRIORITY`).
    pub stream_priority: Option<i32>,
    /// A paired Host that the user wants to reach, now or by reconnecting.
    /// Only then may the directory be asked for its present relay.
    pub wanted: bool,
}

impl TransportTarget {
    pub fn new(address: impl Into<String>, port: u16, expected_fingerprint: Option<String>) -> Self {
        Self {
            address: address.into(),
            port,
            expected_fingerprint: expected_fingerprint.filter(|s| !s.trim().is_empty()),
            lan_approval: false,
            connect_timeout: Duration::from_secs(5),
            stream_priority: None,
            wanted: false,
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
    #[error("{}", tr::connect_timeout(.timeout_secs, .endpoint))]
    Timeout { endpoint: String, timeout_secs: u64 },
    #[error("{}", tr::tcp_connect_failed(.endpoint, .source))]
    Connect {
        endpoint: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{}", tr::fingerprint_mismatch(.expected, .actual))]
    FingerprintMismatch { expected: String, actual: String },
    #[error("{}", tr::tls_handshake_failed(.0))]
    TlsHandshake(String),
    #[error("{}", tr::quic_connect_failed(.0))]
    Iroh(String),
    #[error("{}", tr::quic_connect_failed(.0))]
    IrohIdentity(String),
    #[error("{}", tr::configuration_error(.0))]
    Config(String),
}

/// Pluggable control-plane transport abstraction.
pub trait HostTransport: Send + Sync {
    /// Report before localizing or discarding an authenticated refusal. A
    /// terminal or transfer can outlive the window or pairing that opened it.
    fn refusal(&self, _host: &crate::model::store::PairedHostRecord, _error: &deskpane_protocol::ErrorMessage) {}
    fn identity_changed(&self, _host: &crate::model::store::PairedHostRecord) {}
    fn pairing_verified(&self, _host: &crate::model::store::PairedHostRecord, _started: std::time::Instant) {}
    fn recheck_pairing(&self, _host: &crate::model::store::PairedHostRecord) {}
    fn watch_close(&self, _host: &crate::model::store::PairedHostRecord, _connection: &mut ConnectedTransport) {}

    fn name(&self) -> &'static str;
    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>>;
}
