use std::sync::Arc;

use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};

use crate::model::state::TransportKind;
use crate::model::store::{constant_time_fingerprint_eq, normalize_fingerprint, sha256_hex};
use crate::transport::{
    BoxFuture, ConnectedTransport, HostTransport, TransportError, TransportTarget,
};

#[allow(deprecated)]
fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[derive(Debug)]
struct PinnedCertVerifier {
    expected_fingerprint: Option<String>,
    observed_fingerprint: Arc<Mutex<Option<String>>>,
    mismatch: Arc<Mutex<Option<(String, String)>>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let actual = sha256_hex(end_entity.as_ref());
        *self.observed_fingerprint.lock() = Some(actual.clone());

        if let Some(expected) = &self.expected_fingerprint {
            if !constant_time_fingerprint_eq(expected, &actual) {
                *self.mismatch.lock() = Some((normalize_fingerprint(expected), actual));
                return Err(RustlsError::InvalidCertificate(
                    rustls::CertificateError::ApplicationVerificationFailure,
                ));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// TLS 1.3 over TCP (`TCP_NODELAY`) transport with SHA-256 certificate fingerprint pinning.
/// 100% compatible with existing Windows `deskpane-host.exe` v0.1.0.
#[derive(Debug, Default, Clone)]
pub struct TlsTcpTransport;

impl TlsTcpTransport {
    /// The stream and the fingerprint of the certificate that the peer showed.
    pub(super) async fn open(
        target: &TransportTarget,
    ) -> Result<(TlsStream<TcpStream>, String), TransportError> {
        let endpoint = format!("{}:{}", target.address.trim(), target.port);
        let timeout = target.connect_timeout;

        let tcp_stream = tokio::time::timeout(timeout, TcpStream::connect(&endpoint))
            .await
            .map_err(|_| TransportError::Timeout {
                endpoint: endpoint.clone(),
                timeout_secs: timeout.as_secs().max(1),
            })?
            .map_err(|source| TransportError::Connect {
                endpoint: endpoint.clone(),
                source,
            })?;

        let _ = tcp_stream.set_nodelay(true);

        let provider = crypto_provider();
        let observed = Arc::new(Mutex::new(None));
        let mismatch = Arc::new(Mutex::new(None));

        let verifier = Arc::new(PinnedCertVerifier {
            expected_fingerprint: target.expected_fingerprint.clone(),
            observed_fingerprint: observed.clone(),
            mismatch: mismatch.clone(),
            provider: provider.clone(),
        });

        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| TransportError::Config(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();

        // rustls requires a ServerName (SNI/IP); pinned self-signed certs verify by SHA-256.
        let server_name = ServerName::try_from(target.address.trim().to_string())
            .or_else(|_| ServerName::try_from("deskpane-host.local".to_string()))
            .map_err(|e| TransportError::Config(e.to_string()))?;

        let connector = TlsConnector::from(Arc::new(config));
        let tls_stream = tokio::time::timeout(timeout, connector.connect(server_name, tcp_stream))
            .await
            .map_err(|_| TransportError::Timeout {
                endpoint: endpoint.clone(),
                timeout_secs: timeout.as_secs().max(1),
            })?
            .map_err(|e| {
                if let Some((expected, actual)) = mismatch.lock().take() {
                    TransportError::FingerprintMismatch { expected, actual }
                } else {
                    TransportError::TlsHandshake(e.to_string())
                }
            })?;

        let fingerprint = observed.lock().clone().unwrap_or_default();
        Ok((tls_stream, fingerprint))
    }
}

impl HostTransport for TlsTcpTransport {
    fn name(&self) -> &'static str {
        "TLS 1.3 / TCP"
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let (tls_stream, peer_fingerprint) = Self::open(target).await?;
            let transport_kind = TransportKind::infer_from_address(&target.address);

            Ok(ConnectedTransport {
                stream: Box::new(tls_stream),
                transport_kind,
                peer_fingerprint,
                endpoint: None,
                iroh_connection: None,
            })
        })
    }
}
