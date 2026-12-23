//! One still picture of a temporary Host on 127.0.0.1, over real QUIC and TLS,
//! without a session. The desktop is synthetic.

use std::sync::Arc;

use deskpane_gpui::{
    model::{last_picture, store::PairedHostRecord},
    transport::{
        DeskPaneTransport,
        snapshot::{SnapshotError, fetch},
    },
};
use deskpane_host::{
    desktop::mock::MockDesktopBackend,
    local::{ForegroundHost, ForegroundOptions, Request},
};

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

    *desktop.still.lock().unwrap() = Some(Err("locked".into()));
    assert_eq!(ask(&first), Err(SnapshotError::Unavailable), "locked");

    let picture = image::RgbImage::from_fn(960, 540, |x, y| image::Rgb([x as u8, y as u8, 90]));
    *desktop.still.lock().unwrap() = Some(Ok(picture));
    let second = pair("second");
    let jpeg = ask(&second).expect("a picture");
    assert_eq!(last_picture::decode(&jpeg).unwrap().dimensions(), (960, 540));
    assert_eq!(ask(&second), Err(SnapshotError::Unavailable), "not again at once");

    let (mut record, transport) = pair("third");
    record.auth_token = "withdrawn".into();
    assert_eq!(ask(&(record, transport)), Err(SnapshotError::Revoked));

    drop(host);
    assert_eq!(request(&first), Err(SnapshotError::Unavailable));
}
