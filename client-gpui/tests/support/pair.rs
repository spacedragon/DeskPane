use deskpane_gpui::model::store::PairedHostRecord;
use deskpane_gpui::transport::{DeskPaneTransport, HostSessionClient, IrohTransport};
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

/// Pairs with a one-time code and the local user's approval.
pub fn pair(
    runtime: &tokio::runtime::Runtime,
    dir: &std::path::Path,
    name: &str,
    status: impl Fn() -> Snapshot,
    call: impl Fn(Request),
) -> (PairedHostRecord, Arc<DeskPaneTransport>) {
    call(Request::Generate {});
    let ticket = until("ticket", || status().addresses.ticket);
    let code = status().code.expect("pairing code");
    let transport = Arc::new(DeskPaneTransport(IrohTransport::new(
        dir.join(format!("{name}.key")),
    )));
    let address = format!("iroh:{ticket}");
    let pairing = runtime.spawn(HostSessionClient::pair_async(
        transport.clone(),
        address.clone(),
        0,
        None,
        "legacy".into(),
        name.into(),
        code,
    ));
    // A correct code alone is not enough. Nobody is paired until approval.
    let (id, asked) = until("pairing request", || status().pending);
    assert_eq!(asked, name);
    assert!(!status().devices.iter().any(|d| d.name == name));
    call(Request::Review { id: id.clone() });
    call(Request::Approve { id });
    let outcome = runtime.block_on(pairing).unwrap().unwrap();
    assert!(outcome.approved);
    let record = PairedHostRecord {
        host_id: outcome.host_id,
        host_name: outcome.host_name,
        address,
        port: 0,
        cert_fingerprint: outcome.cert_fingerprint,
        auth_token: outcome.auth_token.unwrap(),
        clipboard_enabled: false,
        selected_display_id: None,
    };
    (record, transport)
}
