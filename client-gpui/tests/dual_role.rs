//! One process as client and Host at once, over real QUIC on 127.0.0.1 with a
//! synthetic desktop. Nothing here touches the user's desktop, an installed
//! service or the network.
#![cfg(any(windows, target_os = "linux"))]

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use deskpane_gpui::model::local_host::{HostOwner, Incoming, RoleRouter};
use deskpane_gpui::model::store::PairedHostRecord;
use deskpane_gpui::platform::local_host::{LocalHostControl, MOCK_VAR, ServiceTask};
use deskpane_gpui::transport::{
    DeskPaneTransport, HostClientEvent, HostSessionClient, IrohTransport,
};
use deskpane_host::local::{ForegroundHost, ForegroundOptions, Request, Snapshot};
use deskpane_protocol::{ControlState, MessageBody, WireMessage};

type Events = async_channel::Receiver<HostClientEvent>;

struct Visitor {
    client: Arc<HostSessionClient>,
    events: Events,
    record: PairedHostRecord,
}

fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Pairs with a one-time code and the local user's approval, then connects.
fn visit(
    runtime: &tokio::runtime::Runtime,
    dir: &std::path::Path,
    name: &str,
    status: impl Fn() -> Snapshot,
    call: impl Fn(Request),
) -> Visitor {
    call(Request::Generate {});
    let ticket = until("ticket", || status().addresses.ticket);
    let code = status().code.expect("pairing code");
    let transport = Arc::new(DeskPaneTransport(IrohTransport::new(
        dir.join(format!("{name}.key")),
    )));
    let address = format!("iroh:{ticket}");
    let pairing = runtime.spawn(HostSessionClient::pair_async(
        transport.clone(),
        address.clone(),
        0,
        None,
        "legacy".into(),
        name.into(),
        code,
    ));
    // A correct code alone is not enough. Nobody is paired until approval.
    let (id, asked) = until("pairing request", || status().pending);
    assert_eq!(asked, name);
    assert!(!status().devices.iter().any(|d| d.name == name));
    call(Request::Review { id: id.clone() });
    call(Request::Approve { id });
    let outcome = runtime.block_on(pairing).unwrap().unwrap();
    assert!(outcome.approved);
    let record = PairedHostRecord {
        host_id: outcome.host_id,
        host_name: outcome.host_name,
        address,
        port: 0,
        cert_fingerprint: outcome.cert_fingerprint,
        auth_token: outcome.auth_token.unwrap(),
        clipboard_enabled: false,
        selected_display_id: None,
    };
    let _guard = runtime.enter();
    let (client, events) = HostSessionClient::new(transport);
    let visitor = Visitor {
        client: client.into(),
        events,
        record,
    };
    visitor.connect(name);
    visitor
}

impl Visitor {
    fn connect(&self, name: &str) {
        self.client
            .connect(self.record.clone(), "legacy".into(), name.into());
        until("connected", || match self.events.try_recv().ok()? {
            HostClientEvent::Connected { .. } => Some(()),
            HostClientEvent::Disconnected { reason } => panic!("refused: {reason}"),
            _ => None,
        });
    }

    fn left(&self) -> bool {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .any(|e| matches!(e, HostClientEvent::Disconnected { .. }))
    }
}

