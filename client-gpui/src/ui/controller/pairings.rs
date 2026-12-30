//! How the window takes part in changes of the pairings, and how the app ends.
//! `model::pairings` holds them and does the saving.
use super::*;
#[cfg(all(test, target_os = "macos"))]
use std::path::PathBuf;
use crate::{
    model::{
        pairings::{Change, Written},
        pending::Place,
    },
    ui::quit_window::{Answer, QuitWindow},
};

/// How long the app may go on saving after the user quit before it says so.
const QUIET: Duration = Duration::from_secs(3);
/// And until it asks again, if the user wants to wait.
const ASK_AGAIN: Duration = Duration::from_secs(20);

impl AppController {
    pub(super) fn spawn_written_changes(
        written: Receiver<Written>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Ok(written) = written.recv().await {
                let done = this.update(cx, |ctrl, cx| {
                    ctrl.change_written(written, cx);
                    cx.notify();
                });
                if done.is_err() {
                    return;
                }
            }
        })
    }

    pub(super) fn change_pairings(&mut self, change: Change) {
        self.pairings.change(change);
        self.store_data = self.pairings.shown();
        self.mcp.sync_paired_hosts(&self.store_data);
        self.previews.reconcile(&self.store_data.hosts, &self.store_data.client_id);
    }

    /// Another client may have added, removed or replaced devices meanwhile.
    fn show_pairings(&mut self) {
        self.store_data = self.pairings.shown();
        self.mcp.sync_paired_hosts(&self.store_data);
        self.previews.reconcile(&self.store_data.hosts, &self.store_data.client_id);
        let _ = self.prepare_preferences();
        if self.prefs.initialize_profiles(&self.store_data.hosts, Default::default()) {
            self.save_preferences();
        }
        if self.selected_host_id.is_some() && self.selected_host().is_none() {
            self.selected_host_id = self.store_data.hosts.first().map(|h| h.host_id.clone());
            self.sync_selected_host_standby_prefs();
            self.reconcile_standby_preview_for_selected_host();
        }
    }

    pub(super) fn change_written(&mut self, written: Written, cx: &mut Context<Self>) {
        let Written { change, result } = written;
        if let Err(err) = &result {
            tracing::warn!(kind = ?err.kind(), "could not save a pairing change");
        }
        match change {
            Change::Pair { record, attempt, known, request, .. } => {
                self.pairing_written(record, attempt, known, request, result, cx);
            }
            Change::Unpair(host) => self.unpairing_written(host.host_id, result.is_ok(), cx),
            Change::Clipboard { enabled, .. } => {
                self.show_pairings();
                if result.is_err() {
                    let message =
                        if enabled { tr::clipboard_on_unsaved() } else { tr::clipboard_off_unsaved() };
                    self.push_notice(NoticeLevel::Warning, message.into());
                    if self.is_session_open() {
                        self.push_session_toast(NoticeLevel::Warning, message);
                    }
                }
                self.sync_selected_host_standby_prefs();
            }
            Change::Display { .. } => {
                self.show_pairings();
                self.sync_selected_host_standby_prefs();
            }
            Change::Name { .. } | Change::Routes(_) => self.show_pairings(),
        }
    }

    // MARK: - Pairing

    /// The pairing is in progress until it is saved. What was chosen for this
    /// Host by then stays, only a new one gets these settings.
    pub(super) fn save_pairing(
        &mut self,
        mut record: PairedHostRecord,
        attempt: Option<deskpane_code::Attempt>,
    ) {
        record.clipboard_enabled = true;
        record.selected_display_id = None;
        self.pairing_in_progress = true;
        self.pairings.pair(record, attempt, self.pair_generation);
        self.store_data = self.pairings.shown();
        self.mcp.sync_paired_hosts(&self.store_data);
        self.previews.reconcile(&self.store_data.hosts, &self.store_data.client_id);
    }

    fn pairing_written(
        &mut self,
        record: PairedHostRecord,
        attempt: Option<deskpane_code::Attempt>,
        known: Vec<deskpane_code::Attempt>,
        request: u64,
        result: Result<(), Arc<std::io::Error>>,
        cx: &mut Context<Self>,
    ) {
        // Otherwise the user has left the dialog in the meantime.
        let wanted = request == self.pair_generation;
        if wanted {
            self.pairing_in_progress = false;
        }
        self.show_pairings();
        let (host, over_tls) = (Place::of(&record), record.client_id.is_some());
        let host_id = record.host_id;
        if let Err(err) = result {
            let problem = tr::pairing_store_failed(&err);
            if attempt.is_some() {
                // It stays on the disk and can be repeated.
                self.refresh_unfinished(cx);
            }
            if !wanted {
                return self.push_notice(NoticeLevel::Error, problem);
            }
            self.pairing_status = Some(Err(problem));
            if attempt.is_some() {
                self.code_answered(false, cx);
            }
            return;
        }
        self.host_online(&host_id, None);
        self.fetch_previews(cx);
        // They would reconnect with the token this one replaces.
        close_host_windows(
            &host_id,
            [&mut self.terminal_windows, &mut self.file_transfer_windows],
            cx,
        );
        self.file_transfer_views.remove(&host_id);
        // Later the user may be busy with another device.
        if wanted || self.selected_host_id.is_none() {
            self.select_host(host_id.clone());
        }
        if wanted {
            self.last_connect_error = None;
        } else {
            self.last_connect_error.take_if(|(id, _)| *id == host_id);
        }
        let _ = self.lifecycle.on_host_paired(&host_id);
        self.long_term_paired(&host, attempt.as_ref(), &known, cx);
        let paired = tr::paired_open_desktop(&record.host_name);
        match (attempt, wanted) {
            // There is no picture to open.
            (Some(_), _) if over_tls => {
                let text = tr::paired_without_picture();
                self.push_notice(NoticeLevel::Success, text.into());
                if wanted {
                    self.pairing_status = Some(Ok(text.into()));
                    self.code_answered(false, cx);
                }
            }
            (Some(_), true) => {
                // Nothing connects while another desktop is open.
                let open = self.is_session_open();
                let text = if open { paired } else { tr::connected_and_saved().into() };
                self.arrive(host_id, text, None, cx);
            }
            // Too late for a desktop.
            (Some(_), false) => self.push_notice(NoticeLevel::Success, paired),
            (None, _) => {
                if wanted {
                    self.pairing_status = Some(Ok(paired));
                }
                self.push_notice(NoticeLevel::Success, tr::paired_new_device(&record.host_name));
            }
        }
    }

    /// `Unpaired` tells whether it was saved.
    pub fn remove_host(&mut self, host_id: &str, cx: &mut Context<Self>) {
        let host = self.store_data.hosts.iter().find(|host| host.host_id == host_id).cloned();
        let Some(host) = host else {
            return cx.emit(Unpaired { host_id: host_id.to_owned(), saved: false });
        };
        // A pairing that was asked for before this must not bring it back.
        if let Some(request) = &mut self.pending_pair_target {
            request.removed.insert(host_id.to_owned());
        }
        self.change_pairings(Change::Unpair(host));
    }

    fn unpairing_written(&mut self, host_id: String, saved: bool, cx: &mut Context<Self>) {
        // A failed write must leave even a live session untouched.
        if saved {
            self.host_removed(&host_id, cx);
        } else {
            if let Some(request) = &mut self.pending_pair_target {
                request.removed.remove(&host_id);
            }
            self.show_pairings();
        }
        cx.emit(Unpaired { host_id, saved });
    }

    // MARK: - The end

    /// Whether the app may end now.
    pub fn everything_is_saved(&self) -> impl Fn() -> bool + use<> {
        let pairings = self.pairings.clone();
        move || pairings.is_saved()
    }

    /// Ends the connections and saves what is not saved yet.
    pub fn finish(&mut self) -> impl Future<Output = ()> + use<> {
        let (closed, saved) = (self.shutdown(), self.pairings.finish());
        async move {
            closed.await;
            saved.await;
        }
    }

    /// Like `quit`, but closing a window is no reason to ask again. It can be
    /// the question itself, after the user chose to wait.
    pub fn last_window_closed(&mut self, cx: &mut Context<Self>) {
        if self.quitting.is_none() {
            self.quit(cx);
        }
    }

    /// GPUI allows only 200 ms in on_app_quit. Let the event loop run while
    /// the connection finishes and the last changes are saved, before
    /// requesting platform shutdown. If saving takes long or fails, the user
    /// decides how long to wait.
    pub fn quit(&mut self, cx: &mut Context<Self>) {
        if let Some(quitting) = &self.quitting {
            let _ = quitting.try_send(Answer::Ask);
            return;
        }
        let (answers, answered) = async_channel::unbounded();
        self.quitting = Some(answers.clone());
        // Closing the question must not end the app.
        cx.set_quit_mode(QuitMode::Explicit);
        let (closed, saved) = (self.shutdown(), self.pairings.finish());
        let pairings = self.pairings.clone();
        cx.spawn(async move |_, cx| {
            closed.await;
            if !saved_or_given_up(pairings, saved, (answers, answered), cx).await {
                tracing::warn!("the user has quit without the last pairing changes");
            }
            cx.update(|cx| cx.quit());
        }).detach();
    }
}

