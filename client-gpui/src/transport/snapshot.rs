//! Asks a paired Host for one still picture of its desktop. This is neither a
//! session nor a stream: the Host answers with one message and hangs up.
use std::{sync::Arc, time::Duration};

use deskpane_protocol::{
    Capabilities, ErrorCode, ErrorMessage, Hello, MessageBody, SessionRequest, WireMessage,
    read_message, write_message,
};

use super::{HostTransport, TransportTarget};
use crate::model::{last_picture, state::TransportKind, store::PairedHostRecord};

/// Includes the connection and the capture on the Host.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotError {
    /// The pairing is fine, but there is no new picture: this Host already sent
    /// one, is locked or in use.
    Unavailable,
    /// Paused, or the Host did not or could not check the pairing. Perhaps later.
    Denied,
    /// No answer.
    Unreachable,
    /// Asking this Host again is pointless.
    Unsupported,
    /// The Host no longer accepts this device.
    Revoked,
}

/// Returns a JPEG file that this computer can decode.
pub async fn fetch(
    transport: Arc<dyn HostTransport>,
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
) -> Result<Vec<u8>, SnapshotError> {
    tokio::time::timeout(TIMEOUT, ask(&*transport, &record, client_id, client_name))
        .await
        .unwrap_or(Err(SnapshotError::Unreachable))
}

async fn ask(
    transport: &dyn HostTransport,
    record: &PairedHostRecord,
    client_id: String,
    client_name: String,
) -> Result<Vec<u8>, SnapshotError> {
    if record.cert_fingerprint.is_empty() {
        return Err(SnapshotError::Unsupported);
    }
    let target = TransportTarget::new(
        record.address.clone(),
        record.port,
        Some(record.cert_fingerprint.clone()),
    );
    let mut connected = transport
        .connect(&target)
        .await
        .map_err(|_| SnapshotError::Unreachable)?;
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
        .map_err(|_| SnapshotError::Denied)?;
    match read_message(&mut connected.stream).await {
        Ok(Some(message)) => picture(message.body),
        // A paused Host hangs up before it reads anything.
        _ => Err(SnapshotError::Denied),
    }
}

fn picture(answer: MessageBody) -> Result<Vec<u8>, SnapshotError> {
    match answer {
        MessageBody::DesktopSnapshot(snapshot) => snapshot
            .decode()
            .ok()
            .filter(|jpeg| last_picture::decode(jpeg).is_some())
            .ok_or(SnapshotError::Unsupported),
        MessageBody::Error(ErrorMessage { code, message, .. }) => Err(match code {
            // The Host answers these only after it found the pairing.
            ErrorCode::SnapshotUnavailable | ErrorCode::SessionBusy => SnapshotError::Unavailable,
            ErrorCode::ControlDisabled => SnapshotError::Denied,
            // Other refusals with this code do not say that the pairing ended.
            ErrorCode::Unauthorized if message == "deskpane:invalid_token" => SnapshotError::Revoked,
            ErrorCode::Unauthorized => SnapshotError::Denied,
            // Hosts before this feature cannot read the request.
            _ => SnapshotError::Unsupported,
        }),
        _ => Err(SnapshotError::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_protocol::DesktopSnapshot;

    #[test]
    fn every_answer_has_one_meaning() {
        use SnapshotError::*;
        let refusal = |code, message: &str| {
            picture(MessageBody::Error(ErrorMessage {
                code,
                message: message.into(),
                fatal: true,
            }))
            .unwrap_err()
        };
        assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:invalid_token"), Revoked);
        assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:pairing_verification_failed"), Denied);
        assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:identity_invalid"), Denied);
        assert_eq!(refusal(ErrorCode::SessionBusy, ""), Unavailable);
        assert_eq!(refusal(ErrorCode::ControlDisabled, "host_paused"), Denied);
        assert_eq!(refusal(ErrorCode::SnapshotUnavailable, ""), Unavailable);
        assert_eq!(refusal(ErrorCode::InvalidMessage, "unknown variant"), Unsupported);
        let junk = MessageBody::DesktopSnapshot(DesktopSnapshot::new(b"not a picture"));
        assert_eq!(picture(junk), Err(Unsupported));
    }
}
