//! One still preview of each paired Host on its device page. It is fetched when
//! the Host comes online, without opening the desktop, and the Host has blurred
//! it before sending. It stays as it is until the Host goes offline, also
//! during and after a session, unless the Host denies access. It is only in
//! memory, so none comes back after a restart.
use super::AppController;
use crate::model::{last_picture, store::PairedHostRecord};
use crate::transport::{
    client::shared_runtime,
    snapshot::{self, SnapshotError},
};
use deskpane_protocol::DesktopSnapshot;
use gpui_kit::{App, Context, RenderImage};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// After the first failure. Longer than the Host's own limit.
const RETRY: Duration = Duration::from_secs(15);
/// After any other, for example until somebody unlocks the Host.
const REPEAT: Duration = Duration::from_secs(60);

/// Offline ends a period, except that a revocation lasts for the pairing.
struct Period {
    /// The pairing it belongs to.
    pairing: PairedHostRecord,
    reachable: bool,
    revoked: bool,
    unsupported: bool,
    check_at: Option<Instant>,
    /// Where the last check found the Host, if it speaks QUIC.
    route: Option<String>,
    /// When to ask. Nothing is asked during a request or after an answer.
    next: Option<Instant>,
    failed: bool,
    /// The request whose answer still counts.
    request: Option<u64>,
    image: Option<(Arc<RenderImage>, SystemTime)>,
}

impl Period {
    fn retry(&mut self, now: Instant) {
        self.next = Some(now + if self.failed { REPEAT } else { RETRY });
        self.failed = true;
    }

    fn matches(&self, host: &PairedHostRecord) -> bool {
        self.pairing.same_pairing(host)
    }
}

#[derive(Default)]
pub(super) struct OnlinePreviews {
    hosts: HashMap<String, Period>,
    last_request: u64,
    /// The exact credentials used at dial time, even if the store changes.
    pub(super) session: Option<PairedHostRecord>,
    /// Still in the image atlas of the windows.
    retired: Vec<Arc<RenderImage>>,
}

impl OnlinePreviews {
    /// Repeating this while the Host stays online changes nothing.
    fn online(&mut self, host: &PairedHostRecord, route: Option<String>, now: Instant) {
        if self.hosts.get(&host.host_id).is_none_or(|p| !p.matches(host)) {
            self.offline(&host.host_id);
            let period = Period {
                pairing: host.clone(),
                reachable: true,
                revoked: false,
                unsupported: false,
                check_at: None,
                route: None,
                next: Some(now),
                failed: false,
                request: None,
                image: None,
            };
            self.hosts.insert(host.host_id.clone(), period);
        }
        if let Some(period) = self.hosts.get_mut(&host.host_id) {
            period.reachable = true;
            if route.is_some() {
                period.route = route;
            }
        }
    }

    pub(super) fn reconcile(&mut self, hosts: &[PairedHostRecord], client_id: &str) {
        self.hosts.retain(|_, period| {
            if hosts.iter().any(|host| period.matches(&host.effective_pairing(client_id))) {
                return true;
            }
            self.retired.extend(period.image.take().map(|(image, _)| image));
            false
        });
    }

    /// A connectivity change cannot undo an explicit revocation.
    fn offline(&mut self, host_id: &str) {
        if let Some(period) = self.hosts.get_mut(host_id).filter(|p| p.revoked) {
            period.reachable = false;
            period.route = None;
            return;
        }
        let image = self.hosts.remove(host_id).and_then(|p| p.image);
        self.retired.extend(image.map(|(image, _)| image));
    }

    /// Drops every preview, voids every request and asks again.
    pub(super) fn restart(&mut self, now: Instant) {
        for period in self.hosts.values_mut() {
            self.retired.extend(period.image.take().map(|(image, _)| image));
            period.check_at = None;
            period.next = (!period.revoked && !period.unsupported).then_some(now);
            period.failed = false;
            period.request = None;
        }
    }

