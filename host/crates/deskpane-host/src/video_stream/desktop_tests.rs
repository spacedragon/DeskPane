use super::*;
use std::thread;

fn confirmed_gate() -> Gate {
    let mut g = Gate::new(60);
    g.bind(Some(7));
    g.awaiting_key = false;
    g.sent.push_back(1);
    g.ack(VideoPresented {
        epoch: g.epoch,
        seq: 1,
    });
    g
}

#[test]
fn a_slow_desktop_query_does_not_block_capture_or_send() {
    for delay_ms in [500, 1700] {
        let gate = Arc::new(Mutex::new(confirmed_gate()));
        let (frames, mut rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink {
            frames,
            status,
            gate: gate.clone(),
            token: 1,
            release: None,
        };
        let (entered, ready) = std::sync::mpsc::channel();
        let check = thread::spawn(move || {
            let g = gate.lock().unwrap();
            let (g, current) = refresh_desktop(
                &gate,
                g,
                "health",
                Some(|id| {
                    entered.send(()).unwrap();
                    thread::sleep(Duration::from_millis(delay_ms));
                    id == 7
                }),
            );
            assert!(current);
            g.stats.sent
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        for i in 1..=3 {
            assert!(sink.push(StreamPipelineEvent::Capture {
                acquire: Default::default(),
                polled_at: Instant::now(),
                desktop_id: 7,
                idle: false,
                reused: false,
                wait_us: 0,
                convert_us: 0,
                encode_us: 0,
                target_bps: 1,
                rate: (false, None),
            }));
            assert!(sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                codec: deskpane_protocol::VideoCodec::Hevc,
                recovery: Recovery::Normal,
                is_idr: false,
                width: 3840,
                height: 2160,
                capture_ts_us: i * 16_667,
                annex_b: vec![0; 1024],
            })));
            let item = rx.try_recv().unwrap();
            let g = lock_gate(&sink.gate, "admission");
            assert_eq!((item.epoch, item.ticket), (g.epoch, g.ticket));
            drop(g);
            thread::sleep(Duration::from_millis(5));
            lock_gate(&sink.gate, "send_return").sent_bytes(
                Instant::now(),
                item.seq,
                item.frame.annex_b.len() as u32,
            );
        }
        assert_eq!(check.join().unwrap(), 3);
    }
}

#[test]
fn stale_desktop_results_neither_authorize_nor_revoke_a_replacement() {
    for matches in [false, true] {
        let gate = Mutex::new(confirmed_gate());
        let g = gate.lock().unwrap();
        let old = g.input_epoch;
        let probe = g.desktop_probe.clone();
        let (g, current) = refresh_desktop(
            &gate,
            g,
            "health",
            Some(|_| {
                let mut g = gate.try_lock().unwrap();
                assert!(probe.try_lock().is_err());
                g.retire_input();
                assert!(g.desktop_probe.try_lock().is_ok());
                let epoch = g.epoch;
                g.sent.push_back(2);
                g.ack(VideoPresented { epoch, seq: 2 });
                matches
            }),
        );
        assert!(!current);
        assert!(!g.accepts_input(old, true));
        assert!(g.accepts_input(g.input_epoch, true));
        assert_eq!(g.desktop_id, Some(7));
    }
}

#[test]
fn an_ack_during_a_probe_does_not_authorize_an_unconfirmed_request() {
    let mut g = confirmed_gate();
    g.retire_input();
    let token = g.input_epoch;
    let gate = Mutex::new(g);
    let confirm = |_| {
        let mut g = gate.try_lock().unwrap();
        let epoch = g.epoch;
        g.sent.push_back(3);
        g.ack(VideoPresented { epoch, seq: 3 });
        true
    };
    assert!(checked_input(&gate, token, true, Some(confirm)).is_none());
    assert!(checked_input(&gate, token, true, Some(|_| true)).is_some());
}

#[test]
fn input_must_still_be_valid_after_the_query() {
    let gate = Mutex::new(confirmed_gate());
    let epoch = gate.lock().unwrap().epoch;
    let reset = |_| {
        gate.try_lock().unwrap().invalidate();
        true
    };
    assert!(checked_input(&gate, Some(epoch), false, Some(reset)).is_none());
    let token = gate.lock().unwrap().input_epoch;
    assert!(checked_input(&gate, token, true, Some(|_| true)).is_some());
    assert!(checked_input(&gate, token, true, Some(|_| false)).is_none());
    let g = gate.lock().unwrap();
    assert_eq!(g.desktop_id, None);
    assert!(!g.accepts_input(token, true));
}

#[test]
fn a_protected_capture_during_a_preview_probe_fences_the_old_field() {
    let mut g = confirmed_gate();
    g.ordinary = Some(true);
    let health = VideoHealth {
        epoch: g.epoch,
        input_epoch: g.input_epoch,
        latest: Some(1),
        repair: false,
        ordinary: g.reported_ordinary(),
        preview: None,
        window: None,
    };
    assert_eq!(health.ordinary, None);
    let gate = Arc::new(Mutex::new(g));
    let first = preview_generation(&gate, &health, Some(|_| true)).unwrap();
    let (frames, _rx) = mpsc::channel(2);
    let (status, _control) = mpsc::unbounded_channel();
    let sink = VideoSink {
        frames,
        status,
        gate: gate.clone(),
        token: 1,
        release: None,
    };
    let poll = |protected| {
        sink.push(StreamPipelineEvent::Capture {
            acquire: deskpane_media_win::pipeline::AcquireSample {
                protected,
                ordinary: Some(!protected),
                ..Default::default()
            },
            polled_at: Instant::now(),
            desktop_id: 7,
            idle: false,
            reused: false,
            wait_us: 0,
            convert_us: 0,
            encode_us: 0,
            target_bps: 1,
            rate: (false, None),
        })
    };
    let query = |_| {
        assert!(gate.try_lock().is_ok());
        assert!(poll(true));
        assert_eq!(gate.lock().unwrap().reported_ordinary(), Some(false));
        assert!(poll(false));
        gate.lock().unwrap().ack(VideoPresented {
            epoch: health.epoch,
            seq: 1,
        });
        true
    };
    assert_eq!(preview_generation(&gate, &health, Some(query)), None);
    let next = preview_generation(&gate, &health, Some(|_| true)).unwrap();
    assert_ne!(next, first);
    assert_eq!(preview_generation(&gate, &health, Some(|_| false)), None);
    assert_eq!(gate.lock().unwrap().desktop_id, None);
}
