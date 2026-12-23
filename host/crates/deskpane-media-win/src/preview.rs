//! Positive session and foreground checks in addition to the capture
//! thread's desktop binding and DXGI protected-content checks.

#[cfg(any(windows, test))]
fn safe_foreground(name: &str) -> bool {
    !name.is_empty()
        && !["LockApp.exe", "LogonUI.exe", "consent.exe"]
            .iter()
            .any(|blocked| name.eq_ignore_ascii_case(blocked))
}

#[cfg(windows)]
pub fn unlocked() -> bool {
    use windows::{
        core::PWSTR,
        Win32::{
            Foundation::CloseHandle,
            System::{RemoteDesktop::*, Threading::*},
            UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
        },
    };
    // SAFETY: WTS owns the result until WTSFreeMemory. Check its size and
    // level before reading the union. Never persist the process path.
    unsafe {
        let mut session = 0;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session).is_err()
            || session == 0
            || session != WTSGetActiveConsoleSessionId()
        {
            return false;
        }
        let mut ptr = PWSTR::null();
        let mut bytes = 0;
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session,
            WTSSessionInfoEx,
            &mut ptr,
            &mut bytes,
        )
        .is_err()
            || ptr.is_null()
        {
            return false;
        }
        let unlocked = if bytes as usize >= std::mem::size_of::<WTSINFOEXW>() {
            let info = ptr.0.cast::<WTSINFOEXW>().read_unaligned();
            info.Level == 1 && {
                let state = info.Data.WTSInfoExLevel1;
                state.SessionId == session
                    && state.SessionState == WTSActive
                    && state.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
            }
        } else {
            false
        };
        WTSFreeMemory(ptr.0.cast());
        if !unlocked {
            return false;
        }
        let window = GetForegroundWindow();
        let mut pid = 0;
        if window.is_invalid() || GetWindowThreadProcessId(window, Some(&mut pid)) == 0 || pid == 0
        {
            return false;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(process);
        ok && GetForegroundWindow() == window
            && path
                .get(..len as usize)
                .and_then(|p| String::from_utf16(p).ok())
                .and_then(|name| {
                    name.rsplit_once('\\')
                        .map(|(_, base)| safe_foreground(base))
                })
                == Some(true)
    }
}

#[test]
fn default_desktop_is_insufficient_even_if_wts_reports_unlocked() {
    for process in ["", "lockapp.EXE", "LogonUI.exe", "consent.exe"] {
        assert!(!safe_foreground(process));
    }
    assert!(safe_foreground("explorer.exe"));
}

use deskpane_protocol::FrostedPreview;
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

type Check = Arc<dyn Fn() -> bool + Send + Sync>;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(3);

/// Shared only by a single session's producer and its ordered health
/// reports. The producer never waits for policy or holds the lock across
/// readback. Clearing the slot also fences an outstanding readback.
#[derive(Default)]
pub struct Channel {
    authorized: OnceLock<Check>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreviewChannel")
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    renewed: Option<Instant>,
    sampled: Option<Instant>,
    field: Option<FrostedPreview>,
}

impl State {
    fn clear(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }

    fn permitted(&self, now: Instant) -> bool {
        self.renewed
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(600))
    }

    fn fresh(&self, now: Instant) -> bool {
        self.sampled
            .is_some_and(|at| now.duration_since(at) < SAMPLE_INTERVAL)
    }

    fn report(&mut self, allowed: bool, now: Instant) -> Option<FrostedPreview> {
        // A presentation receipt can renew permission even on a still desktop.
        // Only a new image can start another sample lifetime. Fence even a
        // readback that is still pending when its sampling interval ends.
        if !allowed || !self.permitted(now) || (self.sampled.is_some() && !self.fresh(now)) {
            self.clear();
        }
        if allowed {
            self.renewed = Some(now);
        }
        self.field
    }

    fn ticket(&self, now: Instant) -> Option<Ticket> {
        (self.permitted(now) && !self.fresh(now)).then_some(Ticket(self.generation))
    }
}

pub struct Ticket(u64);

impl Channel {
    pub fn enable(&self, check: Check) {
        let _ = self.authorized.set(check);
    }

    pub fn clear(&self) {
        self.state.lock().unwrap().clear();
    }

    pub fn report(&self, active: bool) -> Option<FrostedPreview> {
        let check = self.authorized.get()?;
        let allowed = active && check();
        let mut state = self.state.lock().unwrap();
        state.report(allowed, Instant::now())
    }

    /// Take the ticket before polling the producer. A frame acquired under
    /// the previous permission must not become the first frame after resume.
    pub fn begin(&self) -> Option<Ticket> {
        self.authorized.get()?;
        self.state.lock().unwrap().ticket(Instant::now())
    }

