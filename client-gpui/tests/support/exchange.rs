//! Exercise the production long-term exchange with an isolated pending store.
use deskpane_gpui::{
    model::{pending::PendingStore, store::PairedHostRecord},
    transport::{
        IrohTransport,
        code::{Codes, Plan, Request, Way},
        directory::Directory,
    },
};
use std::sync::Arc;

pub async fn pair(device: IrohTransport, name: &str, way: Way, code: String) -> PairedHostRecord {
    let dir = tempfile::tempdir().unwrap();
    let codes = Codes::new(
        device,
        Arc::new(Directory::new("off")),
        Arc::new(PendingStore::new(dir.path().join("pending.json"))),
    );
    let grant = codes
        .run(Request {
            plan: Plan::New(way),
            name: name.into(),
            code: zeroize::Zeroizing::new(code),
        })
        .await
        .unwrap();
    assert!(grant.visit.is_none());
    grant.record
}
