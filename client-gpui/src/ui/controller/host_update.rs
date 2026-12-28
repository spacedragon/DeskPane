//! Remote updates belong to the authenticated desktop, never to the sidebar.
use super::{*, pairing_writes::write_waiting};
use crate::transport::RouteRefresh;
use deskpane_protocol::{HostUpdate, HostUpdateStatus as Status, UpdateFailure as Failure};

#[derive(Default)]
pub(super) struct Remote {
    host: String,
    identity: String,
    version: Option<String>,
    status: Option<Status>,
    result: Option<ResultState>,
    deadline: Option<Instant>,
    awaiting_commit: bool,
    // Expiry stops retries, but an existing dial can still deliver Welcome.
    pub(super) recovery_session: Option<u64>,
    pending_routes: Option<Box<RouteRefresh>>,
}

enum ResultState {
    Verified,
    Mismatch(String),
    Unverified,
    Offline,
}

impl Remote {
    pub(super) fn expected_identity(&self, id: Option<&str>) -> Option<String> {
        self.restarting(id).then(|| self.identity.clone())
    }

    pub(super) fn connected(
        &mut self,
        session: u64,
        id: &str,
        identity: &str,
        version: Option<String>,
    ) -> bool {
        // Welcome proves which binary answered, even while the watchdog
        // or the service installer can still restore its predecessor.
        self.expire(Instant::now());
        if self.recovery_session == Some(session)
            && matches!(self.result, Some(ResultState::Unverified))
        {
            return false;
        }
        self.pending_routes = None;
        if self.restarting(Some(id)) {
            if identity != self.identity {
                self.awaiting_commit = false;
                return false;
            }
            // The outgoing Host may still accept a retry while the installer
            // stages the replacement. Its Welcome is provisional too.
            self.version = version;
            self.awaiting_commit = true;
            return true;
        }
        *self = Self {
            host: id.into(),
            identity: identity.into(),
            version,
            ..Default::default()
        };
        true
    }

    pub(super) fn restarting(&self, id: Option<&str>) -> bool {
        id == Some(&self.host) && matches!(self.status, Some(Status::Restarting { .. }))
    }

    pub(super) fn set_recovery_session(&mut self, session: Option<u64>) {
        self.recovery_session = session;
        self.awaiting_commit = false;
        self.pending_routes = None;
    }

    pub(super) fn disconnected(&mut self) {
        self.set_recovery_session(None);
        if self.deadline.is_some() && !matches!(self.status, Some(Status::Restarting { .. })) {
            self.status = None;
            self.deadline = None;
            self.result = Some(ResultState::Offline);
        }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        if self.deadline.is_some_and(|d| now >= d) {
            self.result = Some(match (self.status.take(), &self.version) {
                (Some(Status::Restarting { version }), Some(running))
                    if self.awaiting_commit && running != &version =>
                {
                    ResultState::Mismatch(version)
                }
                _ => ResultState::Unverified,
            });
            self.deadline = None;
            self.awaiting_commit = false;
            self.pending_routes = None;
        }
    }

    pub(super) fn report(&mut self, status: Status) {
        self.expire(Instant::now());
        if self.deadline.is_none() {
            return;
        }
        let seconds = match &status {
            Status::Committed { version } => {
                if self.awaiting_commit
                    && self.version.as_ref() == Some(version)
                    && matches!(&self.status, Some(Status::Restarting { version: wanted }) if wanted == version)
                {
                    self.awaiting_commit = false;
                    self.status = None;
                    self.deadline = None;
                    self.result = Some(ResultState::Verified);
                }
                return;
            }
            // Only the initiating desktop can still report a handoff
            // failure. No later progress message may renew this window.
            Status::Failed { .. } if self.awaiting_commit => return,
            Status::Failed { .. } => None,
            _ if matches!(self.status, Some(Status::Restarting { .. })) => return,
            Status::Current | Status::Available { .. } => None,
            Status::Checking => Some(45),
            Status::Downloading { .. } | Status::Verifying { .. } => Some(920),
            Status::Restarting { .. } => Some(150),
        };
        self.deadline = seconds.map(|s| Instant::now() + Duration::from_secs(s));
        self.status = Some(status);
    }

