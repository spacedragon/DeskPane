//! Lightweight authenticated `AppCatalog` query client for listing authorized
//! launchable applications and attachable running windows on a paired Host.

use std::sync::Arc;
use std::time::{Duration, Instant};

use deskpane_i18n as tr;
use deskpane_protocol::{
    Capabilities, ErrorCode, Hello, MessageBody, SessionRequest, WireMessage, read_message,
    write_message,
};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{RemoteAppError, RemoteAppInventory};
use crate::model::state::TransportKind;
use crate::model::store::PairedHostRecord;
use crate::transport::{HostTransport, TransportError, TransportTarget};

const CATALOG_TIMEOUT: Duration = Duration::from_secs(8);

/// Connects to a paired Host over an independent `AppCatalog` session and retrieves
/// its authorized launchable application catalog and open windows list.
///
/// Older Hosts that predate `remote_apps` omit `welcome.app_catalog` or return
/// `ErrorCode::InvalidMessage` / `Unsupported` / `RemoteAppUnavailable`, which is
/// mapped cleanly to `RemoteAppError::UnsupportedHost`.
pub async fn fetch_remote_app_inventory(
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    transport: Arc<dyn HostTransport>,
) -> Result<RemoteAppInventory, RemoteAppError> {
    let mut target = TransportTarget::new(
        record.address.clone(),
        record.port,
        Some(record.cert_fingerprint.clone()),
    );
    target.wanted = true;

    let connected = tokio::time::timeout(CATALOG_TIMEOUT, transport.connect(&target))
        .await
        .map_err(|_| RemoteAppError::Transport("catalog connection timed out".into()))?
        .map_err(|err| match err {
            TransportError::FingerprintMismatch { .. } => {
                RemoteAppError::Transport(tr::terminal_identity_changed().into())
            }
            other => RemoteAppError::Transport(other.to_string()),
        })?;

    let iroh = connected.transport_kind == TransportKind::Iroh;
    let matches_pairing = !record.cert_fingerprint.is_empty()
        && if iroh {
            record.host_id == format!("iroh:{}", connected.peer_fingerprint)
        } else {
            !record.host_id.starts_with(deskpane_iroh::PREFIX)
        };
    if !matches_pairing {
        return Err(RemoteAppError::Transport(
            tr::terminal_identity_changed().into(),
        ));
    }

    let eff_client_id = connected.client_id(record.client_id(client_id));
    let hello = WireMessage::v1(MessageBody::Hello(Hello {
        client_id: eff_client_id,
        client_name,
        auth_token: record.auth_token.clone(),
        capabilities: Capabilities {
            keyboard: false,
            mouse_absolute: false,
            mouse_relative: false,
            clipboard_text: false,
            diagnostic_ids: true,
            remote_apps: true,
            remote_app_audio: true,
            ..Default::default()
        },
        session: Some(SessionRequest::AppCatalog),
    }));

    let mut stream = connected.stream;
    let _keep_endpoint = connected.endpoint;
    exchange_catalog(&mut stream, &record.host_id, &hello).await
}

async fn exchange_catalog<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host_id: &str,
    hello: &WireMessage,
) -> Result<RemoteAppInventory, RemoteAppError> {
    tokio::time::timeout(CATALOG_TIMEOUT, write_message(stream, hello))
        .await
        .map_err(|_| RemoteAppError::Transport("catalog handshake write timed out".into()))?
        .map_err(|e| RemoteAppError::Transport(e.to_string()))?;

    let reply = tokio::time::timeout(CATALOG_TIMEOUT, read_message(stream))
        .await
        .map_err(|_| RemoteAppError::Transport("catalog handshake response timed out".into()))?
        .map_err(|e| RemoteAppError::Transport(e.to_string()))?
        .ok_or_else(|| RemoteAppError::Transport("Host closed catalog connection".into()))?;

    match reply.body {
        MessageBody::Welcome(welcome) => {
            let Some(catalog) = welcome.app_catalog.filter(|_| welcome.capabilities.remote_apps) else {
                return Err(RemoteAppError::UnsupportedHost(
                    tr::app_unsupported_host().into(),
                ));
            };
            Ok(RemoteAppInventory {
                host_id: host_id.to_string(),
                apps: catalog.apps,
                windows: catalog.windows,
                supports_process_audio: welcome.capabilities.remote_app_audio,
                refreshed_at: Instant::now(),
            })
        }
        MessageBody::Error(err) => {
            let text = tr::peer_message(&err.message).to_string();
            match err.code {
                ErrorCode::RemoteAppUnavailable
                | ErrorCode::Unsupported
                | ErrorCode::InvalidMessage
                | ErrorCode::SessionBusy => Err(RemoteAppError::UnsupportedHost(text)),
                ErrorCode::Unauthorized | ErrorCode::ControlDisabled => {
                    Err(RemoteAppError::Restricted(text))
                }
                _ => Err(RemoteAppError::Transport(text)),
            }
        }
        _ => Err(RemoteAppError::UnsupportedHost(
            tr::app_unsupported_host().into(),
        )),
    }
}
