//! Asks a paired Host for one blurred preview of its desktop. This is neither a
//! session nor a stream: the Host answers with one message and hangs up.
use std::{sync::Arc, time::Duration};

use deskpane_protocol::{
    Capabilities, DesktopSnapshot, ErrorCode, ErrorMessage, FrostedPreview, Hello, MessageBody,
    SessionRequest, WireMessage, read_message, write_message,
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
    /// The Host paused access or could not verify the pairing.
    Denied,
}

/// Whether the Host says that this device is not paired. Other refusals can
/// have the same error code.
pub(crate) fn unpaired(error: &ErrorMessage) -> bool {
    error.code == ErrorCode::Unauthorized
        && ["deskpane:invalid_token", "deskpane:revoked", "deskpane:identity_invalid"].iter().any(
            |id| {
                // Some Hosts send the protocol's legacy English diagnostic.
                error.message == *id
                    || error.message == deskpane_i18n::session_diagnostic(id, false)
            },
        )
}

pub async fn fetch(
    transport: Arc<dyn HostTransport>,
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
) -> Result<FrostedPreview, SnapshotError> {
    request(transport, record, client_id, client_name, false)
        .await?
        .map(|snap| snap.preview)
        .ok_or(SnapshotError::Unsupported)
}

pub(crate) async fn request(
    transport: Arc<dyn HostTransport>,
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    check: bool,
) -> Result<Option<DesktopSnapshot>, SnapshotError> {
    tokio::time::timeout(TIMEOUT, ask(&*transport, &record, client_id, client_name, check))
        .await
        .unwrap_or(Err(SnapshotError::NotNow))
}

async fn ask(
    transport: &dyn HostTransport,
    record: &PairedHostRecord,
    client_id: String,
    client_name: String,
    check: bool,
) -> Result<Option<DesktopSnapshot>, SnapshotError> {
    if record.cert_fingerprint.trim().is_empty() || crate::model::store::is_visit(&record.host_id) {
        return Err(SnapshotError::Unsupported);
    }
    let target = TransportTarget::new(
        record.address.clone(),
        record.port,
        Some(record.cert_fingerprint.clone()),
    );
    let mut connected = transport.connect(&target).await.map_err(|err| match err {
        super::TransportError::FingerprintMismatch { .. }
        | super::TransportError::IrohIdentity(_) => SnapshotError::Denied,
        _ => SnapshotError::NotNow,
    })?;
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
        return Err(SnapshotError::Denied);
    }
    transport.watch_close(record, &mut connected);
    let hello = Hello {
        client_id: connected.client_id(record.client_id(client_id)),
        client_name,
        auth_token: record.auth_token.clone(),
        capabilities: Capabilities {
            keyboard: false,
            mouse_absolute: false,
            clipboard_text: false,
            diagnostic_ids: true,
            desktop_preview_image: true,
            ..Default::default()
        },
        session: Some(if check { SessionRequest::CheckSnapshot } else { SessionRequest::Snapshot }),
    };
    write_message(&mut connected.stream, &WireMessage::v1(MessageBody::Hello(hello)))
        .await
        .map_err(|_| SnapshotError::NotNow)?;
    match read_message(&mut connected.stream).await {
        Ok(Some(message)) => match message.body {
            MessageBody::SnapshotAllowed if check => Ok(None),
            MessageBody::DesktopSnapshot(_) if check => Err(SnapshotError::Denied),
            body => preview(body).map(Some),
        },
        // A paused Host hangs up before it reads anything.
        _ => Err(SnapshotError::NotNow),
    }
}

fn preview(answer: MessageBody) -> Result<DesktopSnapshot, SnapshotError> {
    match answer {
        MessageBody::DesktopSnapshot(snapshot) => Ok(snapshot),
        MessageBody::Error(error) if unpaired(&error) => Err(SnapshotError::Revoked),
        MessageBody::Error(error) => Err(match error.code {
            ErrorCode::SnapshotUnavailable | ErrorCode::SessionBusy => SnapshotError::NotNow,
            ErrorCode::ControlDisabled | ErrorCode::Unauthorized => SnapshotError::Denied,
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
    for id in ["deskpane:invalid_token", "deskpane:revoked", "deskpane:identity_invalid"] {
        assert_eq!(refusal(ErrorCode::Unauthorized, id), Revoked);
        assert_eq!(
            refusal(ErrorCode::Unauthorized, deskpane_i18n::session_diagnostic(id, false)),
            Revoked
        );
    }
    assert_eq!(refusal(ErrorCode::Unauthorized, "deskpane:pairing_verification_failed"), Denied);
    assert_eq!(refusal(ErrorCode::ControlDisabled, "host_paused"), Denied);
    assert_eq!(refusal(ErrorCode::SnapshotUnavailable, ""), NotNow);
    assert_eq!(refusal(ErrorCode::InvalidMessage, "unknown variant"), Unsupported);
    assert_eq!(refusal(ErrorCode::Unsupported, ""), Unsupported);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Revoked,
    Denied,
    VerificationPending(std::time::Instant),
    Verified {
        started: std::time::Instant,
        confirmed: std::time::Instant,
    },
    /// A transport failure can obscure the final message.
    Recheck,
}

/// The same transport serves desktops, remote apps, terminals and transfers.
/// Report only policy decisions, never localized text.
pub(crate) struct Observed {
    pub transport: super::DeskPaneTransport,
    pub decisions: async_channel::Sender<(PairedHostRecord, Decision)>,
}

impl HostTransport for Observed {
    fn name(&self) -> &'static str {
        self.transport.name()
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> super::BoxFuture<'a, Result<super::ConnectedTransport, super::TransportError>> {
        self.transport.connect(target)
    }

    fn pairing_verified(&self, host: &PairedHostRecord, started: std::time::Instant) {
        let decision = Decision::Verified { started, confirmed: std::time::Instant::now() };
        let _ = self.decisions.try_send((host.clone(), decision));
    }

    fn recheck_pairing(&self, host: &PairedHostRecord) {
        let _ = self.decisions.try_send((host.clone(), Decision::Recheck));
    }

    fn watch_close(&self, host: &PairedHostRecord, connection: &mut super::ConnectedTransport) {
        if let Some(guard) = &mut connection.endpoint {
            let decisions = self.decisions.clone();
            let host = host.clone();
            guard.on_revoked = Some(Box::new(move || {
                let _ = decisions.try_send((host, Decision::Revoked));
            }));
        }
    }

    fn refusal(&self, host: &PairedHostRecord, error: &ErrorMessage) {
        if unpaired(error) {
            let _ = self.decisions.try_send((host.clone(), Decision::Revoked));
        } else if error.code == ErrorCode::ControlDisabled {
            self.identity_changed(host);
        } else if error.code == ErrorCode::Unauthorized
            && (error.message == "deskpane:pairing_verification_failed"
                || error.message
                    == deskpane_i18n::session_diagnostic(
                        "deskpane:pairing_verification_failed",
                        false,
                    ))
        {
            let _ = self
                .decisions
                .try_send((host.clone(), Decision::VerificationPending(std::time::Instant::now())));
        }
    }

    fn identity_changed(&self, host: &PairedHostRecord) {
        let _ = self.decisions.try_send((host.clone(), Decision::Denied));
    }
}