    fn message(&self) -> Option<String> {
        if let Some(result) = &self.result {
            return Some(match result {
                ResultState::Verified => tr::updated_to(self.version.as_deref()?),
                ResultState::Mismatch(wanted) => tr::host_update_mismatch(wanted),
                ResultState::Unverified => tr::host_update_unverified().into(),
                ResultState::Offline => tr::host_update_offline().into(),
            });
        }
        Some(match self.status.as_ref()? {
            Status::Committed { .. } => return None,
            Status::Checking => tr::checking_for_updates().into(),
            Status::Current => tr::updates_up_to_date().into(),
            Status::Available { version } => tr::update_available(version),
            Status::Downloading { version, percent } => {
                let label = tr::update_downloading(version);
                match percent {
                    Some(value) => format!("{label}  {value}%"),
                    None => label,
                }
            }
            Status::Verifying { version } => tr::update_verifying(version),
            Status::Restarting { version } => tr::host_update_restart(version),
            Status::Failed { reason } => explain(*reason).into(),
        })
    }
}

fn explain(reason: Failure) -> &'static str {
    match reason {
        Failure::Control => tr::host_update_control(),
        Failure::Busy => tr::host_update_busy(),
        Failure::Unsupported => tr::host_update_old(),
        Failure::Permission => tr::host_update_permission(),
        Failure::Network => tr::update_network(),
        Failure::RateLimited => tr::update_rate_limited(),
        Failure::Release => tr::update_list_unusable(),
        Failure::NoPackage => tr::update_no_package(),
        Failure::Checksum => tr::update_checksum(),
        Failure::Package => tr::host_update_package(),
        Failure::DiskFull => tr::update_disk_full(),
        Failure::RolledBack => tr::update_rolled_back(),
        Failure::Install => tr::host_update_failed(),
    }
}

