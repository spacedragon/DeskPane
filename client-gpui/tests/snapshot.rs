//! One blurred preview of a temporary Host on 127.0.0.1, over real QUIC,
//! without a session. The desktop is synthetic.

use std::sync::Arc;

use deskpane_gpui::{
    model::store::PairedHostRecord,
    transport::{
        DeskPaneTransport, IrohTransport,
        presence::Target,
        snapshot::{SnapshotError, fetch},
    },
};
use deskpane_host::{
    desktop::mock::MockDesktopBackend,
    local::{ForegroundHost, ForegroundOptions, Request},
    preview::frost_bgra,
};
use deskpane_iroh::{EndpointAddr, EndpointTicket, parse_ticket};

#[path = "support/pair.rs"]
mod pairing;

/// Two pixels, repeated all over the synthetic desktop.
const SHARP: [u8; 8] = [0, 0, 0, 0, 255, 255, 255, 0];

#[test]
fn a_paired_device_gets_a_blurred_preview_and_never_looks_like_a_visitor() {
    // Set before any other thread exists. This file has only this test.
    unsafe { std::env::set_var(deskpane_iroh::LOOPBACK_VAR, "1") };
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("host")).unwrap();
    std::fs::write(dir.path().join("host/iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let start = || {
        ForegroundHost::start(ForegroundOptions {
            dir: dir.path().join("host"),
            listen: ([127, 0, 0, 1], 0).into(),
            desktop: desktop.clone(),
            input_error: Box::new(|| None),
            ordinary: || true,
            configure: Box::new(|host| {
                // A preview must work without any stream.
                host.video_stream_provider = None;
                host.audio_stream_provider = None;
            }),
        })
        .unwrap()
    };
    let host = start();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let status = || host.call(Request::Status {}).unwrap();
    let pairing_status = || host.call(Request::PrivateStatus {}).unwrap();
    let pair = |name| {
        pairing::pair(&runtime, dir.path(), name, pairing_status, |r| {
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
    assert_eq!(ask(&first), Err(SnapshotError::Unsupported), "no previews here");

    *desktop.preview.lock().unwrap() = Some(Box::new(|| Err("locked".into())));
    assert_eq!(ask(&first), Err(SnapshotError::NotNow), "locked");

    *desktop.preview.lock().unwrap() = Some(Box::new(|| {
        let bgra: Vec<_> = SHARP.iter().copied().cycle().take(640 * 400 * 4).collect();
        Ok(frost_bgra(640, 400, 640 * 4, &bgra).unwrap())
    }));
    let second = pair("second");
    let colors: Vec<_> = ask(&second).expect("a preview").rgb().collect();
    // The sharp picture has nothing but black and white columns.
    assert!(colors.iter().all(|c| (100..156).contains(c)), "{colors:?}");
    assert_eq!(ask(&second), Err(SnapshotError::NotNow), "not in a loop");

    // Another key with the token of a paired device, or a wrong token.
    let (stranger, _) = pair("third");
    let other = Arc::new(DeskPaneTransport(IrohTransport::new(dir.path().join("other.key"))));
    assert_eq!(ask(&(stranger.clone(), other)), Err(SnapshotError::Revoked));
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
        host: PairedHostRecord { address: format!("iroh:{}", EndpointTicket::new(old)), ..moved },
        hint: None,
    };
    let fresh = || Arc::new(DeskPaneTransport(IrohTransport::new(dir.path().join("fourth.key"))));
    assert_eq!(ask(&(target.host.clone(), fresh())), Err(SnapshotError::NotNow));
    target.hint = Some(ticket);
    target.host.address = target.address().unwrap();
    assert!(ask(&(target.host, fresh())).is_ok(), "at the announced address");

    host.call(Request::Pause {}).unwrap();
    assert_eq!(ask(&first), Err(SnapshotError::NotNow), "remote access is off");
    drop(host);
    assert_eq!(request(&first), Err(SnapshotError::NotNow), "offline");

    // Neither side leaves a sharp picture in a file.
    let mut folders = vec![dir.path().to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
                continue;
            }
            let bytes = std::fs::read(entry.path()).unwrap();
            let image = [&b"\xff\xd8\xff"[..], b"\x89PNG", b"BM", b"RIFF"];
            assert!(!image.iter().any(|magic| bytes.starts_with(magic)), "{entry:?}");
            assert!(!bytes.windows(SHARP.len()).any(|w| w == SHARP), "{entry:?}");
        }
    }
}
