//! A draft belongs to the host that opened the control center.
use super::{App, AppContext, Entity, FocusHandle, InputEvent, InputState, Window};
use crate::model::frame_rate::{CUSTOM_MAX_FPS, CUSTOM_MIN_FPS, FrameRate};

pub(super) struct Editor {
    pub input: Entity<InputState>,
    pub visible: bool,
    pub editing: bool,
    pub rejected: Option<String>,
    pub host: Option<String>,
}

impl Editor {
    pub fn new(window: &mut Window, cx: &mut App) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(format!("{CUSTOM_MIN_FPS}–{CUSTOM_MAX_FPS}"))
        });
        Self {
            input,
            visible: false,
            editing: false,
            host: None,
            rejected: None,
        }
    }

    pub fn show(
        &mut self,
        host: Option<String>,
        saved: FrameRate,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.visible = true;
        self.host = host;
        self.restore(saved, window, cx);
    }

    pub fn cancel(&mut self) {
        self.editing = false;
        self.rejected = None;
    }

    fn restore(&mut self, saved: FrameRate, window: &mut Window, cx: &mut App) {
        self.cancel();
        let text = saved
            .custom_value()
            .map(|v| v.to_string())
            .unwrap_or_default();
        self.input
            .update(cx, |state, cx| state.set_value(text, window, cx));
    }

    pub fn edit(&mut self, requested: u32, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |state, cx| {
            if !self.editing && self.rejected.is_none() {
                let fps = requested.clamp(u32::from(CUSTOM_MIN_FPS), u32::from(CUSTOM_MAX_FPS));
                state.set_value(fps.to_string(), window, cx);
            }
            state.focus(window, cx);
        });
        self.editing = true;
    }

    pub fn event(
        &mut self,
        event: &InputEvent,
        host: Option<&str>,
        saved: FrameRate,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<FrameRate> {
        match event {
            InputEvent::Change => {
                // Some input methods send an unchanged Change after PressEnter.
                if self
                    .rejected
                    .as_deref()
                    .is_some_and(|bad| bad != self.input.read(cx).value().as_str())
                {
                    self.rejected = None;
                }
            }
            InputEvent::PressEnter { .. } | InputEvent::Blur if self.visible => {
                return self.commit(host, saved, window, cx);
            }
            _ => {}
        }
        None
    }

    fn commit(
        &mut self,
        host: Option<&str>,
        saved: FrameRate,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<FrameRate> {
        if host.is_none() || self.host.as_deref() != host || !(self.editing || saved.is_custom()) {
            return None;
        }
        let raw = self.input.read(cx).value();
        let Some(fps) = FrameRate::parse_custom(&raw) else {
            self.rejected = Some(raw.to_string());
            return None;
        };
        self.cancel();
        let normalized = fps.to_string();
        if raw.as_str() != normalized {
            self.input
                .update(cx, |state, cx| state.set_value(normalized, window, cx));
        }
        (saved != FrameRate::Custom(fps)).then_some(FrameRate::Custom(fps))
    }

    // Backdrop clicks may blur the input after the HUD is already gone. Settle
    // it here for all dismissals and before a native window close tears it down.
    pub fn finish(
        &mut self,
        host: Option<&str>,
        saved: FrameRate,
        focus: Option<&FocusHandle>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Option<FrameRate>, ()> {
        if !std::mem::take(&mut self.visible) {
            return Ok(None);
        }
        let rate = self.commit(host, saved, window, cx);
        if let Some(focus) = focus {
            window.focus(focus, cx);
        }
        if self.rejected.is_some() {
            self.restore(saved, window, cx);
            return Err(());
        }
        Ok(rate)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Input, hud_layer};
    use super::InputEvent;
    use super::*;
    use core::prelude::v1::test;
    use gpui_kit::*;

    struct Probe {
        editor: Editor,
        focus: FocusHandle,
        saved: FrameRate,
        writes: usize,
        hud: bool,
        _sub: Subscription,
    }

    impl Probe {
        fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
            let mut editor = Editor::new(window, cx);
            let sub = cx.subscribe_in(
                &editor.input,
                window,
                |s, _, event: &InputEvent, window, cx| {
                    if s.hud
                        && let Some(rate) = s.editor.event(event, Some("a"), s.saved, window, cx)
                    {
                        s.saved = rate;
                        s.writes += 1;
                    }
                },
            );
            editor.show(Some("a".into()), FrameRate::Auto, window, cx);
            editor.edit(60, window, cx);
            Self {
                editor,
                focus: cx.focus_handle(),
                saved: FrameRate::Auto,
                writes: 0,
                hud: true,
                _sub: sub,
            }
        }
    }

    impl Render for Probe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let root = div().size_full().track_focus(&self.focus);
            if self.hud {
                root.child(hud_layer(
                    div()
                        .id("panel")
                        .h(px(120.))
                        .child(Input::new(&self.editor.input)),
                    None,
                    false,
                    cx,
                    |s, cx| {
                        s.hud = false;
                        cx.notify();
                    },
                ))
            } else {
                if let Ok(Some(rate)) =
                    self.editor
                        .finish(Some("a"), self.saved, Some(&self.focus), window, cx)
                {
                    self.saved = rate;
                    self.writes += 1;
                }
                root
            }
        }
    }

    #[test]
    fn backdrop_settles_the_first_draft_once_and_returns_canvas_focus() {
        for action in ["backdrop", "enter", "blur", "invalid"] {
            let mut app = TestAppContext::single();
            app.update(gpui_kit::init);
            let (view, cx) = app.add_window_view(Probe::new);
            cx.simulate_resize(size(px(800.), px(600.)));
            cx.deactivate_window();
            cx.update(|win, _| win.activate_window());
            cx.run_until_parked();
            cx.update(|win, cx| win.draw(cx).clear(cx));
            cx.update(|win, cx| {
                view.read(cx)
                    .editor
                    .input
                    .clone()
                    .update(cx, |s, cx| s.focus(win, cx))
            });
            cx.simulate_keystrokes(if cfg!(target_os = "macos") {
                "cmd-a"
            } else {
                "ctrl-a"
            });
            cx.simulate_keystrokes(if action == "invalid" {
                "4 8 1 enter"
            } else {
                "7 5"
            });
            if action == "enter" {
                cx.simulate_keystrokes("enter");
            } else if action == "blur" {
                cx.update(|win, cx| win.focus(&view.read(cx).focus.clone(), cx));
            }
            cx.run_until_parked();
            cx.update(|win, cx| win.draw(cx).clear(cx));
            view.read_with(cx, |s, _| {
                assert_eq!(s.editor.rejected.is_some(), action == "invalid", "{action}");
                assert_eq!(
                    s.writes,
                    usize::from(matches!(action, "enter" | "blur")),
                    "{action}"
                );
            });
            cx.simulate_click(point(px(20.), px(400.)), Modifiers::none());
            cx.update(|win, cx| win.draw(cx).clear(cx));
            cx.run_until_parked();
            cx.update(|win, cx| {
                let s = view.read(cx);
                assert!(s.focus.is_focused(win), "{action}");
                assert!(!s.hud);
                assert_eq!(s.writes, usize::from(action != "invalid"));
                assert_eq!(
                    s.saved,
                    if action == "invalid" {
                        FrameRate::Auto
                    } else {
                        FrameRate::Custom(75)
                    }
                );
            });
        }
    }

    #[test]
    fn closing_the_window_only_saves_valid_drafts_for_the_same_host() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (_, cx) = app.add_window_view(Probe::new);
        cx.update(|win, cx| {
            let saved = FrameRate::Custom(75);
            let mut editor = Editor::new(win, cx);
            for raw in ["", "ab", "4", "481", "90"] {
                editor.show(Some("a".into()), saved, win, cx);
                editor.input.update(cx, |s, cx| s.set_value(raw, win, cx));
                let result = editor.finish(Some("a"), saved, None, win, cx);
                if raw == "90" {
                    assert_eq!(result, Ok(Some(FrameRate::Custom(90))));
                } else {
                    assert_eq!(result, Err(()));
                    assert_eq!(editor.input.read(cx).value().as_str(), "75");
                }
            }
            editor.show(Some("a".into()), saved, win, cx);
            editor.input.update(cx, |s, cx| s.set_value("481", win, cx));
            editor.event(&InputEvent::Blur, Some("a"), saved, win, cx);
            editor.event(&InputEvent::Change, Some("a"), saved, win, cx);
            assert_eq!(editor.rejected.as_deref(), Some("481"));
            editor.input.update(cx, |s, cx| s.set_value("48", win, cx));
            editor.event(&InputEvent::Change, Some("a"), saved, win, cx);
            assert_eq!(editor.rejected, None);
            editor.input.update(cx, |s, cx| s.set_value("90", win, cx));
            assert_eq!(editor.finish(Some("b"), saved, None, win, cx), Ok(None));
        });
    }
}
