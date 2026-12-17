//! Media threads start and end while iroh asks Windows for the default route. Without
//! `keep_com_alive` that crashes or hangs. Only the first query of a process is
//! exposed, so every attempt runs in a process of its own.
#![cfg(windows)]
use deskpane_iroh::{confine, iroh::endpoint::presets, Endpoint, RelayMode, LOOPBACK_VAR};
use std::{
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Barrier,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

const CHILD_VAR: &str = "DESKPANE_TEST_COM_CHILD";

#[test]
fn media_threads_may_end_during_the_route_query() {
    if std::env::var_os(CHILD_VAR).is_some() {
        return bind_while_media_threads_come_and_go();
    }
    // Without the fix about four in ten attempts fail.
    for attempt in 0..16 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "media_threads_may_end_during_the_route_query"])
            .env(CHILD_VAR, "1")
            .env(LOOPBACK_VAR, "1")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("attempt {attempt} hung");
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "attempt {attempt}: {status}");
    }
}

fn bind_while_media_threads_come_and_go() {
    let stop = AtomicBool::new(false);
    let started = Barrier::new(3);
    thread::scope(|scope| {
        for hold in [1, 2] {
            let (stop, started) = (&stop, &started);
            scope.spawn(move || {
                unsafe {
                    assert!(CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) >= 0);
                    started.wait();
                    CoUninitialize();
                }
                while !stop.load(Ordering::SeqCst) {
                    unsafe {
                        assert!(CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) >= 0);
                        thread::sleep(Duration::from_millis(hold));
                        CoUninitialize();
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            });
        }
        started.wait();
        // Binding waits for the query.
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0)
                .unwrap()
                .bind()
                .await
                .unwrap()
                .close()
                .await;
        });
        stop.store(true, Ordering::SeqCst);
    });
}
