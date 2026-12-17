use std::{io, sync::Mutex};

/// Keeps COM running for the rest of the process. Call it before binding an endpoint,
/// and do not bind if it fails.
///
/// iroh asks Windows Management Instrumentation for the default route on a thread
/// that does not initialize COM. It then borrows the multithreaded apartment of any
/// thread that has one, such as a decoder. If that thread ends during the query, the
/// apartment disappears under it and the process crashes or corrupts its heap.
pub fn keep_com_alive() -> io::Result<()> {
    static PIN: Pin = Pin::new();
    PIN.hold(acquire)
}

#[cfg(windows)]
fn acquire() -> io::Result<()> {
    let mut cookie = std::ptr::null_mut();
    // Never released, so the cookie is not kept.
    let result = unsafe { windows_sys::Win32::System::Com::CoIncrementMTAUsage(&mut cookie) };
    if result < 0 {
        let error = io::Error::from_raw_os_error(result);
        return Err(io::Error::other(format!("could not keep COM running: {error}")));
    }
    Ok(())
}

#[cfg(not(windows))]
fn acquire() -> io::Result<()> {
    Ok(())
}

/// Remembers one success. A failure is returned and the next call tries again.
struct Pin(Mutex<bool>);

impl Pin {
    const fn new() -> Self {
        Self(Mutex::new(false))
    }

    fn hold(&self, acquire: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let mut held = self.0.lock().unwrap();
        if !*held {
            acquire()?;
            *held = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{confine_after, Endpoint, RelayMode};
    use iroh::endpoint::presets;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Barrier,
    };

    #[tokio::test]
    async fn a_failure_prevents_binding_and_the_next_call_retries() {
        let pin = Pin::new();
        let calls = AtomicUsize::new(0);
        let confine = |fail: bool| {
            let acquire = || {
                calls.fetch_add(1, Ordering::SeqCst);
                if fail {
                    Err(io::Error::other("injected"))
                } else {
                    super::acquire()
                }
            };
            let builder = Endpoint::builder(presets::Minimal);
            confine_after(|| pin.hold(acquire), builder, RelayMode::Disabled, 0)
        };
        // No builder comes back, so there is nothing to bind.
        assert_eq!(confine(true).err().unwrap().to_string(), "injected");
        assert_eq!(confine(true).err().unwrap().to_string(), "injected");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        confine(false).unwrap().bind().await.unwrap().close().await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        // The success is remembered: a failing call is no longer made.
        confine(true).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn concurrent_calls_keep_one_reference() {
        let (pin, calls, start) = (Pin::new(), AtomicUsize::new(0), Barrier::new(8));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    pin.hold(|| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(windows)]
    #[test]
    fn com_outlives_the_last_thread_that_initialized_it() {
        use windows_sys::Win32::System::Com::{
            CoGetApartmentType, CoInitializeEx, CoUninitialize, APTTYPE_MTA, COINIT_MULTITHREADED,
        };
        keep_com_alive().unwrap();
        std::thread::spawn(|| unsafe {
            assert!(CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) >= 0);
            CoUninitialize();
        })
        .join()
        .unwrap();
        // A thread without its own initialization still has an apartment.
        std::thread::spawn(|| unsafe {
            let (mut kind, mut qualifier) = (-1, 0);
            assert_eq!(CoGetApartmentType(&mut kind, &mut qualifier), 0);
            assert_eq!(kind, APTTYPE_MTA);
        })
        .join()
        .unwrap();
    }
}
