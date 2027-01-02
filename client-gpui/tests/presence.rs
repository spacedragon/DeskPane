//! The reachability check against a temporary Host on 127.0.0.1. It must tell
//! a reachable Host from everything else and never look like a visitor.

use std::{
    net::TcpListener,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use deskpane_gpui::{
    model::store::PairedHostRecord,
    transport::presence::{Reach, Target, check},
};
use deskpane_host::{
    desktop::mock::MockDesktopBackend,
    local::{ForegroundHost, ForegroundOptions, Request},
};
use deskpane_iroh::{EndpointTicket, SecretKey, parse_ticket};

fn record(id: &str, address: String, port: u16, fingerprint: String) -> Target {
    Target {
        host: PairedHostRecord {
            host_id: id.into(),
            host_name: id.into(),
            address,
            port,
            cert_fingerprint: fingerprint,
            auth_token: "not sent by a check".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        },
        hint: None,
    }
}

fn run(targets: Vec<Target>) -> Vec<Reach> {
    let found = Arc::new(Mutex::new(Vec::new()));
    let sink = found.clone();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(check(targets, move |id, reach| {
            sink.lock().unwrap().push((id, reach))
        }));
    let mut found = found.lock().unwrap().clone();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().map(|(_, reach)| reach).collect()
}

#[test]
fn only_the_paired_host_counts_and_it_notices_no_visitor() {
    // Set before any other thread exists. This file has only this test.
    unsafe { std::env::set_var(deskpane_iroh::LOOPBACK_VAR, "1") };
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("host")).unwrap();
    std::fs::write(dir.path().join("host/iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let host = ForegroundHost::start(ForegroundOptions {
        dir: dir.path().join("host"),
        listen: ([127, 0, 0, 1], 0).into(),
        desktop: desktop.clone(),
        input_error: Box::new(|| None),
        ordinary: || true,
        configure: Box::new(|host| {
            host.video_stream_provider = None;
            host.audio_stream_provider = None;
        }),
    })
    .unwrap();
    let status = || host.call(Request::Status {}).unwrap();
    let start = Instant::now();
    let (ticket, id) = loop {
        if let Some(iroh) = status().iroh
            && let Some(ticket) = iroh.ticket
        {
            break (ticket, iroh.endpoint_id);
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    };
    // Another key at the very same address, like a replaced computer.
    let mut other = parse_ticket(&ticket).unwrap();
    other.id = SecretKey::generate().public();
    let (other_id, other) = (other.id.to_string(), EndpointTicket::new(other).to_string());
    // Accepts every connection and never answers, as a TUN proxy may do.
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = proxy.local_addr().unwrap().port();
    let (tls_port, tls_pin) = (host.address.port(), status().fingerprint);
    let targets = || {
        vec![
            record("1 quic", format!("iroh:{ticket}"), 0, id.clone()),
            record("2 other key", format!("iroh:{other}"), 0, other_id.clone()),
            record("3 broken", "iroh:nonsense".into(), 0, id.clone()),
            record("4 tls", "127.0.0.1".into(), tls_port, tls_pin.clone()),
            record("5 tls pin", "127.0.0.1".into(), tls_port, "ab".repeat(32)),
            record("6 proxy", "127.0.0.1".into(), proxy_port, tls_pin.clone()),
        ]
    };
    use Reach::*;
    for _ in 0..2 {
        assert_eq!(
            run(targets()),
            [Online, NotFound, Unknown, Online, NotFound, NotFound]
        );
        let seen = status();
        assert!(seen.controller.is_none() && seen.pending.is_none() && !seen.viewing);
        assert!(seen.desktop.is_none() && seen.devices.is_empty() && seen.terminals == 0);
        assert!(desktop.recorded_inputs().is_empty());
    }
    let targets = targets();
    drop(host);
    assert_eq!(
        run(targets),
        [NotFound, NotFound, Unknown, NotFound, NotFound, NotFound]
    );
}
