use super::*;
use std::future::Future;

// Poll up to the blocked transaction without giving another task a turn.
async fn queued<F: Future>(mut f: std::pin::Pin<&mut F>) {
    tokio::select! {
        biased;
        _ = &mut f => panic!("transaction was not blocked"),
        _ = std::future::ready(()) => (),
    }
}

#[tokio::test]
async fn revoke_after_redemption_before_queueing_wins() {
    let dir = tempfile::tempdir().unwrap();
    let host = managed(dir.path());
    let rt = &host.runtime;
    let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
    assert!(submit(&host, "visitor", &code).await);
    let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
    let stall = rt.store.stall_next_save();
    let (tx, redeemed) = tokio::sync::oneshot::channel();
    *rt.saves.redeemed.lock().unwrap() = Some(tx);
    let (saved, (approved, removed)) = tokio::join!(
        rt.set_clipboard_allowed(false),
        async {
            let resume = stall.await.unwrap();
            let pair = submit(&host, "visitor", &code);
            tokio::pin!(pair);
            queued(pair.as_mut()).await;
            let proceed = redeemed.await.unwrap();
            let revoke = rt.revoke_client("visitor");
            tokio::pin!(revoke);
            queued(revoke.as_mut()).await;
            assert!(rt.state.lock().await.paired_clients.is_empty());
            proceed.send(()).unwrap();
            queued(pair.as_mut()).await;
            drop(resume);
            tokio::join!(pair, revoke)
        },
    );
    saved.unwrap();
    assert!(removed.unwrap());
    assert!(!approved);
    assert!(rt.store.read_state().unwrap().paired_clients.is_empty());
    assert!(rt.state.lock().await.paired_clients.is_empty());
}

#[tokio::test]
async fn resume_cancelled_before_commit_stays_closed() {
    for pause in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        host.apply(Request::Pause {}).await.unwrap();
        let rt = &host.runtime;
        let stall = rt.store.stall_next_save();
        let resume = tokio::select! {
            _ = host.apply(Request::Resume {}) => panic!("resumed before commit"),
            resume = stall => resume.unwrap(),
        };
        if pause {
            let close = host.apply(Request::Pause {});
            tokio::pin!(close);
            queued(close.as_mut()).await;
            drop(resume);
            close.await.unwrap();
        } else {
            drop(resume);
        }
        rt.refresh_state().await.unwrap();
        assert!(!host.apply(Request::PanelStatus {}).await.unwrap().enabled);
        assert!(!*rt.service_gate.as_ref().unwrap().borrow());
        assert!(!rt.state.lock().await.control_enabled);
        assert!(!rt.store.load_state().unwrap().control_enabled);
    }
}

#[tokio::test]
async fn a_committed_resume_survives_the_caller_leaving() {
    let dir = tempfile::tempdir().unwrap();
    let host = managed(dir.path());
    host.apply(Request::Pause {}).await.unwrap();
    let rt = &host.runtime;
    let stall = rt.store.stall_next_save();
    let mut gate = rt.service_gate.as_ref().unwrap().subscribe();
    {
        let request = host.apply(Request::Resume {});
        tokio::pin!(request);
        let resume = tokio::select! {
            _ = &mut request => panic!("resumed before commit"),
            resume = stall => resume.unwrap(),
        };
        // Hold publication until the disk worker has completed the rename,
        // then drop the pipe request before publication can run.
        let _state = rt.state.lock().await;
        drop(resume);
        rt.saves.disk.run(|| ()).await.unwrap();
        assert!(rt.store.read_state().unwrap().control_enabled);
    }
    tokio::time::timeout(Duration::from_secs(2), gate.changed()).await.unwrap().unwrap();
    assert!(*gate.borrow());
    assert!(rt.state.lock().await.control_enabled);
    assert!(host.apply(Request::PanelStatus {}).await.unwrap().enabled);
}

#[tokio::test]
async fn last_slot_in_flight_preserves_the_next_code() {
    let dir = tempfile::tempdir().unwrap();
    let host = full_service(dir.path()).await;
    let rt = &host.runtime;
    rt.revoke_client("visitor-0").await.unwrap();
    let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
    let stall = rt.store.stall_next_save();
    let (first, (reply, code, window)) = tokio::join!(
        submit(&host, "last", &code),
        async {
            let resume = stall.await.unwrap();
            let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
            assert!(!submit(&host, "next", "000000").await);
            let window = rt.pairing_codes.lock().unwrap().active.clone().unwrap();
            let reply = response(&host, "next", &code);
            tokio::pin!(reply);
            let result = tokio::select! {
                biased;
                result = &mut reply => result,
                _ = std::future::ready(()) => { drop(resume); reply.await }
            };
            (result, code.clone(), window)
        }
    );
    assert!(first);
    assert_eq!(reply.reason.as_deref(), Some("pairing_device_limit"));
    let remaining = rt.pairing_codes.lock().unwrap().active.clone().unwrap();
    assert_eq!(window.expires_at, remaining.expires_at);
    assert_eq!(window.attempts_left, remaining.attempts_left);
    rt.revoke_client("last").await.unwrap();
    assert!(submit(&host, "next", &code).await);
}

