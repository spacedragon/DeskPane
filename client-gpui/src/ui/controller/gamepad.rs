use super::*;
#[cfg(any(windows, target_os = "macos"))]
use deskpane_protocol::{GamepadMessage, GamepadState};

impl AppController {
    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn gamepad_task(_: &mut Context<Self>) -> Task<()> {
        Task::ready(())
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn gamepad_task(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut pads = None;
            let mut last = None;
            let mut sent = Instant::now();
            loop {
                let Ok(active) = this.update(cx, |ctrl, _| {
                    let active = ctrl.input_controller.is_forwarding_active()
                        && ctrl.network_video_active()
                        && !ctrl.hud_visible
                        && !ctrl.status_open;
                    let state = if active {
                        let source = pads.get_or_insert_with(gilrs::Gilrs::new);
                        source.as_mut().ok().and_then(|source| {
                            while source.next_event().is_some() {}
                            source.gamepads().next().map(|(_, pad)| snapshot(pad))
                        })
                    } else {
                        None
                    };
                    if state != last
                        || (state.is_some() && sent.elapsed() >= Duration::from_millis(100))
                    {
                        ctrl.host_client.send(WireMessage::v1(MessageBody::Gamepad(
                            GamepadMessage {
                                state,
                                video_epoch: ctrl.input_controller.video_epoch,
                            },
                        )));
                        last = state;
                        sent = Instant::now();
                    }
                    active
                }) else {
                    break;
                };
                cx.background_executor()
                    .timer(Duration::from_millis(if active { 8 } else { 100 }))
                    .await;
            }
        })
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn snapshot(pad: gilrs::Gamepad<'_>) -> GamepadState {
    use gilrs::{Axis::*, Button::*};
    let mut buttons = 0;
    for (key, bit) in [
        DPadUp,
        DPadDown,
        DPadLeft,
        DPadRight,
        Start,
        Select,
        LeftThumb,
        RightThumb,
        LeftTrigger,
        RightTrigger,
        Mode,
        South,
        East,
        West,
        North,
    ]
    .into_iter()
    .zip([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15])
    {
        if pad.is_pressed(key) {
            buttons |= 1 << bit;
        }
    }
    let sticks = [LeftStickX, LeftStickY, RightStickX, RightStickY]
        .map(|axis| (pad.value(axis) * 32767.0).round() as i16);
    let triggers = [LeftTrigger2, RightTrigger2].map(|key| {
        pad.button_data(key)
            .map_or(0, |d| (d.value() * 255.0).round() as u8)
    });
    GamepadState {
        buttons,
        sticks,
        triggers,
    }
}