/// Writes new routes of a pairing without holding up the window. Only one of
/// these runs at a time.
async fn save_routes(
    this: &gpui_kit::WeakEntity<AppController>,
    host_id: &str,
    find: impl Fn(&PairedHostRecord) -> Option<RouteRefresh>,
    cx: &mut gpui_kit::AsyncApp,
) {
    // Another DeskPane may be writing the file at this moment.
    for _ in 0..5 {
        let work = this.update(cx, |ctrl, _| {
            let host = ctrl.store_data.hosts.iter().find(|host| host.host_id == host_id)?.clone();
            let routes = find(&host)?;
            Some((ctrl.begin_write()?, ctrl.pairing_store.clone(), routes, host))
        });
        let Ok(Some((write, store, routes, before))) = work else { return };
        let mut saved = before.clone();
        let work = write.run(move || (routes.apply(&store, &mut saved), saved));
        let (result, saved) = cx.background_spawn(work).await;
        // The user may have paired or removed the Host in the meantime.
        let unchanged = this.update(cx, |ctrl, _| {
            let same = |host: &&mut PairedHostRecord| {
                host.host_id == before.host_id
                    && host.cert_fingerprint == before.cert_fingerprint
                    && host.auth_token == before.auth_token
                    && host.address == before.address
            };
            let host = ctrl.store_data.hosts.iter_mut().find(same);
            let unchanged = host.is_some();
            if let (Some(host), Ok(true)) = (host, &result) {
                host.address = saved.address;
            }
            unchanged
        });
        write_waiting(this, cx).await;
        match (result, unchanged) {
            (_, Err(_)) | (Ok(true), _) | (Ok(false), Ok(true)) => return,
            (Ok(false), Ok(false)) => {}
            (Err(err), _) => {
                tracing::warn!(kind = ?err.kind(), "Could not save new routes of a Host");
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        }
    }
}

impl AppController {
    // A provisional ticket may supersede the only saved route back to the
    // previous program. Publish it only after this session confirms commit.
    pub(super) fn host_routes(
        &mut self,
        routes: Option<Box<RouteRefresh>>,
        cx: &mut Context<Self>,
    ) {
        let update = &mut self.host_update;
        if update.awaiting_commit {
            update.pending_routes = routes;
            return;
        }
        let Some(routes) = routes.filter(|routes| routes.host_id() == update.host) else { return };
        let turn = self.route_turn.clone();
        cx.spawn(async move |this, cx| {
            let _turn = turn.lock().await;
            let id = routes.host_id().to_owned();
            save_routes(&this, &id, |_| Some((*routes).clone()), cx).await;
        })
        .detach();
    }

    /// A desktop, terminal or file transfer has reached a Host over a relay
    /// that its pairing did not contain.
    pub(super) fn spawn_learned_routes(
        learned: async_channel::Receiver<(deskpane_iroh::EndpointId, deskpane_iroh::RelayUrl)>,
        turn: Arc<tokio::sync::Mutex<()>>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Ok((id, relay)) = learned.recv().await {
                let _turn = turn.lock().await;
                let id = deskpane_iroh::device_id(id);
                let route = |host: &PairedHostRecord| RouteRefresh::over_relay(host, relay.clone());
                save_routes(&this, &id, route, cx).await;
            }
        })
    }

    pub(super) fn report_host_update(&mut self, status: Status, cx: &mut Context<Self>) {
        self.host_update.report(status);
        if matches!(self.host_update.result, Some(ResultState::Verified)) {
            let routes = self.host_update.pending_routes.take();
            self.host_routes(routes, cx);
        }
    }

    pub(in crate::ui) fn host_software(
        &self,
        id: &str,
    ) -> (Option<String>, Option<String>, Option<HostUpdate>) {
        let update = &self.host_update;
        if update.host != id {
            return (None, Some(tr::host_update_control().into()), None);
        }
        let Some(version) = &update.version else {
            return (
                None,
                Some(
                    update
                        .message()
                        .unwrap_or_else(|| tr::host_update_old().into()),
                ),
                None,
            );
        };
        let installed = Some(tr::host_update_version(version));
        if update.deadline.is_some() {
            return (installed, update.message(), None);
        }
        if !self.is_host_connected_for(id) || !self.input_controller.has_control() {
            return (
                installed,
                Some(
                    update
                        .message()
                        .unwrap_or_else(|| tr::host_update_control().into()),
                ),
                None,
            );
        }
        let action = match update.status {
            Some(Status::Available { .. }) => Some(HostUpdate::Install),
            Some(Status::Failed {
                reason: Failure::Unsupported | Failure::Permission,
            }) => None,
            _ => Some(HostUpdate::Check),
        };
        (installed, update.message(), action)
    }

    pub(in crate::ui) fn request_host_update(
        &mut self,
        id: &str,
        action: HostUpdate,
        cx: &mut Context<Self>,
    ) {
        if self.selected_host_id.as_deref() != Some(id) || self.host_software(id).2 != Some(action)
        {
            return;
        }
        self.host_update.result = None;
        self.host_update.deadline = Some(Instant::now() + Duration::from_secs(45));
        self.host_update.status = Some(Status::Checking);
        self.host_client
            .send(WireMessage::v1(MessageBody::HostUpdate(action)));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Instant, Remote, ResultState, Status};

    fn restarting() -> Remote {
        let mut state = Remote::default();
        state.connected(1, "iroh:device", "server", Some("1.0.0".into()));
        state.deadline = Some(Instant::now() + Duration::from_secs(45));
        state.report(Status::Restarting {
            version: "1.1.0".into(),
        });
        state.disconnected();
        assert!(state.restarting(Some("iroh:device")));
        assert!(!state.restarting(Some("other")));
        state
    }

    #[test]
    fn staging_can_reconnect_to_the_outgoing_host_before_the_actual_stop() {
        let mut state = restarting();
        let deadline = state.deadline;
        assert!(state.connected(2, "iroh:device", "server", Some("1.0.0".into())));
        state.report(Status::Committed {
            version: "1.0.0".into(),
        });
        assert_eq!(
            state.deadline, deadline,
            "outgoing Host consumed the retry window"
        );
        assert!(state.result.is_none() && state.restarting(Some("iroh:device")));
        state.disconnected();
        assert!(state.restarting(Some("iroh:device")));
        assert!(state.connected(3, "iroh:device", "server", Some("1.1.0".into())));
        assert_eq!(state.deadline, deadline);
        state.report(Status::Committed {
            version: "1.1.0".into(),
        });
        assert!(matches!(state.result, Some(ResultState::Verified)));
    }

    #[test]
    fn a_staging_retry_does_not_renew_the_deadline_or_confirm_a_different_welcome() {
        for connected in [true, false] {
            let mut state = restarting();
            let deadline = state.deadline.unwrap();
            for session in [2, 3] {
                state.set_recovery_session(Some(session));
                state.connected(session, "iroh:device", "server", Some("1.0.0".into()));
                for version in ["1.0.0", "1.1.0"] {
                    state.report(Status::Committed {
                        version: version.into(),
                    });
                }
                state.report(Status::Restarting {
                    version: "1.1.0".into(),
                });
                state.report(Status::Checking);
                assert_eq!(state.deadline, Some(deadline));
                assert!(state.result.is_none());
                if session == 2 || !connected {
                    state.disconnected();
                }
            }
            state.expire(deadline);
            if connected {
                assert!(matches!(state.result, Some(ResultState::Mismatch(_))));
            } else {
                assert!(matches!(state.result, Some(ResultState::Unverified)));
            }
            assert!(!state.restarting(Some("iroh:device")));
        }
    }

    #[test]
    fn only_the_expected_host_and_version_confirm_success() {
        let mut state = restarting();
        let deadline = state.deadline;
        let committed = Status::Committed {
            version: "1.1.0".into(),
        };
        state.report(committed.clone());
        state.connected(1, "iroh:device", "server", Some("1.1.0".into()));
        state.report(Status::Committed {
            version: "wrong".into(),
        });
        assert_eq!(state.deadline, deadline);
        assert!(state.result.is_none() && state.restarting(Some("iroh:device")));
        state.disconnected();
        state.report(committed.clone());
        assert_eq!(state.deadline, deadline);
        assert!(state.result.is_none());
        state.connected(1, "iroh:device", "server", Some("1.1.0".into()));
        state.report(committed);
        assert!(matches!(state.result, Some(ResultState::Verified)));
        assert!(!state.restarting(Some("iroh:device")));
        let mut unknown = restarting();
        unknown.connected(1, "iroh:device", "server", None);
        unknown.expire(unknown.deadline.unwrap());
        assert!(matches!(unknown.result, Some(ResultState::Unverified)));
        let mut state = restarting();
        state.connected(1, "other", "server", Some("1.1.0".into()));
        assert!(state.result.is_none());
    }

    #[test]
    fn late_recovery_welcome_and_commit_leave_the_timeout_intact() {
        for tick_first in [false, true] {
            let mut state = restarting();
            state.recovery_session = Some(17);
            state.deadline = Some(Instant::now());
            if tick_first {
                state.expire(Instant::now());
            }
            assert!(!state.connected(17, "iroh:device", "server", Some("1.1.0".into())));
            state.report(Status::Committed {
                version: "1.1.0".into(),
            });
            assert!(matches!(state.result, Some(ResultState::Unverified)));
            assert!(!state.awaiting_commit && state.deadline.is_none());
            assert_eq!(state.identity, "server");
            assert_eq!(state.version.as_deref(), Some("1.0.0"));
            assert!(state.connected(18, "iroh:device", "server", Some("1.0.0".into())));
            assert!(state.result.is_none());
        }
    }

    #[test]
    fn a_different_host_cannot_confirm_or_extend_an_update() {
        let mut state = restarting();
        let deadline = state.deadline;
        state.connected(1, "iroh:device", "changed", Some("1.1.0".into()));
        state.report(Status::Committed {
            version: "1.1.0".into(),
        });
        assert_eq!(
            state.expected_identity(Some("iroh:device")).as_deref(),
            Some("server")
        );
        assert_eq!(state.deadline, deadline);
        assert!(state.result.is_none() && !state.awaiting_commit);
        state.disconnected();
        state.connected(1, "iroh:device", "server", Some("1.0.0".into()));
        assert!(state.result.is_none());
        state.expire(state.deadline.unwrap());
        assert!(matches!(state.result, Some(ResultState::Mismatch(_))));
    }

    #[test]
    fn matching_welcome_without_commit_can_still_roll_back_or_time_out() {
        let mut state = restarting();
        state.connected(1, "iroh:device", "server", Some("1.1.0".into()));
        state.disconnected();
        state.connected(1, "iroh:device", "server", Some("1.0.0".into()));
        assert!(state.result.is_none());
        state.expire(state.deadline.unwrap());
        assert!(matches!(state.result, Some(ResultState::Mismatch(_))));
        let mut state = restarting();
        state.connected(1, "iroh:device", "server", Some("1.1.0".into()));
        state.expire(Instant::now() + Duration::from_secs(151));
        state.report(Status::Committed {
            version: "1.1.0".into(),
        });
        assert!(matches!(state.result, Some(ResultState::Unverified)));
    }

    #[test]
    fn disconnect_or_timeout_is_never_success_or_an_install_retry() {
        let mut state = restarting();
        state.expire(Instant::now() + Duration::from_secs(151));
        assert!(matches!(state.result, Some(ResultState::Unverified)));
        assert!(!state.restarting(Some("iroh:device")));
        state.report(Status::Restarting {
            version: "1.1.0".into(),
        });
        assert!(state.status.is_none());
        state.deadline = Some(Instant::now() + Duration::from_secs(45));
        state.report(Status::Verifying {
            version: "1.1.0".into(),
        });
        state.disconnected();
        assert!(matches!(state.result, Some(ResultState::Offline)));
        assert!(!state.restarting(Some("iroh:device")));
    }
}
