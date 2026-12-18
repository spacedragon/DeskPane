#![cfg(target_os = "linux")]

use deskpane_gpui::{model::local_host::HostOwner, platform::local_host::LocalHostControl};
use deskpane_host::local::Request;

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
    host.stop_application();
    assert_eq!(host.status().owner, HostOwner::Application(false));
}
