use super::*;
#[cfg(any(windows, target_os = "macos", test))]
use deskpane_protocol::{GamepadMessage, GamepadState};

#[cfg(any(windows, target_os = "macos", test))]
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);

#[cfg(any(windows, target_os = "macos", test))]
fn should_forward_gamepad(input: &InputSessionController, network_video_active: bool) -> bool {
    // Local session overlays (Control Center, status popover) only take
    // keyboard and mouse focus; keep forwarding gamepad snapshots so the
    // Host virtual controller stays plugged in while adjusting settings.
    input.is_forwarding_active() && network_video_active
}

#[cfg(any(windows, target_os = "macos", test))]
#[derive(Debug)]
struct GamepadRelay {
    last: Option<GamepadState>,
    sent: Instant,
}

#[cfg(any(windows, target_os = "macos", test))]
impl GamepadRelay {
    fn new(now: Instant) -> Self {
        Self {
            last: None,
            sent: now,
        }
    }

    fn step(
        &mut self,
        active: bool,
        video_epoch: Option<u32>,
        now: Instant,
        read_pad: impl FnOnce() -> Option<GamepadState>,
    ) -> Option<WireMessage> {
        let state = if active { read_pad() } else { None };
        let due = state != self.last
            || (state.is_some() && now.saturating_duration_since(self.sent) >= HEARTBEAT_INTERVAL);
        if !due {
            return None;
        }
        self.last = state;
        self.sent = now;
        Some(WireMessage::v1(MessageBody::Gamepad(GamepadMessage {
            state,
            video_epoch,
        })))
    }
}

impl AppController {
    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn gamepad_task(_: &mut Context<Self>) -> Task<()> {
        Task::ready(())
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn gamepad_task(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut pads = None;
            let mut relay = GamepadRelay::new(Instant::now());
            loop {
                let Ok(active) = this.update(cx, |ctrl, _| {
                    // Turning it off unplugs the one on the Host.
                    let active = ctrl.prefs.profile(ctrl.media_host_id.as_deref()).gamepad
                        && should_forward_gamepad(
                            &ctrl.input_controller,
                            ctrl.network_video_active(),
                        );
                    let msg = relay.step(
                        active,
                        ctrl.input_controller.video_epoch,
                        Instant::now(),
                        || {
                            let source = pads.get_or_insert_with(gilrs::Gilrs::new);
                            source.as_mut().ok().and_then(|source| {
                                while source.next_event().is_some() {}
                                source.gamepads().next().map(|(_, pad)| snapshot(pad))
                            })
                        },
                    );
                    if let Some(msg) = msg {
                        ctrl.host_client.send(msg);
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

#[cfg(test)]
mod tests {
    use super::{GamepadRelay, HEARTBEAT_INTERVAL, should_forward_gamepad};
    use crate::model::input::InputSessionController;
    use deskpane_protocol::{GamepadMessage, GamepadState, MessageBody, WireMessage};
    use std::time::{Duration, Instant};

    fn active_input() -> InputSessionController {
        let mut input = InputSessionController::native();
        input.window_focused = true;
        input.user_control_enabled = true;
        input.host_connected = true;
        input.host_control_enabled = true;
        input.video_signal_active = true;
        input.video_epoch = Some(7);
        input
    }

    fn pad(buttons: u16) -> GamepadState {
        GamepadState {
            buttons,
            ..Default::default()
        }
    }

    #[test]
    fn control_center_release_keeps_gamepad_forwarding_and_heartbeats_alive() {
        let mut input = active_input();
        let start = Instant::now();
        let mut relay = GamepadRelay::new(start);

        let first = relay.step(
            should_forward_gamepad(&input, true),
            input.video_epoch,
            start,
            || Some(pad(0x1000)),
        );
        assert_eq!(
            first,
            Some(WireMessage::v1(MessageBody::Gamepad(GamepadMessage {
                video_epoch: Some(7),
                state: Some(pad(0x1000)),
            })))
        );

        // Opening Control Center sends ReleaseAllInput for keyboard/mouse safety,
        // but must not stop gamepad forwarding or emit an unplug snapshot.
        let release_msgs = input.release_all("control_center");
        assert!(matches!(
            release_msgs.as_slice(),
            [WireMessage {
                body: MessageBody::ReleaseAllInput(rel),
                ..
            }] if rel.reason == "control_center"
        ));
        assert!(should_forward_gamepad(&input, true));

        let within_interval = relay.step(
            should_forward_gamepad(&input, true),
            input.video_epoch,
            start + Duration::from_millis(20),
            || Some(pad(0x1000)),
        );
        assert_eq!(within_interval, None);

        let heartbeat = relay.step(
            should_forward_gamepad(&input, true),
            input.video_epoch,
            start + HEARTBEAT_INTERVAL,
            || Some(pad(0x1000)),
        );
        assert_eq!(
            heartbeat,
            Some(WireMessage::v1(MessageBody::Gamepad(GamepadMessage {
                video_epoch: Some(7),
                state: Some(pad(0x1000)),
            })))
        );
    }

    #[test]
    fn focus_loss_view_only_or_video_stop_unplugs_gamepad() {
        for deactivate in [
            |input: &mut InputSessionController, net: &mut bool| {
                let _ = input.set_window_focused(false);
                let _ = net;
            },
            |input: &mut InputSessionController, net: &mut bool| {
                let _ = input.set_user_control_enabled(false);
                let _ = net;
            },
            |input: &mut InputSessionController, net: &mut bool| {
                let _ = input.pause_for_displays();
                let _ = net;
            },
            |_input: &mut InputSessionController, net: &mut bool| {
                *net = false;
            },
        ] {
            let mut input = active_input();
            let mut net = true;
            let start = Instant::now();
            let mut relay = GamepadRelay::new(start);
            assert!(relay
                .step(
                    should_forward_gamepad(&input, net),
                    input.video_epoch,
                    start,
                    || Some(pad(1)),
                )
                .is_some());

            deactivate(&mut input, &mut net);
            assert!(!should_forward_gamepad(&input, net));
            let unplug = relay.step(
                should_forward_gamepad(&input, net),
                input.video_epoch,
                start + Duration::from_millis(8),
                || panic!("physical pad should not be polled while inactive"),
            );
            assert_eq!(
                unplug,
                Some(WireMessage::v1(MessageBody::Gamepad(GamepadMessage {
                    video_epoch: Some(7),
                    state: None,
                })))
            );
        }
    }
}
