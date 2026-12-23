//! The frosted preview of a paired Host on its device page, without a session.
//! The Host sends one when it comes online. It is only in memory, and only
//! while the Host keeps saying that this device may see it and that its desktop
//! is neither locked nor masked. No stream is opened or decoded for it.
use super::AppController;
use crate::model::{
    last_picture,
    online_snapshot::{OnlineSnapshots, Outcome},
};
use crate::transport::{
    client::shared_runtime,
    snapshot::{self, SnapshotError},
};
use deskpane_protocol::FrostedPreview;
use gpui_kit::{App, Context, RenderImage};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
pub(super) struct OnlinePreviews {
    online: OnlineSnapshots,
    /// Where the last check found each Host, if it speaks QUIC.
    routes: HashMap<String, String>,
    /// The Host with an open session when this was updated last.
    session: Option<String>,
    /// Whether that session shows a preview of its own.
    live: bool,
    /// Drawn for the selected Host.
    drawn: Option<(FrostedPreview, Arc<RenderImage>)>,
    /// Still in the image atlas of each window.
    replaced: Vec<Arc<RenderImage>>,
}

impl OnlinePreviews {
    /// Drops what has expired and draws what the selected Host has now.
    fn update(&mut self, selected: Option<&str>, time: SystemTime) {
        self.online.expire(time);
        let preview = selected.and_then(|id| self.online.preview(id, time)).map(|(p, _)| p);
        if self.drawn.as_ref().map(|(p, _)| *p) != preview {
            self.replaced.extend(self.drawn.take().map(|(_, image)| image));
            self.drawn = preview.map(|p| (p, last_picture::render(&p)));
        }
    }

    /// `drawn` alone never decides, since it may be older than the last word
    /// of the Host.
    fn shown(&self, selected: &str, time: SystemTime) -> Option<(Arc<RenderImage>, SystemTime)> {
        let (preview, taken) = self.online.preview(selected, time)?;
        let (drawn, image) = self.drawn.as_ref()?;
        (*drawn == preview).then(|| (image.clone(), taken))
    }

    fn arrived(
        &mut self,
        host_id: &str,
        request: u64,
        answer: Result<FrostedPreview, SnapshotError>,
        now: Instant,
        time: SystemTime,
    ) {
        let outcome = match &answer {
            Ok(_) | Err(SnapshotError::AlreadySent) => Outcome::Granted,
            Err(SnapshotError::Unsupported | SnapshotError::Revoked) => Outcome::Unsupported,
            Err(SnapshotError::Denied | SnapshotError::Unreachable) => Outcome::Failed,
        };
        if !self.online.answered(host_id, request, outcome, now) {
            return;
        }
        match answer {
            Ok(preview) => self.online.hold(host_id, preview, time),
            Err(SnapshotError::AlreadySent) => self.online.confirm(host_id, time),
            // One lost answer says nothing. The last one runs out by itself.
            Err(SnapshotError::Unreachable) => {}
            Err(SnapshotError::Revoked) => self.online.revoke(host_id),
            Err(SnapshotError::Denied | SnapshotError::Unsupported) => self.online.withdraw(host_id),
        }
    }
}

impl AppController {
    /// May be repeated: only the first time after `host_offline` counts.
    pub(in crate::ui) fn host_online(&mut self, host_id: &str, route: Option<String>) {
        if let Some(route) = route {
            self.previews.routes.insert(host_id.to_owned(), route);
        }
        self.previews.online.online(host_id, Instant::now());
    }

    pub(in crate::ui) fn host_offline(&mut self, host_id: &str) {
        self.previews.online.offline(host_id);
        self.previews.routes.remove(host_id);
    }

    pub(in crate::ui) fn host_uncertain(&mut self, host_id: &str) {
        self.previews.online.uncertain(host_id);
    }

    /// It has just answered, so it is online.
    pub(super) fn host_paired(&mut self, host_id: &str, cx: &mut Context<Self>) {
        self.previews.online.renew(host_id, Instant::now());
        // Pairing has just used the saved address.
        self.previews.routes.remove(host_id);
        self.take_snapshots(true, cx);
    }

    /// The Host of the open session says that its desktop cannot be shown, or
    /// that this device may not see it any longer.
    pub(super) fn withdraw_online_preview(&mut self, revoked: bool) {
        let Some(host_id) = self.session_host().map(|h| h.host_id.clone()) else {
            return;
        };
        if revoked {
            self.previews.online.revoke(&host_id);
        } else {
            self.previews.online.withdraw(&host_id);
        }
    }