    pub fn sample(
        &self,
        Ticket(generation): Ticket,
        read: impl FnOnce() -> Option<FrostedPreview>,
    ) {
        let Some(check) = self.authorized.get() else {
            return;
        };
        {
            let mut state = self.state.lock().unwrap();
            let now = Instant::now();
            if generation != state.generation || !state.permitted(now) || state.fresh(now) {
                return;
            }
            // Never lend this readback's new timestamp to the previous image.
            state.field = None;
            state.sampled = Some(now);
        }
        let field = if check() {
            read().filter(|_| check())
        } else {
            None
        };
        let mut state = self.state.lock().unwrap();
        if generation == state.generation {
            let now = Instant::now();
            if state.permitted(now) && state.fresh(now) && field.is_some() {
                state.field = field;
            } else {
                state.clear();
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn readback(
    texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
) -> Option<FrostedPreview> {
    use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM};
    // SAFETY: Copy only the current BGRA surface and borrow its mapped bytes
    // on the producer thread. No staging resource leaves this call.
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.Height > 16384 || desc.Width > 16384 {
            return None;
        }
        let device = texture.GetDevice().ok()?;
        let context = device.GetImmediateContext().ok()?;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.MiscFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .ok()?;
        let staging = staging?;
        context.CopyResource(&staging, texture);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
            .ok()?;
        let stride = map.RowPitch as usize;
        let field = if !map.pData.is_null() && unlocked() {
            let bytes =
                std::slice::from_raw_parts(map.pData.cast::<u8>(), stride * desc.Height as usize);
            FrostedPreview::from_bgra(desc.Width, desc.Height, stride, bytes)
        } else {
            None
        };
        context.Unmap(&staging, 0);
        field
    }
}

#[test]
fn revoked_or_late_samples_require_a_new_frame() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let channel = Channel::default();
    let allowed = Arc::new(AtomicBool::new(true));
    let check = allowed.clone();
    channel.enable(Arc::new(move || check.load(Ordering::Acquire)));
    let field = |shade| FrostedPreview::from_bgra(128, 80, 512, &vec![shade; 512 * 80]);
    assert!(channel.begin().is_none());
    assert_eq!(channel.report(true), None);
    channel.sample(channel.begin().unwrap(), || field(10));
    assert_eq!(channel.report(true), field(10));
    allowed.store(false, Ordering::Release);
    assert_eq!(channel.report(true), None);
    allowed.store(true, Ordering::Release);
    assert_eq!(channel.report(true), None);
    channel.sample(channel.begin().unwrap(), || {
        channel.clear();
        channel.report(true);
        field(20)
    });
    assert_eq!(channel.report(true), None);
    channel.sample(channel.begin().unwrap(), || field(30));
    assert_eq!(channel.report(true), field(30));
    channel.state.lock().unwrap().renewed = Some(Instant::now() - Duration::from_secs(1));
    assert_eq!(channel.report(true), None);
    channel.sample(channel.begin().unwrap(), || field(40));
    assert_eq!(channel.report(false), None);
    assert_eq!(channel.report(true), None);
    channel.sample(channel.begin().unwrap(), || None);
    assert_eq!(channel.report(true), None);
}

#[cfg(test)]
mod freshness {
    use super::*;
    use crate::pipeline::AcquireSample;

    fn exercise(initial: bool, change_once: bool, pointer_only: bool) {
        let channel = Channel::default();
        channel.enable(Arc::new(|| true));
        let field = FrostedPreview::from_bgra(128, 80, 512, &vec![51; 512 * 80]).unwrap();
        // The first desktop frame can predate the first presentation receipt.
        assert!(channel.begin().is_none());
        assert_eq!(channel.report(true), None);
        if initial {
            channel.sample(channel.begin().unwrap(), || Some(field));
        }
        let mut state = channel.state.lock().unwrap();
        let start = state.sampled.unwrap_or(state.renewed.unwrap());
        // Keep the presentation permit alive for four whole sampling periods.
        for tick in 0..=60 {
            let now = start + Duration::from_millis(200 * tick);
            let changed = change_once && tick == 5;
            let poll = AcquireSample {
                pointer_only: !changed && pointer_only,
                wait_timeout: !changed && !pointer_only,
                ..Default::default()
            };
            if poll.new_preview_image() {
                assert!(changed);
                assert!(
                    state.ticket(now).is_none(),
                    "no extra readback during cooldown"
                );
            }
            let shown = state.report(true, now);
            assert!(state.permitted(now));
            assert_eq!(shown.is_some(), initial && tick < 15, "health tick {tick}");
        }
        assert!(state.ticket(start + Duration::from_secs(12)).is_some());
    }

    #[test]
    fn expired_readback_cannot_replace_a_newer_sample() {
        let channel = Channel::default();
        channel.enable(Arc::new(|| true));
        let field = |shade| FrostedPreview::from_bgra(128, 80, 512, &vec![shade; 512 * 80]);
        assert!(channel.report(true).is_none());
        channel.sample(channel.begin().unwrap(), || {
            {
                let mut state = channel.state.lock().unwrap();
                // Advance the pending operation through a whole interval,
                // ending on the real clock used by the replacement readback.
                let start = Instant::now() - SAMPLE_INTERVAL;
                state.sampled = Some(start);
                state.renewed = Some(start);
                for tick in 1..=15 {
                    assert!(state
                        .report(true, start + Duration::from_millis(tick * 200))
                        .is_none());
                }
            }
            channel.sample(channel.begin().unwrap(), || field(102));
            field(51)
        });
        assert_eq!(channel.report(true), field(102));
    }

    #[test]
    fn one_change_inside_cooldown_then_timeouts() {
        exercise(true, true, false);
    }

    #[test]
    fn pointer_only_updates_cannot_renew_a_sample() {
        exercise(true, true, true);
    }

    #[test]
    fn static_from_first_frame_with_or_without_initial_authority() {
        exercise(false, false, false);
        exercise(true, false, false);
    }
}
