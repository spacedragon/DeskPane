#![cfg(target_os = "linux")]

use deskpane_gpui::transport::{
    HostClientEvent, HostSessionClient, TerminalClientEvent, TerminalConnection,
};
use deskpane_gpui::{model::local_host::HostOwner, platform::local_host::LocalHostControl};
use deskpane_host::local::Request;
#[path = "support/pair.rs"]
mod pairing;
use pairing::until;

#[test]
fn foreground_host_starts_pauses_and_stops_without_a_desktop() {
    let profile = tempfile::tempdir().unwrap();
    // This integration binary has a single test. Set up before starting the Host.
    unsafe {
        std::env::set_var("DESKPANE_PROFILE_DIR", profile.path());
        std::env::set_var(deskpane_iroh::LOOPBACK_VAR, "1");
        std::env::remove_var("DESKPANE_MOCK_DESKTOP");
    }
    let host = LocalHostControl::default();
    assert_eq!(host.status().owner, HostOwner::Application(false));
    host.start_application().unwrap();
    assert!(host.status().snapshot.unwrap().enabled);
    host.request(Request::Pause {}).unwrap();
    assert!(!host.status().snapshot.unwrap().enabled);
    host.request(Request::Resume {}).unwrap();
    assert!(host.status().snapshot.unwrap().enabled);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let snapshot = || host.status().snapshot.unwrap();
    let (record, transport) = pairing::pair(&rt, profile.path(), "visitor", snapshot, |request| {
        host.request(request).unwrap()
    });
    host.request(Request::AllowTerminal {
        id: snapshot().devices[0].id.clone(),
    })
    .unwrap();
    let _guard = rt.enter();
    let (term, messages) = TerminalConnection::new(
        record.clone(),
        "legacy".into(),
        "visitor".into(),
        transport.clone(),
    );
    term.connect((80, 25), None);
    until("terminal open", || match messages.try_recv().ok()?.event {
        TerminalClientEvent::Ready(_) => Some(()),
        TerminalClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
        _ => None,
    });
    let (client, events) = HostSessionClient::new(transport);
    client.connect(record, "legacy".into(), "visitor".into());
    until("desktop refusal", || match events.try_recv().ok()? {
        HostClientEvent::Connected { .. } => panic!("unexpected desktop"),
        HostClientEvent::HostError { fatal: true, .. } | HostClientEvent::Disconnected { .. } => {
            Some(())
        }
        _ => None,
    });
    assert!(snapshot().controller.is_none());
    assert_eq!(snapshot().terminals, 1);
    host.close_panel();
    until("terminal stopped", || {
        match messages.try_recv().ok()?.event {
            TerminalClientEvent::Exit(_) | TerminalClientEvent::Disconnected { .. } => Some(()),
            _ => None,
        }
    });
    assert!(host.start_application().is_err());
    // The next start turns remote access on again, but only after a choice.
    let marker = profile.path().join("remote_access_on");
    std::fs::remove_file(&marker).unwrap();
    let started = |restore: bool| {
        let next = LocalHostControl::default();
        if restore {
            assert!(next.remembered());
            next.restore(false).unwrap();
        } else {
            assert!(!next.remembered());
            next.turn_on().unwrap();
        }
        next
    };
    let next = started(false);
    assert!(next.remembered());
    next.close_panel();
    let next = started(true);
    assert_eq!(next.status().owner, HostOwner::Application(true));
    assert_eq!(next.status().snapshot.unwrap().devices.len(), 1);
    next.close_panel();
    assert!(next.remembered(), "quitting is no choice");
    // Pausing and stopping are.
    let next = started(true);
    next.request(Request::Pause {}).unwrap();
    assert!(!next.remembered());
    next.request(Request::Resume {}).unwrap();
    assert!(next.remembered());
    next.request(Request::Pause {}).unwrap();
    next.close_panel();
    // Turning it on means on, although it was paused.
    let next = started(false);
    assert!(next.status().snapshot.unwrap().enabled);
    next.turn_off().unwrap();
    next.turn_off().unwrap();
    assert!(!next.remembered());
    // Paused elsewhere. The Host must not keep the port and the directory.
    let next = started(false);
    next.request(Request::Pause {}).unwrap();
    next.close_panel();
    std::fs::write(&marker, "").unwrap();
    let next = started(true);
    assert_eq!(next.status().owner, HostOwner::Application(false));
    assert!(!next.remembered());
    // A choice that cannot be saved is not silently lost, but still holds now.
    let next = started(false);
    std::fs::remove_file(&marker).unwrap();
    std::fs::create_dir(&marker).unwrap();
    assert!(next.turn_off().is_err());
    assert_eq!(next.status().owner, HostOwner::Application(false));
    std::fs::remove_dir(&marker).unwrap();
    // Deterministically close after the Host worker exists but before
    // binding any listener. A generic startup error must not pass this test.
    let (closed, receiver) = tokio::sync::watch::channel(false);
    let result =
        deskpane_host::local::ForegroundHost::start(deskpane_host::local::ForegroundOptions {
            dir: profile.path().join("racing"),
            listen: ([127, 0, 0, 1], 0).into(),
            desktop: deskpane_host::desktop::create_default_backend(false),
            input_error: Box::new(|| None),
            ordinary: || true,
            configure: Box::new(move |runtime| {
                runtime.panel_closed = Some(receiver);
                closed.send_replace(true);
            }),
        });
    let error = result.err().expect("closed panel admitted a Host");
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    // Distinguish panel cancellation from a dropped startup channel (also BrokenPipe).
    assert_eq!(error.to_string(), deskpane_i18n::panel_closed());
    assert_eq!(host.status().owner, HostOwner::Application(false));
}
