//! One process as client and Host at once, over real QUIC on 127.0.0.1 with a
//! synthetic desktop. Nothing here touches the user's desktop, an installed
//! service or the network.
#![cfg(any(windows, target_os = "linux"))]

use std::sync::Arc;

use deskpane_gpui::model::local_host::{HostOwner, Incoming, RoleRouter};
use deskpane_gpui::model::store::PairedHostRecord;
use deskpane_gpui::platform::local_host::{LocalHostControl, MOCK_VAR, ServiceTask};
use deskpane_gpui::transport::{HostClientEvent, HostSessionClient};
use deskpane_host::local::{ForegroundHost, ForegroundOptions, Request, Snapshot};
use deskpane_protocol::{ControlState, MessageBody, WireMessage};

type Events = async_channel::Receiver<HostClientEvent>;

struct Visitor {
    client: Arc<HostSessionClient>,
    events: Events,
    record: PairedHostRecord,
}

#[path = "support/pair.rs"]
mod pairing;
use pairing::until;

fn visit(
    runtime: &tokio::runtime::Runtime,
    dir: &std::path::Path,
    name: &str,
    status: impl Fn() -> Snapshot,
    call: impl Fn(Request),
) -> Visitor {
    let (record, transport) = pairing::pair(runtime, dir, name, status, call);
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
            HostClientEvent::Disconnected { reason, .. } => panic!("refused: {reason}"),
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

    // 1. Not started yet. The isolated run ignores any installed service.
    let control = LocalHostControl::default();
    let mut router = RoleRouter::default();
    let status = control.status();
    assert_eq!(status.owner, HostOwner::Application(false));
    assert!(status.snapshot.is_none());
    assert!(control.request(deskpane_host::local::Use::Pair.request(false)).is_err());
    for task in [
        ServiceTask::Install,
        ServiceTask::Uninstall,
        ServiceTask::Start,
        ServiceTask::Stop,
    ] {
        assert!(control.service(task).is_err(), "{task:?}");
    }

    // 2. Running is not being controlled.
    control.start_by_default().unwrap();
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
    let remote_status = || remote.call(Request::AccessStatus {}).unwrap();
    let outgoing = visit(&runtime, dir.path(), "me", remote_status, |r| {
        remote.call(r).unwrap();
    });
    let outgoing_name = until("outgoing session", || remote_status().controller);
    assert_eq!(outgoing_name, "me");
    assert_eq!(remote_status().devices[0].name, "App · me");

    // 4. A visitor watches first and is announced only on taking control.
    let visitor = visit(&runtime, dir.path(), "visitor", snapshot, |r| {
        control.request(r).unwrap();
    });
    until("incoming session", || snapshot().controller);
    let intent = |active| {
        visitor
            .client
            .send(WireMessage::v1(MessageBody::ControlState(ControlState {
                text_control_epoch: None,
                active,
                reason: "test".into(),
            })));
        until("input state", || {
            (snapshot().viewing != active).then_some(())
        });
    };
    // The client has not reported its mode yet, then reports that it watches.
    for _ in 0..2 {
        let sample = snapshot();
        assert!(sample.viewing && sample.control_notice().is_none());
        assert!(!router.observe(Some(&sample)));
        assert_eq!(router.incoming(), Incoming::Viewing);
        intent(false);
    }
    intent(true);
    assert_eq!(snapshot().control_notice().unwrap().acquisition, 1);
    assert!(router.observe(Some(&snapshot())), "announced");
    assert_eq!(router.incoming(), Incoming::Controlled);
    assert!(router.shows_host());
    #[cfg(windows)]
    let mut background = RoleRouter::default();
    #[cfg(windows)]
    {
        assert!(background.observe_quietly(Some(&snapshot())));
        assert!(!background.shows_host());
        until("notice expired while both sessions stay connected", || {
            let sample = snapshot();
            assert!(sample.controller.is_some());
            assert!(!visitor.left() && !outgoing.left());
            assert!(!background.observe_quietly(Some(&sample)));
            assert!(!background.shows_host());
            (sample.elapsed >= deskpane_host::local::NOTICE_SECONDS
                && sample.control_notice().is_none())
            .then_some(())
        });
    }

    // 5. The visitor only watches for a while. That is reported separately.
    intent(false);
    router.observe(Some(&snapshot()));
    assert_eq!(router.incoming(), Incoming::Viewing);
    assert!(snapshot().control_notice().is_none());
    intent(true);
    #[cfg(windows)]
    {
        let current = snapshot();
        assert!(current.elapsed >= deskpane_host::local::NOTICE_SECONDS);
        assert!(
            current.control_notice().is_some(),
            "late control needs a fresh notice"
        );
    }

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
    control
        .request(Request::DisconnectDesktop {
            id: snapshot().desktop.unwrap().id,
        })
        .unwrap();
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
    assert_eq!(remote_status().controller.as_ref(), Some(&outgoing_name));

    // 8. The saved pairing reconnects. It includes everything.
    visitor.connect("visitor");
    until("second visit", || snapshot().controller);
    intent(true);
    #[cfg(windows)]
    {
        background.observe_quietly(Some(&snapshot()));
        assert_eq!(background.incoming(), Incoming::Controlled);
        assert!(!background.shows_host());
    }
    assert!(
        router.observe(Some(&snapshot())),
        "a new visit is announced"
    );
    let device = snapshot().devices.remove(0);
    assert!(device.terminal && device.gamepad && device.file_transfer);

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

    // 10. Turned off, it stays off until the user turns it on again.
    control.turn_off().unwrap();
    assert_eq!(control.status().owner, HostOwner::Application(false));
    control.start_by_default().unwrap();
    assert_eq!(control.status().owner, HostOwner::Application(false));
    assert!(control.request(deskpane_host::local::Use::Pair.request(false)).is_err());
    control.turn_on().unwrap();
    assert!(snapshot().enabled);
    control.stop_application();
    control.start_by_default().unwrap();
    assert!(snapshot().enabled);
    assert!(!outgoing.left());
    assert_eq!(remote_status().controller.as_ref(), Some(&outgoing_name));
    outgoing.client.disconnect();
    visitor.client.disconnect();
    control.stop_application();
}
