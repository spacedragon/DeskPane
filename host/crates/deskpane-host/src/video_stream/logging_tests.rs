use super::*;
use std::io::{self, Write};
use std::thread;

struct SlowWriter {
    delay: Duration,
    completed: std::sync::mpsc::Sender<()>,
}

impl Write for SlowWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.delay.is_zero() {
            thread::sleep(std::mem::take(&mut self.delay));
            self.completed.send(()).unwrap();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn exercise(delay: Duration, asynchronous: bool) {
    let mut g = Gate::new(60);
    g.awaiting_key = false;
    let (frames, mut rx) = mpsc::channel(2);
    let (status, _control) = mpsc::unbounded_channel();
    let sink = VideoSink {
        frames,
        status,
        gate: Arc::new(Mutex::new(g)),
        token: 1,
        release: None,
    };
    let frame = EncodedVideoFrame {
        codec: deskpane_protocol::VideoCodec::Hevc,
        recovery: Recovery::Normal,
        is_idr: false,
        width: 3840,
        height: 2160,
        capture_ts_us: 16_667,
        annex_b: vec![0; 1024],
    };
    let (completed, observed) = std::sync::mpsc::channel();
    let slow = SlowWriter { delay, completed };
    let _guard;
    let output: Box<dyn Write + Send> = if asynchronous {
        let (writer, guard) = crate::logging::start(slow).unwrap();
        _guard = guard;
        Box::new(writer)
    } else {
        Box::new(slow)
    };
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(Mutex::new(output))
        .finish();
    let sender = thread::spawn(move || {
        let item = rx.blocking_recv().unwrap();
        let queue = item.at.elapsed();
        let send = Instant::now();
        thread::sleep(Duration::from_millis(5));
        (queue, send.elapsed(), Instant::now())
    });
    let (encoded, next_capture) = tracing::subscriber::with_default(subscriber, || {
        let encoded = Instant::now();
        assert!(sink.push(StreamPipelineEvent::Frame(frame)));
        (encoded, Instant::now())
    });
    let (queue, send, sent) = sender.join().unwrap();
    // The asynchronous writer must actually process the injected slow record.
    observed.recv_timeout(Duration::from_secs(5)).unwrap();
    let gap = sent - encoded;
    let capture = next_capture - encoded;
    eprintln!("delay={delay:?} gap={gap:?} next={capture:?} queue={queue:?} send={send:?}");
    assert!(queue + send < Duration::from_millis(150));
    if asynchronous {
        assert!(gap < delay / 2 && capture < delay / 2);
    } else {
        assert!(gap >= delay && capture >= delay);
    }
}

#[test]
fn slow_logs_do_not_stall_capture_and_send() {
    for ms in [500, 1700] {
        exercise(Duration::from_millis(ms), false);
        exercise(Duration::from_millis(ms), true);
    }
}