/// Waits for the last changes. False if the user does not want to wait.
pub(super) async fn saved_or_given_up(
    pairings: Arc<Pairings>,
    saved: impl Future<Output = ()>,
    (answers, answered): (async_channel::Sender<Answer>, Receiver<Answer>),
    cx: &mut AsyncApp,
) -> bool {
    let mut saved = std::pin::pin!(saved);
    let mut wait = QUIET;
    let mut question: Option<AnyWindowHandle> = None;
    loop {
        let timer = cx.background_executor().timer(wait);
        let answer = tokio::select! {
            biased;
            () = &mut saved => return true,
            answer = answered.recv() => answer.unwrap_or(Answer::Quit),
            () = timer => {
                // While it is still there it must not come to the front.
                let shown = |question: AnyWindowHandle| question.update(cx, |_, _, _| ()).is_ok();
                if question.is_some_and(shown) {
                    continue;
                }
                Answer::Ask
            }
        };
        match answer {
            Answer::Quit => return false,
            Answer::Wait => {
                if let Some(window) = question.take() {
                    let _ = window.update(cx, |_, window, _| window.remove_window());
                }
            }
            Answer::Ask => {
                let open = question.is_some_and(|question| {
                    question.update(cx, |_, window, _| crate::ui::chrome::activate(window)).is_ok()
                });
                if !open {
                    question = QuitWindow::open(pairings.clone(), answers.clone(), cx).await;
                }
            }
        }
        wait = ASK_AGAIN;
    }
}

