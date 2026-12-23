//! Asks a paired Host for one frosted preview of its desktop. This is neither a
//! session nor a stream: the Host answers with one message and hangs up.
use std::{sync::Arc, time::Duration};

use deskpane_protocol::{
    Capabilities, ErrorCode, ErrorMessage, FrostedPreview, Hello, MessageBody, SessionRequest, WireMessage,
    read_message, write_message,
};

use super::{HostTransport, TransportTarget};
use crate::model::{state::TransportKind, store::PairedHostRecord};

/// Includes the connection and the capture on the Host.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotError {
    /// The last preview is still valid: this device may see it, and the desktop
    /// is neither locked nor masked.
    AlreadySent,
    /// Nothing may be shown: locked, masked, paused, or the Host did not say or
    /// could not check. Perhaps later.
    Denied,
    /// No answer.
    Unreachable,
    /// Asking this Host again is pointless.
    Unsupported,
    /// The Host no longer accepts this device.
    Revoked,
}

pub async fn fetch(
    transport: Arc<dyn HostTransport>,
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
) -> Result<FrostedPreview, SnapshotError> {
    tokio::time::timeout(TIMEOUT, ask(&*transport, &record, client_id, client_name))
        .await
        .unwrap_or(Err(SnapshotError::Unreachable))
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
        Ok(Some(message)) => preview(message.body),
        // A paused Host hangs up before it reads anything. An unknown format
        // of the preview cannot be read either.
        _ => Err(SnapshotError::Denied),
    }
}

fn preview(answer: MessageBody) -> Result<FrostedPreview, SnapshotError> {
    match answer {
        MessageBody::DesktopSnapshot(snapshot) => Ok(snapshot.preview),
        MessageBody::Error(ErrorMessage { code, message, .. }) => Err(match code {
            ErrorCode::SnapshotAlreadySent => SnapshotError::AlreadySent,
            ErrorCode::SnapshotUnavailable
            | ErrorCode::SessionBusy
            | ErrorCode::ControlDisabled => SnapshotError::Denied,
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

    #[test]
    fn every_answer_has_one_meaning() {
        use SnapshotError::*;
        let refusal = |code, message: &str| {
            preview(MessageBody::Error(ErrorMessage {
                code,
                message: message.into(),
                fatal: true,
            }))
            .unwrap_err()
        };
        assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:invalid_token"), Revoked);
        assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:pairing_verification_failed"), Denied);
        assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:identity_invalid"), Denied);
        assert_eq!(refusal(ErrorCode::SessionBusy, ""), Denied);
        assert_eq!(refusal(ErrorCode::ControlDisabled, "host_paused"), Denied);
        assert_eq!(refusal(ErrorCode::SnapshotUnavailable, ""), Denied);
        assert_eq!(refusal(ErrorCode::InvalidMessage, "unknown variant"), Unsupported);
        assert_eq!(refusal(ErrorCode::SnapshotAlreadySent, ""), AlreadySent);
    }
}