#[tokio::test]
async fn a_revoking_device_keeps_its_slot_until_removal_commits() {
    let dir = tempfile::tempdir().unwrap();
    let host = full_service(dir.path()).await;
    let rt = &host.runtime;
    let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
    assert!(!submit(&host, "next", "000000").await);
    let window = rt.pairing_codes.lock().unwrap().active.clone().unwrap();
    let stall = rt.store.stall_next_save();
    let (saved, (revoked, reply)) = tokio::join!(
        rt.set_clipboard_allowed(false),
        async {
            let resume = stall.await.unwrap();
            let revoke = rt.revoke_client("visitor-0");
            tokio::pin!(revoke);
            queued(revoke.as_mut()).await;
            assert_eq!(rt.state.lock().await.paired_clients.len(), MAX_DEVICES - 1);
            let pair = response(&host, "next", &code);
            tokio::pin!(pair);
            tokio::select! {
                biased;
                reply = &mut pair => { drop(resume); (revoke.await, reply) }
                _ = std::future::ready(()) => { drop(resume); tokio::join!(revoke, pair) }
            }
        }
    );
    saved.unwrap();
    assert!(revoked.unwrap());
    assert_eq!(reply.reason.as_deref(), Some("pairing_device_limit"));
    let remaining = rt.pairing_codes.lock().unwrap().active.clone().unwrap();
    assert_eq!(window.expires_at, remaining.expires_at);
    assert_eq!(window.attempts_left, remaining.attempts_left);
    assert!(submit(&host, "next", &code).await);
}

async fn pairing_stream(host: &LocalHost) -> (tokio::io::DuplexStream, tokio::io::DuplexStream) {
    use deskpane_protocol::{write_message, MessageBody, PairRequest, WireMessage};
    let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
    let (mut client, server) = tokio::io::duplex(4096);
    write_message(&mut client, &WireMessage::v1(MessageBody::PairRequest(PairRequest {
        client_id: "visitor".into(),
        client_name: "Visitor".into(),
        pairing_code: code,
    }))).await.unwrap();
    (client, server)
}

async fn cancel_before_commit(replace: bool, peer_closed: bool) {
    let dir = tempfile::tempdir().unwrap();
    let host = managed(dir.path());
    let rt = &host.runtime;
    if replace {
        let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
        assert!(submit(&host, "visitor", &code).await);
    }
    let tokens = |state: &crate::config::HostState| {
        state.paired_clients.iter().map(|c| c.auth_token.clone()).collect::<Vec<_>>()
    };
    let before = tokens(&rt.store.read_state().unwrap());
    let (mut client, server) = pairing_stream(&host).await;
    let stall = rt.store.stall_next_save();
    let pair = crate::session::handle_peer(server, rt.clone(), None, None);
    tokio::pin!(pair);
    let resume = tokio::select! {
        _ = &mut pair => panic!("ended before commit"),
        resume = stall => resume.unwrap(),
    };
    if peer_closed {
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), pair).await.unwrap();
        drop(resume);
        rt.saves.disk.run(|| ()).await.unwrap();
    } else {
        host.apply(Request::Disconnect {}).await.unwrap();
        // The disk may wake up before the peer processes the gate notice.
        drop(resume);
        rt.saves.disk.run(|| ()).await.unwrap();
        pair.await;
        assert!(deskpane_protocol::read_message(&mut client).await.unwrap().is_none());
    }
    assert!(rt.pending_pairings().is_empty());
    assert!(tokens(&rt.store.read_state().unwrap()) == before);
    assert!(tokens(&*rt.state.lock().await) == before);
}

#[tokio::test]
async fn disconnect_before_commit_keeps_the_device_list() {
    cancel_before_commit(false, false).await;
}

#[tokio::test]
async fn disconnect_before_commit_keeps_the_previous_pairing() {
    cancel_before_commit(true, false).await;
}

#[tokio::test]
async fn closing_the_peer_before_commit_preserves_the_pairing() {
    cancel_before_commit(true, true).await;
}

#[tokio::test]
async fn disconnect_after_commit_restores_the_previous_pairing() {
    let dir = tempfile::tempdir().unwrap();
    let host = managed(dir.path());
    let rt = &host.runtime;
    let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
    assert!(submit(&host, "visitor", &code).await);
    let before = rt.store.read_state().unwrap().paired_clients;
    let (mut client, server) = pairing_stream(&host).await;
    let (tx, committed) = tokio::sync::oneshot::channel();
    *rt.saves.committed.lock().unwrap() = Some(tx);
    let pair = crate::session::handle_peer(server, rt.clone(), None, None);
    tokio::pin!(pair);
    let resume = tokio::select! {
        _ = &mut pair => panic!("ended before commit"),
        resume = committed => resume.unwrap(),
    };
    assert!(rt.store.read_state().unwrap().paired_clients != before);
    host.apply(Request::Disconnect {}).await.unwrap();
    resume.send(()).unwrap();
    pair.await;
    assert!(deskpane_protocol::read_message(&mut client).await.unwrap().is_none());
    rt.drain_saves().await.unwrap();
    assert_eq!(rt.store.read_state().unwrap().paired_clients, before);
    assert_eq!(rt.state.lock().await.paired_clients, before);
}

#[tokio::test]
async fn a_committed_pairing_is_published_if_the_request_ends() {
    let dir = tempfile::tempdir().unwrap();
    let host = managed(dir.path());
    let rt = &host.runtime;
    let (_client, server) = pairing_stream(&host).await;
    let stall = rt.store.stall_next_save();
    {
        let pair = crate::session::handle_peer(server, rt.clone(), None, None);
        tokio::pin!(pair);
        let resume = tokio::select! {
            _ = &mut pair => panic!("ended before commit"),
            resume = stall => resume.unwrap(),
        };
        let _state = rt.state.lock().await;
        drop(resume);
        rt.saves.disk.run(|| ()).await.unwrap();
        assert_eq!(rt.store.read_state().unwrap().paired_clients.len(), 1);
    }
    rt.finish_saves().await;
    assert_eq!(rt.state.lock().await.paired_clients.len(), 1);
}
