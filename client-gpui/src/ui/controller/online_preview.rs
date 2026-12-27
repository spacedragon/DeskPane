//! One still preview of each paired Host on its device page. It is fetched when
//! the Host comes online, without opening the desktop, and the Host has blurred
//! it before sending. It stays as it is until the Host goes offline, also
//! during and after a session or while the Host is locked. It is only in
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
    token: String,
    /// Where the last check found the Host, if it speaks QUIC.
    route: Option<String>,
    /// When to ask. Nothing is asked during a request or after an answer.
    next: Option<Instant>,
    failed: bool,
    /// The request whose answer still counts.
    request: Option<u64>,
    image: Option<(Arc<RenderImage>, SystemTime)>,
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
        if self.hosts.get(&host.host_id).is_none_or(|p| p.token != host.auth_token) {
            self.offline(&host.host_id);
            let period = Period {
                token: host.auth_token.clone(),
                route: None,
                next: Some(now),
                failed: false,
                request: None,
                image: None,
            };
            self.hosts.insert(host.host_id.clone(), period);
        }
        if let (Some(period), Some(route)) = (self.hosts.get_mut(&host.host_id), route) {
            period.route = Some(route);
        }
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
            (period.next, period.failed, period.request) = (Some(now), false, None);
        }
    }

    /// The Host has ended the pairing. Nothing is asked before a new one.
    fn revoke(&mut self, host_id: &str) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            self.retired.extend(period.image.take().map(|(image, _)| image));
            (period.next, period.request) = (None, None);
        }
    }

    /// Returns the number that the answer has to name, if it is time to ask.
    fn ask(&mut self, host: &PairedHostRecord, now: Instant) -> Option<u64> {
        let period = self.hosts.get_mut(&host.host_id).filter(|p| p.token == host.auth_token)?;
        period.next.take_if(|at| *at <= now)?;
        self.last_request += 1;
        period.request = Some(self.last_request);
        period.request
    }

    fn answered(
        &mut self,
        host_id: &str,
        request: u64,
        answer: Result<FrostedPreview, SnapshotError>,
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
            Ok(preview) => period.image = Some((last_picture::render(&preview), time)),
            Err(SnapshotError::NotNow) => {
                period.next = Some(now + if period.failed { REPEAT } else { RETRY });
                period.failed = true;
            }
            Err(SnapshotError::Unsupported | SnapshotError::Revoked) => {}
        }
    }

    fn image(&self, host: &PairedHostRecord) -> Option<&(Arc<RenderImage>, SystemTime)> {
        self.hosts.get(&host.host_id).filter(|p| p.token == host.auth_token)?.image.as_ref()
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

    /// The Host of the open session no longer accepts this device.
    pub(super) fn session_revoked(&mut self) {
        if let Some(host_id) = self.session_host().map(|h| h.host_id.clone()) {
            self.previews.revoke(&host_id);
        }
    }

    /// Asks the Hosts that are online and have not sent a preview yet.
    pub(in crate::ui) fn fetch_previews(&mut self, cx: &mut Context<Self>) {
        if !self.keeps_last_picture() {
            return;
        }
        for host in &self.store_data.hosts {
            let Some(request) = self.previews.ask(host, Instant::now()) else {
                continue;
            };
            let mut record = host.clone();
            if let Some(route) = self.previews.hosts.get(&host.host_id).and_then(|p| p.route.clone()) {
                // The key stays pinned, whatever was announced.
                record.address = route;
            }
            let host_id = host.host_id.clone();
            let answer = shared_runtime().spawn(snapshot::fetch(
                self.host_client.transport(),
                record,
                self.store_data.client_id.clone(),
                self.store_data.client_name.clone(),
            ));
            cx.spawn(async move |this, cx| {
                let answer = answer.await.unwrap_or(Err(SnapshotError::NotNow));
                if let Err(reason) = &answer {
                    tracing::debug!(?reason, "no desktop preview");
                }
                let _ = this.update(cx, |ctrl, cx| {
                    ctrl.previews.answered(&host_id, request, answer, Instant::now(), SystemTime::now());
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
            None => self.remote_preview().map(|image| (image, None)),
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
        }
    }

    fn field() -> FrostedPreview {
        FrostedPreview::from_bgra(128, 80, 512, &[200; 128 * 80 * 4]).unwrap()
    }

    /// Online with a preview.
    fn shown(p: &mut OnlinePreviews, host: &PairedHostRecord, now: Instant) {
        p.online(host, None, now);
        let request = p.ask(host, now).expect("due");
        p.answered(&host.host_id, request, Ok(field()), now, SystemTime::now());
        assert!(p.image(host).is_some());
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
            ("unpaired by the Host", |p, _| p.revoke("a")),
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
            p.answered("a", late, Ok(field()), now, SystemTime::now());
            for token in ["1", "2"] {
                let again = host("a", token);
                assert!(p.image(&again).is_none(), "{why}");
                p.online(&again, None, now);
                p.ask(&again, now);
                p.answered("a", late, Ok(field()), now, SystemTime::now());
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
