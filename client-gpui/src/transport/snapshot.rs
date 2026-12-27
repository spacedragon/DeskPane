//! Asks a paired Host for one blurred preview of its desktop. This is neither a
//! session nor a stream: the Host answers with one message and hangs up.
use std::{sync::Arc, time::Duration};

use deskpane_protocol::{
    Capabilities, ErrorCode, ErrorMessage, FrostedPreview, Hello, MessageBody, SessionRequest, WireMessage,
    read_message, write_message,
};

use super::{HostTransport, TransportTarget};
use crate::model::{state::TransportKind, store::PairedHostRecord};

/// Includes the connection and the capture on the Host.
const TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotError {
    /// Locked, paused or no answer. Perhaps later.
    NotNow,
    /// This Host never sends one, for example because it is too old.
    Unsupported,
    /// The Host no longer accepts this device.
    Revoked,
}

/// Whether the Host says that this device is not paired. Other refusals can
/// have the same error code.
pub(crate) fn unpaired(error: &ErrorMessage) -> bool {
    matches!(error.message.as_str(), "deskpane:invalid_token" | "deskpane:revoked")
}

pub async fn fetch(
    transport: Arc<dyn HostTransport>,
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
) -> Result<FrostedPreview, SnapshotError> {
    tokio::time::timeout(TIMEOUT, ask(&*transport, &record, client_id, client_name))
        .await
        .unwrap_or(Err(SnapshotError::NotNow))
}

async fn ask(
    transport: &dyn HostTransport,
    record: &PairedHostRecord,
    client_id: String,
    client_name: String,
) -> Result<FrostedPreview, SnapshotError> {
    if record.cert_fingerprint.is_empty() {
        return Err(SnapshotError::Unsupported);
    }
    let target = TransportTarget::new(
        record.address.clone(),
        record.port,
        Some(record.cert_fingerprint.clone()),
    );
    let mut connected = transport.connect(&target).await.map_err(|_| SnapshotError::NotNow)?;
    let quic = connected.transport_kind == TransportKind::Iroh;
    let same_host = if quic {
        record.cert_fingerprint == connected.peer_fingerprint
            && record.host_id == format!("iroh:{}", connected.peer_fingerprint)
    } else {
        !record.host_id.starts_with(deskpane_iroh::PREFIX)
    };
    if !same_host {
        return Err(SnapshotError::Unsupported);
    }
    let hello = Hello {
        client_id: connected.client_id(client_id),
        client_name,
        auth_token: record.auth_token.clone(),
        capabilities: Capabilities {
            keyboard: false,
            mouse_absolute: false,
            clipboard_text: false,
            diagnostic_ids: true,
            ..Default::default()
        },
        session: Some(SessionRequest::Snapshot),
    };
    write_message(&mut connected.stream, &WireMessage::v1(MessageBody::Hello(hello)))
        .await
        .map_err(|_| SnapshotError::NotNow)?;
    match read_message(&mut connected.stream).await {
        Ok(Some(message)) => preview(message.body),
        // A paused Host hangs up before it reads anything.
        _ => Err(SnapshotError::NotNow),
    }
}

fn preview(answer: MessageBody) -> Result<FrostedPreview, SnapshotError> {
    match answer {
        MessageBody::DesktopSnapshot(snapshot) => Ok(snapshot.preview),
        MessageBody::Error(error) if unpaired(&error) => Err(SnapshotError::Revoked),
        MessageBody::Error(error) => Err(match error.code {
            ErrorCode::SnapshotUnavailable
            | ErrorCode::SessionBusy
            | ErrorCode::ControlDisabled
            | ErrorCode::Unauthorized => SnapshotError::NotNow,
            // Hosts before this feature cannot read the request.
            _ => SnapshotError::Unsupported,
        }),
        _ => Err(SnapshotError::Unsupported),
    }
}

#[test]
fn every_answer_has_one_meaning() {
    use SnapshotError::*;
    let refusal = |code, message: &str| {
        let error = ErrorMessage { code, message: message.into(), fatal: true };
        preview(MessageBody::Error(error)).unwrap_err()
    };
    assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:invalid_token"), Revoked);
    assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:pairing_verification_failed"), NotNow);
    assert_eq!(refusal(ErrorCode::ControlDisabled, "host_paused"), NotNow);
    assert_eq!(refusal(ErrorCode::SnapshotUnavailable, ""), NotNow);
    assert_eq!(refusal(ErrorCode::InvalidMessage, "unknown variant"), Unsupported);
    assert_eq!(refusal(ErrorCode::Unsupported, ""), Unsupported);
}
