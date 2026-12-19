use deskpane_protocol::GamepadState;
use std::{
    sync::mpsc::{self, SyncSender},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Pad {
    tx: Option<SyncSender<GamepadState>>,
    retry: Option<Instant>,
}

impl Pad {
    pub fn reset(&mut self) {
        if self.tx.take().is_none() {
            return;
        }
        // Also rate-limit repeated plug/unplug requests from a remote peer.
        self.retry = Some(Instant::now() + Duration::from_millis(200));
    }

    pub fn update(&mut self, state: Option<GamepadState>) {
        let Some(state) = state else {
            return self.reset();
        };
        if self.tx.is_none() {
            if self.retry.is_some_and(|until| Instant::now() < until) {
                return;
            }
            self.retry = Some(Instant::now() + Duration::from_secs(2));
            let (tx, rx) = mpsc::sync_channel(8);
            // Driver setup may block. Never block the session or replay a backlog
            // after a slow plug-in. Dropping the sender also unplugs the device.
            if std::thread::Builder::new()
                .name("gamepad".into())
                .spawn(move || {
                    if let Err(e) = run(rx) {
                        tracing::warn!("virtual gamepad: {e}");
                    }
                })
                .is_err()
            {
                return;
            }
            self.tx = Some(tx);
        }
        if self
            .tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(state).is_err())
        {
            self.tx = None;
        }
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn run(rx: mpsc::Receiver<GamepadState>) -> Result<()> {
    forward(rx, open()?, Duration::from_millis(500))
}

fn forward(
    rx: mpsc::Receiver<GamepadState>,
    mut send: impl FnMut(GamepadState) -> Result<()>,
    timeout: Duration,
) -> Result<()> {
    while let Ok(mut state) = rx.recv_timeout(timeout) {
        loop {
            match rx.try_recv() {
                Ok(next) => state = next,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        send(state)?;
    }
    Ok(())
}

#[cfg(windows)]
fn open() -> Result<impl FnMut(GamepadState) -> Result<()>> {
    use vigem_client::{Client, TargetId, XButtons, XGamepad, XTarget};
    let mut pad = XTarget::new(Client::connect()?, TargetId::XBOX360_WIRED);
    pad.plugin()?;
    pad.wait_ready()?;
    Ok(move |s: GamepadState| {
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
    })
}

#[cfg(target_os = "linux")]
fn open() -> Result<impl FnMut(GamepadState) -> Result<()>> {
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
    Ok(move |s: GamepadState| {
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
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn open() -> Result<impl FnMut(GamepadState) -> Result<()>> {
    Ok(|_| Err("unsupported host".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_expires_even_with_a_live_sender_and_skips_stale_setup_input() {
        let (tx, rx) = mpsc::sync_channel(2);
        let held = GamepadState {
            buttons: 1,
            ..Default::default()
        };
        tx.send(held).unwrap();
        tx.send(GamepadState::default()).unwrap();
        let mut observed = Vec::new();
        forward(
            rx,
            |s| {
                observed.push(s);
                Ok(())
            },
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(observed, [GamepadState::default()]);
        assert!(tx.send(held).is_err());
    }

    #[test]
    fn disconnect_during_setup_never_replays_buttons() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(GamepadState {
            buttons: 1,
            ..Default::default()
        })
        .unwrap();
        drop(tx);
        forward(rx, |_| panic!("stale input"), Duration::ZERO).unwrap();
    }
}
