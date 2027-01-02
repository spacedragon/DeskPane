use std::{sync::Arc, time::Duration};

use deskpane_gpui::{
    model::{state::TransportKind, store::PairedHostRecord},
    transport::{
        BoxFuture, ConnectedTransport, FileTransferClientEvent, FileTransferConnection,
        HostTransport, TransportError, TransportTarget,
    },
};
use deskpane_host::file_transfer::pacer::VideoQueuePressure;
use deskpane_protocol::{
    ErrorCode, ErrorMessage, MessageBody, WireMessage, read_message, write_message,
};

struct Reply(Option<ErrorMessage>);

impl HostTransport for Reply {
    fn name(&self) -> &'static str {
        "handshake fixture"
    }

    fn connect<'a>(
        &'a self,
        _: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        let reply = self.0.clone();
        Box::pin(async move {
            let (stream, mut peer) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                read_message(&mut peer).await.unwrap().unwrap();
                if let Some(error) = reply {
                    write_message(&mut peer, &WireMessage::v1(MessageBody::Error(error)))
                        .await
                        .unwrap();
                }
            });
            Ok(ConnectedTransport {
                stream: Box::new(stream),
                transport_kind: TransportKind::Lan,
                peer_fingerprint: "test".into(),
                endpoint: None,
                iroh_connection: None,
            })
        })
    }
}

async fn rejection(reply: Option<ErrorMessage>) -> (Option<ErrorCode>, String, bool) {
    let (conn, events) = FileTransferConnection::new(
        PairedHostRecord {
            host_id: "test".into(),
            host_name: "Test".into(),
            address: "127.0.0.1".into(),
            port: 0,
            cert_fingerprint: "test".into(),
            auth_token: "test".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        },
        "test".into(),
        "Test".into(),
        Arc::new(Reply(reply)),
        VideoQueuePressure::new(),
    );
    conn.connect(None);
    loop {
        match tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap()
            .event
        {
            FileTransferClientEvent::Connecting => {}
            FileTransferClientEvent::Disconnected {
                code,
                reason,
                retryable,
            } => return (code, reason, retryable),
            other => panic!("unexpected event {other:?}"),
        }
    }
}

const RC2: &str = "json serialization error: unknown variant `file_transfer`, expected `desktop` or `terminal` at line 1 column 346";

#[tokio::test]
async fn rc2_rejection_recommends_updating_the_host_in_each_language() {
    for (language, action) in [
        ("en", "Update DeskPane"),
        ("zh-Hans", "更新"),
        ("zh-Hant", "更新"),
    ] {
        deskpane_i18n::apply(language);
        let (code, reason, retryable) = rejection(Some(ErrorMessage {
            code: ErrorCode::InvalidMessage,
            message: RC2.into(),
            fatal: true,
        }))
        .await;
        assert_eq!(code, Some(ErrorCode::Unsupported));
        assert!(!retryable);
        assert_eq!(reason, deskpane_i18n::ft_host_unsupported());
        assert!(reason.contains(action), "{reason}");
        assert!(!reason.contains("json"));
    }
    deskpane_i18n::apply("en");
}

#[tokio::test]
async fn unrelated_errors_and_network_loss_are_not_upgrade_prompts() {
    use ErrorCode::*;
    for (code, message) in [
        (
            InvalidMessage,
            RC2.replace("file_transfer", "another_request"),
        ),
        (InvalidMessage, RC2.replace("terminal", "another_variant")),
        (InvalidMessage, format!("{RC2} extra")),
        (FileTransferPermissionDenied, RC2.into()),
        (SessionBusy, "deskpane:control_busy".into()),
        (
            FileTransferUnavailable,
            "Console user profile unavailable".into(),
        ),
    ] {
        let (received, reason, retryable) = rejection(Some(ErrorMessage {
            code,
            message,
            fatal: true,
        }))
        .await;
        assert_eq!(received, Some(code));
        assert!(!retryable);
        assert!(!reason.contains("json"), "{reason}");
        assert_ne!(reason, deskpane_i18n::ft_host_unsupported());
    }
    let (code, _, retryable) = rejection(None).await;
    assert_eq!(code, None);
    assert!(retryable);
}
