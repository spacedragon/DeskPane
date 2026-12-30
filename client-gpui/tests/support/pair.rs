use deskpane_gpui::model::store::PairedHostRecord;
use deskpane_gpui::transport::{DeskPaneTransport, IrohTransport, code::Way};
#[path = "exchange.rs"]
mod exchange;
use deskpane_host::local::{Request, Snapshot};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
pub fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Pairs with a one-time code.
pub fn pair(
    runtime: &tokio::runtime::Runtime,
    dir: &std::path::Path,
    name: &str,
    status: impl Fn() -> Snapshot,
    call: impl Fn(Request),
) -> (PairedHostRecord, Arc<DeskPaneTransport>) {
    call(deskpane_host::local::Use::Pair.request(false));
    let ticket = until("ticket", || status().addresses.ticket);
    let code = status().code.expect("pairing code");
    let transport = Arc::new(DeskPaneTransport(IrohTransport::new(
        dir.join(format!("{name}.key")),
    )));
    let endpoint = deskpane_iroh::parse_ticket(&ticket).unwrap();
    let port = endpoint.ip_addrs().find(|ip| ip.is_ipv4() && ip.ip().is_loopback()).unwrap().port();
    let record = runtime.block_on(exchange::pair(transport.0.clone(), name,
        Way::Address { host: "127.0.0.1".into(), port }, code));
    assert_eq!(record.cert_fingerprint, endpoint.id.to_string());
    let paired = status();
    assert!(paired.pending.is_none() && paired.code.is_none());
    assert!(paired.devices.iter().any(|d| {
        d.id.starts_with("iroh:") && d.name == format!("App · {name}")
    }));
    (record, transport)
}
