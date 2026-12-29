//! The exchange over TLS, for networks that block UDP and Hosts without QUIC.
//! TLS proves no client key. The Host therefore decides nothing about the
//! device before the finish, and only an attempt or the code leads that far.
use super::{read, reason, settle, write};
use crate::{
    arrivals::Arrival,
    config::TlsIdentity,
    directory::now,
    session::{handle_from, HostRuntime},
};
use deskpane_code::{Connection, Request, EXPORTER_LABEL};
use deskpane_host_core::{Exchange, Start};
use deskpane_protocol::code::{Bytes, Message, Reason};
use std::{cell::Cell, future::Future, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{io::AsyncWriteExt, net::TcpStream};
use tokio_rustls::server::TlsStream;

/// The time for the client to try QUIC, and then for the exchange.
const LIMIT: Duration = Duration::from_secs(30);

tokio::task_local! {
    /// Whether this connection has asked where the Host is.
    static LOCATED: Cell<bool>;
}

/// Over QUIC nobody listens to this.
pub(super) fn located() {
    let _ = LOCATED.try_with(|asked| asked.set(true));
}

/// The SHA-256 of what a client sees as the certificate of this Host.
pub(crate) fn certificate(identity: &TlsIdentity) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(&identity.cert_der).into()
}

/// Serve one connection. After an answer to `locate` it stays open for an
/// exchange, because the client may find that QUIC does not get through.
pub(crate) async fn serve(
    mut stream: TlsStream<TcpStream>,
    rt: Arc<HostRuntime>,
    peer: SocketAddr,
    certificate: [u8; 32],
    arrival: &Arrival,
) {
    // Keep the same generation across locate and the following exchange.
    let permit = rt.service_gate.as_ref().map(|gate| gate.subscribe());
    let asked = LOCATED
        .scope(Cell::new(false), async {
            handle_from(&mut stream, rt.clone(), None, None, Some(arrival)).await;
            LOCATED.with(Cell::get)
        })
        .await;
    if asked {
        while_open(
            &rt,
            permit,
            exchange(&mut stream, &rt, peer, certificate, arrival),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.shutdown()).await;
    }
}

/// End with the panel and with remote access, like every other connection.
async fn while_open(
    rt: &HostRuntime,
    permit: Option<tokio::sync::watch::Receiver<bool>>,
    work: impl Future<Output = ()>,
) {
    let closed = async {
        if let Some(mut closed) = rt.panel_closed.clone() {
            if closed.wait_for(|closed| *closed).await.is_ok() {
                return;
            }
        }
        std::future::pending().await
    };
    let revoked = async {
        if let Some(mut permit) = permit {
            // Disconnect also changes the generation while leaving access on.
            if *permit.borrow() {
                let _ = permit.changed().await;
            }
            return;
        }
        std::future::pending().await
    };
    tokio::select! {
        biased;
        () = closed => (),
        () = revoked => (),
        () = work => (),
    }
}

async fn exchange(
    s: &mut TlsStream<TcpStream>,
    rt: &Arc<HostRuntime>,
    peer: SocketAddr,
    certificate: [u8; 32],
    arrival: &Arrival,
) {
    let Some(connection) = binding(s, certificate) else {
        return;
    };
    let Ok(local) = s.get_ref().0.local_addr() else {
        return;
    };
    // Most clients leave here, because QUIC worked.
    let Ok(Ok(first)) = tokio::time::timeout(LIMIT, read(s)).await else {
        return;
    };
    let _ = tokio::time::timeout(LIMIT, async {
        let scan = deskpane_iroh::approval::tcp_in_lan;
        #[cfg(test)]
        let scan = rt.codes().scan.unwrap_or(scan);
        // This can list the network interfaces, which takes seconds on some
        // computers. The other sessions and the time limit must not wait.
        let near = tokio::task::spawn_blocking(move || scan(local, peer));
        let outside = !near.await.unwrap_or(false);
        let answer = run(s, rt, connection, first, outside, arrival)
            .await
            .unwrap_or_else(|reason| Message::CodeError { reason });
        let _ = write(s, answer).await;
    })
    .await;
}

/// `None` with TLS 1.2, whose exporter does not cover the whole handshake.
fn binding(s: &TlsStream<TcpStream>, certificate: [u8; 32]) -> Option<Connection> {
    let tls = s.get_ref().1;
    if tls.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3) {
        return None;
    }
    let exporter = tls
        .export_keying_material([0; 32], EXPORTER_LABEL, Some(b""))
        .ok()?;
    Some(Connection::tls(certificate, Bytes(exporter)))
}

async fn run(
    s: &mut TlsStream<TcpStream>,
    rt: &Arc<HostRuntime>,
    connection: Connection,
    first: Message,
    outside: bool,
    arrival: &Arrival,
) -> Result<Message, Reason> {
    let request = Request::parse(connection, first).map_err(|_| Reason::Refused)?;
    let start = Start::from_request(&request, outside).map_err(reason)?;
    let x = begin(rt, start).await?;
    let (proof, reply) = if request.is_retry() {
        request.answer_retry(x.retry_credential())?
    } else {
        request
            .answer(x.credential())
            .map_err(|_| Reason::Refused)?
    };
    write(s, reply).await?;
    match proof.verify(read(s).await?) {
        // Only a proven device can be admitted, so this stands for nobody.
        Ok(admission) => {
            // From here on nobody may take its place. If somebody already has,
            // the code must not be used up for an answer that never leaves.
            if !arrival.keep() {
                return Err(Reason::Busy);
            }
            settle(rt, x, Some(admission), [0; 32]).await
        }
        Err(refusal) => {
            let _ = settle(rt, x, None, [0; 32]).await;
            Err(refusal)
        }
    }
}

/// A retry shows its entry first. Only then does it learn whether its attempt
/// is known, and waits if the pairing is still being saved.
async fn begin(rt: &HostRuntime, mut start: Start) -> Result<Exchange, Reason> {
    if start.is_retry() {
        let mut codes = rt.codes();
        let number = codes.number;
        codes
            .host
            .check_entry(now(), &mut start, number)
            .map_err(reason)?;
    }
    loop {
        {
            let mut codes = rt.codes();
            if !codes.host.waiting_for_save(&start) {
                let number = codes.number;
                return codes.host.begin(now(), start, number).map_err(reason);
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(test)]
mod tests;
