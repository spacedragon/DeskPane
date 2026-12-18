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
    let racing = LocalHostControl::default();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _ = racing.start_application();
        });
        racing.close_panel();
    });
    assert_eq!(racing.status().owner, HostOwner::Application(false));
    assert_eq!(host.status().owner, HostOwner::Application(false));
}
