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
        // A separate profile alone still inherits the user's desktop and portal.
        std::env::set_var("HOME", profile.path());
        std::env::set_var("XDG_RUNTIME_DIR", profile.path());
        std::env::set_var("DESKPANE_PROFILE_DIR", profile.path());
        std::env::set_var(deskpane_iroh::LOOPBACK_VAR, "1");
        for var in [
            "DESKPANE_MOCK_DESKTOP",
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_TYPE",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "GAMESCOPE_WAYLAND_DISPLAY",
            "DISPLAY",
            "XAUTHORITY",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
        ] {
            std::env::remove_var(var);
        }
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
    // Use the real request path and retain the poll result until after a
    // newer action has completed. A stale result cannot restore the offer.
    use deskpane_host::local::{OfferStatus, Use};
    let mut controls = deskpane_gpui::model::local_host::OfferControls::default();
    for purpose in [Use::Pair, Use::Temporary] {
        controls.purpose = purpose;
        host.request(controls.purpose.request(false)).unwrap();
        let shown = snapshot();
        let old = controls.revision();
        assert!(controls.observe(old, Some(&shown)));
        let offer = shown.access.as_ref().unwrap();
        assert_eq!(offer.purpose, purpose);
        assert_eq!(offer.status, OfferStatus::Open);
        let action = controls.invalidate();
        host.request(Request::VoidCode { expected: offer.offer_id() }).unwrap();
        let closed = snapshot();
        assert_eq!(closed.access.as_ref().unwrap().status, OfferStatus::Withdrawn);
        assert!(controls.observe(action, Some(&closed)));
        assert!(!controls.observe(old, Some(&shown)));
        assert_eq!(controls.purpose, Use::Temporary);
        controls.purpose = purpose;
        controls.reset();
        host.request(controls.purpose.request(false)).unwrap();
        assert_eq!(snapshot().access.unwrap().purpose, Use::Temporary);
    }
    let (record, transport) = pairing::pair(&rt, profile.path(), "visitor", snapshot, |request| {
        host.request(request).unwrap()
    });
    // Nothing to allow: the pairing includes terminals, and system sharing
    // reports why this headless environment cannot share the desktop.
    assert!(snapshot().devices[0].terminal);
    let sharing = snapshot()
        .system_sharing
        .expect("Linux foreground Host must report system sharing status");
    assert!(!sharing.setup.supported());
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
    let reason = until("desktop refusal", || match events.try_recv().ok()? {
        HostClientEvent::Connected { .. } => panic!("unexpected desktop"),
        HostClientEvent::HostError {
            fatal: true,
            message,
            ..
        } => Some(message),
        HostClientEvent::Disconnected { reason, .. } => Some(reason),
        _ => None,
    });
    assert!(
        !reason.contains("deskpane:"),
        "refusal leaked raw diagnostic ID: {reason}"
    );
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
