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
use deskpane_protocol::FrostedPreview;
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

/// From when a Host comes online until it goes offline or is paired anew.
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
    fn matches(&self, host: &PairedHostRecord) -> bool {
        self.pairing.same_pairing(host)
    }
}

#[derive(Default)]
pub(super) struct OnlinePreviews {
    hosts: HashMap<String, Period>,
    last_request: u64,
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

    pub(super) fn reconcile(&mut self, hosts: &[PairedHostRecord]) {
        self.hosts.retain(|_, period| {
            if hosts.iter().any(|host| period.matches(host)) {
                return true;
            }
            self.retired.extend(period.image.take().map(|(image, _)| image));
            false
        });
    }

    /// Also when it is no longer paired. A late answer is void.
    fn offline(&mut self, host_id: &str) {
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
            period.next = (!period.revoked && !period.unsupported).then_some(now + RETRY);
        }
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
        answer: Result<Option<FrostedPreview>, SnapshotError>,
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
            Ok(preview) => {
                if let Some(preview) = preview {
                    period.image = Some((last_picture::render(&preview), time));
                    tracing::info!("blurred desktop preview ready");
                }
                period.check_at = Some(now + REPEAT);
            }
            Err(SnapshotError::NotNow) if period.image.is_some() => {
                // Losing a probe says nothing about access or the display.
                period.check_at = Some(now + REPEAT);
            }
            Err(SnapshotError::NotNow) => {
                period.next = Some(now + if period.failed { REPEAT } else { RETRY });
                period.failed = true;
            }
            Err(reason) => {
                period.unsupported = reason == SnapshotError::Unsupported;
                self.withdraw(host_id, reason == SnapshotError::Revoked, now);
            }
        }
    }

    /// A permission check uses a separate request kind that cannot capture.
    fn check(&mut self, host: &PairedHostRecord, now: Instant) -> Option<u64> {
        let p = self.hosts.get_mut(&host.host_id).filter(|p| p.matches(host) && p.reachable)?;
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
            self.previews.online(host, route, Instant::now());
        }
    }

    pub(in crate::ui) fn host_offline(&mut self, host_id: &str) {
        self.previews.offline(host_id);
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
                        ctrl.withdraw_preview(&record, reason == SnapshotError::Revoked);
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

    fn withdraw_preview(&mut self, host: &PairedHostRecord, revoked: bool) {
        if self.previews.hosts.get(&host.host_id).is_some_and(|p| p.matches(host)) {
            self.previews.withdraw(&host.host_id, revoked, Instant::now());
            if self.session_host_id() == Some(&host.host_id) {
                self.preview.clear();
                self.desktop_access.frosted_preview = false;
            }
        }
    }

    pub(super) fn protected_preview(&mut self) {
        if let Some(host) = self.paired_session_host().cloned() {
            self.withdraw_preview(&host, false);
        }
    }

    pub(in crate::ui) fn host_unknown(&mut self, id: &str) {
        if let Some(p) = self.previews.hosts.get_mut(id) {
            p.reachable = false;
        }
    }

    /// Older Hosts only know the optional session field. Never negotiate
    /// recurring video samples alongside a one-shot request.
    pub(super) fn legacy_preview(&self, host: &PairedHostRecord) -> bool {
        self.keeps_last_picture()
            && self
                .previews
                .hosts
                .get(&host.host_id)
                .is_some_and(|p| p.matches(host) && p.unsupported && !p.revoked)
    }

    /// Asks the Hosts that are online and have not sent a preview yet.
    pub(in crate::ui) fn fetch_previews(&mut self, cx: &mut Context<Self>) {
        if !self.keeps_last_picture() {
            return;
        }
        for host in &self.store_data.hosts {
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
            let host_id = host.host_id.clone();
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
                    if !ctrl.keeps_last_picture() {
                        return;
                    }
                    ctrl.previews.reconcile(&ctrl.store_data.hosts);
                    ctrl.previews.answered(
                        &host_id,
                        request,
                        answer,
                        Instant::now(),
                        SystemTime::now(),
                    );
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
            client_id: None,
        }
    }

    fn field() -> FrostedPreview {
        FrostedPreview::from_bgra(128, 80, 512, &[200; 128 * 80 * 4]).unwrap()
    }

    /// Online with a preview.
    fn shown(p: &mut OnlinePreviews, host: &PairedHostRecord, now: Instant) {
        p.online(host, None, now);
        let request = p.ask(host, now).expect("due");
        p.answered(&host.host_id, request, Ok(Some(field())), now, SystemTime::now());
        assert!(p.image(host).is_some());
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
            p.reconcile(&[changed.clone()]);
            assert!(p.image(&a).is_none());
            shown(&mut p, &changed, now);
            assert!(!p.hosts["a"].matches(&a));
        }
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
        shown(&mut p, &a, now);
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