#[cfg(all(test, target_os = "macos"))]
impl AppController {
    /// Exercise the current long-term exchange and the production save
    /// callback. Leave the dialog before the save completes, so this
    /// pairing does not also request a desktop.
    pub(in crate::ui) fn pair_without_opening(
        &mut self,
        port: u16,
        code: zeroize::Zeroizing<String>,
    ) {
        use crate::transport::code::{Plan, Request, Way};
        let request = Request {
            name: self.store_data.client_name.clone(),
            plan: Plan::New(Way::Address { host: "127.0.0.1".into(), port }),
            code,
        };
        let grant = crate::transport::client::shared_runtime()
            .block_on(self.codes.run(request))
            .unwrap();
        assert!(grant.visit.is_none() && grant.record.host_id.starts_with("iroh:"));
        self.save_pairing(grant.record, Some(grant.attempt));
        self.leave_dialog();
    }

    /// Uses the files in this folder from here on.
    pub(super) fn use_files(&mut self, prefs: PathBuf, hosts: PathBuf) {
        self.prefs_store = Arc::new(ClientPrefsStore::new(prefs));
        let (pending, prefs) = (self.codes.pending.clone(), self.prefs_store.clone());
        let (pairings, written) = Pairings::open(PairingStore::new(hosts), pending, prefs);
        (self.pairings, self.written) = (pairings, written);
        self.store_data = self.pairings.shown();
        self.mcp.sync_paired_hosts(&self.store_data);
        self.previews.reconcile(&self.store_data.hosts, &self.store_data.client_id);
    }

    /// Waits for the writer and hears from it, like the window does.
    pub(super) fn settle(&mut self, cx: &mut Context<Self>) {
        self.pairings.wait_idle();
        while let Ok(written) = self.written.try_recv() {
            self.change_written(written, cx);
        }
    }

    pub(super) fn pair_now(&mut self, record: PairedHostRecord) {
        self.pairings.pair(record, None, 0);
        self.pairings.wait_idle();
        while let Ok(written) = self.written.try_recv() {
            assert!(written.result.is_ok());
        }
        self.store_data = self.pairings.shown();
        self.mcp.sync_paired_hosts(&self.store_data);
        self.previews.reconcile(&self.store_data.hosts, &self.store_data.client_id);
    }
}
