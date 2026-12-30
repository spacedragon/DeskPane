//! Applies local requests to a running Host and reports its state.

use super::*;
use crate::{
    config::{HostState, HostStore},
    iroh_server::{IrohServer, IrohStatus},
    pairing::{Decision, PendingPairingApproval},
    session::{HostAddresses, HostRuntime},
};
use std::{
    io,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch, Mutex};

type Result<T> = io::Result<T>;

fn denied() -> io::Error {
    io::Error::from(io::ErrorKind::PermissionDenied)
}

struct Pending {
    id: String,
    request: PendingPairingApproval,
    until: Instant,
    displayed: bool,
}

fn clear(slot: &mut Option<Pending>, decision: Decision) {
    if let Some(p) = slot.take() {
        let _ = p.request.responder.send(decision);
    }
}

fn expire(slot: &mut Option<Pending>, now: Instant) {
    if let Some(p) = slot {
        if p.request.responder.is_closed() {
            *slot = None;
        } else if now >= p.until {
            let decision = if p.displayed {
                Decision::Expired
            } else {
                Decision::Unavailable
            };
            clear(slot, decision);
        }
    }
}

/// The authority over one running Host. Callers decide who may reach it: the
/// agent authorizes each pipe request, the application only serves its user.
pub struct LocalHost {
    pub runtime: Arc<HostRuntime>,
    input_error: Box<dyn Fn() -> Option<String> + Send + Sync>,
    fingerprint: String,
    lan: watch::Sender<Option<String>>,
    iroh: Option<IrohServer>,
    pending: Mutex<Option<Pending>>,
}

/// The address other computers on this network can use.
pub fn lan_route(port: u16) -> Option<String> {
    deskpane_iroh::lan_address((std::net::Ipv4Addr::UNSPECIFIED, port).into())
}

/// QUIC is an addition to TLS. Without it the Host still works on the LAN.
pub async fn start_iroh(runtime: &Arc<HostRuntime>, port: u16) -> Option<IrohServer> {
    match IrohServer::start_with_default_port(runtime.clone(), port).await {
        Ok(server) => server,
        Err(err) => {
            tracing::warn!("iroh unavailable, keeping TLS active: {err}");
            None
        }
    }
}

pub(crate) fn label(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(48)
        .collect()
}

fn devices_from_state(state: &HostState, pipe: bool, include_browsers: bool) -> Vec<Device> {
    // Only service replies cross a bounded pipe. In-process callers must be
    // able to revoke every saved credential, including legacy TLS identities.
    state.paired_clients.iter()
        // A legacy tray interprets a restricted device as an outdated
        // service. Only the new status request understands browser access.
        .filter(|c| include_browsers || c.kind == deskpane_protocol::code::Kind::App)
        .filter(|c| !pipe || valid_device_id(&c.client_id))
        .take(if pipe { MAX_DEVICES } else { usize::MAX })
        .map(|c| Device {
            id: c.client_id.clone(),
            name: crate::short_id::distinguish(c, &state.paired_clients, |c| {
                let name = label(&deskpane_protocol::code::clean_name(&c.client_name));
                let kind = match c.kind {
                    deskpane_protocol::code::Kind::Browser => "Browser",
                    deskpane_protocol::code::Kind::App => "App",
                };
                if c.client_id.starts_with(deskpane_iroh::PREFIX)
                    || c.client_id.starts_with(deskpane_code::TLS_PREFIX)
                {
                    // Compare the labels after making room for the device type.
                    let skip = (name.chars().count() + kind.len() + 3).saturating_sub(48);
                    format!("{kind} · {}", name.chars().skip(skip).collect::<String>())
                } else { name }
            }),
            gamepad: c.gamepad_enabled,
            terminal: c.terminal_enabled,
            file_transfer: c.file_transfer_enabled,
        })
        .collect()
}

/// Paired devices saved in `dir`, read without starting a Host or opening any
/// listening socket. Missing state returns an empty list without creating an identity.
pub fn saved_devices(dir: &Path) -> Result<Vec<Device>> {
    let state = HostStore::read_if_present(dir).map_err(io::Error::other)?;
    Ok(state.map(|s| devices_from_state(&s, false, true)).unwrap_or_default())
}

/// Inspect a second identity without writing a lock or creating files there.
/// Only the selected Host uses the locked reads above.
#[cfg(target_os = "linux")]
pub fn earlier_devices(dir: &Path) -> Result<Vec<Device>> {
    let state = HostStore::inspect(dir).map_err(io::Error::other)?;
    Ok(state.map(|s| devices_from_state(&s, false, true)).unwrap_or_default())
}

/// Revokes a paired device directly in `dir` while no foreground Host is
/// running, without opening any listening socket.
pub fn revoke_offline(dir: &Path, client_id: &str) -> Result<bool> {
    let Some(state) = HostStore::read_if_present(dir).map_err(io::Error::other)? else {
        return Ok(false);
    };
    let store = HostStore::new(dir).map_err(io::Error::other)?;
    let desktop = Arc::new(crate::desktop::mock::MockDesktopBackend::default());
    let runtime = HostRuntime::new(store, state, desktop, false, None);
    #[cfg(target_os = "linux")]
    let runtime = {
        let mut runtime = runtime;
        runtime.lock_offline().map_err(io::Error::other)?;
        runtime
    };
    // No executor or live sessions. The offline pairing lock above also
    // covers consent cleanup.
    let (_, removed) = runtime.store.update_state(|state| {
        let device = crate::policy::Credential::of(state, client_id)?;
        crate::policy::Withdrawal::Pairing(device).apply(state).then_some(())
    }).map_err(io::Error::other)?;
    #[cfg(target_os = "linux")]
    runtime.store.forget_consent(client_id).map_err(io::Error::other)?;
    Ok(removed.is_some())
}

