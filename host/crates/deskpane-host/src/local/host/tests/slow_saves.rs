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
