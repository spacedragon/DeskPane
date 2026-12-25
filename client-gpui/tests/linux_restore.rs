#![cfg(target_os = "linux")]
//! Remote access turned on again at the next start, outside a test profile.

use deskpane_gpui::{model::local_host::HostOwner, platform::local_host::LocalHostControl};
use std::time::{Duration, Instant};

#[test]
fn a_taken_port_is_reported_once_and_a_chosen_state_directory_is_remembered() {
    let home = tempfile::tempdir().unwrap();
    // This integration binary has a single test. Set up before starting the Host.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("DESKPANE_STATE_DIR", home.path().join("state"));
        std::env::set_var(deskpane_iroh::LOOPBACK_VAR, "1");
        for var in ["DESKPANE_PROFILE_DIR", "DESKPANE_MOCK_DESKTOP", "XDG_CURRENT_DESKTOP"] {
            std::env::remove_var(var);
        }
    }
    // Nothing has created the directory of the application yet.
    let host = LocalHostControl::default();
    host.turn_on().unwrap();
    assert!(host.remembered());
    host.close_panel();

    // Another program holds the port and keeps it. If it is not this test, all
    // the better.
    unsafe { std::env::remove_var(deskpane_iroh::LOOPBACK_VAR) };
    let _held = std::net::TcpListener::bind(("0.0.0.0", deskpane_iroh::DEFAULT_QUIC_PORT));
    let next = LocalHostControl::default();
    assert!(next.remembered());
    let start = Instant::now();
    let error = next.restore(false).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    assert_eq!(next.status().owner, HostOwner::Application(false));
    // The user did not turn it off.
    assert!(next.remembered());
}
