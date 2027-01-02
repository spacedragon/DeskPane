//! One shutdown or sleep request to a paired Host. Like a snapshot this is
//! neither a session nor a stream: the Host answers once and hangs up, and
//! an accepted answer means the disconnect that follows is expected.
use std::{sync::Arc, time::Duration};
use deskpane_protocol::{
    Capabilities, ErrorCode, Hello, MessageBody, PowerAction, PowerResult, SessionRequest,
    WireMessage, read_message, write_message,
};
use super::{HostTransport, TransportTarget};
use crate::model::{state::TransportKind, store::PairedHostRecord};

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerError {
    /// The Host refused: not a paired app client, or no longer paired.
    Denied,
    /// The Host cannot do this.
    Unsupported,
    /// No answer, or the link failed.
    NotNow,
}

pub async fn request(
    transport: Arc<dyn HostTransport>,
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    action: PowerAction,
) -> Result<PowerResult, PowerError> {
    tokio::time::timeout(TIMEOUT, ask(&*transport, &record, client_id, client_name, action))
        .await
        .unwrap_or(Err(PowerError::NotNow))
}

async fn ask(
    transport: &dyn HostTransport,
    record: &PairedHostRecord,
    client_id: String,
    client_name: String,
    action: PowerAction,
) -> Result<PowerResult, PowerError> {
    if record.cert_fingerprint.trim().is_empty() || crate::model::store::is_visit(&record.host_id) {
        return Err(PowerError::Denied);
    }
    let target = TransportTarget::new(
        record.address.clone(),
        record.port,
        Some(record.cert_fingerprint.clone()),
    );
    let mut connected = transport.connect(&target).await.map_err(|_| PowerError::NotNow)?;
    let quic = connected.transport_kind == TransportKind::Iroh;
    let same_host = if quic {
        record.cert_fingerprint == connected.peer_fingerprint
            && record.host_id == format!("iroh:{}", connected.peer_fingerprint)
    } else {
        !record.host_id.starts_with(deskpane_iroh::PREFIX)
            && record
                .host_id
                .strip_prefix("tls:")
                .is_none_or(|pin| pin == connected.peer_fingerprint)
            && record.cert_fingerprint == connected.peer_fingerprint
    };
    if !same_host {
        return Err(PowerError::Denied);
    }
    transport.watch_close(record, &mut connected);
    let hello = Hello {
        client_id: connected.client_id(record.client_id(client_id)),
        client_name,
        auth_token: record.auth_token.clone(),
        capabilities: Capabilities { power: true, ..Default::default() },
        session: Some(SessionRequest::Power { action }),
    };
    write_message(&mut connected.stream, &WireMessage::v1(MessageBody::Hello(hello)))
        .await
        .map_err(|_| PowerError::NotNow)?;
    match read_message(&mut connected.stream).await {
        Ok(Some(message)) => match message.body {
            MessageBody::PowerResult(result) => Ok(result),
            MessageBody::Error(error) => Err(map_error(error.code)),
            _ => Err(PowerError::NotNow),
        },
        _ => Err(PowerError::NotNow),
    }
}

fn map_error(code: ErrorCode) -> PowerError {
    match code {
        ErrorCode::Unauthorized => PowerError::Denied,
        ErrorCode::Unsupported => PowerError::Unsupported,
        _ => PowerError::NotNow,
    }
}

#[test]
fn refusal_codes_map_to_meanings() {
    assert_eq!(map_error(ErrorCode::Unauthorized), PowerError::Denied);
    assert_eq!(map_error(ErrorCode::Unsupported), PowerError::Unsupported);
    assert_eq!(map_error(ErrorCode::InvalidMessage), PowerError::NotNow);
    assert_eq!(map_error(ErrorCode::ControlDisabled), PowerError::NotNow);
}