impl LocalHost {
    /// `runtime` must have a service gate and a clipboard relay.
    pub fn new(
        runtime: Arc<HostRuntime>,
        fingerprint: String,
        iroh: Option<IrohServer>,
        input_error: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            runtime,
            input_error: Box::new(input_error),
            fingerprint,
            lan: watch::channel(None).0,
            iroh,
            pending: Mutex::new(None),
        }
    }

    /// The service supervisor restarts an exited agent. Close admission under
    /// the state lock and let the normal shutdown path drain the old agent.
    /// A failed withdrawal must never be lost to an automatic restart.
    #[cfg(any(windows, test))]
    pub(crate) async fn retire_stalled_agent(&self) -> bool {
        let rt = &self.runtime;
        if !rt.system_service || !rt.codes().restart_required() {
            return false;
        }
        let _state = rt.state.lock().await;
        let codes = rt.codes();
        if !codes.restart_required() || !rt.unsaved.lock().unwrap().is_empty()
            || !rt.pending_pairings().is_empty() || codes.writing.is_some()
            || !codes.checking.is_empty() || !codes.removing.is_empty()
            || codes.host.pending_code().is_some() || !codes.checks.is_empty()
            || rt.terminals.running_count() != 0 || rt.file_transfers.active_count() != 0
            || codes.change == NumberChange::Waiting
        {
            return false;
        }
        let Some(gate) = &rt.service_gate else { return false };
        gate.send_replace(false);
        true
    }

    /// Cancels every session and shell, then closes the QUIC endpoint.
    pub async fn stop(&mut self) {
        if let Some(gate) = &self.runtime.service_gate {
            let _state = self.runtime.state.lock().await;
            self.runtime.saves.invalidate(&crate::policy::Withdrawal::Control);
            gate.send_replace(false);
        }
        clear(&mut *self.pending.lock().await, Decision::Cancelled);
        self.runtime.terminals.close_all();
        self.runtime.remote_apps.close_all();
        if let Some(iroh) = self.iroh.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), iroh.shutdown()).await;
        }
    }

    /// The graphical session releases held keys as it ends.
    pub async fn wait_until_released(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while self.runtime.active_session_client_id.lock().await.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    pub async fn apply(&self, req: Request) -> Result<Snapshot> {
        self.apply_request(req, true).await
    }

    pub(crate) async fn apply_request(&self, req: Request, pipe: bool) -> Result<Snapshot> {
        let rt = &self.runtime;
        let gate = rt.service_gate.as_ref().expect("managed agent");
        let clipboard = rt.service_clipboard.as_ref().expect("managed clipboard");
        if let Request::DisconnectDesktop { id } = &req {
            // Recheck at the authority even if the UI just read the same ID.
            let visitor = rt.active_session_client_id.lock().await.clone();
            let found = {
                let visit = rt.desktop_session.lock().unwrap();
                let current = visit.as_ref().filter(|v| &v.id == id);
                current.map(|v| v.stop.send_replace(())).is_some()
            };
            // It would come back by itself. A paired device may do so.
            if found {
                rt.end_session(visitor.as_deref()).await;
            }
        } else if matches!(req, Request::Disconnect {}) {
            // Cancel every stream from the current generation. Do not turn
            // the global permission on when a stale button is clicked.
            {
                // Fence pending saves before waking their connections. The
                // disk worker may run first after the gate changes.
                let _state = rt.state.lock().await;
                for candidate in rt.pending_pairings() {
                    rt.saves.invalidate(&crate::policy::Withdrawal::Pairing(candidate));
                }
                gate.send_modify(|_| {});
            }
            // Otherwise a client could resume its shell right after the local
            // user ended the connection.
            rt.terminals.close_all();
            rt.remote_apps.close_all();
            rt.end_session(None).await;
        }
        let expected = match req {
            Request::ReplaceCode { expected, .. } => Some(expected),
            _ => None,
        };
        let access = matches!(req, Request::ReplaceCode { .. } | Request::AccessStatus {} | Request::PrivateStatus {}
            | Request::CreateCode { .. } | Request::VoidCode { .. } | Request::ChangeNumber {} | Request::EndVisit { .. });
        let private = !pipe || matches!(req, Request::PrivateStatus {} | Request::ReplaceCode { .. } | Request::CreateCode { .. });
        let mut pending = self.pending.lock().await;
        expire(&mut pending, Instant::now());
        #[cfg(target_os = "linux")]
        let (req, audio) = match req {
            Request::OfferSessionWithAudio {} if !pipe && rt.system_sharing.is_some() => {
                (Request::OfferSession {}, true)
            }
            other => (other, false),
        };
        #[cfg(not(target_os = "linux"))]
        let audio = false;
        let about_session = matches!(
            req,
            Request::SessionStatus {}
                | Request::OfferSession {}
                | Request::WithdrawKey {}
                | Request::EndSession {}
        );
        let mut session_key = None;
        let panel = access || matches!(
            req,
            Request::PanelStatus {} | Request::CodeStatus {} | Request::SessionStatus {}
        );
        let tray = panel || matches!(req, Request::TrayStatus {});
        let mut generation_error = None;
        let show_code = !pipe || matches!(req, Request::Generate {} | Request::CodeStatus {});
        match req {
            Request::Disconnect {} | Request::DisconnectDesktop { .. } => (),
            Request::Pause {} => {
                // Cancel first, including stalled sends and in-flight pairing.
                gate.send_replace(false);
                clear(&mut pending, Decision::Cancelled);
                rt.set_control_enabled(false)
                    .await
                    .map_err(io::Error::other)?;
            }
            Request::Resume {} => {
                // A pipe timeout before commit cancels the grant. Once the
                // rename starts, finish publication even if the caller leaves.
                let request = Arc::new(());
                let generation = rt.saves.register(
                    crate::policy::Withdrawal::Control, Some(Arc::downgrade(&request)),
                );
                let host = rt.clone();
                tokio::spawn(async move {
                    let saved = host.change_state(Some(generation.clone()), |state| {
                        state.control_enabled = true;
                        Some(())
                    }).await.map_err(io::Error::other)?;
                    let state = host.state.lock().await;
                    if !saved || generation.revoked() || !state.control_enabled {
                        return Err(denied());
                    }
                    host.service_gate.as_ref().unwrap().send_replace(true);
                    Ok(())
                }).await.map_err(io::Error::other)??;
                drop(request);
            }
            Request::AccessStatus {} | Request::PrivateStatus {} => (),
            Request::ReplaceCode { purpose, audio, .. } | Request::CreateCode { purpose, audio } if *gate.borrow() && purpose != Use::Legacy => {
                if audio && (pipe || !cfg!(target_os = "linux") || purpose != Use::Temporary) {
                    return Err(denied());
                }
                let purpose = match purpose {
                    Use::Pair => deskpane_code::Purpose::LongTerm,
                    _ => deskpane_code::Purpose::Temporary,
                };
                if let Err(reason) = rt.create_offer(purpose, audio, expected).await {
                    if !pipe || !reason.starts_with("deskpane:") {
                        return Err(io::Error::other(deskpane_i18n::peer_message(reason)));
                    }
                    generation_error = Some(reason);
                }
            }
            Request::VoidCode { expected } => { rt.revoke_offer(Some(expected)).await; }
            Request::EndVisit { ref id } if valid_device_id(id) => rt.end_session(Some(id)).await,
            Request::ChangeNumber {} if *gate.borrow() => {
                let directory = self.live_quic().and_then(IrohServer::directory).ok_or_else(denied)?;
                let mut codes = rt.codes();
                if codes.number_change().blocked() || codes.number.is_none() {
                    return Err(denied());
                }
                let reply = directory.change_update();
                codes.change = NumberChange::Waiting;
                let rt = rt.clone();
                tokio::spawn(async move {
                    let result = reply.await;
                    let mut codes = rt.codes();
                    codes.change_at = Some(Instant::now());
                    codes.change = result.into();
                });
            }
            Request::Generate {} | Request::ReplaceCode { purpose: Use::Legacy, audio: false, .. }
                if *gate.borrow() => {
                let state = rt.state.lock().await;
                if !state.control_enabled { return Err(denied()); }
                let mut codes = rt.codes();
                if let Err(reason) = codes.check_replacement(expected) {
                    generation_error = Some(reason);
                } else if codes.open(None, crate::pairing::CODE_TTL).is_some() {
                    clear(&mut pending, Decision::Cancelled);
                } else {
                    generation_error = codes.pairing_blocker();
                }
                // Generate predates withdrawal reporting. An old reader
                // would interpret an unfamiliar refusal as success.
                if pipe && !access && matches!(generation_error, Some("deskpane:offer_pending" | "deskpane:offer_retry")) {
                    return Err(denied());
                }
                if let Some(reason) = generation_error.filter(|_| !pipe) {
                    return Err(io::Error::other(deskpane_i18n::peer_message(reason)));
                }
            }
            Request::CancelCode {} => {
                let mut codes = rt.codes();
                if codes.legacy_status.is_some() && codes.active.take().is_some() { codes.legacy_status = Some(OfferStatus::Withdrawn); }
            }
            Request::OfferSession {} if *gate.borrow() => {
                let unreachable = || io::Error::other(deskpane_i18n::session_needs_relay());
                let iroh = self.iroh.as_ref().ok_or_else(unreachable)?;
                let secret = rt.offer_session_with_audio(audio).await.ok_or_else(denied)?;
                session_key = iroh.session_key(secret);
                if session_key.is_none() {
                    rt.withdraw_session_key();
                    return Err(unreachable());
                }
            }
            Request::WithdrawKey {} => rt.withdraw_session_key(),
            Request::EndSession {} => rt.end_session(None).await,
            Request::Review { id } => {
                pending
                    .as_mut()
                    .filter(|p| p.id == id)
                    .ok_or_else(denied)?
                    .displayed = true;
            }
            Request::Approve { ref id } | Request::Deny { ref id } if *gate.borrow() => {
                if pending.as_ref().is_none_or(|p| p.id != *id) {
                    return Err(denied());
                }
                let accepted = matches!(req, Request::Approve { .. });
                let request = pending.take().unwrap().request;
                // Capture the path on the approval click, never after a recovery.
                let decision = if accepted {
                    (request.verify)().map_or(Decision::RouteChanged, Decision::Allow)
                } else {
                    Decision::Deny
                };
                request.responder.send(decision).map_err(|_| denied())?;
                if decision == Decision::RouteChanged {
                    return Err(denied());
                }
            }
            Request::Revoke { ref id } => {
                if !rt.revoke_client(id).await.map_err(io::Error::other)? {
                    return Err(denied());
                }
            }
            #[cfg(target_os = "linux")]
            Request::SetUpSharing {} => {
                rt.clone().set_up_system_sharing().await.map_err(io::Error::other)?
            }
            #[cfg(target_os = "linux")]
            Request::RevokeSharing {} => rt
                .clone()
                .change_sharing(false)
                .await
                .map_err(io::Error::other)?,
            Request::Status {}
            | Request::TrayStatus {}
            | Request::PanelStatus {}
            | Request::SessionStatus {}
            | Request::CodeStatus {} => (),
            _ => return Err(denied()),
        }
        let (active, elapsed, viewing, desktop) = {
            // Claim and release take the same two locks in this order.
            let active = rt.active_session_client_id.lock().await;
            let slot = rt.desktop_session.lock().unwrap();
            let visit = slot.as_ref();
            let elapsed = visit.map_or(0, |v| v.started.elapsed().as_secs());
            let viewing = visit.is_some_and(|v| v.controlled_since.is_none());
            let desktop = visit.filter(|_| tray).map(|v| DesktopVisit {
                id: v.id.clone(),
                acquisition: v.acquisition,
                control_seconds: v.controlled_since.map(|t| t.elapsed().as_secs()),
            });
            (active.clone(), elapsed, viewing, desktop)
        };
        let (addresses, iroh) = self.current_addresses();
        let (host, controller, devices, visitor, details) = {
            let st = rt.state.lock().await;
            let visitor = st.temporary.iter()
                .find(|c| active.as_ref() == Some(&c.client_id))
                .or_else(|| st.temporary.first())
                .map(|c| crate::short_id::display_name(c, &st.temporary));
            let details = access.then(|| AccessPanel::read(
                &mut rt.codes(), &st, active.as_deref(), elapsed,
                self.iroh.as_ref().is_some_and(|q| q.relay_off),
                addresses.lan.is_none() && iroh.as_ref().is_none_or(|q| q.relay_url.is_none()), private,
            ));
            let controller = active.map(|id| {
                st.paired_clients
                    .iter()
                    .chain(&st.temporary)
                    .find(|c| c.client_id == id)
                    .map(|c| crate::short_id::display_name(c, if st.temporary.contains(c) { &st.temporary } else { &st.paired_clients }))
                    .unwrap_or_default()
            });
            let devices = devices_from_state(&st, pipe, !pipe || access);
            (label(&st.host_name), controller, devices, visitor, details)
        };
        let pairing = rt.codes();
        let win = pairing
            .active
            .as_ref()
            .filter(|w| (panel || show_code) && w.remaining_secs() > 0);
        let (access, mut code, seconds) = match details {
            Some((access, text, seconds)) => (Some(access), text, seconds),
            None => (None, win.filter(|_| show_code).map(|w| w.code.clone()), win.map_or(0, |w| w.remaining_secs())),
        };
        // A rejected replacement must never return the other window's code.
        if generation_error.is_some() { code = None; }
        let diagnostics = access.is_some();
        Ok(Snapshot {
            access,
            foreground: None,
            elapsed,
            desktop,
            clipboard_allowed: clipboard.allowed(),
            clipboard_active: clipboard.generation() != 0,
            // Legacy Generate readers recognize only the raw blocker IDs.
            input_error: if let Some(reason) = generation_error {
                Some(reason.into())
            } else if pairing.restart_required() {
                Some(deskpane_i18n::session_diagnostic("deskpane:desktop_cleanup_stalled", diagnostics).into())
            } else { (self.input_error)() },
            host,
            controller,
            viewing,
            enabled: *gate.borrow(),
            fingerprint: self.fingerprint.clone(),
            addresses,
            iroh,
            paired: rt
                .last_pair
                .borrow()
                .as_ref()
                .filter(|(at, _)| panel && at.elapsed() < Duration::from_secs(5))
                .map(|(_, name)| name.clone()),
            code,
            retry_seconds: (panel || show_code).then(|| pairing.retry_seconds()).filter(|n| *n > 0),
            seconds,
            approval_seconds: pending.as_ref().map_or(0, |p| {
                p.until
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .div_ceil(1000) as u64
            }),
            comparison: pending.as_ref().and_then(|p| p.request.comparison.clone()),
            peer_key: pending
                .as_ref()
                .and_then(|p| p.request.client_id.strip_prefix("iroh:"))
                .filter(|key| key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|k| format!("{}…{}", &k[..10], &k[58..])),
            pending: pending
                .as_ref()
                .map(|p| (p.id.clone(), label(&p.request.client_name))),
            terminals: rt.terminals.running_count(),
            file_transfers: rt.file_transfers.active_count(),
            devices,
            #[cfg(target_os = "linux")]
            system_sharing: rt.sharing_status(),
            #[cfg(not(target_os = "linux"))]
            system_sharing: None,
            temporary: (!pipe || about_session).then(|| TemporarySession {
                key: session_key,
                seconds: rt.temporary.lock().unwrap().remaining_secs(),
                visitor,
            }),
        })
    }

    pub(crate) fn live_quic(&self) -> Option<&IrohServer> {
        self.iroh.as_ref().filter(|listener| listener.listening())
    }

    fn current_addresses(&self) -> (HostAddresses, Option<IrohStatus>) {
        let iroh = self.iroh.as_ref().map(IrohServer::status);
        let current = self.runtime.addresses.borrow().clone();
        let lan = current.lan.or_else(|| self.lan.borrow().clone());
        let ticket = iroh
            .as_ref()
            .and_then(|s| s.ticket.clone())
            .or(current.ticket);
        let addresses = HostAddresses { lan, ticket };
        if *self.runtime.addresses.borrow() != addresses {
            self.runtime.addresses.send_replace(addresses.clone());
        }
        (addresses, iroh)
    }

    pub fn publish_addresses(&self, lan: Option<String>) {
        self.lan.send_replace(lan.clone());
        let ticket = self.iroh.as_ref().and_then(|s| s.status().ticket);
        let addresses = HostAddresses { lan, ticket };
        if *self.runtime.addresses.borrow() != addresses {
            self.runtime.addresses.send_replace(addresses);
        }
    }

    pub async fn approvals(&self, mut rx: mpsc::Receiver<PendingPairingApproval>) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                Some(request) = rx.recv() => {
                    let mut slot = self.pending.lock().await;
                    expire(&mut slot,Instant::now());
                    if !self.runtime.service_gate.as_ref().is_some_and(|g|*g.borrow()) || request.responder.is_closed() {
                        continue;
                    }
                    if slot.is_none() {
                        *slot = Some(Pending {
                            id: uuid::Uuid::new_v4().to_string(),
                            request,
                            until: Instant::now() + Duration::from_secs(30),
                            displayed: false,
                        });
                    } else {
                        let _ = request.responder.send(Decision::Busy);
                    }
                }
                _ = tick.tick() => {
                    let mut slot = self.pending.lock().await;
                    expire(&mut slot,Instant::now());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    mod slow_saves;
    fn managed(dir: &Path) -> LocalHost {
        let store = HostStore::new(dir).unwrap();
        let state = store.load_state().unwrap();
        let desktop = Arc::new(crate::desktop::mock::MockDesktopBackend::default());
        let mut rt = HostRuntime::new(store, state, desktop, false, None);
        rt.system_service = true;
        rt.service_gate = Some(watch::channel(true).0);
        rt.service_clipboard = Some(crate::service_clipboard::ServiceClipboard::new(
            true,
            || true,
        ));
        LocalHost::new(Arc::new(rt), String::new(), None, || None)
    }

    #[tokio::test]
    async fn stalled_service_defers_retirement_until_withdrawals_are_safe() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let rt = &host.runtime;
        assert!(!host.retire_stalled_agent().await);
        rt.codes().cleanup_started = Some(Instant::now() - Duration::from_secs(16));
        rt.unsaved.lock().unwrap().push(Arc::new(crate::policy::Withdrawal::Control));
        assert!(!host.retire_stalled_agent().await);
        assert!(*rt.service_gate.as_ref().unwrap().borrow());
        rt.unsaved.lock().unwrap().clear();
        assert!(host.retire_stalled_agent().await);
        assert!(!*rt.service_gate.as_ref().unwrap().borrow());
        assert!(host.apply(Request::Generate {}).await.is_err());
    }

    #[tokio::test]
    async fn legacy_trays_never_mistake_browsers_for_incomplete_app_pairings() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let id = deskpane_iroh::device_id(deskpane_iroh::SecretKey::generate().public());
        host.runtime.state.lock().await.paired_clients.push(crate::config::PairedClient {
            client_id: id.clone(),
            client_name: "Example".into(),
            kind: deskpane_protocol::code::Kind::Browser,
            auth_token: String::new(),
            terminal_enabled: false,
            file_transfer_enabled: false,
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            paired_at_unix: 1,
        });
        for req in [Request::Status {}, Request::PanelStatus {}, Request::TrayStatus {}] {
            let previous = host.apply(req).await.unwrap();
            assert!(previous.devices.is_empty());
            assert!(!previous.withholds());
        }
        let current = host.apply(Request::AccessStatus {}).await.unwrap();
        assert_eq!(current.devices.len(), 1);
        let device = &current.devices[0];
        assert_eq!(device.id, id);
        assert_eq!(device.description(), (deskpane_i18n::browser_kind(), "Example"));
        assert!(!device.terminal && !device.gamepad && !device.file_transfer);
    }

    #[tokio::test]
    async fn a_menu_cannot_reinterpret_a_temporary_choice_after_a_slow_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        host.runtime.codes().endpoint = crate::pairing::CodeEndpoint::from_sockets(
            deskpane_iroh::SecretKey::generate().public(), &["127.0.0.1:32123".parse().unwrap()]);
        let shown = host.apply(Request::PrivateStatus {}).await.unwrap();
        let legacy = host.apply(Request::CodeStatus {}).await.unwrap();
        let fallback = legacy;
        assert!(shown.selected_code(Use::Temporary, &fallback).is_none());
        assert!(fallback.selected_code(Use::Legacy, &shown).is_none());
        assert!(host.runtime.codes().active.is_none());
        let refreshed = host.apply(Request::PrivateStatus {}).await.unwrap();
        let request = shown.selected_code(Use::Temporary, &refreshed).unwrap();
        let issued = host.apply(request).await.unwrap();
        assert_eq!(issued.access.as_ref().unwrap().purpose, Use::Temporary);
        assert!(shown.selected_code(Use::Temporary, &issued).is_none());
        assert!(host.runtime.codes().active.is_none());
    }

    #[tokio::test]
    async fn a_delayed_approval_cannot_copy_cancel_or_replace_a_different_offer() {
        use crate::role::Role;
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        host.runtime.codes().endpoint = crate::pairing::CodeEndpoint::from_sockets(
            deskpane_iroh::SecretKey::generate().public(), &["127.0.0.1:32123".parse().unwrap()]);
        let empty = host.apply(Request::PrivateStatus {}).await.unwrap();
        let first = host.apply(empty.selected_code(Use::Temporary, &empty).unwrap()).await.unwrap();
        let cancel = first.selected_void(&first).unwrap();
        let second = host.apply(first.selected_code(Use::Pair, &first).unwrap()).await.unwrap();
        assert!(first.selected_copy(&second, false, true).is_none());
        assert!(first.selected_copy(&second, false, false).is_none());
        assert!(first.selected_copy(&second, true, false).is_none());
        assert!(first.selected_void(&second).is_none());
        host.apply(cancel).await.unwrap();
        host.apply(Request::CancelCode {}).await.unwrap();
        for original in [&empty, &first] {
            for purpose in [Use::Temporary, Use::Pair, Use::Legacy] {
                let request = original.selected_code(purpose, original).unwrap();
                let Request::ReplaceCode { expected, .. } = request else { panic!() };
                let argument = Role::ReplaceCode(purpose, expected).argument();
                let Role::ReplaceCode(purpose, expected) = Role::parse(Some(&argument)) else { panic!() };
                let denied = host.apply(Request::ReplaceCode { purpose, expected, audio: false }).await.unwrap();
                assert_eq!(denied.generation_error(), Some(deskpane_i18n::menu_changed()));
                assert!(denied.code.is_none());
                assert_eq!(denied.offer_id(), second.offer_id());
            }
        }
        let latest = host.apply(Request::PrivateStatus {}).await.unwrap();
        assert!(second.selected_copy(&latest, false, true).is_some());
        let legacy = host.apply(latest.selected_code(Use::Legacy, &latest).unwrap()).await.unwrap();
        assert!(legacy.code.is_some());
        host.apply(Request::CancelCode {}).await.unwrap();
        assert!(host.apply(Request::PrivateStatus {}).await.unwrap().code.is_none());
    }

    #[tokio::test]
    async fn a_cleanup_warning_does_not_hide_a_successfully_created_temporary_code() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        host.runtime.codes().endpoint = crate::pairing::CodeEndpoint::from_sockets(
            deskpane_iroh::SecretKey::generate().public(), &["127.0.0.1:32123".parse().unwrap()]);
        let menu = host.apply(Request::PrivateStatus {}).await.unwrap();
        host.runtime.codes().cleanup_started = Some(Instant::now() - Duration::from_secs(16));
        let issued = host.apply(menu.selected_code(Use::Temporary, &menu).unwrap()).await.unwrap();
        assert!(issued.code.is_some() && issued.input_error.is_some());
        assert!(issued.generation_error().is_none());
        let current = host.apply(Request::PrivateStatus {}).await.unwrap();
        assert!(issued.selected_copy(&current, false, true).is_some());
    }

    #[tokio::test]
    async fn older_launcher_can_copy_after_two_polls_on_both_service_versions() {
        for legacy in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let host = managed(dir.path());
            host.publish_addresses(Some("192.0.2.7:39450".into()));
            let query = |request| {
                if legacy {
                    serde_json::from_slice(&wire_request(&request).unwrap()).unwrap()
                } else { request }
            };
            let panel = host.apply(query(Request::AccessStatus {})).await.unwrap();
            let request = panel.review_request(Use::Legacy, None).unwrap();
            assert_eq!(matches!(request, Request::Generate {}), legacy);
            let issued = host.apply(request).await.unwrap();
            assert!(issued.code.is_some());
            for _ in 0..2 {
                let poll = host.apply(query(Request::PrivateStatus {})).await.unwrap();
                assert!(issued.review_current(&poll));
                assert!(issued.selected_copy(&poll, false, false).is_some());
            }
            let newer = host.apply(issued.review_request(Use::Legacy, None).unwrap()).await.unwrap();
            assert!(newer.code.is_some());
            assert!(!issued.review_current(&newer));
            assert!(issued.selected_copy(&newer, false, false).is_none());
        }
    }

    #[tokio::test]
    async fn generate_refusals_are_understood_by_both_readers() {
        const LANGUAGE: &str = "DESKPANE_TEST_GENERATE_LANGUAGE";
        let Ok(language) = std::env::var(LANGUAGE) else {
            for tag in ["en", "zh-Hans", "zh-Hant"] {
                assert!(std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "local::host::tests::generate_refusals_are_understood_by_both_readers"])
                    .env(LANGUAGE, tag).status().unwrap().success());
            }
            return;
        };
        deskpane_i18n::initialize(&language);
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        for (reason, elapsed) in [
            ("deskpane:pair_guest_active", None),
            ("deskpane:desktop_cleaning", Some(0)),
            ("deskpane:desktop_cleanup_stalled", Some(16)),
        ] {
            {
                let mut codes = host.runtime.codes();
                codes.legacy_guest = elapsed.is_none();
                codes.cleanup_started = elapsed.map(|seconds| Instant::now() - Duration::from_secs(seconds));
            }
            let reply = host.apply(Request::Generate {}).await.unwrap();
            assert!(reply.code.is_none());
            assert_eq!(reply.input_error.as_deref(), Some(reason));
            assert_eq!(reply.generation_error(), Some(deskpane_i18n::peer_message(reason)));
        }
    }

    #[tokio::test]
    async fn older_service_returns_legacy_digits_only_to_the_private_panel() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        host.publish_addresses(Some("192.0.2.7:39450".into()));
        let issued = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
        let public = host.apply(Request::PanelStatus {}).await.unwrap();
        let private = host.apply(Request::CodeStatus {}).await.unwrap();
        let old = |request| serde_json::from_slice::<Request>(&wire_request(&request).unwrap()).unwrap();
        let admin = host.apply(old(Request::PrivateStatus {})).await.unwrap();
        assert!(admin.code == private.code && admin.access.is_none());
        assert!(admin.code.as_ref() == Some(&issued));
        assert!(admin.invitation(false).is_some_and(|text| text.lines().next() == Some(issued.as_str())));
        assert!(admin.invitation(true).is_none());
        let public_request = old(Request::AccessStatus {});
        assert_ne!(public_request.channel(), Channel::Admin);
        let user = host.apply(public_request).await.unwrap();
        assert!(user.code == public.code && user.access.is_none());
        for query in [Request::PrivateStatus {}, Request::AccessStatus {}] {
            let wire = wire_request(&query).unwrap();
            let request = authorize(&wire, query.channel(), Some(1), 1, true).unwrap();
            assert_eq!(query, request);
            let panel = host.apply(request).await.unwrap();
            assert!(panel.access.is_some());
            assert_eq!(panel.code.is_some(), query.channel() == Channel::Admin);
        }
        let private = wire_request(&Request::PrivateStatus {}).unwrap();
        assert!(authorize(&private, Channel::Admin, Some(1), 1, false).is_none());
        assert!(authorize(&private, Channel::Status, Some(1), 1, true).is_none());
        assert!(user.code.is_none());
        assert!(user.invitation(false).is_none());
    }

    #[tokio::test]
    async fn code_is_private_and_replacement_respects_legacy_readers() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        host.runtime.codes().endpoint = crate::pairing::CodeEndpoint::from_sockets(
            deskpane_iroh::SecretKey::generate().public(), &["127.0.0.1:32123".parse().unwrap()]);
        let create = |purpose| host.apply(Request::CreateCode { purpose, audio: false });
        let first = create(Use::Temporary).await.unwrap();
        let code = first.code.unwrap();
        assert!(is_pairing_info(&code));
        assert_eq!(first.access.unwrap().status, OfferStatus::Open);
        for req in [Request::AccessStatus {}, Request::Status {}, Request::PanelStatus {},
                    Request::TrayStatus {}, Request::SessionStatus {}] {
            let new = matches!(req, Request::AccessStatus {});
            let snap = host.apply(req).await.unwrap();
            assert!(snap.code.is_none());
            let json = serde_json::to_string(&snap).unwrap();
            assert!(!json.contains(&code));
            assert_eq!(json.contains("\"access\""), new);
        }
        host.publish_addresses(Some("192.0.2.7:39450".into()));
        {
            let mut codes = host.runtime.codes();
            codes.directory = crate::directory::DirectoryAccess::Public;
            codes.number = Some(deskpane_code::Number::parse("100000006").unwrap());
        }
        let private = host.apply(Request::PrivateStatus {}).await.unwrap();
        assert!(private.code.as_deref() == Some(&code));
        assert_eq!(private.access.as_ref().unwrap().reach, Reach::Ready);
        assert!(is_pairing_info(&private.invitation(true).unwrap()));
        assert!(is_pairing_info(&private.invitation(false).unwrap()));
        let pair = create(Use::Pair).await.unwrap();
        assert!(pair.code.is_some_and(|c| c != code));
        assert_eq!(pair.access.unwrap().purpose, Use::Pair);
        let legacy = host.apply(Request::Generate {}).await.unwrap();
        assert!(legacy.code.is_some());
        assert!(host.runtime.codes().host.attempts().is_none());
        let pair = create(Use::Pair).await.unwrap();
        assert!(pair.invitation(true).is_none());
        assert!(host.apply(Request::CodeStatus {}).await.unwrap().code.is_none());
        let expected = pair.offer_id().unwrap();
        host.apply(Request::VoidCode { expected }).await.unwrap();
        let status = host.apply(Request::PrivateStatus {}).await.unwrap();
        assert!(status.code.is_none());
        assert_eq!(status.access.unwrap().status, OfferStatus::Withdrawn);
    }

    #[tokio::test]
    async fn a_temporary_session_is_reported_only_to_those_who_know_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        assert!(host.apply(Request::OfferSession {}).await.is_err(), "a browser needs a relay");
        let secret = host.runtime.offer_session().await.unwrap();
        for req in [Request::Status {}, Request::TrayStatus {}, Request::PanelStatus {}, Request::CodeStatus {}] {
            assert!(!serde_json::to_string(&host.apply(req).await.unwrap()).unwrap().contains("temporary"));
        }
        let session = |s: Snapshot| s.temporary.map(|t| (t.key, t.seconds, t.visitor)).unwrap();
        let status = || async { session(host.apply(Request::SessionStatus {}).await.unwrap()) };
        assert_eq!(status().await, (None, 300, None));
        host.runtime.redeem_session("iroh:a", "Safari", &secret).await.unwrap();
        assert_eq!(status().await, (None, 0, Some("Safari".into())));
        assert!(host.apply(Request::PanelStatus {}).await.unwrap().devices.is_empty());
        host.runtime.offer_session().await.unwrap();
        host.apply(Request::Disconnect {}).await.unwrap();
        assert_eq!(status().await, (None, 300, None), "the unused key was not part of the visit");
        assert_eq!(session(host.apply(Request::WithdrawKey {}).await.unwrap()), (None, 0, None));
        assert!(session(host.apply_request(Request::Status {}, false).await.unwrap()).0.is_none());
        host.apply(Request::Pause {}).await.unwrap();
        assert!(host.apply(Request::OfferSession {}).await.is_err());
    }

    #[tokio::test]
    async fn service_code_is_never_echoed_to_the_console_user() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let code = host
            .apply(Request::Generate {})
            .await
            .unwrap()
            .code
            .unwrap();
        for req in [
            Request::Status {},
            Request::TrayStatus {},
            Request::PanelStatus {},
            Request::Disconnect {},
        ] {
            assert!(host.apply(req).await.unwrap().code.is_none());
        }
        assert_eq!(
            host.apply(Request::CodeStatus {})
                .await
                .unwrap()
                .code
                .as_ref(),
            Some(&code)
        );
        let foreground = host.apply_request(Request::Status {}, false).await.unwrap();
        assert_eq!(foreground.code, Some(code));
    }

    async fn submit(host: &LocalHost, id: &str, code: &str) -> bool {
        response(host, id, code).await.approved
    }

    async fn response(host: &LocalHost, id: &str, code: &str) -> deskpane_protocol::PairResponse {
        use deskpane_protocol::{
            read_message, write_message, MessageBody, PairRequest, WireMessage,
        };
        let (mut client, server) = tokio::io::duplex(4096);
        write_message(
            &mut client,
            &WireMessage::v1(MessageBody::PairRequest(PairRequest {
                client_id: id.into(),
                client_name: "Visitor".into(),
                pairing_code: code.into(),
            })),
        )
        .await
        .unwrap();
        crate::session::handle_peer(server, host.runtime.clone(), None, None).await;
        let MessageBody::PairResponse(reply) =
            read_message(&mut client).await.unwrap().unwrap().body
        else {
            panic!("missing pairing response")
        };
        assert_eq!(reply.approved, reply.auth_token.is_some());
        reply
    }

    #[tokio::test]
    async fn a_failed_save_never_returns_a_pairing_token() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
        host.runtime.store.fail_next_write();
        let reply = response(&host, "visitor", &code).await;
        assert_eq!(reply.reason.as_deref(), Some("pairing_save_failed"));
        assert!(!reply.approved && reply.auth_token.is_none());
        assert!(host.runtime.state.lock().await.paired_clients.is_empty());
        assert!(host.runtime.store.load_state().unwrap().paired_clients.is_empty());
    }

    #[tokio::test]
    async fn revoking_a_device_also_stops_its_pending_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
        assert!(submit(&host, "visitor", &code).await);
        let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
        let started = host.runtime.store.stall_next_save();
        let mut events = host.runtime.control_tx.subscribe();
        let (paused, go) = tokio::sync::oneshot::channel();
        let (paired, revoked, ()) = tokio::join!(
            submit(&host, "visitor", &code),
            async {
                paused.send(started.await.unwrap()).unwrap();
                host.runtime.revoke_client("visitor").await.unwrap()
            },
            async {
                let resume = go.await.unwrap();
                assert!(matches!(events.recv().await.unwrap(), crate::session::HostControlCommand::RevokeClient(_)));
                drop(resume);
            }
        );
        assert!(!paired && revoked);
        assert!(host.runtime.store.load_state().unwrap().paired_clients.is_empty());
    }

    #[tokio::test]
    async fn pairing_foreground_rejects_unaddressable_devices() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = managed(dir.path());
        Arc::get_mut(&mut host.runtime).unwrap().system_service = false;
        let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
        assert!(!submit(&host, "prefix suffix", &code).await);
        assert!(host.apply(Request::PanelStatus {}).await.unwrap().devices.is_empty());
    }

    #[tokio::test]
    async fn pairing_panel_can_cancel_a_hidden_code_without_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
        let panel = host.apply(Request::PanelStatus {}).await.unwrap();
        assert!(panel.code.is_none() && (1..=300).contains(&panel.seconds));
        let cancel: Request = serde_json::from_str(r#"{"action":"CancelCode"}"#).unwrap();
        assert_eq!(cancel.channel(), super::super::Channel::Operator);
        let result = host.apply(cancel).await.unwrap();
        assert!(result.code.is_none() && result.seconds == 0);
        assert!(!submit(&host, "visitor", &code).await);
    }

    #[tokio::test]
    async fn one_code_pairs_exactly_one_visitor_without_review() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let code = host
            .apply(Request::Generate {})
            .await
            .unwrap()
            .code
            .unwrap();
        let (a, b) = tokio::join!(submit(&host, "a", &code), submit(&host, "b", &code));
        assert_ne!(a, b);
        let status = host.apply(Request::CodeStatus {}).await.unwrap();
        assert!(status.pending.is_none() && status.code.is_none());
        assert_eq!(status.devices.len(), 1);
        assert_eq!(status.paired.as_deref(), Some("Visitor"));
        assert!(host
            .apply(Request::Status {})
            .await
            .unwrap()
            .paired
            .is_none());
        let id = status.devices[0].id.clone();
        assert_eq!(id, if a { "a" } else { "b" });
        assert!(host
            .apply(Request::Revoke { id })
            .await
            .unwrap()
            .devices
            .is_empty());
        assert!(!submit(&host, "c", &code).await);
    }

    #[tokio::test]
    async fn service_never_grants_access_that_cannot_be_revoked_from_the_panel() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let code = host
            .apply(Request::Generate {})
            .await
            .unwrap()
            .code
            .unwrap();
        assert!(!submit(&host, "bad/id", &code).await);
        assert!(!submit(&host, "a", &code).await);
    }

    async fn full_service(dir: &Path) -> LocalHost {
        let host = managed(dir);
        for n in 0..MAX_DEVICES {
            let code = host
                .apply(Request::Generate {})
                .await
                .unwrap()
                .code
                .unwrap();
            assert!(submit(&host, &format!("visitor-{n}"), &code).await);
        }
        host
    }

    #[tokio::test]
    async fn full_service_hides_tls_registration_and_counts_all_wrong_codes() {
        let dir = tempfile::tempdir().unwrap();
        let host = full_service(dir.path()).await;
        let ids = ["visitor-0", "extra"];
        let invalid = response(&host, ids[0], "000000").await;
        assert_eq!(invalid.reason.as_deref(), Some("pairing_code_invalid_or_expired"));
        assert_eq!(response(&host, ids[1], "000000").await, invalid);
        for id in ids {
            let code = host.apply(Request::Generate {}).await.unwrap().code.unwrap();
            for n in 1..=5 {
                assert_eq!(response(&host, id, "000000").await, invalid);
                if n == 4 {
                    // A valid submission at capacity cannot reset the budget.
                    let full = response(&host, id, &code).await;
                    assert_eq!(full.reason.as_deref(), Some("pairing_device_limit"));
                }
                let status = host.apply(Request::CodeStatus {}).await.unwrap();
                assert_eq!(status.code.is_some(), n < 5);
            }
            assert_eq!(response(&host, id, &code).await, invalid);
        }
        let cooldown = host.apply(Request::Generate {}).await.unwrap();
        assert!(cooldown.retry_seconds.is_some() && cooldown.code.is_none());
        for id in ids {
            assert_eq!(response(&host, id, "000000").await, invalid);
        }
    }

    #[tokio::test]
    async fn full_service_only_discloses_capacity_for_a_valid_code_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let host = full_service(dir.path()).await;
        let code = host
            .apply(Request::Generate {})
            .await
            .unwrap()
            .code
            .unwrap();
        let full = response(&host, "extra", &code).await;
        assert_eq!(full.reason.as_deref(), Some("pairing_device_limit"));
        assert!(!full.approved);
        assert_eq!(response(&host, "visitor-0", &code).await, full);
        assert_eq!(host.apply(Request::CodeStatus {}).await.unwrap().code.as_ref(), Some(&code));
        host.apply(Request::Revoke { id: "visitor-1".into() }).await.unwrap();
        assert!(submit(&host, "extra", &code).await);
        assert!(!submit(&host, "visitor-0", &code).await);
        assert_eq!(
            host.apply(Request::PanelStatus {})
                .await
                .unwrap()
                .devices
                .len(),
            MAX_DEVICES
        );
    }

    #[tokio::test]
    async fn codes_expire_on_replacement_pause_timeout_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let rt = &host.runtime;
        let code = rt
            .start_pairing_window(None, Duration::from_secs(600))
            .await;
        assert!(host.apply(Request::CodeStatus {}).await.unwrap().seconds <= 300);
        let next = rt
            .start_pairing_window(None, Duration::from_secs(300))
            .await;
        assert!(!submit(&host, "a", &code).await);
        rt.set_control_enabled(false).await.unwrap();
        host.apply(Request::Resume {}).await.unwrap();
        assert!(!submit(&host, "a", &next).await);
        let expired = rt.start_pairing_window(None, Duration::ZERO).await;
        assert!(!submit(&host, "a", &expired).await);
        let code = host
            .apply(Request::Generate {})
            .await
            .unwrap()
            .code
            .unwrap();
        host.apply(Request::Pause {}).await.unwrap();
        assert!(host.apply(Request::Generate {}).await.is_err());
        host.apply(Request::Resume {}).await.unwrap();
        assert!(!submit(&host, "a", &code).await);
        let code = host
            .apply(Request::Generate {})
            .await
            .unwrap()
            .code
            .unwrap();
        drop(host);
        assert!(!submit(&managed(dir.path()), "a", &code).await);
    }

    #[tokio::test]
    async fn codes_allow_five_guesses_and_rate_limit_across_regenerations() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        for _ in 0..2 {
            let code = host
                .apply(Request::Generate {})
                .await
                .unwrap()
                .code
                .unwrap();
            for n in 1..=5 {
                assert!(!submit(&host, "a", "000000").await);
                assert_eq!(
                    host.apply(Request::CodeStatus {})
                        .await
                        .unwrap()
                        .code
                        .is_some(),
                    n < 5
                );
            }
            assert!(!submit(&host, "a", &code).await);
        }
        let (responder, mut rx) = tokio::sync::oneshot::channel();
        *host.pending.lock().await = Some(Pending {
            id: "nearby".into(),
            request: PendingPairingApproval {
                verify: Box::new(|| None),
                client_id: "peer".into(),
                client_name: "peer".into(),
                comparison: Some("ABCD EFFF".into()),
                responder,
            },
            until: Instant::now() + Duration::from_secs(30),
            displayed: true,
        });
        let attempt = host.apply(Request::Generate {}).await;
        assert!(matches!(rx.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
        let snapshot = attempt.unwrap();
        assert!(snapshot.code.is_none() && snapshot.pending.is_some());
        let status = serde_json::to_value(snapshot).unwrap();
        assert!((1..=60).contains(&status["retry_seconds"].as_u64().unwrap()));
        assert!(serde_json::to_value(host.apply(Request::TrayStatus {}).await.unwrap())
            .unwrap().get("retry_seconds").is_none());
    }

    #[tokio::test]
    async fn approval_during_an_outage_cannot_be_replayed_after_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let host = managed(dir.path());
        let (responder, rx) = tokio::sync::oneshot::channel();
        *host.pending.lock().await = Some(Pending {
            id: "fixture".into(),
            request: PendingPairingApproval {
                verify: Box::new(|| None),
                client_id: "peer".into(),
                client_name: "Peer".into(),
                comparison: Some("ABCD EFFF".into()),
                responder,
            },
            until: Instant::now() + Duration::from_secs(30),
            displayed: true,
        });
        assert!(host.apply(Request::Approve { id: "fixture".into() }).await.is_err());
        assert_eq!(rx.await.unwrap(), Decision::RouteChanged);
        assert!(host.pending.lock().await.is_none());
    }

    #[test]
    fn expiry_is_not_a_denial_or_a_grant() {
        for (displayed, expected) in [(false, Decision::Unavailable), (true, Decision::Expired)] {
            let (responder, mut rx) = tokio::sync::oneshot::channel();
            let now = Instant::now();
            let mut p = Some(Pending {
                id: "fixture".into(),
                request: PendingPairingApproval {
                    verify: Box::new(|| None),
                    client_id: "fixture".into(),
                    client_name: "fixture".into(),
                    comparison: None,
                    responder,
                },
                until: now + Duration::from_secs(30),
                displayed,
            });
            expire(&mut p, now + Duration::from_millis(29999));
            assert!(p.is_some());
            expire(&mut p, now + Duration::from_secs(30));
            assert_eq!(rx.try_recv().unwrap(), expected);
            assert!(p.is_none());
        }
    }

    #[test]
    fn saved_devices_and_offline_revocation_work_without_starting_a_host() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent");
        assert!(saved_devices(&missing).unwrap().is_empty());
        assert!(!missing.exists());

        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.control_enabled = false;
        state.paired_clients = vec![
            crate::config::PairedClient {
                kind: Default::default(),
                client_id: "mac-a".into(),
                client_name: "Mac A".into(),
                auth_token: "tok-a".into(),
                clipboard_enabled: true,
                terminal_enabled: true,
                file_transfer_enabled: true,
                gamepad_enabled: true,
                gamepad_revision: 0,
                paired_at_unix: 1,
            },
            crate::config::PairedClient {
                kind: Default::default(),
                client_id: "mac-b".into(),
                client_name: "Mac B".into(),
                auth_token: "tok-b".into(),
                clipboard_enabled: false,
                terminal_enabled: true,
                file_transfer_enabled: true,
                gamepad_enabled: true,
                gamepad_revision: 0,
                paired_at_unix: 2,
            },
        ];
        store.save_state(&state).unwrap();

        let devices = saved_devices(dir.path()).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "mac-a");
        assert!(revoke_offline(dir.path(), "mac-a").unwrap());
        assert!(!revoke_offline(dir.path(), "mac-a").unwrap());
        assert!(!revoke_offline(dir.path(), "unknown id").unwrap());

        let after = store.load_state().unwrap();
        assert!(!after.control_enabled, "offline revoke keeps remote access off");
        assert_eq!(after.paired_clients.len(), 1);
        assert_eq!(after.paired_clients[0].client_id, "mac-b");
    }

    #[test]
    fn browser_labels_remain_distinct_after_fitting_the_device_type() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients = ["a", "b"].map(|prefix| crate::config::PairedClient {
            kind: deskpane_protocol::code::Kind::Browser,
            client_id: format!("{}{}", deskpane_iroh::PREFIX, prefix.repeat(64)),
            client_name: format!("{prefix}{}", "x".repeat(47)),
            auth_token: "token".into(),
            clipboard_enabled: false,
            terminal_enabled: false,
            file_transfer_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            paired_at_unix: 1,
        }).to_vec();
        let labels = |state: &HostState| devices_from_state(state, false, true).into_iter()
            .map(|device| device.name).collect::<Vec<_>>();
        let names = labels(&state);
        assert_ne!(names[0], names[1]);
        assert!(names.iter().all(|name| name.starts_with("Browser · ") && name.chars().count() <= 48));
        let original = devices_from_state(&state, false, true);
        let target = original[0].removal_name(&original);
        state.paired_clients.reverse();
        assert_eq!(labels(&state), names.into_iter().rev().collect::<Vec<_>>());
        store.save_state(&state).unwrap();
        let reordered = saved_devices(dir.path()).unwrap();
        let selected = reordered.iter().find(|d| d.removal_name(&reordered) == target).unwrap();
        assert!(revoke_offline(dir.path(), &selected.id).unwrap());
        let remaining = saved_devices(dir.path()).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, original[1].id);
    }

    #[test]
    fn only_pipe_replies_limit_the_list_and_filter_legacy_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.control_enabled = false;
        let legacy = "older client/é\n\u{202e}";
        state.paired_clients = std::iter::once(legacy.to_owned())
            .chain((1..=33).map(|n| format!("client-{n}")))
            .map(|client_id| crate::config::PairedClient {
                kind: Default::default(),
                client_id,
                client_name: "Visitor".into(),
                auth_token: "token".into(),
                clipboard_enabled: false,
                terminal_enabled: true,
                file_transfer_enabled: true,
                gamepad_enabled: true,
                gamepad_revision: 0,
                paired_at_unix: 1,
            })
            .collect();
        store.save_state(&state).unwrap();

        let pipe = devices_from_state(&state, true, true);
        assert_eq!(pipe.len(), MAX_DEVICES);
        assert_eq!(pipe[0].id, "client-1");
        let local = saved_devices(dir.path()).unwrap();
        assert_eq!(local.len(), 34);
        assert_eq!(local[0].id, legacy);
        assert!(!local[0].short_id().contains(['\n', '\u{202e}']));
        assert_eq!(local[33].id, "client-33");
        assert!(revoke_offline(dir.path(), &local[33].id).unwrap());
        assert!(revoke_offline(dir.path(), &local[0].id).unwrap());
        assert_eq!(saved_devices(dir.path()).unwrap(), pipe);
        assert!(!store.load_state().unwrap().control_enabled);
    }
}
