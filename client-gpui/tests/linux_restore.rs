#![cfg(target_os = "linux")]
//! Port conflict handling for automatic Linux Host startup.

use deskpane_gpui::{model::local_host::HostOwner, platform::local_host::LocalHostControl};
use std::time::{Duration, Instant};

#[test]
fn a_taken_port_is_reported_once_and_recovers_when_released() {
    let home = tempfile::tempdir().unwrap();
    // This integration binary has a single test. Set up before starting the Host.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("DESKPANE_STATE_DIR", home.path().join("state"));
        for var in [
            "DESKPANE_PROFILE_DIR",
            "DESKPANE_MOCK_DESKTOP",
            deskpane_iroh::LOOPBACK_VAR,
            "XDG_CURRENT_DESKTOP",
        ] {
            std::env::remove_var(var);
        }
    }
    let held = std::net::TcpListener::bind(("0.0.0.0", deskpane_iroh::DEFAULT_QUIC_PORT));
    let next = LocalHostControl::default();
    let start = Instant::now();
    let error = next.start_by_default().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    assert_eq!(error.to_string(), deskpane_i18n::another_host_runs());
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "AddrInUse must fail fast: {:?}",
        start.elapsed()
    );
    assert_eq!(next.status().owner, HostOwner::Application(false));
    // If this test held the port itself, releasing it lets the next retry start.
    if let Ok(listener) = held {
        drop(listener);
        next.start_by_default().unwrap();
        assert_eq!(next.status().owner, HostOwner::Application(true));
        next.close_panel();
    }
}
