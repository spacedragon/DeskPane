//! One still picture of a temporary Host on 127.0.0.1, over real QUIC and TLS,
//! without a session. The desktop is synthetic.

use std::sync::Arc;

use deskpane_gpui::{
    model::{last_picture, store::PairedHostRecord},
    transport::{
        DeskPaneTransport, IrohTransport,
        presence::Target,
        snapshot::{SnapshotError, fetch},
    },
};
use deskpane_host::{
    desktop::mock::MockDesktopBackend,
    local::{ForegroundHost, ForegroundOptions, Request},
};
use deskpane_iroh::{EndpointAddr, EndpointTicket, parse_ticket};

#[path = "support/pair.rs"]
mod pairing;

#[test]
fn a_paired_device_gets_one_picture_and_never_looks_like_a_visitor() {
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
            // A snapshot must work without any stream.
            host.video_stream_provider = None;
            host.audio_stream_provider = None;
        }),
    })
    .unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let status = || host.call(Request::Status {}).unwrap();
    let pair = |name| {
        pairing::pair(&runtime, dir.path(), name, status, |r| {
            host.call(r).unwrap();
        })
    };
    let request = |(record, transport): &(PairedHostRecord, Arc<DeskPaneTransport>)| {
        runtime.block_on(fetch(transport.clone(), record.clone(), "legacy".into(), "me".into()))
    };
    let ask = |device: &_| {
        let answer = request(device);
        let seen = status();
        assert!(seen.controller.is_none() && !seen.viewing && seen.desktop.is_none());
        assert!(desktop.recorded_inputs().is_empty() && desktop.wakes() == 0);
        answer
    };

    let first = pair("first");
    assert_eq!(ask(&first), Err(SnapshotError::Unsupported), "no pictures here");

    *desktop.still.lock().unwrap() = Some(Box::new(|| Err("locked".into())));
    assert_eq!(ask(&first), Err(SnapshotError::Unavailable), "locked");

    *desktop.still.lock().unwrap() = Some(Box::new(|| {
        Ok(image::RgbImage::from_fn(960, 540, |x, y| image::Rgb([x as u8, y as u8, 90])))
    }));
    let second = pair("second");
    let jpeg = ask(&second).expect("a picture");
    assert_eq!(last_picture::decode(&jpeg).unwrap().dimensions(), (960, 540));
    let picture = host.call(Request::TrayStatus {}).unwrap().picture.expect("a notice");
    assert_eq!(picture.name, "second");
    let log = std::fs::read_to_string(dir.path().join("host/snapshots.log")).unwrap();
    assert_eq!(log.lines().count(), 1, "one line per picture");
    assert_eq!(ask(&second), Err(SnapshotError::Unavailable), "not again");

    let (mut record, transport) = pair("third");
    record.auth_token = "withdrawn".into();
    assert_eq!(ask(&(record, transport)), Err(SnapshotError::Revoked));

    // The Host moved: nothing answers at the saved address any more, but the
    // same key announces another one.
    let (moved, transport) = pair("fourth");
    drop(transport);
    let ticket = moved.address.strip_prefix("iroh:").unwrap().to_owned();
    let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let old = EndpointAddr::new(parse_ticket(&ticket).unwrap().id)
        .with_ip_addr(gone.local_addr().unwrap());
    let mut target = Target {
        host: PairedHostRecord {
            address: format!("iroh:{}", EndpointTicket::new(old)),
            ..moved
        },
        hint: None,
    };
    let fresh = || Arc::new(DeskPaneTransport(IrohTransport::new(dir.path().join("fourth.key"))));
    assert_eq!(ask(&(target.host.clone(), fresh())), Err(SnapshotError::Unreachable));
    target.hint = Some(ticket);
    target.host.address = target.address().unwrap();
    assert!(ask(&(target.host, fresh())).is_ok(), "at the announced address");

    host.call(Request::Pause {}).unwrap();
    assert_eq!(ask(&first), Err(SnapshotError::Denied), "paused");
    drop(host);
    assert_eq!(request(&first), Err(SnapshotError::Unreachable));
}
