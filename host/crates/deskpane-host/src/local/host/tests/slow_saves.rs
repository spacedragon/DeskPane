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
