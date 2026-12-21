use crate::video_stream::Permit;
use deskpane_protocol::GamepadState;
use std::{
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How long one snapshot may drive the device, counted from its receipt.
const LIFETIME: Duration = Duration::from_millis(500);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
/// Applies snapshots to one plugged-in device. Dropping it unplugs the device.
pub type Sink = Box<dyn FnMut(GamepadState) -> Result<()>>;
/// Plugs a device in. May block, so it only runs on the worker thread.
pub type Open = Arc<dyn Fn() -> Result<Sink> + Send + Sync>;

/// The virtual gamepad of this system, if it has one.
pub(crate) fn source() -> Option<Open> {
    #[cfg(any(windows, target_os = "linux"))]
    return Some(Arc::new(open));
    #[cfg(not(any(windows, target_os = "linux")))]
    None
}

pub(crate) struct Snapshot {
    pub state: GamepadState,
    pub received: Instant,
    pub permit: Permit,
}

#[derive(Default)]
struct Slot {
    closed: bool,
    /// Only the newest one.
    next: Option<Snapshot>,
}

/// Connects the session to one worker. Once closed it never opens again, so
/// nothing accepted before a reset can reach a later device.
#[derive(Default)]
pub(crate) struct Link {
    slot: Mutex<Slot>,
    wake: Condvar,
}

impl Link {
    /// Returns whether it was still open.
    pub fn close(&self) -> bool {
        let mut slot = self.slot.lock().unwrap();
        slot.next = None;
        self.wake.notify_one();
        !std::mem::replace(&mut slot.closed, true)
    }

    /// The next snapshot, or `None` once the link is closed or `until` passed.
    fn next(&self, until: Option<Instant>) -> Option<Snapshot> {
        let mut slot = self.slot.lock().unwrap();
        loop {
            if slot.closed {
                return None;
            }
            if let Some(next) = slot.next.take() {
                return Some(next);
            }
            let wait = until?.checked_duration_since(Instant::now())?;
            slot = self.wake.wait_timeout(slot, wait).unwrap().0;
        }
    }
}

/// Names one claim of one session. Never used again, not even by a later
/// session of the same client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Claim(u64);

struct Owner {
    claim: Claim,
    client_id: String,
    open: Open,
}

/// The one virtual gamepad of a Host. It belongs to the desktop session that
/// claimed it. The Host can take it away without waiting for that session.
#[derive(Default)]
pub(crate) struct Pad {
    owner: Option<Owner>,
    claims: u64,
    worker: Option<(Arc<Link>, JoinHandle<()>)>,
    retry: Option<Instant>,
}

impl Pad {
    pub fn claim(&mut self, client_id: &str, open: Open) -> Claim {
        self.reset();
        self.claims += 1;
        let claim = Claim(self.claims);
        self.owner = Some(Owner {
            claim,
            client_id: client_id.into(),
            open,
        });
        claim
    }

    fn owned_by(&self, claim: Claim) -> bool {
        self.owner.as_ref().is_some_and(|owner| owner.claim == claim)
    }

    /// Ends this claim, if it is still the current one. Later updates do
    /// nothing until a session claims again.
    pub fn release(&mut self, claim: Claim) {
        if self.owned_by(claim) {
            self.end();
        }
    }

    fn end(&mut self) {
        self.owner = None;
        self.reset();
    }

    pub fn claimed(&self) -> bool {
        self.owner.is_some()
    }

    pub fn revoke(&mut self, client_id: &str) {
        if self.owner.as_ref().is_some_and(|owner| owner.client_id == client_id) {
            self.end();
        }
    }

    /// Discards pending input and unplugs the device. Does not wait for a
    /// driver call that is already running. The worker unplugs right after it.
    pub fn reset(&mut self) {
        if let Some((link, _)) = &self.worker {
            if link.close() {
                // Also rate-limit repeated plug/unplug requests from a remote peer.
                self.retry = Some(Instant::now() + Duration::from_millis(200));
            }
        }
    }

    /// `None` unplugs the device. Does nothing for any but the current claim.
    pub fn update(&mut self, claim: Claim, next: Option<Snapshot>) {
        let Some(owner) = self.owner.as_ref().filter(|owner| owner.claim == claim) else {
            return;
        };
        let open = owner.open.clone();
        let Some(next) = next else {
            return self.reset();
        };
        if let Some((link, worker)) = &self.worker {
            let mut slot = link.slot.lock().unwrap();
            if !slot.closed {
                slot.next = Some(next);
                link.wake.notify_one();
                return;
            }
            // Never plug in a second device while the old one is still there.
            if !worker.is_finished() {
                return;
            }
        }
        if self.retry.is_some_and(|until| Instant::now() < until) {
            return;
        }
        let link = Arc::new(Link::default());
        if !next.permit.bind(&link) {
            return;
        }
        self.retry = Some(Instant::now() + Duration::from_secs(2));
        link.slot.lock().unwrap().next = Some(next);
        let shared = link.clone();
        // Driver setup may block. Never block the session on it.
        self.worker = std::thread::Builder::new()
            .name("gamepad".into())
            .spawn(move || {
                if let Err(e) = run(&shared, &open) {
                    tracing::warn!("virtual gamepad: {e}");
                }
                shared.close();
            })
            .ok()
            .map(|worker| (link, worker));
    }
}

impl Drop for Pad {
    fn drop(&mut self) {
        self.reset();
    }
}

fn run(link: &Link, open: &Open) -> Result<()> {
    let mut send = open()?;
    let mut until = None;
    while let Some(next) = link.next(until) {
        // Device setup or a slow driver call may have used up its lifetime,
        // and the desktop it was meant for may be gone.
        if !next.permit.valid() || next.received.elapsed() >= LIFETIME {
            break;
        }
        send(next.state)?;
        until = Some(next.received + LIFETIME);
    }
    Ok(())
}

#[cfg(windows)]
fn open() -> Result<Sink> {
    use vigem_client::{Client, TargetId, XButtons, XGamepad, XTarget};
    let mut pad = XTarget::new(Client::connect()?, TargetId::XBOX360_WIRED);
    pad.plugin()?;
    pad.wait_ready()?;
    Ok(Box::new(move |s: GamepadState| {
        let [thumb_lx, thumb_ly, thumb_rx, thumb_ry] = s.sticks;
        pad.update(&XGamepad {
            buttons: XButtons(s.buttons & !0x0800),
            left_trigger: s.triggers[0],
            right_trigger: s.triggers[1],
            thumb_lx,
            thumb_ly,
            thumb_rx,
            thumb_ry,
        })?;
        Ok(())
    }))
}

#[cfg(target_os = "linux")]
fn open() -> Result<Sink> {
    use evdev::{
        uinput::VirtualDevice, AbsInfo, AbsoluteAxisCode as A, AbsoluteAxisEvent, AttributeSet,
        KeyCode as K, KeyEvent, UinputAbsSetup,
    };
    let buttons = [
        K::BTN_START,
        K::BTN_SELECT,
        K::BTN_THUMBL,
        K::BTN_THUMBR,
        K::BTN_TL,
        K::BTN_TR,
        K::BTN_MODE,
        K::BTN_SOUTH,
        K::BTN_EAST,
        K::BTN_NORTH, // BTN_X in the Linux Xbox layout
        K::BTN_WEST,  // BTN_Y
    ];
    let mut keys = AttributeSet::new();
    for key in buttons {
        keys.insert(key);
    }
    let axes = [
        A::ABS_X,
        A::ABS_Y,
        A::ABS_RX,
        A::ABS_RY,
        A::ABS_Z,
        A::ABS_RZ,
        A::ABS_HAT0X,
        A::ABS_HAT0Y,
    ];
    let mut builder = VirtualDevice::builder()?
        .name("DeskPane Gamepad")
        .with_keys(&keys)?;
    for (i, axis) in axes.into_iter().enumerate() {
        let (min, max) = match i {
            0..=3 => (-32768, 32767),
            4 | 5 => (0, 255),
            _ => (-1, 1),
        };
        builder = builder.with_absolute_axis(&UinputAbsSetup::new(
            axis,
            AbsInfo::new(0, min, max, 0, 0, 0),
        ))?;
    }
    let mut pad = builder.build()?;
    Ok(Box::new(move |s: GamepadState| {
        let bit = |i: u32| i32::from((s.buttons >> i) & 1);
        let [lx, ly, rx, ry] = s.sticks;
        let values = [
            lx.into(),
            ly.saturating_neg().into(),
            rx.into(),
            ry.saturating_neg().into(),
            s.triggers[0].into(),
            s.triggers[1].into(),
            bit(3) - bit(2),
            bit(1) - bit(0),
        ];
        let mut events = Vec::with_capacity(19);
        for (key, i) in buttons
            .into_iter()
            .zip([4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15])
        {
            events.push(*KeyEvent::new(key, bit(i)));
        }
        for (axis, value) in axes.into_iter().zip(values) {
            events.push(*AbsoluteAxisEvent::new(axis, value));
        }
        pad.emit(&events)?;
        Ok(())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver};

    /// The one that `pad` makes.
    const CLAIM: Claim = Claim(1);

    #[derive(Debug, PartialEq)]
    enum Event {
        Opening,
        Sent(u16),
        Unplugged,
    }

    struct Device(mpsc::Sender<Event>);
    impl Drop for Device {
        fn drop(&mut self) {
            let _ = self.0.send(Event::Unplugged);
        }
    }

    /// A claimed pad whose device takes until `ready` returns to plug in.
    fn pad(ready: impl Fn() + Send + Sync + 'static) -> (Pad, Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let open: Open = Arc::new(move || {
            let device = Device(tx.lock().unwrap().clone());
            device.0.send(Event::Opening)?;
            ready();
            Ok(Box::new(move |s: GamepadState| {
                device.0.send(Event::Sent(s.buttons))?;
                Ok(())
            }))
        });
        let mut pad = Pad::default();
        assert_eq!(pad.claim("one", open), CLAIM);
        (pad, rx)
    }

    fn held(buttons: u16, received: Instant, permit: &Permit) -> Option<Snapshot> {
        Some(Snapshot {
            state: GamepadState {
                buttons,
                ..Default::default()
            },
            received,
            permit: permit.clone(),
        })
    }

    fn next(rx: &Receiver<Event>) -> Event {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    /// Holds device setup until the returned sender is used.
    fn blocked() -> (mpsc::Sender<()>, impl Fn() + Send + Sync) {
        let (go, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        (go, move || wait.lock().unwrap().recv().unwrap())
    }

    #[test]
    fn slow_setup_discards_a_press_that_expired_meanwhile() {
        let permit = Permit::confirmed();
        let (mut pad, rx) = pad(|| std::thread::sleep(LIFETIME + Duration::from_millis(50)));
        pad.update(CLAIM, held(1, Instant::now(), &permit));
        assert_eq!(next(&rx), Event::Opening);
        assert_eq!(next(&rx), Event::Unplugged);
    }

    #[test]
    fn setup_time_counts_towards_the_lifetime_of_a_press() {
        let permit = Permit::confirmed();
        let (mut pad, rx) = pad(|| std::thread::sleep(Duration::from_millis(300)));
        let received = Instant::now();
        pad.update(CLAIM, held(1, received, &permit));
        assert_eq!(next(&rx), Event::Opening);
        assert_eq!(next(&rx), Event::Sent(1));
        assert_eq!(next(&rx), Event::Unplugged);
        let lived = received.elapsed();
        assert!(lived >= LIFETIME);
        assert!(lived < LIFETIME + Duration::from_millis(250), "{lived:?}");
    }

    #[test]
    fn slow_setup_applies_only_the_newest_snapshot() {
        let (go, ready) = blocked();
        let permit = Permit::confirmed();
        let (mut pad, rx) = pad(ready);
        let stale = Instant::now().checked_sub(LIFETIME).unwrap();
        pad.update(CLAIM, held(1, stale, &permit));
        assert_eq!(next(&rx), Event::Opening);
        for buttons in 2..40 {
            pad.update(CLAIM, held(buttons, stale, &permit));
        }
        pad.update(CLAIM, held(40, Instant::now(), &permit));
        go.send(()).unwrap();
        assert_eq!(next(&rx), Event::Sent(40));
    }

    #[test]
    fn revocation_cancels_queued_input_and_outlives_later_updates() {
        let (go, ready) = blocked();
        let permit = Permit::confirmed();
        let (mut pad, rx) = pad(ready);
        pad.update(CLAIM, held(1, Instant::now(), &permit));
        assert_eq!(next(&rx), Event::Opening);
        pad.revoke("two");
        assert!(pad.owner.is_some(), "another device was revoked");
        pad.revoke("one");
        pad.update(CLAIM, held(2, Instant::now(), &permit));
        go.send(()).unwrap();
        assert_eq!(next(&rx), Event::Unplugged);
        std::thread::sleep(Duration::from_millis(250));
        pad.update(CLAIM, held(3, Instant::now(), &permit));
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn a_reset_unplugs_at_once_and_never_overlaps_the_next_device() {
        let (go, ready) = blocked();
        let permit = Permit::confirmed();
        let (mut pad, rx) = pad(ready);
        pad.update(CLAIM, held(1, Instant::now(), &permit));
        assert_eq!(next(&rx), Event::Opening);
        pad.reset();
        std::thread::sleep(Duration::from_millis(250));
        // The first setup still blocks, so this must not start another one.
        pad.update(CLAIM, held(2, Instant::now(), &permit));
        go.send(()).unwrap();
        assert_eq!(next(&rx), Event::Unplugged);
        go.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            pad.update(CLAIM, held(3, Instant::now(), &permit));
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(event) => break assert_eq!(event, Event::Opening),
                Err(_) => assert!(Instant::now() < deadline),
            }
        }
        assert_eq!(next(&rx), Event::Sent(3));
        let reset = Instant::now();
        pad.reset();
        while next(&rx) != Event::Unplugged {}
        assert!(reset.elapsed() < LIFETIME, "waited for expiry");
    }

    #[test]
    fn a_desktop_switch_during_setup_discards_the_press_without_the_session() {
        let (go, ready) = blocked();
        let old = Permit::confirmed();
        let (mut pad, rx) = pad(ready);
        pad.update(CLAIM, held(1, Instant::now(), &old));
        assert_eq!(next(&rx), Event::Opening);
        old.switch_desktop(8);
        // Neither the queued press nor a late one for the old desktop.
        pad.update(CLAIM, held(2, Instant::now(), &old));
        go.send(()).unwrap();
        assert_eq!(next(&rx), Event::Unplugged);
        std::thread::sleep(Duration::from_millis(50));
        pad.retry = None;
        pad.update(CLAIM, held(3, Instant::now(), &old));
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        go.send(()).unwrap();
        pad.update(CLAIM, held(4, Instant::now(), &Permit::confirmed()));
        assert_eq!(next(&rx), Event::Opening);
        assert_eq!(next(&rx), Event::Sent(4));
    }

    #[test]
    fn a_desktop_switch_unplugs_a_held_press_without_the_session() {
        let permit = Permit::confirmed();
        let (mut pad, rx) = pad(|| ());
        pad.update(CLAIM, held(1, Instant::now(), &permit));
        assert_eq!(next(&rx), Event::Opening);
        assert_eq!(next(&rx), Event::Sent(1));
        let switched = Instant::now();
        permit.switch_desktop(8);
        assert_eq!(next(&rx), Event::Unplugged);
        assert!(switched.elapsed() < Duration::from_millis(300), "waited for expiry");
    }

    #[test]
    fn every_update_is_checked_against_its_own_desktop() {
        // Even if nothing has closed the link.
        let link = Link::default();
        let ended = Permit::confirmed();
        ended.switch_desktop(8);
        link.slot.lock().unwrap().next = held(1, Instant::now(), &ended);
        let open: Open = Arc::new(|| Ok(Box::new(|_| panic!("applied"))));
        run(&link, &open).unwrap();
    }

    #[test]
    fn a_previous_session_neither_drives_nor_unplugs_the_newly_claimed_device() {
        let permit = Permit::confirmed();
        let (mut pad, first) = pad(|| ());
        pad.update(CLAIM, held(1, Instant::now(), &permit));
        assert_eq!(next(&first), Event::Opening);
        assert_eq!(next(&first), Event::Sent(1));
        // The same client again, so that its name cannot tell them apart.
        let (mut other, second) = self::pad(|| ());
        let open = other.owner.take().unwrap().open;
        let claim = pad.claim("one", open);
        assert_eq!(next(&first), Event::Unplugged);
        // The old session can neither plug the new device in nor reach it.
        pad.retry = None;
        pad.update(CLAIM, held(2, Instant::now(), &permit));
        assert!(second.recv_timeout(Duration::from_millis(50)).is_err());
        let deadline = Instant::now() + Duration::from_secs(5);
        while second.try_recv() != Ok(Event::Opening) {
            assert!(Instant::now() < deadline);
            pad.update(claim, held(3, Instant::now(), &permit));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(next(&second), Event::Sent(3));
        pad.update(CLAIM, held(4, Instant::now(), &permit));
        pad.update(CLAIM, None);
        pad.release(CLAIM);
        pad.update(claim, held(5, Instant::now(), &permit));
        // The loop may have sent the same press once more.
        let event = std::iter::from_fn(|| Some(next(&second))).find(|e| *e != Event::Sent(3));
        assert_eq!(event, Some(Event::Sent(5)));
    }
}
