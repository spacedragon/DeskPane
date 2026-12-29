//! Asks what to do if the last changes cannot be saved while the app quits.
//! It has a window of its own, because the others may be closed by now.
use std::sync::Arc;

use deskpane_i18n as tr;
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{chrome, theme::tokens};
use crate::model::pairings::Pairings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// The user wants to quit once more, so show the question.
    Ask,
    Wait,
    Quit,
}

pub(super) struct QuitWindow {
    pairings: Arc<Pairings>,
    answers: async_channel::Sender<Answer>,
    _progress: Task<()>,
}

impl QuitWindow {
    pub(super) fn new(
        pairings: Arc<Pairings>,
        answers: async_channel::Sender<Answer>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut progress = pairings.progress();
        let _progress = cx.spawn(async move |this, cx| {
            while progress.changed().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        });
        Self { pairings, answers, _progress }
    }

    pub(super) async fn open(
        pairings: Arc<Pairings>,
        answers: async_channel::Sender<Answer>,
        cx: &mut AsyncApp,
    ) -> Option<AnyWindowHandle> {
        let opening = cx.update(|cx| {
            let bounds = Bounds::centered(None, size(px(440.), px(320.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                is_resizable: false,
                is_minimizable: false,
                titlebar: Some(TitlebarOptions {
                    title: Some("DeskPane".into()),
                    ..Default::default()
                }),
                show: !chrome::hidden(),
                focus: !chrome::hidden(),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |_, cx| {
                cx.new(|cx| Self::new(pairings, answers, cx))
            })
        });
        match opening.await {
            Ok((window, _)) => Some(window.into()),
            Err(error) => {
                tracing::warn!(%error, "failed to say that the last changes are not saved");
                None
            }
        }
    }

    fn button(&self, id: &'static str, label: &'static str, answer: Answer) -> Button {
        let answers = self.answers.clone();
        Button::new(id).label(label).small().on_click(move |_, _, _| {
            let _ = answers.try_send(answer);
        })
    }
}

impl Render for QuitWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let problem = self.pairings.problem().map(|err| tr::quit_save_problem(&err));
        div()
            .id("quit-question")
            .role(Role::AlertDialog)
            .aria_label(tr::quit_unsaved())
            .aria_description(tr::quit_unsaved_text())
            .size_full()
            .p(px(22.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .bg(rgb(tokens::BG))
            .text_color(rgb(tokens::FG))
            .text_size(px(13.))
            .child(
                // A long reason must not push the buttons out of the window.
                div()
                    .id("quit-text")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr::quit_unsaved()),
                    )
                    .child(
                        div()
                            .text_color(rgb(tokens::SECONDARY_FG))
                            .child(tr::quit_unsaved_text()),
                    )
                    .when_some(problem, |dialog, problem| {
                        dialog.child(
                            div()
                                .id("quit-problem")
                                .role(Role::Alert)
                                .aria_label(problem.clone())
                                .text_color(rgb(tokens::DANGER_FG))
                                .child(problem),
                        )
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .debug_selector(|| "quit-actions".into())
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(self.button("quit-anyway", tr::quit_anyway(), Answer::Quit).danger())
                    .child(self.button("quit-wait", tr::keep_waiting(), Answer::Wait).primary()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{pending::PendingStore, store::{ClientPrefsStore, PairingStore}};
    use std::prelude::v1::test;

    #[test]
    fn it_says_why_the_last_try_failed_and_reports_the_choice() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let (pairings, _written) = Pairings::open(
            PairingStore::new(path("hosts")),
            Arc::new(PendingStore::new(path("pending"))),
            Arc::new(ClientPrefsStore::new(path("prefs"))),
        );
        // Anything that cannot be read as a list of pairings.
        std::fs::write(path("hosts"), "{").unwrap();
        pairings.set_display("host", "screen".into());
        pairings.wait_idle();
        let (answers, answered) = async_channel::unbounded();
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let shown = pairings.clone();
        let (_, cx) = app.add_window_view(|_, cx| QuitWindow::new(shown, answers, cx));
        cx.simulate_resize(size(px(440.), px(320.)));
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
        let problem = tr::quit_save_problem(&pairings.problem().expect("it failed"));
        let problem = serde_json::to_string(&problem).unwrap();
        assert!(tree.contains(tr::quit_unsaved_text()) && tree.contains(&problem), "{tree}");
        let actions = cx.debug_bounds("quit-actions").unwrap();
        assert!(actions.bottom() <= px(320.) && actions.right() <= px(440.), "{actions:?}");
        for (from_right, answer) in [(20., Answer::Wait), (130., Answer::Quit)] {
            let at = point(actions.right() - px(from_right), actions.center().y);
            cx.simulate_click(at, Modifiers::none());
            cx.run_until_parked();
            assert_eq!(answered.try_recv(), Ok(answer));
        }
    }
}
