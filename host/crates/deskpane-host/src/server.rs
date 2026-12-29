use std::net::SocketAddr;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_rustls::{server::TlsStream, TlsAcceptor};

use crate::arrivals::{Arrival, Arrivals, Door, HANDSHAKE};
use crate::config::TlsIdentity;
use crate::session::HostRuntime;
use crate::short_id;

#[allow(deprecated)]
fn tls_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub fn build_tls_acceptor(identity: &TlsIdentity) -> Result<TlsAcceptor, String> {
    let mut cert_slice = identity.cert_pem.as_bytes();
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_slice)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse cert PEM: {e}"))?;

    let mut key_slice = identity.key_pem.as_bytes();
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_slice)
        .map_err(|e| format!("failed to parse key PEM: {e}"))?
        .ok_or_else(|| "no private key found in PEM".to_string())?;

    let config = ServerConfig::builder_with_provider(tls_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls protocol version config error: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("invalid tls cert/key: {e}"))?;

    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub struct RunningHostServer {
    pub local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl RunningHostServer {
    pub(crate) fn listening(&self) -> bool {
        !self.join_handle.is_finished()
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.join_handle.await;
    }
}

pub async fn start_tls_server(
    bind_addr: &str,
    identity: &TlsIdentity,
    runtime: Arc<HostRuntime>,
) -> Result<RunningHostServer, String> {
    let acceptor = build_tls_acceptor(identity)?;
    let certificate = short_id::tls::certificate(identity);
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("bind {bind_addr} failed: {e}"))?;
    let local_addr = listener.local_addr().map_err(|e| e.to_string())?;

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    let join_handle = tokio::spawn(async move {
        let mut policy = Box::pin(runtime.watch_state());
        let mut codes = Box::pin(short_id::maintain_without_quic(runtime.clone()));
        let (arrivals, mut door) = (Arrivals::default(), Door::default());
        loop {
            tokio::select! {
                () = &mut policy => unreachable!("runs until the server stops"),
                () = &mut codes => unreachable!("runs until the server stops"),
                shutdown = &mut shutdown_rx => {
                    tracing::info!("TLS server shutting down");
                    drop(policy);
                    drop(codes);
                    drop(listener);
                    if shutdown.is_ok() {
                        runtime.finish_saves().await;
                    }
                    break;
                }
                (tcp_stream, peer_addr) = door.next(|| listener.accept()) => {
                    let Some((arrival, closed)) = arrivals.enter(peer_addr.ip()) else {
                        continue;
                    };
                    let _ = tcp_stream.set_nodelay(true);
                    let (acceptor, runtime) = (acceptor.clone(), runtime.clone());
                    let work = async move {
                        if let Some(stream) = handshake(tcp_stream, acceptor, &arrival).await {
                            short_id::tls::serve(stream, runtime, peer_addr, certificate, &arrival)
                                .await;
                        }
                    };
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            () = closed => (),
                            () = work => (),
                        }
                    });
                }
            }
        }
    });

    Ok(RunningHostServer {
        local_addr,
        shutdown_tx: Some(shutdown_tx),
        join_handle,
    })
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    acceptor: TlsAcceptor,
    arrival: &Arrival,
) -> Option<TlsStream<S>> {
    match tokio::time::timeout(HANDSHAKE, acceptor.accept(stream)).await {
        Ok(Ok(stream)) => {
            tracing::debug!(ip = %arrival.ip, "TLS handshake succeeded");
            return Some(stream);
        }
        Ok(Err(e)) => arrival.failed(format_args!("TLS handshake failed: {e}")),
        Err(_) => arrival.failed("TLS handshake timed out"),
    }
    None
}

#[cfg(test)]
mod tests;