    fn withdraw(&mut self, host_id: &str, revoked: bool, now: Instant) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.revoked |= revoked;
            period.check_at = None;
            self.retired.extend(period.image.take().map(|(image, _)| image));
            period.request = None;
            if period.revoked || period.unsupported {
                period.next = None;
            } else {
                period.retry(now);
            }
        }
    }

    /// A terminal, transfer or desktop may report revocation even before the
    /// first presence check, or after the Host went offline.
    fn invalidate(&mut self, host: &PairedHostRecord, revoked: bool, now: Instant) {
        if !self.hosts.get(&host.host_id).is_some_and(|p| p.matches(host)) {
            if !revoked {
                return;
            }
            self.online(host, None, now);
        }
        self.withdraw(&host.host_id, revoked, now);
    }

    /// Returns the number that the answer has to name, if it is time to ask.
    fn ask(&mut self, host: &PairedHostRecord, now: Instant) -> Option<u64> {
        let period = self.hosts.get_mut(&host.host_id).filter(|p| p.matches(host))?;
        if !period.reachable {
            return None;
        }
        period.next.take_if(|at| *at <= now)?;
        self.last_request += 1;
        period.request = Some(self.last_request);
        period.request
    }

    fn answered(
        &mut self,
        host_id: &str,
        request: u64,
        answer: Result<Option<DesktopSnapshot>, SnapshotError>,
        now: Instant,
        time: SystemTime,
    ) {
        let Some(period) = self.hosts.get_mut(host_id) else {
            return;
        };
        if period.request.take_if(|current| *current == request).is_none() {
            return;
        }
        match answer {
            Ok(snapshot) => {
                period.failed = false;
                if let Some(snapshot) = snapshot {
                    period.image = Some((last_picture::render_snapshot(&snapshot), time));
                    tracing::info!("blurred desktop preview ready");
                }
                period.check_at.get_or_insert(now + REPEAT);
            }
            Err(SnapshotError::NotNow) if period.image.is_some() => {
                // Losing a probe says nothing about access or the display.
                period.check_at.get_or_insert(now + REPEAT);
            }
            Err(SnapshotError::NotNow) => {
                period.retry(now);
            }
            Err(reason) => {
                period.unsupported = reason == SnapshotError::Unsupported;
                self.withdraw(host_id, reason == SnapshotError::Revoked, now);
            }
        }
    }

    /// Preserve the still during ambiguous connection loss. If a request
    /// predates this signal, check again once its answer arrives.
    fn recheck(&mut self, host: &PairedHostRecord, now: Instant) -> bool {
        let Some(p) = self.hosts.get_mut(&host.host_id).filter(|p| p.matches(host)) else {
            return false;
        };
        if p.image.is_none() && p.request.is_none() {
            return false;
        }
        p.check_at = Some(now);
        p.request.is_none() && p.reachable
    }

    /// A permission check uses a separate request kind that cannot capture.
    fn check(&mut self, host: &PairedHostRecord, now: Instant) -> Option<u64> {
        let p = self.hosts.get_mut(&host.host_id).filter(|p| p.matches(host) && p.reachable)?;
        if p.image.is_none() || p.request.is_some() {
            return None;
        }
        p.check_at.take_if(|at| *at <= now)?;
        self.last_request += 1;
        p.request = Some(self.last_request);
        p.request
    }

    fn image(&self, host: &PairedHostRecord) -> Option<&(Arc<RenderImage>, SystemTime)> {
        self.hosts.get(&host.host_id).filter(|p| p.matches(host))?.image.as_ref()
    }

    /// Returns whether an image was dropped, so that the page is drawn again.
    pub(super) fn drop_retired(&mut self, cx: &mut App) -> bool {
        let any = !self.retired.is_empty();
        for image in self.retired.drain(..) {
            cx.drop_image(image, None);
        }
        any
    }
}

impl AppController {
    pub(in crate::ui) fn host_online(&mut self, host_id: &str, route: Option<String>) {
        if let Some(host) = self.store_data.hosts.iter().find(|h| h.host_id == host_id) {
            self.previews.online(
                &host.effective_pairing(&self.store_data.client_id),
                route,
                Instant::now(),
            );
        }
    }