    /// Asks the Hosts that are due: all of them, or only for the word that the
    /// preview from them is still valid.
    pub(in crate::ui) fn take_snapshots(&mut self, all: bool, cx: &mut Context<Self>) {
        if self.prefs.skip_last_picture {
            return;
        }
        for host_id in self.previews.online.due(Instant::now()) {
            // Nothing new during a session. It does not vouch for this one.
            let in_use = self.is_host_connected_for(&host_id) || self.is_host_connecting_for(&host_id);
            if (in_use || !all) && !self.previews.online.holds(&host_id) {
                continue;
            }
            let Some(record) = self.store_data.hosts.iter().find(|h| h.host_id == host_id) else {
                self.host_offline(&host_id);
                continue;
            };
            let mut record = record.clone();
            if let Some(route) = self.previews.routes.get(&host_id) {
                // The key stays pinned, whatever was announced.
                record.address.clone_from(route);
            }
            let Some(request) = self.previews.online.ask(&host_id, Instant::now()) else {
                continue;
            };
            let answer = shared_runtime().spawn(snapshot::fetch(
                self.host_client.transport(),
                record,
                self.store_data.client_id.clone(),
                self.store_data.client_name.clone(),
            ));
            cx.spawn(async move |this, cx| {
                let answer = answer.await.unwrap_or(Err(SnapshotError::Unreachable));
                if let Err(reason) = &answer {
                    tracing::debug!(?reason, "no new desktop preview");
                }
                let _ = this.update(cx, |ctrl, cx| {
                    let (now, time) = (Instant::now(), SystemTime::now());
                    ctrl.previews.arrived(&host_id, request, answer, now, time);
                    ctrl.draw_online_preview(cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Call after every event of a Host and regularly.
    pub(super) fn draw_online_preview(&mut self, cx: &mut App) {
        let session = self.session_host().map(|h| h.host_id.clone());
        let session = session.filter(|id| self.is_host_connected_for(id));
        if session != self.previews.session
            && let Some(ended) = std::mem::replace(&mut self.previews.session, session)
        {
            self.previews.online.doubt(&ended, Instant::now());
            self.previews.live = false;
        }
        if self.prefs.skip_last_picture {
            // Also voids what is still under way.
            self.previews.online.restart(Instant::now());
        }
        self.previews.update(self.selected_host_id.as_deref(), SystemTime::now());
        for image in self.previews.replaced.drain(..) {
            cx.drop_image(image, None);
        }
    }

    /// Whether the open session has just brought a preview of its own. Without
    /// one its desktop may be locked, but perhaps the video only starts anew.
    pub(super) fn session_previews(&mut self, live: bool) {
        if std::mem::replace(&mut self.previews.live, live) && !live
            && let Some(host_id) = self.session_host().map(|h| h.host_id.clone())
        {
            self.previews.online.doubt(&host_id, Instant::now());
        }
    }

    /// The preview from when the Host came online, with its Unix time. It stays
    /// as it is during a session. Without one, the preview of the session.
    pub(in crate::ui) fn home_preview(&self) -> Option<(Arc<RenderImage>, Option<i64>)> {
        let host_id = self.selected_host_id.as_deref().filter(|_| self.keeps_last_picture())?;
        // The end of a session may not have been noticed here yet.
        let ended = !self.is_host_connected_for(host_id) && self.previews.session.as_deref() == Some(host_id);
        if ended {
            return None;
        }
        // One in doubt is not replaced meanwhile.
        if !self.previews.online.holds(host_id) {
            return self.remote_preview().map(|image| (image, None));
        }
        let (image, taken) = self.previews.shown(host_id, SystemTime::now())?;
        Some((image, Some(taken.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn frosted(shade: u8) -> FrostedPreview {
        FrostedPreview::from_bgra(128, 80, 512, &[shade; 128 * 80 * 4]).unwrap()
    }

    #[test]
    fn only_the_right_answer_keeps_a_preview_on_the_page() {
        use SnapshotError::*;
        let (now, time) = (Instant::now(), SystemTime::now());
        let answers = [
            (Err(AlreadySent), true),
            (Err(Unreachable), true),
            (Err(Denied), false),
            (Err(Unsupported), false),
            (Err(Revoked), false),
        ];
        for (answer, stays) in answers {
            let mut p = OnlinePreviews::default();
            let ask = |p: &mut OnlinePreviews, answer| {
                let request = p.online.ask("a", now).unwrap();
                p.arrived("a", request, answer, now, time);
            };
            p.online.online("a", now);
            ask(&mut p, Ok(frosted(200)));
            p.update(Some("a"), time);
            let (image, taken) = p.shown("a", time).unwrap();
            assert_eq!(taken, time);
            // Smooth areas from a few blocks, whatever the desktop shows.
            assert!(image.as_bytes(0).unwrap().iter().all(|b| b.abs_diff(204) < 2 || *b == 255));
            assert!(p.shown("b", time).is_none(), "another Host");
            assert!(p.shown("a", time + Duration::from_secs(90)).is_none());

            // The page looks before the next update.
            ask(&mut p, answer);
            assert_eq!(p.shown("a", time).is_some(), stays, "{answer:?}");
            p.update(Some("a"), time);
            assert_eq!(p.drawn.is_some(), stays);
            assert_eq!(p.replaced.len(), usize::from(!stays), "leaves the atlas too");
        }
    }
}
