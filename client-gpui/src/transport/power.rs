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
    /// No answer, or the link failed. An explicit Host refusal comes back
    /// as `Ok(PowerResult { accepted: false, .. })` with its reason.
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
        return Err(PowerError::NotNow);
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
        return Err(PowerError::NotNow);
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
            // An explicit refusal keeps its reason instead of looking
            // like a missing reply.
            MessageBody::Error(error) => Ok(refusal_result(error.code)),
            _ => Err(PowerError::NotNow),
        },
        _ => Err(PowerError::NotNow),
    }
}

/// The Host's refusal, as a `PowerResult` so the UI can show the reason.
fn refusal_result(code: ErrorCode) -> PowerResult {
    let reason = match code {
        ErrorCode::Unauthorized => "power_permission_denied",
        ErrorCode::Unsupported => "power_unsupported",
        _ => "power_failed",
    };
    PowerResult { accepted: false, reason: Some(reason.into()) }
}

#[test]
fn refusal_codes_keep_their_reason() {
    let denied = refusal_result(ErrorCode::Unauthorized);
    assert!(!denied.accepted && denied.reason.as_deref() == Some("power_permission_denied"));
    let unsupported = refusal_result(ErrorCode::Unsupported);
    assert!(!unsupported.accepted && unsupported.reason.as_deref() == Some("power_unsupported"));
    let other = refusal_result(ErrorCode::ControlDisabled);
    assert!(!other.accepted && other.reason.as_deref() == Some("power_failed"));
}

/// Answers one request with a scripted message, or with nothing at all.
#[cfg(test)]
struct ScriptedTransport {
    reply: Option<MessageBody>,
}

#[cfg(test)]
impl HostTransport for ScriptedTransport {
    fn name(&self) -> &'static str {
        "scripted"
    }
    fn connect<'a>(
        &'a self,
        _target: &'a TransportTarget,
    ) -> super::BoxFuture<'a, Result<super::ConnectedTransport, super::TransportError>> {
        Box::pin(async move {
            let (client, mut server) = tokio::io::duplex(64 * 1024);
            if let Some(body) = &self.reply {
                let _ = write_message(&mut server, &WireMessage::v1(body.clone())).await;
            }
            // Hold the server half until the client's Hello arrives, then
            // end the stream after any reply.
            tokio::spawn(async move {
                let _ = read_message(&mut server).await;
            });
            Ok(super::ConnectedTransport {
                stream: Box::new(client),
                transport_kind: TransportKind::Lan,
                peer_fingerprint: "test".into(),
                endpoint: None,
                iroh_connection: None,
            })
        })
    }
}

#[cfg(test)]
fn scripted_record() -> PairedHostRecord {
    PairedHostRecord {
        host_id: "tls:test".into(),
        host_name: "Test".into(),
        address: "192.0.2.1".into(),
        port: 1,
        cert_fingerprint: "test".into(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    }
}

#[tokio::test]
async fn an_explicit_refusal_keeps_its_reason() {
    let transport: Arc<dyn HostTransport> = Arc::new(ScriptedTransport {
        reply: Some(MessageBody::Error(deskpane_protocol::ErrorMessage {
            code: ErrorCode::Unauthorized,
            message: "deskpane:invalid_token".into(),
            fatal: true,
        })),
    });
    let result = request(transport, scripted_record(), "client".into(), "Client".into(), PowerAction::Shutdown).await;
    let result = result.expect("a refusal is still an answer");
    assert!(!result.accepted && result.reason.as_deref() == Some("power_permission_denied"));
}

#[tokio::test]
async fn a_missing_reply_is_not_a_refusal() {
    let transport: Arc<dyn HostTransport> = Arc::new(ScriptedTransport { reply: None });
    let result = request(transport, scripted_record(), "client".into(), "Client".into(), PowerAction::Sleep).await;
    assert_eq!(result, Err(PowerError::NotNow));
}