#[test]
fn incoming_control_switches_roles_and_leaves_outgoing_sessions_alone() {
    let dir = tempfile::tempdir().unwrap();
    // Set before any other thread exists. This file has only this test.
    unsafe {
        std::env::set_var("DESKPANE_PROFILE_DIR", dir.path());
        std::env::set_var(MOCK_VAR, "1");
        std::env::set_var(deskpane_iroh::LOOPBACK_VAR, "1");
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();

    // 1. Off by default. The isolated run ignores any installed service.
    let control = LocalHostControl::default();
    let mut router = RoleRouter::default();
    let status = control.status();
    assert_eq!(status.owner, HostOwner::Application(false));
    assert!(status.snapshot.is_none());
    assert!(control.request(Request::Generate {}).is_err());
    for task in [
        ServiceTask::Install,
        ServiceTask::Uninstall,
        ServiceTask::Start,
        ServiceTask::Stop,
    ] {
        assert!(control.service(task).is_err(), "{task:?}");
    }

    // 2. Running is not being controlled.
    control.start_application().unwrap();
    let snapshot = || control.status().snapshot.expect("running Host");
    assert!(snapshot().enabled);
    assert!(!router.observe(Some(&snapshot())));
    assert_eq!(
        (router.incoming(), router.shows_host()),
        (Incoming::Idle, false)
    );

    // 3. This computer controls another one.
    let remote = ForegroundHost::start(ForegroundOptions {
        dir: dir.path().join("remote"),
        listen: ([127, 0, 0, 1], 0).into(),
        desktop: Arc::new(deskpane_host::desktop::mock::MockDesktopBackend::default()),
        input_error: Box::new(|| None),
        ordinary: || true,
        configure: Box::new(|host| {
            // Never capture the real screen or sound, whatever a peer asks.
            host.video_stream_provider = None;
            host.audio_stream_provider = None;
        }),
    })
    .unwrap();
    let remote_status = || remote.call(Request::Status {}).unwrap();
    let outgoing = visit(&runtime, dir.path(), "me", remote_status, |r| {
        remote.call(r).unwrap();
    });
    until("outgoing session", || remote_status().controller);

    // 4. A visitor takes control of this computer.
    let visitor = visit(&runtime, dir.path(), "visitor", snapshot, |r| {
        control.request(r).unwrap();
    });
    until("incoming session", || snapshot().controller);
    assert!(router.observe(Some(&snapshot())), "announced");
    assert_eq!(router.incoming(), Incoming::Controlled);
    assert!(router.shows_host());

    // 5. The visitor only watches for a while. That is reported separately.
    let intent = |active| {
        visitor
            .client
            .send(WireMessage::v1(MessageBody::ControlState(ControlState {
                active,
                reason: "test".into(),
            })));
        until("input state", || {
            (snapshot().viewing != active).then_some(())
        });
    };
    intent(false);
    router.observe(Some(&snapshot()));
    assert_eq!(router.incoming(), Incoming::Viewing);
    intent(true);

    // 6. Back to the client without ending the visit.
    router.dismiss();
    router.observe(Some(&snapshot()));
    assert_eq!(
        (router.incoming(), router.shows_host()),
        (Incoming::Controlled, false)
    );
    router.reopen();

    // 7. The local user ends it. The Host keeps running, and so does the
    // outgoing session.
    control.request(Request::Disconnect {}).unwrap();
    until("visitor gone", || visitor.left().then_some(()));
    until("slot free", || {
        snapshot().controller.is_none().then_some(())
    });
    router.observe(Some(&snapshot()));
    assert_eq!(
        (router.incoming(), router.shows_host()),
        (Incoming::Idle, false)
    );
    assert!(snapshot().enabled);
    assert!(!outgoing.left());
    assert_eq!(remote_status().controller.as_deref(), Some("me"));

    // 8. The saved pairing reconnects. Terminals need their own permission.
    visitor.connect("visitor");
    until("second visit", || snapshot().controller);
    assert!(
        router.observe(Some(&snapshot())),
        "a new visit is announced"
    );
    let device = snapshot().devices.remove(0);
    assert!(!device.terminal);
    control
        .request(Request::AllowTerminal {
            id: device.id.clone(),
        })
        .unwrap();
    assert!(snapshot().devices[0].terminal);
    assert!(
        control
            .request(Request::DenyTerminal {
                id: "nobody".into()
            })
            .is_err()
    );

    // 9. Revoking ends the visit and the pairing.
    control.request(Request::Revoke { id: device.id }).unwrap();
    until("revoked", || visitor.left().then_some(()));
    until("slot free", || {
        snapshot().controller.is_none().then_some(())
    });
    assert!(snapshot().devices.is_empty());
    visitor
        .client
        .connect(visitor.record.clone(), "legacy".into(), "visitor".into());
    until("refusal", || match visitor.events.try_recv().ok()? {
        HostClientEvent::Connected { .. } => panic!("a revoked device connected"),
        HostClientEvent::HostError { fatal: true, .. } | HostClientEvent::Disconnected { .. } => {
            Some(())
        }
        _ => None,
    });
    assert!(snapshot().controller.is_none());

    // 10. Pausing survives a restart of the Host. The client side is untouched.
    control.request(Request::Pause {}).unwrap();
    control.stop_application();
    assert_eq!(control.status().owner, HostOwner::Application(false));
    control.start_application().unwrap();
    assert!(!snapshot().enabled);
    assert!(snapshot().code.is_none());
    assert!(control.request(Request::Generate {}).is_err());
    assert!(!outgoing.left());
    assert_eq!(remote_status().controller.as_deref(), Some("me"));
    outgoing.client.disconnect();
    visitor.client.disconnect();
    control.stop_application();
}