    pub(in crate::ui) fn host_offline(&mut self, host_id: &str) {
        self.previews.offline(host_id);
        self.remote_app_manager.clear_host_live_catalog(host_id);
    }

    pub(super) fn watch_pairing_refusals(
        transport: crate::transport::DeskPaneTransport,
        cx: &mut Context<Self>,
    ) -> Arc<dyn crate::transport::HostTransport> {
        let (decisions, rx) = async_channel::unbounded();
        let observed = snapshot::Observed { transport, decisions };
        cx.spawn(async move |this, cx| {
            while let Ok((record, reason)) = rx.recv().await {
                if this
                    .update(cx, |ctrl, cx| {
                        if reason == snapshot::Decision::Recheck {
                            if ctrl.previews.recheck(&record, Instant::now()) {
                                ctrl.fetch_previews_for(Some(&record), cx);
                            }
                            return;
                        }
                        if let snapshot::Decision::Verified { started, confirmed } = reason {
                            if ctrl
                                .previews
                                .session
                                .as_ref()
                                .is_some_and(|s| s.same_pairing(&record))
                                && ctrl.legacy_preview(&record)
                            {
                                ctrl.preview.verified(started, confirmed);
                            }
                            return;
                        }
                        ctrl.withdraw_preview(&record, reason);
                        let _ = ctrl.prune_preview(cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Arc::new(observed)
    }

    fn withdraw_preview(&mut self, host: &PairedHostRecord, reason: snapshot::Decision) {
        if self
            .store_data
            .hosts
            .iter()
            .any(|saved| saved.effective_pairing(&self.store_data.client_id).same_pairing(host))
        {
            self.previews.invalidate(host, reason == snapshot::Decision::Revoked, Instant::now());
            if self.previews.session.as_ref().is_some_and(|s| s.same_pairing(host)) {
                if let snapshot::Decision::VerificationPending(at) = reason
                    && self.legacy_preview(host)
                {
                    self.preview.verification_pending(at);
                } else {
                    self.preview.clear();
                    self.desktop_access.frosted_preview = false;
                }
            }
        }
    }

    pub(super) fn protected_preview(&mut self) {
        // Protection invalidates pixels, not the negotiated capability. A
        // legacy Host can send a fresh eligible frame after it resumes.
        self.preview.protect();
        if let Some(host) = self.previews.session.clone() {
            self.previews.invalidate(&host, false, Instant::now());
        }
    }

    pub(in crate::ui) fn host_unknown(&mut self, id: &str) {
        if let Some(p) = self.previews.hosts.get_mut(id) {
            p.reachable = false;
        }
    }

    /// Older Hosts only know the optional session field. Never negotiate
    /// recurring video samples alongside a one-shot request.
    pub(in crate::ui) fn legacy_preview(&self, host: &PairedHostRecord) -> bool {
        let host = host.effective_pairing(&self.store_data.client_id);
        self.keeps_last_picture()
            && self
                .previews
                .hosts
                .get(&host.host_id)
                .is_some_and(|p| p.matches(&host) && p.unsupported && !p.revoked)
    }

    /// Asks the Hosts that are online and have not sent a preview yet.
    pub(in crate::ui) fn fetch_previews(&mut self, cx: &mut Context<Self>) {
        self.fetch_previews_for(None, cx);
    }

    fn fetch_previews_for(&mut self, only: Option<&PairedHostRecord>, cx: &mut Context<Self>) {
        if !self.keeps_last_picture() {
            return;
        }
        for host in &self.store_data.hosts {
            let host = &*host.effective_pairing(&self.store_data.client_id);
            if only.is_some_and(|pairing| !host.same_pairing(pairing)) {
                continue;
            }
            let now = Instant::now();
            let (request, check) = if let Some(request) = self.previews.ask(host, now) {
                (request, false)
            } else if let Some(request) = self.previews.check(host, now) {
                (request, true)
            } else {
                continue;
            };
            let mut record = host.clone();
            if let Some(route) =
                self.previews.hosts.get(&host.host_id).and_then(|p| p.route.clone())
            {
                // The key stays pinned, whatever was announced.
                record.address = route;
            }
            let pairing = host.clone();
            let answer = shared_runtime().spawn(snapshot::request(
                self.host_client.transport(),
                record,
                self.store_data.client_id.clone(),
                self.store_data.client_name.clone(),
                check,
            ));
            cx.spawn(async move |this, cx| {
                let answer = answer.await.unwrap_or(Err(SnapshotError::NotNow));
                if let Err(reason) = &answer {
                    tracing::info!(?reason, check, "desktop preview request unsuccessful");
                }
                let _ = this.update(cx, |ctrl, cx| {
                    // Revocation belongs to the credentials, even if this
                    // request expired, previews were turned off or we reconnected.
                    if matches!(answer, Err(SnapshotError::Revoked)) {
                        ctrl.withdraw_preview(&pairing, snapshot::Decision::Revoked);
                        let _ = ctrl.prune_preview(cx);
                        cx.notify();
                        return;
                    }
                    if !ctrl.keeps_last_picture() {
                        return;
                    }
                    ctrl.previews.reconcile(&ctrl.store_data.hosts, &ctrl.store_data.client_id);
                    ctrl.previews.answered(
                        &pairing.host_id,
                        request,
                        answer,
                        Instant::now(),
                        SystemTime::now(),
                    );
                    // A transport can close during the preceding request.
                    // Complete the pending policy check even with no open page.
                    if ctrl.previews.hosts.get(&pairing.host_id).is_some_and(|p| {
                        p.image.is_some() && p.check_at.is_some_and(|at| at <= Instant::now())
                    }) {
                        ctrl.fetch_previews_for(Some(&pairing), cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// The preview from when the selected Host came online, with its Unix time.
    /// Without one, what an open session brings.
    pub(in crate::ui) fn home_preview(&self) -> Option<(Arc<RenderImage>, Option<i64>)> {
        let host = self.selected_host().filter(|_| self.keeps_last_picture())?;
        let host = &*host.effective_pairing(&self.store_data.client_id);
        match self.previews.image(host) {
            Some((image, taken)) => {
                let taken = taken.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                Some((image.clone(), Some(taken as i64)))
            }
            None if self.legacy_preview(host) => self.remote_preview().map(|image| (image, None)),
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SnapshotError::*;

    fn host(id: &str, token: &str) -> PairedHostRecord {
        PairedHostRecord {
            host_id: id.into(),
            host_name: id.into(),
            address: "127.0.0.1".into(),
            port: 0,
            cert_fingerprint: String::new(),
            auth_token: token.into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: Some(String::new()),
            wake_interfaces: Vec::new(),
            power_capable: None,
        }
    }

    fn field() -> DesktopSnapshot {
        DesktopSnapshot {
            preview: deskpane_protocol::FrostedPreview::from_bgra(
                128,
                80,
                512,
                &[200; 128 * 80 * 4],
            )
            .unwrap(),
            image: None,
        }
    }

    /// Online with a preview.
    fn shown(p: &mut OnlinePreviews, host: &PairedHostRecord, now: Instant) {
        p.online(host, None, now);
        let request = p.ask(host, now).expect("due");
        p.answered(&host.host_id, request, Ok(Some(field())), now, SystemTime::now());
        assert!(p.image(host).is_some());
    }

    #[test]
    fn application_connection_loss_and_refusal_only_affect_the_reported_pairing() {
        use crate::transport::{DeskPaneTransport, HostTransport, IrohTransport};
        use deskpane_protocol::{ErrorCode, ErrorMessage};
        let dir = tempfile::tempdir().unwrap();
        let (decisions, rx) = async_channel::unbounded();
        let observer = snapshot::Observed {
            transport: DeskPaneTransport(IrohTransport::new(dir.path().join("key"))),
            decisions,
        };
        let now = Instant::now();
        let mut previews = OnlinePreviews::default();
        let saved = PairedHostRecord { client_id: None, ..host("a", "first") };
        let a = saved.effective_pairing("mac");
        let other = host("b", "second");
        shown(&mut previews, &a, now);
        shown(&mut previews, &other, now);
        let retained = previews.image(&other).unwrap().0.clone();
        observer.recheck_pairing(&a);
        let (reported, decision) = rx.try_recv().unwrap();
        assert!(decision == snapshot::Decision::Recheck);
        assert!(previews.recheck(&reported, now));
        assert!(previews.image(&a).is_some());
        assert!(previews.check(&other, now).is_none());
        assert!(!previews.recheck(&saved.effective_pairing("other-client"), now));

        observer.refusal(&a, &ErrorMessage {
            code: ErrorCode::Unauthorized, message: "deskpane:revoked".into(), fatal: true,
        });
        let (reported, decision) = rx.try_recv().unwrap();
        assert!(decision == snapshot::Decision::Revoked);
        assert!(a.same_pairing(&reported));
        previews.invalidate(&reported, true, now);
        assert!(previews.image(&a).is_none());
        assert!(Arc::ptr_eq(&retained, &previews.image(&other).unwrap().0));
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn catalog_ticket_for_another_endpoint_withdraws_only_the_saved_pairing() {
        use crate::remote_app::{RemoteAppError, fetch_remote_app_inventory};
        use crate::transport::{DeskPaneTransport, IrohTransport};
        use deskpane_iroh::{EndpointAddr, EndpointTicket, SecretKey};

        let dir = tempfile::tempdir().unwrap();
        let (decisions, rx) = async_channel::unbounded();
        let observer = Arc::new(snapshot::Observed {
            transport: DeskPaneTransport(IrohTransport::new(dir.path().join("key"))),
            decisions,
        });
        let pin = SecretKey::generate().public();
        let ticket = EndpointTicket::new(
            EndpointAddr::new(SecretKey::generate().public()).with_ip_addr(([127, 0, 0, 1], 1).into()),
        );
        let saved = PairedHostRecord {
            address: format!("iroh:{ticket}"),
            cert_fingerprint: pin.to_string(),
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
            ..host(&format!("iroh:{pin}"), "first")
        };
        let other = host("other", "second");
        let now = Instant::now();
        let mut previews = OnlinePreviews::default();
        shown(&mut previews, &saved, now);
        shown(&mut previews, &other, now);
        let retained = previews.image(&other).unwrap().0.clone();
        let result = fetch_remote_app_inventory(
            saved.clone(), "mac".into(), "Mac".into(), observer.clone(),
        ).await;
        assert!(matches!(result, Err(RemoteAppError::Restricted(_))), "{result:?}");
        let (reported, decision) = rx.try_recv().unwrap();
        assert!(saved.same_pairing(&reported));
        assert!(decision == snapshot::Decision::Denied);
        previews.invalidate(&reported, false, now);
        assert!(previews.image(&saved).is_none());
        assert!(Arc::ptr_eq(&retained, &previews.image(&other).unwrap().0));

        // An application connection must report the same denial as the catalog.
        let (bridge, _, _, _) = crate::bridge::NativeBridge::decode_only();
        let manager = Arc::new(crate::remote_app::RemoteAppManager::with_favorites(
            Arc::new(bridge),
            crate::remote_app::RemoteAppFavoritesStore::new(dir.path().join("favorites")),
        ));
        let mut app_previews = OnlinePreviews::default();
        shown(&mut app_previews, &saved, now);
        shown(&mut app_previews, &other, now);
        let (_session, events) = manager.launch_remote_app(
            saved.clone(), "mac".into(), "Mac".into(), "app:calculator".into(), observer.clone(),
        ).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while events.recv().await.is_ok() {}
        }).await.unwrap();
        let (reported, decision) = rx.try_recv().unwrap();
        assert!(saved.same_pairing(&reported));
        assert!(decision == snapshot::Decision::Denied);
        app_previews.invalidate(&reported, false, now);
        assert!(app_previews.image(&saved).is_none());
        assert!(app_previews.image(&other).is_some());
        let check = snapshot::request(
            observer.clone(), saved.clone(), "mac".into(), "Mac".into(), true,
        ).await;
        assert!(matches!(check, Err(SnapshotError::Denied)));

        // A route that cannot be parsed proves nothing about peer identity.
        let broken = PairedHostRecord { address: "iroh:invalid".into(), ..saved.clone() };
        let result = fetch_remote_app_inventory(
            broken, "mac".into(), "Mac".into(), observer,
        ).await;
        assert!(matches!(result, Err(RemoteAppError::Transport(_))));
        let (reported, decision) = rx.try_recv().unwrap();
        assert!(saved.same_pairing(&reported));
        assert!(decision == snapshot::Decision::Recheck);
        assert!(rx.is_empty());
    }

    #[test]
    fn checking_access_does_not_replace_a_picture_and_uncertainty_preserves_backoff() {
        let (mut p, now, a) = (OnlinePreviews::default(), Instant::now(), host("a", "1"));
        shown(&mut p, &a, now);
        let first = p.image(&a).unwrap().0.clone();
        p.hosts.get_mut("a").unwrap().reachable = false;
        assert!(p.check(&a, now + REPEAT).is_none());
        p.online(&a, None, now + REPEAT);
        let check = p.check(&a, now + REPEAT).unwrap();
        assert!(p.ask(&a, now + REPEAT * 10).is_none());
        p.answered("a", check, Ok(None), now + REPEAT, SystemTime::now());
        assert!(Arc::ptr_eq(&first, &p.image(&a).unwrap().0));
        let check = p.check(&a, now + REPEAT * 2).unwrap();
        p.answered("a", check, Err(Denied), now + REPEAT * 2, SystemTime::now());
        assert!(p.image(&a).is_none());
        p.hosts.get_mut("a").unwrap().reachable = false;
        assert!(p.ask(&a, now + REPEAT * 4).is_none());
        p.online(&a, None, now + REPEAT * 2);
        assert!(p.ask(&a, now + REPEAT * 2).is_none());
        let request = p.ask(&a, now + REPEAT * 2 + RETRY).unwrap();
        p.withdraw("a", true, now);
        p.restart(now);
        p.answered("a", request, Ok(Some(field())), now, SystemTime::now());
        assert!(p.image(&a).is_none() && p.ask(&a, now + REPEAT * 10).is_none());
    }

    #[test]
    fn a_replacement_key_or_short_code_identity_never_inherits_a_picture() {
        let (mut p, now, a) = (OnlinePreviews::default(), Instant::now(), host("a", "1"));
        for changed in [
            PairedHostRecord { cert_fingerprint: "other".into(), ..a.clone() },
            PairedHostRecord { client_id: Some("tls:new".into()), ..a.clone() },
        ] {
            shown(&mut p, &a, now);
            assert!(p.image(&changed).is_none());
            p.reconcile(std::slice::from_ref(&changed), "");
            assert!(p.image(&a).is_none());
            shown(&mut p, &changed, now);
            assert!(!p.hosts["a"].matches(&a));
        }
    }

    #[test]
    fn a_legacy_tls_preview_belongs_to_the_effective_installation_id() {
        let (mut p, now) = (OnlinePreviews::default(), Instant::now());
        use crate::model::store::{ClientStoreData, PairingStore};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("client_hosts.json");
        let store = PairingStore::new(file.clone());
        let tls = PairedHostRecord { client_id: None, ..host("tls:pin", "token") };
        let mut data = ClientStoreData {
            client_id: "first".into(),
            client_name: "test".into(),
            hosts: vec![tls],
        };
        std::fs::write(&file, serde_json::to_vec(&data).unwrap()).unwrap();
        let first = store.reload().unwrap();
        let a = first.hosts[0].effective_pairing(&first.client_id);
        shown(&mut p, &a, now);
        data.client_id = "second".into();
        std::fs::write(&file, serde_json::to_vec(&data).unwrap()).unwrap();
        let second = store.reload().unwrap();
        let b = second.hosts[0].effective_pairing(&second.client_id);
        assert!(p.image(&b).is_none());
        p.reconcile(&second.hosts, &second.client_id);
        assert!(p.image(&a).is_none());
        shown(&mut p, &b, now);
        assert!(p.image(&a).is_none());
        let explicit = host("tls:pin", "token");
        assert!(
            explicit.effective_pairing("first").same_pairing(&explicit.effective_pairing("second"))
        );
    }

    #[test]
    fn one_preview_for_each_time_a_host_is_online() {
        let (mut p, now, a) = (OnlinePreviews::default(), Instant::now(), host("a", "1"));
        assert!(p.ask(&a, now).is_none(), "nobody saw it");
        shown(&mut p, &a, now);
        let first = p.image(&a).unwrap().0.clone();
        for hours in 1..50 {
            let later = now + Duration::from_secs(3600 * hours);
            p.online(&a, None, later);
            assert!(p.ask(&a, later).is_none());
        }
        assert!(Arc::ptr_eq(&first, &p.image(&a).unwrap().0), "stays as it is");
        assert!(p.image(&host("b", "1")).is_none(), "another Host");

        p.offline("a");
        assert!(p.image(&a).is_none() && p.retired.len() == 1);
        assert!(p.ask(&a, now).is_none());
        shown(&mut p, &a, now);
        assert!(!Arc::ptr_eq(&first, &p.image(&a).unwrap().0));
    }

    #[test]
    fn a_failure_is_repeated_slowly_until_it_works_unless_that_is_pointless() {
        let (mut p, mut now, a) = (OnlinePreviews::default(), Instant::now(), host("a", "1"));
        p.online(&a, None, now);
        for pause in [15, 60, 60] {
            let request = p.ask(&a, now).unwrap();
            assert!(p.ask(&a, now + REPEAT * 9).is_none(), "one request at a time");
            p.answered("a", request, Err(NotNow), now, SystemTime::now());
            assert!(p.ask(&a, now + Duration::from_secs(pause - 1)).is_none());
            now += Duration::from_secs(pause);
        }
        for pointless in [Unsupported, Revoked] {
            let request = p.ask(&a, now).unwrap();
            p.answered("a", request, Err(pointless), now, SystemTime::now());
            assert!(p.ask(&a, now + REPEAT * 999).is_none() && p.image(&a).is_none());
            p.offline("a");
            p.online(&a, None, now);
        }
        assert!(p.ask(&a, now + REPEAT * 999).is_none());
        shown(&mut p, &host("a", "2"), now);
    }

    #[test]
    fn temporary_preview_denials_back_off_until_success() {
        let (mut p, mut now, a) = (OnlinePreviews::default(), Instant::now(), host("a", "1"));
        p.online(&a, None, now);
        for pause in [15, 60, 60] {
            let request = p.ask(&a, now).unwrap();
            p.answered("a", request, Err(Denied), now, SystemTime::now());
            now += Duration::from_secs(pause);
            p.online(&a, None, now);
            assert!(p.ask(&a, now - Duration::from_millis(1)).is_none());
        }
        shown(&mut p, &a, now);
        let check = p.check(&a, now + REPEAT).unwrap();
        p.answered("a", check, Err(Denied), now + REPEAT, SystemTime::now());
        assert!(p.image(&a).is_none());
        assert!(p.ask(&a, now + REPEAT + RETRY).is_some());
    }

    #[test]
    fn a_lost_transfer_triggers_only_an_authorization_check() {
        let (mut p, now, a) = (OnlinePreviews::default(), Instant::now(), host("a", "1"));
        shown(&mut p, &a, now);
        let still = p.image(&a).unwrap().0.clone();
        assert!(!p.recheck(&host("a", "new"), now));
        assert!(p.check(&a, now).is_none());
        assert!(p.recheck(&a, now));
        let check = p.check(&a, now).unwrap();
        assert!(p.ask(&a, now).is_none());
        assert!(!p.recheck(&a, now));
        p.answered("a", check, Err(NotNow), now, SystemTime::now());
        assert!(Arc::ptr_eq(&still, &p.image(&a).unwrap().0));
        let check = p.check(&a, now).unwrap();
        p.answered("a", check, Err(Revoked), now, SystemTime::now());
        assert!(p.image(&a).is_none() && !p.recheck(&a, now));
        assert!(p.ask(&a, now + REPEAT).is_none());
    }

    #[test]
    fn a_pending_check_hides_the_still_until_the_same_pairing_is_verified() {
        let (mut p, now, a) = (OnlinePreviews::default(), Instant::now(), host("a", "1"));
        shown(&mut p, &a, now);
        let old = p.image(&a).unwrap().0.clone();
        let check = p.check(&a, now + REPEAT).unwrap();
        p.answered("a", check, Err(Denied), now + REPEAT, SystemTime::now());
        assert!(p.image(&a).is_none());
        shown(&mut p, &a, now + REPEAT + RETRY);
        assert!(!Arc::ptr_eq(&old, &p.image(&a).unwrap().0));
    }

    #[test]
    fn revocation_survives_session_and_connectivity_changes_for_only_one_pairing() {
        let (mut p, now) = (OnlinePreviews::default(), Instant::now());
        let (a, b, new) = (host("a", "1"), host("b", "1"), host("a", "2"));
        shown(&mut p, &a, now);
        shown(&mut p, &b, now);
        let late = p.check(&a, now + REPEAT).unwrap();
        let other = p.image(&b).unwrap().0.clone();
        p.invalidate(&a, true, now);
        assert!(p.image(&a).is_none());
        for _ in 0..2 {
            p.offline("a");
            p.online(&a, Some("moved".into()), now);
            p.invalidate(&a, false, now);
            p.answered("a", late, Ok(Some(field())), now, SystemTime::now());
            assert!(p.image(&a).is_none() && p.ask(&a, now + REPEAT * 99).is_none());
            assert!(Arc::ptr_eq(&other, &p.image(&b).unwrap().0));
        }
        p.reconcile(&[new.clone(), b.clone()], "");
        shown(&mut p, &new, now);
        p.offline("a");
        p.invalidate(&new, true, now);
        p.online(&new, None, now);
        assert!(p.ask(&new, now + REPEAT * 99).is_none());
        assert!(p.image(&b).is_some());
    }

    #[test]
    fn nothing_old_comes_back() {
        let end: [(&str, fn(&mut OnlinePreviews, Instant)); 4] = [
            ("offline or unpaired here", |p, _| p.offline("a")),
            ("unpaired by the Host", |p, _| p.withdraw("a", true, Instant::now())),
            ("turned off", |p, now| p.restart(now)),
            ("paired again", |p, now| p.online(&host("a", "2"), None, now)),
        ];
        for (why, end) in end {
            let (mut p, now, a) = (OnlinePreviews::default(), Instant::now(), host("a", "1"));
            shown(&mut p, &a, now);
            end(&mut p, now);
            assert!(p.image(&a).is_none() && p.image(&host("a", "2")).is_none(), "{why}");
            assert_eq!(p.retired.len(), 1, "leaves the atlas: {why}");

            // An answer that arrives afterwards, also during the next request.
            let mut p = OnlinePreviews::default();
            p.online(&a, None, now);
            let late = p.ask(&a, now).unwrap();
            end(&mut p, now);
            p.answered("a", late, Ok(Some(field())), now, SystemTime::now());
            for token in ["1", "2"] {
                let again = host("a", token);
                assert!(p.image(&again).is_none(), "{why}");
                p.online(&again, None, now);
                p.ask(&again, now);
                p.answered("a", late, Ok(Some(field())), now, SystemTime::now());
                assert!(p.image(&again).is_none(), "{why}");
            }
        }
    }

    #[test]
    fn turning_previews_off_and_on_again_asks_every_host_once() {
        let (mut p, now) = (OnlinePreviews::default(), Instant::now());
        let hosts = ["a", "b", "c"].map(|id| host(id, "1"));
        hosts.iter().for_each(|h| shown(&mut p, h, now));
        p.restart(now);
        assert!(hosts.iter().all(|h| p.image(h).is_none()) && p.retired.len() == 3);
        for h in &hosts {
            assert!(p.ask(h, now).is_some() && p.ask(h, now).is_none());
        }
    }
}
