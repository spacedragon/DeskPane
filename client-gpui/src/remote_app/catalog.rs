//! Lightweight authenticated `AppCatalog` query client for listing authorized
//! launchable applications and attachable running windows on a paired Host.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use deskpane_i18n as tr;
use deskpane_protocol::{
    Capabilities, ErrorCode, Hello, MessageBody, PreviewImage, RemoteAppSnapshotRequest,
    SessionRequest, WireMessage, REMOTE_APP_MAX_SNAPSHOT_WINDOWS, read_message, write_message,
};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{RemoteAppError, RemoteAppInventory};
use crate::model::store::PairedHostRecord;
use crate::transport::HostTransport;

const CATALOG_TIMEOUT: Duration = Duration::from_secs(8);
const SNAPSHOTS_BATCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Connects to a paired Host over an independent `AppCatalog` session and retrieves
/// its authorized launchable application catalog and open windows list.
///
/// Missing capabilities indicate an unsupported Host. An invalid initial
/// message can also mean a malformed request, so preserve the distinction.
pub async fn fetch_remote_app_inventory(
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    transport: Arc<dyn HostTransport>,
) -> Result<RemoteAppInventory, RemoteAppError> {
    let record = record.effective_pairing(&client_id);
    let mut connected = super::connect_paired(&record, transport.as_ref(), CATALOG_TIMEOUT).await?;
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
            remote_app_snapshots: true,
            local_synced_cursor: true,
            ..Default::default()
        },
        session: Some(SessionRequest::AppCatalog),
    }));

    let started = Instant::now();
    let reply = exchange_catalog(&mut connected.stream, &hello).await.inspect_err(|_| {
        transport.recheck_pairing(&record);
    })?;
    match reply.body {
        MessageBody::Welcome(welcome) => {
            let Some(catalog) = welcome.app_catalog.filter(|_| welcome.capabilities.remote_apps) else {
                return Err(RemoteAppError::UnsupportedHost(
                    tr::app_unsupported_host().into(),
                ));
            };
            if let Some(endpoint) = &mut connected.endpoint {
                endpoint.accepted();
            }
            transport.pairing_verified(&record, started);
            Ok(RemoteAppInventory {
                host_id: record.host_id.clone(),
                apps: catalog.apps,
                windows: catalog.windows,
                supports_process_audio: welcome.capabilities.remote_app_audio,
                supports_app_snapshots: welcome.capabilities.remote_app_snapshots,
                refreshed_at: Instant::now(),
            })
        }
        MessageBody::Error(err) => {
            transport.refusal(&record, &err);
            let text = super::handshake_error(&err);
            match err.code {
                ErrorCode::RemoteAppUnavailable
                | ErrorCode::Unsupported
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

async fn exchange_catalog<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    hello: &WireMessage,
) -> Result<WireMessage, RemoteAppError> {
    tokio::time::timeout(CATALOG_TIMEOUT, write_message(stream, hello))
        .await
        .map_err(|_| RemoteAppError::Transport("catalog handshake write timed out".into()))?
        .map_err(|e| RemoteAppError::Transport(e.to_string()))?;

    let reply = tokio::time::timeout(CATALOG_TIMEOUT, read_message(stream))
        .await
        .map_err(|_| RemoteAppError::Transport("catalog handshake response timed out".into()))?
        .map_err(|e| RemoteAppError::Transport(e.to_string()))?
        .ok_or_else(|| RemoteAppError::Transport("Host closed catalog connection".into()))?;
    Ok(reply)
}

/// Fetches static lightly-frosted snapshots for up to `REMOTE_APP_MAX_SNAPSHOT_WINDOWS`
/// running windows over an authenticated `AppCatalog` connection.
///
/// Older Hosts that do not advertise `capabilities.remote_app_snapshots` return an
/// empty map cleanly without error so the UI falls back to placeholders.
pub async fn fetch_remote_app_snapshots(
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    mut window_ids: Vec<String>,
    transport: Arc<dyn HostTransport>,
) -> Result<HashMap<String, Option<PreviewImage>>, RemoteAppError> {
    window_ids.truncate(REMOTE_APP_MAX_SNAPSHOT_WINDOWS);
    if window_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let record = record.effective_pairing(&client_id);
    let mut connected = super::connect_paired(&record, transport.as_ref(), CATALOG_TIMEOUT).await?;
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
            remote_app_audio: false,
            remote_app_snapshots: true,
            local_synced_cursor: false,
            ..Default::default()
        },
        session: Some(SessionRequest::AppCatalog),
    }));

    let started = Instant::now();
    let reply = exchange_catalog(&mut connected.stream, &hello)
        .await
        .inspect_err(|_| {
            transport.recheck_pairing(&record);
        })?;
    match reply.body {
        MessageBody::Welcome(welcome) => {
            if let Some(endpoint) = &mut connected.endpoint {
                endpoint.accepted();
            }
            transport.pairing_verified(&record, started);
            if !welcome.capabilities.remote_apps || !welcome.capabilities.remote_app_snapshots {
                return Ok(HashMap::new());
            }
        }
        MessageBody::Error(err) => {
            transport.refusal(&record, &err);
            return Err(RemoteAppError::Restricted(super::handshake_error(&err)));
        }
        _ => return Ok(HashMap::new()),
    }

    let req = WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
        RemoteAppSnapshotRequest { window_ids },
    ));
    tokio::time::timeout(CATALOG_TIMEOUT, write_message(&mut connected.stream, &req))
        .await
        .map_err(|_| RemoteAppError::Transport("snapshot request write timed out".into()))?
        .map_err(|e| RemoteAppError::Transport(e.to_string()))?;

    let mut out = HashMap::new();
    let deadline = Instant::now() + SNAPSHOTS_BATCH_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let next = match tokio::time::timeout(remaining, read_message(&mut connected.stream)).await
        {
            Ok(Ok(Some(msg))) => msg,
            Ok(Ok(None)) | Err(_) => break,
            Ok(Err(e)) => return Err(RemoteAppError::Transport(e.to_string())),
        };
        match next.body {
            MessageBody::RemoteAppSnapshot(snap) => {
                out.insert(snap.window_id, snap.image);
                if out.len() >= REMOTE_APP_MAX_SNAPSHOT_WINDOWS {
                    // Drain or exit cleanly after reaching the protocol bound.
                    continue;
                }
            }
            MessageBody::RemoteAppSnapshotsDone => break,
            MessageBody::Error(err) => {
                if err.code == ErrorCode::Unauthorized || err.code == ErrorCode::ControlDisabled {
                    transport.refusal(&record, &err);
                }
                break;
            }
            _ => {}
        }
    }
    Ok(out)
}
